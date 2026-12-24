use std::collections::HashMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use redb::{
    Builder, Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use zeroize::Zeroizing;

use super::records::{
    BatchResult, Bot, Customer, CustomerState, DoorKey, Dropped, InboxRecord, InboxState,
    IntakeOp, IntakeResult, Invite, NewAnswer, NewMessage, OutboxRecord, Part, PartMark, Profile,
    Redeemed, RequestRecord, Seen, StoredBody, Version, WaitingCap,
};
use super::seal::{invite_code, load_key_file, IdempotencyKey, Private, Sealer, Table, TelegramId};
use super::{Error, Result};

pub(super) const DB_FILE: &str = "bridge.redb";
const LOCK_FILE: &str = "lock";
const SCHEMA: u32 = 2;
/// The one record key in plain text: a wrong key must fail on it, not miss it.
const SCHEMA_KEY: &[u8] = b"schema";
const CACHE_BYTES: usize = 16 * 1024 * 1024;

const BOT: &[u8] = b"bot";
const OFFSET: &[u8] = b"offset";
const DOOR_KEYS: &[u8] = b"door_keys";
const SEQ: &[u8] = b"seq";
const SEEN: &[u8] = b"seen";
/// Batch and offset commit together, so Telegram can repeat at most the last batch,
/// and `getUpdates` returns at most 100 updates. Twice that is kept.
pub(super) const SEEN_MAX: usize = 200;
const DROPPED: &[u8] = b"dropped";

pub(super) fn definition(t: Table) -> TableDefinition<'static, &'static [u8], &'static [u8]> {
    TableDefinition::new(t.name())
}

/// Every method that writes is one durable commit.
pub struct Store {
    pub(super) sealer: Sealer,
    pub(super) db: Database,
    // after `db`: fields drop in order, the lock goes last
    pub(super) _lock: Lock,
}

pub(super) struct Lock(pub(super) File);

impl Drop for Lock {
    fn drop(&mut self) {
        // closing alone keeps the lock while a forked child still holds a copy
        let _ = self.0.unlock();
    }
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    /// Sets up a new store. Never replaces one.
    pub fn create(data_dir: &Path, key_file: &Path) -> Result<Self> {
        create_dirs(data_dir, sync_dir)?;
        let sealer = unlock(data_dir, key_file)?;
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
        let tx = begin_write(&db)?;
        for t in Table::ALL {
            tx.open_table(definition(t))?;
        }
        tx.open_table(definition(Table::Meta))?.insert(SCHEMA_KEY, schema_value(&sealer)?.as_slice())?;
        tx.commit()?;
        db.close()?;
        fs::rename(&fresh, &path)?;
        sync_dir(data_dir)?;
        Self::start(sealer, &path, lock)
    }

    /// Opens an existing store. Parts left in `sending` become uncertain.
    pub fn open(data_dir: &Path, key_file: &Path) -> Result<Self> {
        let path = data_dir.join(DB_FILE);
        if !path.try_exists()? {
            return Err(Error::Missing);
        }
        let sealer = unlock(data_dir, key_file)?;
        let lock = lock(data_dir)?;
        Self::start(sealer, &path, lock)
    }

    fn start(sealer: Sealer, path: &Path, lock: Lock) -> Result<Self> {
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

    /// Adds a door key `mrk_<id>_<secret>` and returns its generation. The id cannot
    /// change. The previous key stays, and every key an unconfirmed body was sent with.
    pub fn add_door_key(&self, secret: &Private) -> Result<u32> {
        let id = door_key_id(secret.expose()).ok_or(Error::Malformed("door key"))?;
        self.write(|tx| {
            let mut keys: Vec<DoorKey> = tx.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default();
            if keys.last().is_some_and(|k| k.id != id) {
                return Err(Error::OtherDoorKey);
            }
            let generation = keys.last().map_or(1, |k| k.generation + 1);
            keys.push(DoorKey { generation, id: id.to_owned(), secret: secret.clone() });
            let in_use: Vec<u32> = tx
                .all::<InboxRecord>(Table::Inbox)?
                .into_iter()
                .filter(|m| m.state == InboxState::Submitting)
                .filter_map(|m| m.body.map(|b| b.key_generation))
                .collect();
            keys.retain(|k| k.generation + 1 >= generation || in_use.contains(&k.generation));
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

    /// Removes everything about a customer. Refused while a message of theirs is not
    /// closed or an answer is not settled.
    pub fn remove_customer(&self, user_id: TelegramId) -> Result<()> {
        let id = user_id.0.to_le_bytes();
        self.write(|tx| {
            tx.need::<Customer>(Table::Customers, &id, "customer")?;
            for m in tx.all::<InboxRecord>(Table::Inbox)?.iter().filter(|m| m.chat_id == user_id) {
                if m.state != InboxState::Closed {
                    return Err(Error::Illegal("customer with an open message"));
                }
                tx.remove(Table::Inbox, m.key.as_str().as_bytes())?;
            }
            for o in tx.all::<OutboxRecord>(Table::Outbox)?.iter().filter(|o| o.chat_id == user_id) {
                if !o.is_settled() {
                    return Err(Error::Illegal("customer with an unsettled answer"));
                }
                tx.remove(Table::Outbox, o.id.as_bytes())?;
            }
            for r in tx.all::<RequestRecord>(Table::Requests)?.iter().filter(|r| r.chat_id == user_id) {
                tx.remove(Table::Requests, r.request_id.as_bytes())?;
            }
            for v in tx.all::<Version>(Table::Versions)?.iter().filter(|v| v.chat_id == user_id) {
                tx.remove(Table::Versions, &version_id(v.chat_id, v.message_id))?;
            }
            let mut seen: Vec<Seen> = tx.get(Table::Meta, SEEN)?.unwrap_or_default();
            seen.retain(|s| s.chat_id != user_id);
            tx.put(Table::Meta, SEEN, &seen)?;
            if let Some(mut dropped) = tx.get::<Vec<Dropped>>(Table::Meta, DROPPED)? {
                dropped.retain(|d| d.user_id != user_id);
                tx.put(Table::Meta, DROPPED, &dropped)?;
            }
            tx.remove(Table::Customers, &id)
        })
    }

    // --- invitations ---

    /// Returns a new single-use code, which cannot be read again. Times are Unix
    /// seconds; expired invitations are dropped on the way.
    pub fn create_invite(&self, now: i64, expires_at: i64) -> Result<Private> {
        let code = invite_code()?;
        self.write(|tx| {
            tx.retain::<Invite>(Table::Invites, |i| now < i.expires_at)?;
            tx.put(Table::Invites, code.expose().as_bytes(), &Invite { expires_at })
        })?;
        Ok(code)
    }

    /// Uses up the code and admits the sender in one commit. A customer who had left
    /// comes back. Any result but `Admitted` changes nothing.
    pub fn redeem_invite(
        &self,
        code: &str,
        now: i64,
        user_id: TelegramId,
        profile: &Profile,
    ) -> Result<Redeemed> {
        self.write(|tx| tx.redeem(code, now, user_id, profile))
    }

    // --- intake ---

    /// Stores the batch and the next `getUpdates` offset in one commit. The offset may
    /// be lower than the last: ids can restart.
    pub fn commit_batch(&self, offset: i64, messages: &[NewMessage]) -> Result<BatchResult> {
        self.write(|tx| {
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let mut seen: Vec<Seen> = tx.get(Table::Meta, SEEN)?.unwrap_or_default();
            let mut result = BatchResult::default();
            for m in messages {
                match tx.add_message(bot.id, m, true, &mut seen)? {
                    Added::New => result.added += 1,
                    Added::Refused => result.refused += 1,
                    Added::Known | Added::Full => {}
                }
            }
            tx.put_seen(seen)?;
            tx.put(Table::Meta, OFFSET, &offset)?;
            Ok(result)
        })
    }

    /// Applies the steps in order and stores the next offset, in one commit. Like
    /// `commit_batch`, for one `getUpdates` reply at a time.
    pub fn commit_intake(&self, offset: i64, ops: &[IntakeOp], cap: WaitingCap) -> Result<IntakeResult> {
        self.write(|tx| {
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let mut seen: Vec<Seen> = tx.get(Table::Meta, SEEN)?.unwrap_or_default();
            let mut result = IntakeResult::default();
            let mut waiting: Option<HashMap<TelegramId, (usize, usize)>> = None;
            for op in ops {
                match op {
                    IntakeOp::Profile { user_id, profile } => {
                        tx.update_customer(*user_id, |c| c.profile = profile.clone())?;
                    }
                    IntakeOp::Left(id) => tx.move_customer(*id, CustomerState::Active, CustomerState::Left)?,
                    IntakeOp::Returned(id) => tx.move_customer(*id, CustomerState::Left, CustomerState::Active)?,
                    IntakeOp::Redeem { user_id, code, at, profile } => {
                        if tx.redeem(code.expose(), *at, *user_id, profile)? == Redeemed::Admitted {
                            result.admitted.push(*user_id);
                        }
                    }
                    IntakeOp::Message(m) => {
                        let waiting = match &mut waiting {
                            Some(w) => w,
                            None => waiting.insert(tx.waiting()?),
                        };
                        let (count, bytes) = waiting.entry(m.chat_id).or_default();
                        let size = text_len(&m.text);
                        let fits = *count < cap.messages && *bytes + size <= cap.bytes;
                        match tx.add_message(bot.id, m, fits, &mut seen)? {
                            Added::New => {
                                result.added += 1;
                                *count += 1;
                                *bytes += size;
                            }
                            Added::Refused => result.refused += 1,
                            Added::Full => count_dropped(&mut result.dropped, m.chat_id, 1),
                            Added::Known => {}
                        }
                    }
                }
            }
            tx.put_seen(seen)?;
            if !result.dropped.is_empty() {
                let mut total: Vec<Dropped> = tx.get(Table::Meta, DROPPED)?.unwrap_or_default();
                for d in &result.dropped {
                    count_dropped(&mut total, d.user_id, d.count);
                }
                tx.put(Table::Meta, DROPPED, &total)?;
            }
            tx.put(Table::Meta, OFFSET, &offset)?;
            Ok(result)
        })
    }

    /// Messages dropped over the cap since the customer was admitted.
    pub fn dropped(&self) -> Result<Vec<Dropped>> {
        Ok(self.get(Table::Meta, DROPPED)?.unwrap_or_default())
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
        self.change_message(key, |tx, m| {
            if m.state != InboxState::New {
                return Err(Error::Illegal("body on a message that is not new"));
            }
            let keys: Vec<DoorKey> = tx.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default();
            if !keys.iter().any(|k| k.generation == key_generation) {
                return Err(Error::Unknown("door key generation"));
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
        self.change_message(key, |_, m| {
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
        f: impl FnOnce(&Tx, &mut InboxRecord) -> Result<()>,
    ) -> Result<()> {
        let id = key.as_str().as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            f(tx, &mut m)?;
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
        let tx = Tx { tx: begin_write(&self.db)?, sealer: &self.sealer };
        let out = f(&tx)?;
        tx.tx.commit()?;
        Ok(out)
    }

    pub(super) fn get<T: DeserializeOwned>(&self, t: Table, id: &[u8]) -> Result<Option<T>> {
        let k = self.sealer.record_key(t, id);
        let table = self.db.begin_read()?.open_table(definition(t))?;
        read_one(&self.sealer, t, &table, &k)
    }

    fn all<T: DeserializeOwned>(&self, t: Table) -> Result<Vec<T>> {
        read_all(&self.sealer, t, &self.db.begin_read()?.open_table(definition(t))?)
    }
}

enum Added {
    New,
    /// A message already stored, or an edit without a new text.
    Known,
    Refused,
    Full,
}

fn text_len(text: &Option<Private>) -> usize {
    text.as_ref().map_or(0, |t| t.expose().len())
}

fn count_dropped(list: &mut Vec<Dropped>, user_id: TelegramId, n: u64) {
    match list.iter_mut().find(|d| d.user_id == user_id) {
        Some(d) => d.count += n,
        None => list.push(Dropped { user_id, count: n }),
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

    fn remove(&self, t: Table, id: &[u8]) -> Result<()> {
        let k = self.sealer.record_key(t, id);
        self.tx.open_table(definition(t))?.remove(k.as_slice())?;
        Ok(())
    }

    fn retain<T: DeserializeOwned>(&self, t: Table, keep: impl Fn(&T) -> bool) -> Result<()> {
        let mut table = self.tx.open_table(definition(t))?;
        let mut gone = Vec::new();
        for row in table.iter()? {
            let (k, v) = row?;
            if !keep(&decode(self.sealer, t, k.value(), v.value())?) {
                gone.push(k.value().to_vec());
            }
        }
        for k in gone {
            table.remove(k.as_slice())?;
        }
        Ok(())
    }

    /// See `Store::redeem_invite`.
    fn redeem(&self, code: &str, now: i64, user_id: TelegramId, profile: &Profile) -> Result<Redeemed> {
        let id = user_id.0.to_le_bytes();
        match self.get::<Invite>(Table::Invites, code.as_bytes())? {
            Some(i) if now < i.expires_at => {}
            _ => return Ok(Redeemed::Invalid),
        }
        match self.get::<Customer>(Table::Customers, &id)?.map(|c| c.state) {
            Some(CustomerState::Active) => return Ok(Redeemed::AlreadyActive),
            Some(CustomerState::Blocked) => return Ok(Redeemed::Blocked),
            Some(CustomerState::Left) | None => {}
        }
        self.remove(Table::Invites, code.as_bytes())?;
        let c = Customer { user_id, profile: profile.clone(), state: CustomerState::Active };
        self.put(Table::Customers, &id, &c)?;
        Ok(Redeemed::Admitted)
    }

    /// Nothing happens for a stranger or without a change.
    fn update_customer(&self, id: TelegramId, f: impl FnOnce(&mut Customer)) -> Result<()> {
        let id = id.0.to_le_bytes();
        let Some(old) = self.get::<Customer>(Table::Customers, &id)? else { return Ok(()) };
        let mut new = old.clone();
        f(&mut new);
        if new != old {
            self.put(Table::Customers, &id, &new)?;
        }
        Ok(())
    }

    fn move_customer(&self, id: TelegramId, from: CustomerState, to: CustomerState) -> Result<()> {
        self.update_customer(id, |c| {
            if c.state == from {
                c.state = to;
            }
        })
    }

    /// Messages and text bytes per customer that the door has not taken yet.
    fn waiting(&self) -> Result<HashMap<TelegramId, (usize, usize)>> {
        let mut out: HashMap<TelegramId, (usize, usize)> = HashMap::new();
        for m in self.all::<InboxRecord>(Table::Inbox)? {
            if matches!(m.state, InboxState::New | InboxState::Submitting) {
                let (count, bytes) = out.entry(m.chat_id).or_default();
                *count += 1;
                *bytes += text_len(&m.text);
            }
        }
        Ok(out)
    }

    /// `room` matters only for a message that would be stored.
    fn add_message(&self, bot: i64, m: &NewMessage, room: bool, seen: &mut Vec<Seen>) -> Result<Added> {
        let sender = self.get::<Customer>(Table::Customers, &m.chat_id.0.to_le_bytes())?;
        if sender.is_none_or(|c| c.state != CustomerState::Active) {
            return Ok(Added::Refused);
        }
        let key = self.sealer.idempotency_key(bot, m);
        let id = key.as_str().as_bytes();
        let known = self.get::<InboxRecord>(Table::Inbox, id)?.is_some();
        if known || seen.iter().any(|s| s.key == key) {
            return Ok(Added::Known);
        }
        let taken = self.take_version(m, room)?;
        if !matches!(taken, Added::Full) {
            seen.push(Seen { chat_id: m.chat_id, key: key.clone() });
        }
        if !matches!(taken, Added::New) {
            return Ok(taken);
        }
        let record = InboxRecord {
            seq: self.next_seq()?,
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
        self.put(Table::Inbox, id, &record)?;
        Ok(Added::New)
    }

    fn put_seen(&self, mut seen: Vec<Seen>) -> Result<()> {
        seen.drain(..seen.len().saturating_sub(SEEN_MAX));
        self.put(Table::Meta, SEEN, &seen)
    }

    /// Records the message's text as its latest. `Known` for an edit that changed
    /// nothing. Without room a new text is not recorded, so it can still come in later.
    fn take_version(&self, m: &NewMessage, room: bool) -> Result<Added> {
        let id = version_id(m.chat_id, m.message_id);
        let text = m.text.as_ref().map(Private::expose);
        let fingerprint = self.sealer.fingerprint(m.chat_id, m.message_id, text);
        let last: Option<Version> = self.get(Table::Versions, &id)?;
        if last.is_some_and(|v| v.fingerprint == fingerprint) {
            return Ok(Added::Known);
        }
        if !room {
            return Ok(Added::Full);
        }
        let v = Version { chat_id: m.chat_id, message_id: m.message_id, fingerprint };
        self.put(Table::Versions, &id, &v)?;
        Ok(Added::New)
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

fn version_id(chat: TelegramId, message: i64) -> [u8; 16] {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&chat.0.to_le_bytes());
    id[8..].copy_from_slice(&message.to_le_bytes());
    id
}

/// The door's format: `mrk_`, 16 hex digits, `_`, secret.
fn door_key_id(key: &str) -> Option<&str> {
    let (id, secret) = key.strip_prefix("mrk_")?.split_once('_')?;
    let ok = id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !secret.is_empty();
    ok.then_some(id)
}

/// With one phase redb falls back to the commit before a damaged one, which would
/// turn `sending` into `pending`; with two it refuses to open. Header byte 9, which
/// names the newest commit slot, has no checksum: damage there still goes unnoticed.
pub(super) fn begin_write(db: &Database) -> Result<WriteTransaction> {
    let mut tx = db.begin_write()?;
    tx.set_two_phase_commit(true);
    Ok(tx)
}

/// Creates the missing directories one by one and syncs the parent of each.
pub(super) fn create_dirs(
    dir: &Path,
    mut sync: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|d| !d.as_os_str().is_empty() && !d.exists())
        .collect();
    for d in missing.into_iter().rev() {
        DirBuilder::new().mode(0o700).create(d)?;
        sync(d.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

fn unlock(data_dir: &Path, key_file: &Path) -> Result<Sealer> {
    let me = rustix::process::geteuid().as_raw();
    check_data_dir(data_dir, me)?;
    Ok(Sealer::new(&*load_key_file(key_file, data_dir, me)?))
}

/// Another user with write access could swap the lock file and the database.
pub(super) fn check_data_dir(dir: &Path, me: u32) -> Result<()> {
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(Error::DataDir("not a directory"));
    }
    if meta.uid() != me {
        return Err(Error::DataDir("owned by another user"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(Error::DataDir("permissions wider than 0700"));
    }
    Ok(())
}

fn builder() -> Builder {
    let mut b = Database::builder();
    // without the check a damaged file may panic instead of failing
    b.set_cache_size(CACHE_BYTES).set_check_integrity_on_open(true);
    b
}

fn lock(data_dir: &Path) -> Result<Lock> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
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
