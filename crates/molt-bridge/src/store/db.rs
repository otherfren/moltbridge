use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use redb::{
    Builder, Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use zeroize::Zeroizing;

use super::records::{
    Bot, Customer, CustomerState, DoorKey, InboxRecord, InboxState, NewAnswer, NewMessage,
    OutboxRecord, Part, PartMark, Profile, RequestRecord, StoredBody,
};
use super::seal::{load_key_file, IdempotencyKey, Private, Sealer, Table, TelegramId};
use super::{Error, Result};

pub(super) const DB_FILE: &str = "bridge.redb";
const LOCK_FILE: &str = "lock";
const SCHEMA: u32 = 1;
/// The one record key in plain text: a wrong key must fail on it, not miss it.
const SCHEMA_KEY: &[u8] = b"schema";
const CACHE_BYTES: usize = 16 * 1024 * 1024;

const BOT: &[u8] = b"bot";
const OFFSET: &[u8] = b"offset";
const DOOR_KEYS: &[u8] = b"door_keys";
const SEQ: &[u8] = b"seq";

pub(super) fn definition(t: Table) -> TableDefinition<'static, &'static [u8], &'static [u8]> {
    TableDefinition::new(t.name())
}

/// Every method that writes is one durable commit.
pub struct Store {
    pub(super) sealer: Sealer,
    pub(super) db: Database,
    // after `db`: fields drop in order, the lock goes last
    _lock: File,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Sets up a new store. Never replaces one.
    pub fn create(data_dir: &Path, key_file: &Path) -> Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(data_dir)?;
        let sealer = Sealer::new(&*load_key_file(key_file, data_dir)?);
        let lock = lock(data_dir)?;
        let path = data_dir.join(DB_FILE);
        if path.try_exists()? {
            return Err(Error::Exists);
        }
        // redb refuses a half-written file, so a crash must not leave one under the real name
        let fresh = data_dir.join(format!("{DB_FILE}.new"));
        match fs::remove_file(&fresh) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(&fresh)?;
        let db = builder().create(&fresh)?;
        let tx = db.begin_write()?;
        for t in Table::ALL {
            tx.open_table(definition(t))?;
        }
        tx.open_table(definition(Table::Meta))?.insert(SCHEMA_KEY, schema_value(&sealer)?.as_slice())?;
        tx.commit()?;
        db.close()?;
        fs::rename(&fresh, &path)?;
        File::open(data_dir)?.sync_all()?;
        Self::start(sealer, &path, lock)
    }

    /// Opens an existing store. Parts left in `sending` become uncertain.
    pub fn open(data_dir: &Path, key_file: &Path) -> Result<Self> {
        let path = data_dir.join(DB_FILE);
        if !path.try_exists()? {
            return Err(Error::Missing);
        }
        let sealer = Sealer::new(&*load_key_file(key_file, data_dir)?);
        let lock = lock(data_dir)?;
        Self::start(sealer, &path, lock)
    }

    fn start(sealer: Sealer, path: &Path, lock: File) -> Result<Self> {
        let db = builder().open(path)?;
        check_schema(&db, &sealer)?;
        let store = Self { sealer, db, _lock: lock };
        store.settle_interrupted_sends()?;
        Ok(store)
    }

    fn settle_interrupted_sends(&self) -> Result<()> {
        self.write(|tx| {
            for mut o in tx.all::<OutboxRecord>(Table::Outbox)? {
                let mut changed = false;
                for part in o.parts.iter_mut().filter(|p| p.mark == PartMark::Sending) {
                    part.mark = PartMark::Uncertain;
                    changed = true;
                }
                if changed {
                    tx.put(Table::Outbox, o.id.as_bytes(), &o)?;
                }
            }
            Ok(())
        })
    }

    // --- bot and door keys ---

    /// Stores the bot or its new token. The bot itself cannot change.
    pub fn set_bot(&self, bot: &Bot) -> Result<()> {
        self.write(|tx| match tx.get::<Bot>(Table::Meta, BOT)? {
            Some(old) if old.id != bot.id => Err(Error::OtherBot),
            _ => tx.put(Table::Meta, BOT, bot),
        })
    }

    pub fn bot(&self) -> Result<Option<Bot>> {
        self.get(Table::Meta, BOT)
    }

    /// Adds a door key, keeps the previous one, and returns the new generation.
    pub fn add_door_key(&self, secret: &Private) -> Result<u32> {
        self.write(|tx| {
            let mut keys: Vec<DoorKey> = tx.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default();
            let generation = keys.last().map_or(1, |k| k.generation + 1);
            keys.push(DoorKey { generation, secret: secret.clone() });
            let old = keys.len().saturating_sub(2);
            keys.drain(..old);
            tx.put(Table::Meta, DOOR_KEYS, &keys)?;
            Ok(generation)
        })
    }

    pub fn current_door_key(&self) -> Result<Option<DoorKey>> {
        Ok(self.door_keys()?.pop())
    }

    pub fn door_key(&self, generation: u32) -> Result<Option<DoorKey>> {
        Ok(self.door_keys()?.into_iter().find(|k| k.generation == generation))
    }

    fn door_keys(&self) -> Result<Vec<DoorKey>> {
        Ok(self.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default())
    }

    // --- customers ---

    /// False if the customer is already known; the stored record then stays.
    pub fn add_customer(&self, customer: &Customer) -> Result<bool> {
        let id = customer.user_id.0.to_le_bytes();
        self.write(|tx| {
            if tx.get::<Customer>(Table::Customers, &id)?.is_some() {
                return Ok(false);
            }
            tx.put(Table::Customers, &id, customer)?;
            Ok(true)
        })
    }

    pub fn update_profile(&self, user_id: TelegramId, profile: &Profile) -> Result<()> {
        self.change_customer(user_id, |c| c.profile = profile.clone())
    }

    pub fn set_customer_state(&self, user_id: TelegramId, state: CustomerState) -> Result<()> {
        self.change_customer(user_id, |c| c.state = state)
    }

    fn change_customer(&self, id: TelegramId, f: impl FnOnce(&mut Customer)) -> Result<()> {
        let id = id.0.to_le_bytes();
        self.write(|tx| {
            let mut c: Customer = tx.need(Table::Customers, &id, "customer")?;
            f(&mut c);
            tx.put(Table::Customers, &id, &c)
        })
    }

    pub fn customer(&self, user_id: TelegramId) -> Result<Option<Customer>> {
        self.get(Table::Customers, &user_id.0.to_le_bytes())
    }

    pub fn customers(&self) -> Result<Vec<Customer>> {
        self.all(Table::Customers)
    }

    // --- intake ---

    /// Stores the batch and the next `getUpdates` offset in one commit and returns how
    /// many messages were new. The offset may be lower than the last: ids can restart.
    pub fn commit_batch(&self, offset: i64, messages: &[NewMessage]) -> Result<usize> {
        self.write(|tx| {
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let mut added = 0;
            for m in messages {
                let text = m.text.as_ref().map(Private::expose);
                let key =
                    self.sealer.idempotency_key(bot.id, m.chat_id, m.message_id, m.edit_date, text);
                let id = key.as_str().as_bytes();
                if tx.get::<InboxRecord>(Table::Inbox, id)?.is_some() {
                    continue;
                }
                let record = InboxRecord {
                    seq: tx.next_seq()?,
                    key: key.clone(),
                    chat_id: m.chat_id,
                    message_id: m.message_id,
                    date: m.date,
                    edit_date: m.edit_date,
                    reply_to: m.reply_to,
                    text: m.text.clone(),
                    omitted: m.omitted.clone(),
                    body: None,
                    request_id: None,
                    state: InboxState::New,
                };
                tx.put(Table::Inbox, id, &record)?;
                added += 1;
            }
            tx.put(Table::Meta, OFFSET, &offset)?;
            Ok(added)
        })
    }

    pub fn offset(&self) -> Result<Option<i64>> {
        self.get(Table::Meta, OFFSET)
    }

    /// All messages in arrival order.
    pub fn inbox(&self) -> Result<Vec<InboxRecord>> {
        let mut rows: Vec<InboxRecord> = self.all(Table::Inbox)?;
        rows.sort_by_key(|r| r.seq);
        Ok(rows)
    }

    pub fn message(&self, key: &IdempotencyKey) -> Result<Option<InboxRecord>> {
        self.get(Table::Inbox, key.as_str().as_bytes())
    }

    // --- request ---

    /// Stores the request body before its first submit. It cannot be replaced.
    pub fn store_body(&self, key: &IdempotencyKey, json: &Private, key_generation: u32) -> Result<()> {
        self.change_message(key, |m| {
            if m.state != InboxState::New {
                return Err(Error::Illegal("body on a message that is not new"));
            }
            m.body = Some(StoredBody { json: json.clone(), key_generation });
            m.state = InboxState::Submitting;
            Ok(())
        })
    }

    /// Stores the id the door returned. Repeating the same id is harmless.
    pub fn store_request_id(&self, key: &IdempotencyKey, request_id: &str) -> Result<()> {
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, key.as_str().as_bytes(), "message")?;
            if m.request_id.as_deref() == Some(request_id) {
                return Ok(());
            }
            if m.state != InboxState::Submitting {
                return Err(Error::Illegal("request id on a message that is not submitting"));
            }
            if tx.get::<RequestRecord>(Table::Requests, request_id.as_bytes())?.is_some() {
                return Err(Error::Illegal("request id of another message"));
            }
            m.request_id = Some(request_id.to_owned());
            m.state = InboxState::Open;
            tx.put(Table::Inbox, key.as_str().as_bytes(), &m)?;
            let request = RequestRecord {
                request_id: request_id.to_owned(),
                key: key.clone(),
                chat_id: m.chat_id,
                message_id: m.message_id,
                answers: Vec::new(),
            };
            tx.put(Table::Requests, request_id.as_bytes(), &request)
        })
    }

    pub fn request(&self, request_id: &str) -> Result<Option<RequestRecord>> {
        self.get(Table::Requests, request_id.as_bytes())
    }

    /// Ends a message that gets no answer: refused, discarded or dropped.
    pub fn close_request(&self, key: &IdempotencyKey) -> Result<()> {
        self.change_message(key, |m| {
            if m.state == InboxState::Closed {
                return Err(Error::Illegal("message already closed"));
            }
            m.state = InboxState::Closed;
            Ok(())
        })
    }

    fn change_message(
        &self,
        key: &IdempotencyKey,
        f: impl FnOnce(&mut InboxRecord) -> Result<()>,
    ) -> Result<()> {
        let id = key.as_str().as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            f(&mut m)?;
            tx.put(Table::Inbox, id, &m)
        })
    }

    // --- answers ---

    /// False if the answer is already stored; its parts and marks then stay.
    pub fn store_answer(&self, answer: &NewAnswer) -> Result<bool> {
        if answer.parts.is_empty() {
            return Err(Error::Illegal("answer without parts"));
        }
        self.write(|tx| {
            if tx.get::<OutboxRecord>(Table::Outbox, answer.id.as_bytes())?.is_some() {
                return Ok(false);
            }
            let request_id = answer.request_id.as_bytes();
            let mut request: RequestRecord = tx.need(Table::Requests, request_id, "request")?;
            request.answers.push(answer.id.clone());
            tx.put(Table::Requests, request_id, &request)?;
            if answer.closes_request {
                let id = request.key.as_str().as_bytes();
                let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
                m.state = InboxState::Closed;
                tx.put(Table::Inbox, id, &m)?;
            }
            let part = |t: &Private| Part { text: Some(t.clone()), mark: PartMark::Pending };
            let record = OutboxRecord {
                seq: tx.next_seq()?,
                id: answer.id.clone(),
                request_id: answer.request_id.clone(),
                chat_id: request.chat_id,
                parts: answer.parts.iter().map(part).collect(),
            };
            tx.put(Table::Outbox, answer.id.as_bytes(), &record)?;
            Ok(true)
        })
    }

    pub fn answer(&self, id: &str) -> Result<Option<OutboxRecord>> {
        self.get(Table::Outbox, id.as_bytes())
    }

    /// All answers in the order they were stored.
    pub fn outbox(&self) -> Result<Vec<OutboxRecord>> {
        let mut rows: Vec<OutboxRecord> = self.all(Table::Outbox)?;
        rows.sort_by_key(|r| r.seq);
        Ok(rows)
    }

    /// Moves one part to its next mark. A part is sent only after every earlier one.
    pub fn mark_part(&self, answer_id: &str, index: usize, next: PartMark) -> Result<()> {
        self.write(|tx| {
            let mut o: OutboxRecord = tx.need(Table::Outbox, answer_id.as_bytes(), "answer")?;
            let part = o.parts.get(index).ok_or(Error::Unknown("part"))?;
            if !part.mark.may_become(next) {
                return Err(Error::Illegal("part mark"));
            }
            let earlier_sent =
                o.parts[..index].iter().all(|p| matches!(p.mark, PartMark::Sent { .. }));
            if next == PartMark::Sending && !earlier_sent {
                return Err(Error::Illegal("an earlier part is not sent"));
            }
            o.parts[index].mark = next;
            tx.put(Table::Outbox, answer_id.as_bytes(), &o)
        })
    }

    // --- deletion ---

    /// Drops message text, body and answer texts. The records stay, so a refetched
    /// update is still known.
    pub fn delete_text(&self, key: &IdempotencyKey) -> Result<()> {
        let id = key.as_str().as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            if m.state != InboxState::Closed {
                return Err(Error::Illegal("text of an open request"));
            }
            if let Some(request_id) = &m.request_id {
                let r: RequestRecord = tx.need(Table::Requests, request_id.as_bytes(), "request")?;
                for answer in &r.answers {
                    let mut o: OutboxRecord = tx.need(Table::Outbox, answer.as_bytes(), "answer")?;
                    if !o.is_settled() {
                        return Err(Error::Illegal("text of an unsettled answer"));
                    }
                    o.parts.iter_mut().for_each(|p| p.text = None);
                    tx.put(Table::Outbox, answer.as_bytes(), &o)?;
                }
            }
            m.text = None;
            m.body = None;
            tx.put(Table::Inbox, id, &m)
        })
    }

    // --- access ---

    fn write<R>(&self, f: impl FnOnce(&Tx) -> Result<R>) -> Result<R> {
        let tx = Tx { tx: self.db.begin_write()?, sealer: &self.sealer };
        let out = f(&tx)?;
        tx.tx.commit()?;
        Ok(out)
    }

    fn get<T: DeserializeOwned>(&self, t: Table, id: &[u8]) -> Result<Option<T>> {
        let k = self.sealer.record_key(t, id);
        let table = self.db.begin_read()?.open_table(definition(t))?;
        read_one(&self.sealer, t, &table, &k)
    }

    fn all<T: DeserializeOwned>(&self, t: Table) -> Result<Vec<T>> {
        read_all(&self.sealer, t, &self.db.begin_read()?.open_table(definition(t))?)
    }
}

struct Tx<'a> {
    tx: WriteTransaction,
    sealer: &'a Sealer,
}

impl Tx<'_> {
    fn get<T: DeserializeOwned>(&self, t: Table, id: &[u8]) -> Result<Option<T>> {
        let k = self.sealer.record_key(t, id);
        read_one(self.sealer, t, &self.tx.open_table(definition(t))?, &k)
    }

    fn need<T: DeserializeOwned>(&self, t: Table, id: &[u8], what: &'static str) -> Result<T> {
        self.get(t, id)?.ok_or(Error::Unknown(what))
    }

    fn all<T: DeserializeOwned>(&self, t: Table) -> Result<Vec<T>> {
        read_all(self.sealer, t, &self.tx.open_table(definition(t))?)
    }

    fn put<T: Serialize>(&self, t: Table, id: &[u8], value: &T) -> Result<()> {
        let k = self.sealer.record_key(t, id);
        let plain =
            Zeroizing::new(serde_json::to_vec(value).map_err(|_| Error::Malformed(t.name()))?);
        let blob = self.sealer.seal(t, &k, &plain)?;
        self.tx.open_table(definition(t))?.insert(k.as_slice(), blob.as_slice())?;
        Ok(())
    }

    fn next_seq(&self) -> Result<u64> {
        let seq = self.get::<u64>(Table::Meta, SEQ)?.unwrap_or(0) + 1;
        self.put(Table::Meta, SEQ, &seq)?;
        Ok(seq)
    }
}

fn read_one<T: DeserializeOwned>(
    sealer: &Sealer,
    t: Table,
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    k: &[u8],
) -> Result<Option<T>> {
    table.get(k)?.map(|v| decode(sealer, t, k, v.value())).transpose()
}

fn read_all<T: DeserializeOwned>(
    sealer: &Sealer,
    t: Table,
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for row in table.iter()? {
        let (k, v) = row?;
        out.push(decode(sealer, t, k.value(), v.value())?);
    }
    Ok(out)
}

fn decode<T: DeserializeOwned>(sealer: &Sealer, t: Table, k: &[u8], blob: &[u8]) -> Result<T> {
    // serde_json errors can quote the value, so they are not passed on
    serde_json::from_slice(&sealer.open(t, k, blob)?).map_err(|_| Error::Malformed(t.name()))
}

fn builder() -> Builder {
    let mut b = Database::builder();
    // without the check a damaged file may panic instead of failing
    b.set_cache_size(CACHE_BYTES).set_check_integrity_on_open(true);
    b
}

fn lock(data_dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::Locked),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Version in plain text for a later build, then the same version sealed.
fn schema_value(sealer: &Sealer) -> Result<Vec<u8>> {
    let version = SCHEMA.to_le_bytes();
    Ok([version.as_slice(), &sealer.seal(Table::Meta, SCHEMA_KEY, &version)?].concat())
}

fn check_schema(db: &Database, sealer: &Sealer) -> Result<()> {
    let bad = Error::Malformed("meta");
    let table = db.begin_read()?.open_table(definition(Table::Meta))?;
    let Some(value) = table.get(SCHEMA_KEY)? else { return Err(bad) };
    let Some((version, sealed)) = value.value().split_first_chunk::<4>() else { return Err(bad) };
    let found = u32::from_le_bytes(*version);
    if found != SCHEMA {
        return Err(Error::Schema { found, known: SCHEMA });
    }
    if sealer.open(Table::Meta, SCHEMA_KEY, sealed)?.as_slice() != version {
        return Err(bad);
    }
    Ok(())
}
