use std::collections::{HashMap, HashSet};

use redb::{ReadTransaction, ReadableTableMetadata, TableHandle};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::store::answers::{NOTES, OUTGOING, PLACES};
use crate::store::operator::{ExportNote, BOT_NAME, EXPORTED, LINEAGE, MACHINE};
use crate::store::{Lineage, Note, Shelved, NOBODY};

const COMPLETE: &[u8] = b"backup";
const DAMAGED: Error = Error::Backup("backup incomplete or damaged");
const NEWER: Error = Error::Backup("backup made by a newer version");

#[derive(Deserialize, Serialize)]
struct Complete {
    version: u32,
    made_at: i64,
    #[serde(default)]
    sha256: [u8; 32],
}

pub(super) fn rows(from: &ReadTransaction, sealer: &Sealer, to: Option<&WriteTransaction>, live: bool) -> Result<[u8; 32]> {
    let records = Table::records(check_schema(from, sealer, SCHEMA)?);
    let tables = from.list_tables()?.filter(|h| !live || !Table::INDEX.iter().any(|t| t.name() == h.name()));
    if tables.count() != records.clone().count() || from.list_multimap_tables()?.next().is_some() {
        return Err(Error::Inconsistent);
    }
    let skip = sealer.record_key(Table::Meta, COMPLETE);
    let mut hash = Sha256::new();
    for t in records {
        let mut table = to.map(|tx| tx.open_table(definition(t))).transpose()?;
        for row in from.open_table(definition(t))?.iter()? {
            let (k, v) = row?;
            if t == Table::Meta && k.value() == skip {
                continue;
            }
            hash.update(t.name());
            for bytes in [k.value(), v.value()] {
                hash.update((bytes.len() as u32).to_le_bytes());
                hash.update(bytes);
            }
            if let Some(table) = &mut table {
                table.insert(k.value(), v.value())?;
            }
        }
    }
    Ok(hash.finalize().into())
}

fn archive_key(key: &Path, data: &Path) -> Result<Sealer> {
    if !key.try_exists()? {
        return Err(Error::Backup("key file is missing"));
    }
    Ok(Sealer::new(&*load_key_file(key, data, rustix::process::geteuid().as_raw())?))
}

pub(crate) fn make(data: &Path, key: &Path, path: &Path) -> Result<(Lineage, Value)> {
    let source = data.join(DB_FILE);
    if !source.try_exists()? {
        return Err(Error::Missing);
    }
    check_data_dir(data, rustix::process::geteuid().as_raw())?;
    let _lock = lock(data)?;
    let sealer = archive_key(key, data)?;
    if path.try_exists()? {
        return Err(Error::Backup("destination already exists"));
    }
    let db = checked_builder().open(source)?;
    let tx = db.begin_read()?;
    let bridge = check_schema(&tx, &sealer, SCHEMA)?;
    let index = index::compare(&tx, &sealer, Store::bytes(&tx, bridge, &mut || Ok(()))?);
    let (lineage, mut report) = fresh(path, &tx, &sealer, None)?;
    report["index"] = match index {
        Ok(index::IndexCheck::Ok) => json!("ok"),
        Ok(index::IndexCheck::Rebuild) => json!("rebuild"),
        Ok(index::IndexCheck::Mismatch(tables)) => {
            report["index_tables"] = json!(tables);
            json!("mismatch")
        }
        Err(_) => json!("mismatch"),
    };
    Ok((lineage, report))
}

fn fresh(path: &Path, from: &ReadTransaction, sealer: &Sealer, original: Option<Complete>) -> Result<(Lineage, Value)> {
    put_made(path, false, |_, fresh| {
        let copy = checked_builder().create(fresh)?;
        let tx = Tx::new(begin_write(&copy)?, sealer);
        let sha256 = rows(from, sealer, Some(&tx.tx), original.is_none())?;
        if let Some(mark) = &original {
            if mark.sha256 != sha256 {
                return Err(DAMAGED);
            }
        } else {
            tx.put(Table::Meta, COMPLETE, &Complete { version: 1, made_at: unix_now(), sha256 })?;
        }
        tx.tx.commit()?;
        copy.close()?;
        let db = checked_builder().open_read_only(fresh)?;
        let tx = db.begin_read()?;
        check_schema(&tx, sealer, SCHEMA)?;
        let marked = original.is_none();
        let mark = match original {
            Some(mark) => mark,
            None => completion(&tx, sealer)?,
        };
        verify(&tx, sealer, mark, marked)
    })
}

pub(crate) fn restore(data: &Path, key: &Path, path: &Path, verify_only: bool) -> Result<(Lineage, Value)> {
    if !path.try_exists()? {
        return Err(Error::Backup("backup file is missing"));
    }
    let sealer = archive_key(key, data)?;
    if !fs::metadata(path)?.is_file() {
        return Err(Error::Backup("not a backup"));
    }
    let db = checked_builder().open_read_only(path)?;
    let tx = db.begin_read()?;
    check_schema(&tx, &sealer, SCHEMA).map_err(|e| match e {
        Error::Unseal(_) => Error::Backup("wrong key"),
        Error::Schema { found, known } if found > known => NEWER,
        e => e,
    })?;
    let mark = completion(&tx, &sealer)?;
    if verify_only {
        return verify(&tx, &sealer, mark, true);
    }
    create_dirs(data, sync_dir)?;
    check_data_dir(data, rustix::process::geteuid().as_raw())?;
    let _lock = lock(data)?;
    let dest = data.join(DB_FILE);
    if dest.try_exists()? {
        return Err(Error::Exists);
    }
    fresh(&dest, &tx, &sealer, Some(mark))
}

fn completion(tx: &ReadTransaction, sealer: &Sealer) -> Result<Complete> {
    let meta = tx.open_table(definition(Table::Meta))?;
    let k = sealer.record_key(Table::Meta, COMPLETE);
    let mark: Complete = read_one(sealer, Table::Meta, &meta, &k)?.ok_or(Error::Backup("not a backup"))?;
    if mark.version > 1 {
        return Err(NEWER);
    }
    if mark.version != 1 || mark.made_at <= 0 {
        return Err(DAMAGED);
    }
    Ok(mark)
}

fn verify(tx: &ReadTransaction, sealer: &Sealer, mark: Complete, marked: bool) -> Result<(Lineage, Value)> {
    if rows(tx, sealer, None, false)? != mark.sha256 {
        return Err(DAMAGED);
    }
    let (lineage, mut report) = records(tx, sealer, marked)?;
    report["made_at"] = json!(mark.made_at);
    Ok((lineage, report))
}

#[cfg(test)]
impl Store {
    pub(crate) fn check_records(&self) -> Result<()> {
        let tx = self.db.begin_read()?;
        check_schema(&tx, &self.sealer, SCHEMA)?;
        records(&tx, &self.sealer, false).map(|_| ())
    }
}

pub(super) fn each<T: DeserializeOwned>(
    tx: &ReadTransaction,
    sealer: &Sealer,
    t: Table,
    mut check: impl FnMut(T, &[u8]) -> Result<()>,
) -> Result<()> {
    for row in tx.open_table(definition(t))?.iter()? {
        let (key, value) = row?;
        check(decode(sealer, t, key.value(), value.value())?, key.value())?;
    }
    Ok(())
}

fn records(tx: &ReadTransaction, sealer: &Sealer, marked: bool) -> Result<(Lineage, Value)> {
    let bridge = check_schema(tx, sealer, SCHEMA)?;
    if bridge { mode::check(tx, sealer)?; }
    let meta = tx.open_table(definition(Table::Meta))?;
    let mut known = 1 + u64::from(marked);
    macro_rules! field {
        ($name:expr, $ty:ty) => {{
            let key = sealer.record_key(Table::Meta, $name);
            let value = read_one::<$ty>(sealer, Table::Meta, &meta, &key)?;
            known += u64::from(value.is_some());
            value
        }};
    }
    let lineage = field!(LINEAGE, Lineage).ok_or(Error::Inconsistent)?;
    let bot = field!(BOT, Bot);
    let name = field!(BOT_NAME, String);
    let keys = field!(DOOR_KEYS, Vec<DoorKey>).unwrap_or_default();
    // a store founded in the bridge mode never had the API key mode's bot
    let founded = bridge && bot.is_none() && name.is_none() && keys.is_empty();
    let seq = field!(SEQ, u64).unwrap_or_default();
    let seen = field!(SEEN, Vec<Seen>);
    let cursor = field!(CURSOR, Cursor);
    field!(MACHINE, Zeroizing<[u8; 32]>);
    field!(EXPORTED, ExportNote);
    field!(NOTES, Vec<Note>);
    field!(PLACES, HashMap<String, u64>);
    let outgoing = field!(OUTGOING, Vec<String>).unwrap_or_default();
    let mut pending: HashSet<_> = outgoing.iter().map(String::as_str).collect();
    if known != meta.len()? || seen.is_some() != cursor.is_some() || pending.len() != outgoing.len()
        || (!founded && (name.is_none_or(|n| n.is_empty()) || keys.is_empty()
            || bot.is_none_or(|b| b.token.expose().is_empty())))
        || (founded && (cursor.is_some() || !outgoing.is_empty()))
        || lineage.id.len() != 32 || !lineage.id.bytes().all(|b| b.is_ascii_hexdigit())
        || keys.iter().any(|k| door_key_id(k.secret.expose()) != Some(&k.id) || k.id != keys[0].id)
        || keys.windows(2).any(|p| p[0].generation >= p[1].generation)
    {
        return Err(Error::Inconsistent);
    }

    let mut waiting = HashMap::new();
    let mut requests = HashMap::new();
    let mut answers = HashMap::new();
    let [mut new, mut submitting, mut undecided, mut open, mut closed] = [0usize; 5];
    let (mut repeat_messages, mut repeat_answers) = (0usize, 0usize);
    let [mut queued, mut uncertain, mut failed, mut unconfirmed] = [0usize; 4];

    each(tx, sealer, Table::Customers, |r: CustomerRecord, key| {
        let id = r.customer.user_id;
        if id == NOBODY || key != sealer.record_key(Table::Customers, &id.0.to_le_bytes()) {
            return Err(Error::Inconsistent);
        }
        waiting.insert(id, (r.waiting, r.waiting_bytes));
        Ok(())
    })?;
    each(tx, sealer, Table::Inbox, |m: InboxRecord, key| {
        use InboxState::*;
        let unknown = |b: &StoredBody| !keys.iter().any(|k| k.generation == b.key_generation);
        if key != sealer.record_key(Table::Inbox, m.key.as_str().as_bytes())
            || m.seq > seq || m.report.is_some() != (m.chat_id == NOBODY)
            || m.request_id.is_some() != m.received_at.is_some()
            || (m.state != Closed && m.body.as_ref().is_some_and(unknown))
            || (m.state == Closed) != m.closed_at.is_some()
            || (m.state == Open && m.request_id.is_none())
            || (m.state == New && (m.body.is_some() || m.request_id.is_some()))
            || (matches!(m.state, Submitting | Undecided | Open) && m.body.is_none())
        {
            return Err(Error::Inconsistent);
        }
        // Reports can outlive the customer and the answer they refer to.
        if m.report.is_none() {
            let count = waiting.get_mut(&m.chat_id).ok_or(Error::Inconsistent)?;
            if matches!(m.state, New | Submitting | Undecided) {
                count.0 = count.0.checked_sub(1).ok_or(Error::Inconsistent)?;
                count.1 = count.1.checked_sub(text_len(&m.text)).ok_or(Error::Inconsistent)?;
            }
            match m.state {
                New => new += 1,
                Submitting => submitting += 1,
                Undecided => undecided += 1,
                Open => open += 1,
                Closed => closed += 1,
            }
            repeat_messages += usize::from(m.request_id.is_none() && m.state != Closed);
        }
        if let Some(id) = m.request_id {
            if requests.insert(id, (m.key, m.chat_id, m.message_id)).is_some() {
                return Err(Error::Inconsistent);
            }
        }
        Ok(())
    })?;
    each(tx, sealer, Table::Requests, |r: RequestRecord, key| {
        if key != sealer.record_key(Table::Requests, r.request_id.as_bytes())
            || requests.remove(&r.request_id) != Some((r.key, r.chat_id, r.message_id))
        {
            return Err(Error::Inconsistent);
        }
        for id in r.answers {
            if answers.insert(id, (r.request_id.clone(), r.chat_id)).is_some() {
                return Err(Error::Inconsistent);
            }
        }
        Ok(())
    })?;
    each(tx, sealer, Table::Outbox, |o: OutboxRecord, key| {
        let has = |mark| o.parts.iter().any(|p| p.mark == mark);
        let active = !o.is_settled();
        if key != sealer.record_key(Table::Outbox, o.id.as_bytes()) || o.seq > seq || o.parts.is_empty()
            || pending.remove(o.id.as_str()) != (active || o.to_confirm())
            || o.parts.iter().any(|p| !p.mark.is_settled() && p.text.is_none())
        {
            return Err(Error::Inconsistent);
        }
        queued += usize::from(o.has_pending());
        uncertain += usize::from(has(PartMark::Uncertain) || has(PartMark::Sending));
        failed += usize::from(has(PartMark::Failed));
        unconfirmed += usize::from(o.to_confirm());
        repeat_answers += usize::from(active);
        if answers.remove(&o.id) != Some((o.request_id, o.chat_id)) {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    each(tx, sealer, Table::Versions, |v: Version, key| {
        if key != sealer.record_key(Table::Versions, &version_id(v.chat_id, v.message_id))
            || !waiting.contains_key(&v.chat_id)
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    each(tx, sealer, Table::Shelf, |s: Shelved, key| {
        if key != sealer.record_key(Table::Shelf, s.answer.id.as_bytes())
            || s.seq > seq || s.answer.parts.is_empty()
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    each(tx, sealer, Table::Invites, |_: Invite, _| Ok(()))?;
    if !pending.is_empty() || !requests.is_empty() || !answers.is_empty() || waiting.values().any(|n| *n != (0, 0)) {
        return Err(Error::Inconsistent);
    }
    Ok((lineage, json!({
        "customers": waiting.len(),
        "messages": {"new": new, "submitting": submitting, "undecided": undecided, "open": open, "closed": closed},
        "answers": {"waiting": queued, "uncertain": uncertain, "failed": failed, "unconfirmed": unconfirmed},
        "may_repeat": {"messages": repeat_messages, "answers": repeat_answers},
    })))
}
