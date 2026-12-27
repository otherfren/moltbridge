pub(crate) mod backup;
pub(crate) mod index;
pub mod mode;

use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
#[cfg(test)]
use std::panic::resume_unwind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use redb::{
    Builder, Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::watch;
use zeroize::Zeroizing;

#[cfg(feature = "testing")]
use super::records::BatchResult;
use super::records::{
    Bot, Cursor, Customer, CustomerRecord, CustomerState, DoorKey, Dropped, Ended, InboxRecord, InboxState,
    IntakeOp, IntakeResult, IntakeStep, Invite, NewAnswer, NewMessage, Outcome, OutboxRecord, PartMark, Profile,
    Redeemed, RequestRecord, Seen, StoredBody, Version, WaitingCap,
};
use super::operator::{ExportNote, EXPORTED};
use super::seal::{invite_code, invite_id, load_key_file, IdempotencyKey, Private, Sealer, Table, TelegramId};
use super::{Error, Result};
use index::Totals;
use crate::file::{open_lock, put_made};

pub(super) const DB_FILE: &str = "bridge.redb";
const LOCK_FILE: &str = "lock";
const SCHEMA: u32 = 10;
/// The one record key in plain text: a wrong key must fail on it, not miss it.
const SCHEMA_KEY: &[u8] = b"schema";
const CACHE_BYTES: usize = 16 * 1024 * 1024;

pub(super) const BOT: &[u8] = b"bot";
pub(super) const CURSOR: &[u8] = b"cursor";
pub(super) const DOOR_KEYS: &[u8] = b"door_keys";
const SEQ: &[u8] = b"seq";
pub(super) const SEEN: &[u8] = b"seen";
/// Batch and offset commit together, so Telegram can repeat at most the last batch,
/// and `getUpdates` returns at most 100 updates. Twice that is kept.
pub(super) const SEEN_MAX: usize = 200;

pub(super) fn definition(t: Table) -> TableDefinition<'static, &'static [u8], &'static [u8]> {
    TableDefinition::new(t.name())
}

pub(crate) struct Switch {
    pub machine: Option<String>,
    pub customers: Vec<Customer>,
    pub exported: Option<i64>,
    pub uncertain: usize,
    pub undecided: usize,
    pub unfinished: usize,
    /// On their way out or on the shelf.
    pub answers: u64,
    /// Rows the switch's commit refuses to leave behind.
    pub work: u64,
}

pub(crate) struct Snapshot {
    pub switch: Option<Switch>,
    /// In the bridge mode.
    pub bridge: Option<mode::Bridge>,
    pub bot: Option<Bot>,
    pub key: Option<DoorKey>,
    pub lineage: Option<super::Lineage>,
    pub payload: u64,
    pub index: Result<index::IndexCheck>,
}

/// Every method that writes is one durable commit.
pub struct Store {
    pub(super) sealer: Sealer,
    pub(super) db: Database,
    // after `db`: fields drop in order, the lock goes last
    pub(super) _lock: Lock,
    bridge: bool,
    commits: watch::Sender<u64>,
    payload: AtomicU64,
    /// Off while opening: an old copy must not count itself up to date.
    counting: AtomicBool,
    /// The DAO's customers were read to their end by this process, and it is still the bot's machine.
    listed: AtomicBool,
    /// The most bytes of a customer's file the bridge brings, as last heard in this run; `u64::MAX` before.
    files_max: std::sync::atomic::AtomicU64,
    /// Counts the API keys of this run, so that an answer for an older one is told apart.
    keys: std::sync::atomic::AtomicU64,
    /// Replies with no delivery here that an earlier machine called ended, by the DAO's list of this run.
    said: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    seen: std::sync::Mutex<mode::Seen>,
    #[cfg(feature = "testing")]
    pub(super) crash: super::answers::Crash,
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
        let made = put_made(&path, false, |_, fresh| {
            let db = startup_builder().create(fresh)?;
            fill(&db, &sealer)?;
            Ok(db.close()?)
        });
        made.map_err(|e| match e {
            Error::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Error::Exists,
            e => e,
        })?;
        Self::start(sealer, startup_builder().open(path)?, lock)
    }

    /// Without files, for tests that write very often.
    #[cfg(test)]
    pub(crate) fn in_memory() -> Result<Self> {
        let sealer = Sealer::new(&[7; 32]);
        let db = startup_builder().create_with_backend(redb::backends::InMemoryBackend::new())?;
        fill(&db, &sealer)?;
        Self::start(sealer, db, Lock(File::open("/dev/null")?))
    }

    /// Its state at this moment, as a backup has it.
    #[cfg(test)]
    pub(crate) fn copy(&self) -> Result<Self> {
        let mut copy = Self::in_memory()?;
        copy.bridge = self.bridge;
        let to = begin_write(&copy.db)?;
        backup::rows(&self.db.begin_read()?, &self.sealer, Some(&to), true)?;
        to.commit()?;
        copy.rebuild()?;
        Ok(copy)
    }

    /// Opens an existing store. Parts left in `sending` become uncertain.
    pub fn open(data_dir: &Path, key_file: &Path) -> Result<Self> {
        Self::open_with(data_dir, key_file, &mut |_, _| true)
    }

    /// The same. `progress` hears of the rows done and of all, while it makes the index anew. False ends that
    /// with [`Error::Stopped`], and the store stays as it was.
    pub fn open_with(data_dir: &Path, key_file: &Path, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<Self> {
        let path = data_dir.join(DB_FILE);
        if !path.try_exists()? {
            return Err(Error::Missing);
        }
        let sealer = unlock(data_dir, key_file)?;
        let lock = lock(data_dir)?;
        let open = AssertUnwindSafe(|| Self::start_with(sealer, startup_builder().open(path)?, lock, progress));
        catch_unwind(open).unwrap_or_else(|panic| {
            #[cfg(test)]
            if panic.is::<super::Killed>() {
                resume_unwind(panic);
            }
            // redb panics on some damaged pages
            drop(panic);
            Err(Error::Db(Box::new(redb::Error::Corrupted("damaged page".to_owned()))))
        })
    }

    fn start(sealer: Sealer, db: Database, lock: Lock) -> Result<Self> {
        Self::start_with(sealer, db, lock, &mut |_, _| true)
    }

    fn start_with(sealer: Sealer, db: Database, lock: Lock, progress: index::Progress) -> Result<Self> {
        let bridge = check_schema(&db.begin_read()?, &sealer, SCHEMA)?;
        let store = Self {
            sealer,
            db,
            _lock: lock,
            bridge,
            commits: watch::Sender::new(0),
            payload: AtomicU64::new(0),
            counting: AtomicBool::new(false),
            listed: AtomicBool::new(false),
            files_max: std::sync::atomic::AtomicU64::new(u64::MAX),
            keys: Default::default(),
            said: Default::default(),
            seen: Default::default(),
            #[cfg(feature = "testing")]
            crash: Default::default(),
        };
        let sending = store.open_index(progress)?;
        if bridge {
            store.interrupted_deliveries()?;
        } else if sending {
            store.settle_interrupted_sends()?;
        }
        store.counting.store(true, Ordering::Relaxed);
        Ok(store)
    }

    pub fn payload(&self) -> u64 {
        self.payload.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn sum_rows(&self) -> Result<u64> {
        Self::bytes(&self.db.begin_read()?, self.bridge, &mut || Ok(()))
    }

    fn bytes(tx: &redb::ReadTransaction, bridge: bool, step: &mut dyn FnMut() -> Result<()>) -> Result<u64> {
        let mut bytes = 0;
        for t in Table::records(bridge) {
            for row in tx.open_table(definition(t))?.iter()? {
                let (k, v) = row?;
                bytes += (k.value().len() + v.value().len()) as u64;
                step()?;
            }
        }
        Ok(bytes)
    }

    /// Check the key on disk even when the running bridge has its own copy.
    pub(crate) fn inspect(dir: &Path, key: &Path, live: Option<&Store>, switch: bool) -> Result<Snapshot> {
        let path = dir.join(DB_FILE);
        if !path.try_exists()? {
            let me = rustix::process::geteuid().as_raw();
            if dir.try_exists()? {
                check_data_dir(dir, me)?;
            }
            if key.try_exists()? {
                load_key_file(key, dir, me)?;
            }
            return Err(Error::Missing);
        }
        let sealer = unlock(dir, key)?;
        let (_lock, db);
        let tx = match live {
            Some(store) => store.db.begin_read()?,
            None => {
                _lock = lock(dir)?;
                db = checked_builder().open_read_only(path)?;
                db.begin_read()?
            }
        };
        let bridge = check_schema(&tx, &sealer, SCHEMA)?;
        let meta = tx.open_table(definition(Table::Meta))?;
        let key = |id| sealer.record_key(Table::Meta, id);
        let keys: Option<Vec<DoorKey>> = read_one(&sealer, Table::Meta, &meta, &key(DOOR_KEYS))?;
        if bridge {
            mode::check(&tx, &sealer)?;
        }
        let payload = Self::bytes(&tx, bridge, &mut || Ok(()))?;
        let switch = if switch && !bridge {
            let seed: Option<Zeroizing<[u8; 32]>> = index::get(&tx, &sealer, Table::Meta, super::operator::MACHINE)?;
            let note: Option<ExportNote> = index::get(&tx, &sealer, Table::Meta, EXPORTED)?;
            let rows: Vec<CustomerRecord> = read_all(&sealer, Table::Customers, &tx.open_table(definition(Table::Customers))?)?;
            let (uncertain, undecided, unfinished) = index::switch_counts(&tx, &sealer)?;
            let outgoing: Option<Vec<String>> = index::get(&tx, &sealer, Table::Meta, super::answers::OUTGOING)?;
            let count = |t| tx.open_table(definition(t)).map_or(Ok(0), |t| redb::ReadableTableMetadata::len(&t));
            Some(Switch {
                work: count(Table::Waiting)? + count(Table::Unfinished)?,
                answers: outgoing.map_or(0, |ids| ids.len() as u64) + count(Table::Shelf)?,
                machine: seed.map(|s| crate::bridge::MachineKey::from_seed(&s).public()),
                customers: rows.into_iter().map(|r| r.customer).collect(),
                exported: note.map(|n| n.made_at), uncertain, undecided, unfinished,
            })
        } else {
            None
        };
        Ok(Snapshot {
            switch,
            bridge: if bridge { mode::read(&tx, &sealer)? } else { None },
            bot: read_one(&sealer, Table::Meta, &meta, &key(BOT))?,
            key: keys.and_then(|mut keys| keys.pop()),
            lineage: read_one(&sealer, Table::Meta, &meta, &key(super::operator::LINEAGE))?,
            payload,
            index: index::compare(&tx, &sealer, payload),
        })
    }

    pub(crate) fn file_bytes(dir: &Path) -> Option<u64> {
        fs::metadata(dir.join(DB_FILE)).ok().map(|m| m.blocks() * 512)
    }

    // --- bot and door keys ---

    /// Stores the bot or its new token. The bot itself cannot change.
    pub fn set_bot(&self, bot: &Bot) -> Result<()> {
        self.write(|tx| tx.set_bot(bot))
    }

    pub fn bot(&self) -> Result<Option<Bot>> {
        self.meta(BOT)
    }

    /// Adds a door key `mrk_<id>_<secret>` and returns its generation, which stays the same
    /// for the same secret. The id cannot change. The previous key stays, and every key a
    /// body without an end was sent with.
    pub fn add_door_key(&self, secret: &Private) -> Result<u32> {
        self.renew_door_key(secret, false)
    }

    /// The same. `current_dead`: the door refuses the current key, so one that it replaced
    /// may come back.
    pub fn renew_door_key(&self, secret: &Private, current_dead: bool) -> Result<u32> {
        self.write(|tx| tx.add_door_key(secret, current_dead))
    }

    pub fn current_door_key(&self) -> Result<Option<DoorKey>> {
        Ok(self.door_keys()?.pop())
    }

    pub fn door_key(&self, generation: u32) -> Result<Option<DoorKey>> {
        Ok(self.door_keys()?.into_iter().find(|k| k.generation == generation))
    }

    /// The current one is the last.
    pub(crate) fn door_keys(&self) -> Result<Vec<DoorKey>> {
        Ok(self.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default())
    }

    // --- customers ---

    /// False if the customer is already known; the stored record then stays.
    pub fn add_customer(&self, customer: &Customer) -> Result<bool> {
        let id = customer.user_id.0.to_le_bytes();
        self.write(|tx| {
            if tx.customer(customer.user_id)?.is_some() {
                return Ok(false);
            }
            tx.put(Table::Customers, &id, &CustomerRecord::new(customer.clone()))?;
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
            let mut r: CustomerRecord = tx.need(Table::Customers, &id, "customer")?;
            let before = r.customer.state;
            f(&mut r.customer);
            r.signs += u64::from(before != CustomerState::Active && r.customer.state == CustomerState::Active);
            tx.put(Table::Customers, &id, &r)
        })
    }

    pub fn customer(&self, user_id: TelegramId) -> Result<Option<Customer>> {
        let r: Option<CustomerRecord> = self.get(Table::Customers, &user_id.0.to_le_bytes())?;
        Ok(r.map(|r| r.customer))
    }

    pub fn customers(&self) -> Result<Vec<Customer>> {
        let rows: Vec<CustomerRecord> = self.all(Table::Customers)?;
        Ok(rows.into_iter().map(|r| r.customer).collect())
    }

    /// Removes everything about a customer. Refused, and nothing changed, while anything
    /// about them is not finished. See [`Store::remove`].
    pub fn remove_customer(&self, user_id: TelegramId) -> Result<()> {
        self.remove(user_id, false).map(|_| ())
    }

    // --- invitations ---

    /// Returns the single-use code and its public id. Drops expired invitations.
    pub fn create_invite(&self, now: i64, expires_at: i64) -> Result<(Private, String)> {
        let code = invite_code()?;
        let key = self.sealer.record_key(Table::Invites, code.expose().as_bytes());
        let id = invite_id(&key)?;
        self.write(|tx| {
            if tx.get::<ExportNote>(Table::Meta, EXPORTED)?.is_some() {
                return Err(Error::Export(super::ADMISSION_STOPPED));
            }
            tx.retain::<Invite>(Table::Invites, |i| now < i.expires_at)?;
            tx.put(Table::Invites, code.expose().as_bytes(), &Invite { expires_at })
        })?;
        Ok((code, id))
    }

    pub fn invites(&self, now: i64) -> Result<Vec<(String, i64)>> {
        self.api_mode()?;
        let table = self.db.begin_read()?.open_table(definition(Table::Invites))?;
        let mut open = Vec::new();
        for row in table.iter()? {
            let (k, v) = row?;
            let i: Invite = decode(&self.sealer, Table::Invites, k.value(), v.value())?;
            if now < i.expires_at {
                open.push((invite_id(k.value())?, i.expires_at));
            }
        }
        open.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        Ok(open)
    }

    /// Even after expiry a /start sent in time could still arrive.
    pub fn revoke_invite(&self, id: &str) -> Result<()> {
        let unknown = || Error::Unknown("invitation");
        let prefix = u64::from_str_radix(id, 16).map_err(|_| unknown())?.to_be_bytes();
        self.write(|tx| {
            let mut table = tx.tx.open_table(definition(Table::Invites))?;
            let key = {
                let (k, v) = table.range(prefix.as_slice()..)?.next().transpose()?.ok_or_else(unknown)?;
                if invite_id(k.value())? != id {
                    return Err(unknown());
                }
                decode::<Invite>(tx.sealer, Table::Invites, k.value(), v.value())?;
                k.value().to_vec()
            };
            tx.remove_key(&mut table, &key)
        })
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

    /// Test shortcut: messages alone, one per update and without a cap. The cursor gets
    /// no time, so a poller would start without the offset.
    #[cfg(feature = "testing")]
    pub fn commit_batch(&self, offset: i64, messages: &[NewMessage]) -> Result<BatchResult> {
        let step = |m: &NewMessage| IntakeStep {
            update_id: m.update_id,
            at: m.edit_date.unwrap_or(m.date),
            ops: vec![IntakeOp::Message(m.clone())],
        };
        let steps: Vec<_> = messages.iter().map(step).collect();
        let cap = WaitingCap { messages: usize::MAX, bytes: usize::MAX };
        let r = self.commit_intake(Cursor { offset, received_at: 0 }, &steps, cap)?;
        Ok(BatchResult { added: r.added, refused: r.refused })
    }

    /// Applies the updates of one `getUpdates` reply in order and stores the cursor, in one
    /// commit. An update of the replay window is skipped whole. The offset may be lower
    /// than the last: ids can restart.
    pub fn commit_intake(&self, cursor: Cursor, steps: &[IntakeStep], cap: WaitingCap) -> Result<IntakeResult> {
        self.write(|tx| {
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let mut result = IntakeResult::default();
            tx.intake(cursor, steps, |step| {
                for op in &step.ops {
                    tx.apply(bot.id, op, cap, &mut result)?;
                }
                Ok(())
            })?;
            Ok(result)
        })
    }

    /// Messages dropped over the cap since the customer was admitted.
    pub fn dropped(&self) -> Result<Vec<Dropped>> {
        let rows: Vec<CustomerRecord> = self.all(Table::Customers)?;
        let dropped = rows.into_iter().filter(|r| r.dropped > 0);
        Ok(dropped.map(|r| Dropped { user_id: r.customer.user_id, count: r.dropped }).collect())
    }

    pub fn offset(&self) -> Result<Option<i64>> {
        Ok(self.cursor()?.map(|c| c.offset))
    }

    pub fn cursor(&self) -> Result<Option<Cursor>> {
        self.meta(CURSOR)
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

    /// Stores the request body before its first submit; it cannot be replaced. False, and
    /// nothing is stored, while the customer is not active.
    pub fn store_body(&self, key: &IdempotencyKey, json: &Private, key_generation: u32) -> Result<bool> {
        self.change_message(key, |tx, m| {
            if m.state != InboxState::New {
                return Err(Error::Illegal("body on a message that is not new"));
            }
            tx.need_door_key(key_generation)?;
            if !tx.may_go(m)? {
                return Ok(false);
            }
            m.body = Some(StoredBody { json: json.clone(), key_generation, maybe_taken: true });
            m.state = InboxState::Submitting;
            Ok(true)
        })
    }

    /// Call before a body goes out again that was refused for certain. False while the
    /// customer is not active.
    pub(crate) fn send_again(&self, key: &IdempotencyKey) -> Result<bool> {
        self.change_message(key, |tx, m| {
            if !tx.may_go(m)? {
                return Ok(false);
            }
            sent_body(m)?.maybe_taken = true;
            Ok(true)
        })
    }

    /// The first submit, or the first since the last such refusal, was refused for certain.
    /// Returns the reason if this let the message be closed.
    pub(crate) fn not_taken(&self, key: &IdempotencyKey) -> Result<Option<Ended>> {
        self.change_message(key, |tx, m| tx.not_taken(m))
    }

    /// The same with a key that was replaced: from now on it goes with the current one, which
    /// may have changed again during the call. Returns its number, or the reason as above.
    pub(crate) fn not_taken_with_old_key(&self, key: &IdempotencyKey) -> Result<std::result::Result<u32, Ended>> {
        self.change_message(key, |tx, m| {
            if let Some(why) = tx.not_taken(m)? {
                return Ok(Err(why));
            }
            let current = tx.door_keys()?.last().map(|k| k.generation).ok_or(Error::Unknown("door key"))?;
            tx.rekey(m, current).map(|()| Ok(current))
        })
    }

    /// Maybe taken with a key that is dead now. Returns the reason if this closed the message.
    pub(crate) fn leave_undecided(&self, key: &IdempotencyKey) -> Result<Option<Ended>> {
        self.change_message(key, |tx, m| {
            if m.request_id.is_some() {
                return Err(Error::Illegal("the door took it"));
            }
            sent_body(m)?;
            m.state = InboxState::Undecided;
            tx.close_as_wished(m)
        })
    }

    /// Stores the id the door returned. Repeating the same id is harmless. Returns the
    /// reason if the message was to be closed and now is.
    pub fn store_request_id(&self, key: &IdempotencyKey, request_id: &str, received_at: i64) -> Result<Option<Ended>> {
        self.accepted(key, request_id, received_at, false, None)
    }

    /// The same with what else the door said: whether it is answered, or how it ended.
    pub(crate) fn accepted(
        &self,
        key: &IdempotencyKey,
        request_id: &str,
        received_at: i64,
        answered: bool,
        ended: Option<Ended>,
    ) -> Result<Option<Ended>> {
        self.change_message(key, |tx, m| {
            if m.request_id.as_deref() != Some(request_id) || m.state != InboxState::Open {
                tx.map(m, request_id, received_at)?;
                if let Some(why) = tx.close_as_wished(m)? {
                    return Ok(Some(why));
                }
            }
            if let Some(why) = ended {
                return Ok(tx.end(m, why)?.then_some(why));
            }
            if answered {
                (m.missing, m.answered) = (false, true);
            }
            Ok(None)
        })
    }

    pub fn request(&self, request_id: &str) -> Result<Option<RequestRecord>> {
        self.get(Table::Requests, request_id.as_bytes())
    }

    /// The door does not know an open request: its body is to be sent once more.
    pub fn reopen_request(&self, key: &IdempotencyKey) -> Result<()> {
        self.change_message(key, |tx, m| {
            if m.state != InboxState::Open || m.missing {
                return Err(Error::Illegal("another submit of a message that is not open, or was missing before"));
            }
            tx.wait_again(m)?;
            m.state = InboxState::Submitting;
            (m.missing, m.answered) = (true, false);
            Ok(())
        })
    }

    /// The door knows the request, and says whether it is answered.
    pub(crate) fn looked_up(&self, key: &IdempotencyKey, answered: bool) -> Result<()> {
        self.write(|tx| tx.looked_up(key, answered))
    }

    /// From now on the body goes with another key. Refused if the door may have taken it,
    /// but for an undecided message: then it is the operator's decision.
    pub fn rekey_body(&self, key: &IdempotencyKey, key_generation: u32) -> Result<()> {
        self.change_message(key, |tx, m| tx.rekey(m, key_generation))
    }

    /// Ends a message that gets no answer, and drops its text and body. False if it may be
    /// on its way: then it is closed as soon as the door has said what became of it.
    pub fn close_request(&self, key: &IdempotencyKey, ended: Ended) -> Result<bool> {
        self.change_message(key, |tx, m| {
            if m.state == InboxState::Submitting && m.body.as_ref().is_some_and(|b| b.maybe_taken) {
                m.closing = Some(ended);
                return Ok(false);
            }
            tx.close(m, ended)?;
            Ok(true)
        })
    }

    /// The same once the door has spoken. False if a text on the shelf answers it after all.
    pub(crate) fn end_request(&self, key: &IdempotencyKey, ended: Ended) -> Result<bool> {
        self.change_message(key, |tx, m| tx.end(m, ended))
    }

    fn change_message<R>(
        &self,
        key: &IdempotencyKey,
        f: impl FnOnce(&Tx, &mut InboxRecord) -> Result<R>,
    ) -> Result<R> {
        let id = key.as_str().as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            let out = f(tx, &mut m)?;
            tx.put_message(&m)?;
            Ok(out)
        })
    }

    // --- answers ---

    /// The answer holds now, and no other of its request. False if there is nothing new to
    /// send: its parts and marks then stay.
    pub fn store_answer(&self, answer: &NewAnswer) -> Result<bool> {
        if answer.parts.is_empty() {
            return Err(Error::Illegal("answer without parts"));
        }
        self.write(|tx| tx.store_answer(answer))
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

    /// Moves one part to its next mark. A part is sent only once every earlier one is
    /// settled. An uncertain or failed one is reported to the DAO in the same commit.
    pub fn mark_part(&self, answer_id: &str, index: usize, next: PartMark) -> Result<()> {
        self.change_answer(answer_id, |tx, o| {
            let part = o.parts.get(index).ok_or(Error::Unknown("part"))?;
            if !part.mark.may_become(next) {
                return Err(Error::Illegal("part mark"));
            }
            if next == PartMark::Sending && !o.parts[..index].iter().all(|p| p.mark.is_settled()) {
                return Err(Error::Illegal("an earlier part is not settled"));
            }
            let resolved = o.parts[index].mark == PartMark::Uncertain;
            o.parts[index].mark = next;
            match next {
                PartMark::Pending => {
                    o.drop_unless_held();
                    Ok(())
                }
                PartMark::Uncertain => tx.report(o, Outcome::Uncertain),
                PartMark::Failed if !resolved => tx.report(o, Outcome::Failed),
                _ => Ok(()),
            }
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
                    tx.write_answer(&o)?;
                }
            }
            m.text = None;
            m.body = None;
            tx.put_message(&m)
        })
    }

    // --- access ---

    /// Counts the commits of this process.
    pub fn commits(&self) -> watch::Receiver<u64> {
        self.commits.subscribe()
    }

    pub(super) fn api_mode(&self) -> Result<()> {
        if self.bridge { Err(Error::Illegal("requires API key mode")) } else { Ok(()) }
    }

    pub(super) fn write<R>(&self, f: impl FnOnce(&Tx) -> Result<R>) -> Result<R> {
        self.api_mode()?;
        self.transaction(true, f)
    }

    /// For all that follows from one reply: read, decided and stored in one commit, or in none
    /// if nothing follows.
    pub(crate) fn reply<R>(&self, f: impl FnOnce(&Tx) -> Result<R>) -> Result<R> {
        self.api_mode()?;
        self.transaction(false, f)
    }

    pub(super) fn transaction<R>(&self, always: bool, f: impl FnOnce(&Tx) -> Result<R>) -> Result<R> {
        let tx = self.begin()?;
        let out = f(&tx)?;
        if always || tx.has_news.get() {
            self.commit(tx)?;
        }
        Ok(out)
    }

    fn begin(&self) -> Result<Tx<'_>> {
        let tx = Tx::new(begin_write(&self.db)?, &self.sealer);
        tx.totals.replace(tx.need(Table::Totals, b"totals", "totals")?);
        Ok(tx)
    }

    fn commit(&self, tx: Tx) -> Result<()> {
        if self.counting.load(Ordering::Relaxed) {
            tx.count_commit()?;
        }
        tx.finish_index()?;
        self.persist(tx)
    }

    fn persist(&self, tx: Tx) -> Result<()> {
        #[cfg(feature = "testing")]
        if self.crash.commit(false) {
            // redb does not roll back while unwinding
            drop(tx);
            unwind();
        }
        tx.tx.commit()?;
        self.payload.fetch_add(tx.delta.get() as u64, Ordering::Relaxed);
        self.commits.send_modify(|n| *n += 1);
        #[cfg(feature = "testing")]
        if self.crash.commit(true) {
            unwind();
        }
        Ok(())
    }

    pub(super) fn get<T: DeserializeOwned>(&self, t: Table, id: &[u8]) -> Result<Option<T>> {
        self.api_mode()?;
        index::get(&self.db.begin_read()?, &self.sealer, t, id)
    }

    pub(super) fn meta<T: DeserializeOwned>(&self, id: &[u8]) -> Result<Option<T>> {
        index::get(&self.db.begin_read()?, &self.sealer, Table::Meta, id)
    }

    pub(super) fn all<T: DeserializeOwned>(&self, t: Table) -> Result<Vec<T>> {
        self.api_mode()?;
        read_all(&self.sealer, t, &self.db.begin_read()?.open_table(definition(t))?)
    }
}

#[cfg(feature = "testing")]
fn unwind() -> ! {
    #[cfg(test)]
    std::panic::resume_unwind(Box::new(super::answers::Killed));
    #[cfg(not(test))]
    unreachable!("only unit tests arm it")
}

enum Added {
    New,
    /// A message already stored, or an edit without a new text.
    Known,
    Refused,
    Full,
}

fn sent_body(m: &mut InboxRecord) -> Result<&mut StoredBody> {
    let sent = m.state == InboxState::Submitting;
    m.body.as_mut().filter(|_| sent).ok_or(Error::Illegal("no body on its way"))
}

fn text_len(text: &Option<Private>) -> usize {
    text.as_ref().map_or(0, |t| t.expose().len())
}

pub(crate) struct Tx<'a> {
    pub(super) tx: WriteTransaction,
    pub(super) sealer: &'a Sealer,
    has_news: Cell<bool>,
    delta: Cell<i64>,
    totals: RefCell<Totals>,
}

impl<'a> Tx<'a> {
    fn new(tx: WriteTransaction, sealer: &'a Sealer) -> Self {
        Self { tx, sealer, has_news: Cell::new(false), delta: Cell::new(0), totals: Default::default() }
    }
}

/// What a reply can read and change.
impl Tx<'_> {
    pub(crate) fn request(&self, request_id: &str) -> Result<Option<RequestRecord>> {
        self.get(Table::Requests, request_id.as_bytes())
    }

    pub(crate) fn message(&self, key: &IdempotencyKey) -> Result<Option<InboxRecord>> {
        self.get(Table::Inbox, key.as_str().as_bytes())
    }

    pub(crate) fn answer(&self, id: &str) -> Result<Option<OutboxRecord>> {
        self.get(Table::Outbox, id.as_bytes())
    }

    /// See `Store::looked_up`.
    pub(crate) fn looked_up(&self, key: &IdempotencyKey, answered: bool) -> Result<()> {
        let id = key.as_str().as_bytes();
        let mut m: InboxRecord = self.need(Table::Inbox, id, "message")?;
        (m.missing, m.answered) = (false, answered && m.state == InboxState::Open);
        self.put_message(&m)
    }
}

impl Tx<'_> {
    pub(super) fn get<T: DeserializeOwned>(&self, t: Table, id: &[u8]) -> Result<Option<T>> {
        let k = self.sealer.record_key(t, id);
        read_one(self.sealer, t, &self.tx.open_table(definition(t))?, &k)
    }

    pub(super) fn customer(&self, id: TelegramId) -> Result<Option<CustomerRecord>> {
        self.get(Table::Customers, &id.0.to_le_bytes())
    }

    pub(super) fn need<T: DeserializeOwned>(&self, t: Table, id: &[u8], what: &'static str) -> Result<T> {
        self.get(t, id)?.ok_or(Error::Unknown(what))
    }

    pub(super) fn set_bot(&self, bot: &Bot) -> Result<()> {
        match self.get::<Bot>(Table::Meta, BOT)? {
            Some(old) if old.id != bot.id => Err(Error::OtherBot),
            _ => self.put(Table::Meta, BOT, bot),
        }
    }

    pub(super) fn door_keys(&self) -> Result<Vec<DoorKey>> {
        Ok(self.get(Table::Meta, DOOR_KEYS)?.unwrap_or_default())
    }

    /// See `Store::renew_door_key`.
    pub(super) fn add_door_key(&self, secret: &Private, current_dead: bool) -> Result<u32> {
        let id = door_key_id(secret.expose()).ok_or(Error::Malformed("door key"))?;
        let mut keys = self.door_keys()?;
        match keys.last() {
            Some(k) if k.id != id => return Err(Error::OtherDoorKey),
            Some(k) if k.secret == *secret => return Ok(k.generation),
            _ => {}
        }
        let known = keys.iter().position(|k| k.secret == *secret);
        if known.is_some() && !current_dead {
            return Err(Error::Illegal("this key was replaced by a newer one"));
        }
        let generation = keys.last().map_or(1, |k| k.generation + 1);
        keys.push(DoorKey { generation, id: id.to_owned(), secret: secret.clone() });
        let mut inbox: Vec<InboxRecord> = self.all(Table::Inbox)?;
        if let Some(old) = known.map(|at| keys.remove(at).generation) {
            // numbers only grow, and one secret has one: to the door a repeat with it is one
            for m in &mut inbox {
                let Some(body) = m.body.as_mut().filter(|b| b.key_generation == old) else { continue };
                body.key_generation = generation;
                self.put_message(m)?;
            }
        }
        let in_use: Vec<u32> = inbox
            .into_iter()
            .filter(|m| m.state != InboxState::Closed)
            .filter_map(|m| m.body.map(|b| b.key_generation))
            .collect();
        keys.retain(|k| k.generation + 1 >= generation || in_use.contains(&k.generation));
        self.put(Table::Meta, DOOR_KEYS, &keys)?;
        Ok(generation)
    }

    /// See `Store::rekey_body`.
    pub(super) fn rekey(&self, m: &mut InboxRecord, key_generation: u32) -> Result<()> {
        let undecided = m.state == InboxState::Undecided;
        let free = m.state == InboxState::Submitting && m.request_id.is_none();
        let body = m.body.as_mut().filter(|b| undecided || (free && !b.maybe_taken));
        let body = body.ok_or(Error::Illegal("another key on a message the door may have taken"))?;
        self.need_door_key(key_generation)?;
        // for the door the same key is only another repeat
        body.maybe_taken &= body.key_generation == key_generation;
        body.key_generation = key_generation;
        m.state = InboxState::Submitting;
        Ok(())
    }

    fn need_door_key(&self, generation: u32) -> Result<()> {
        let keys = self.door_keys()?;
        let known = keys.iter().any(|k| k.generation == generation);
        known.then_some(()).ok_or(Error::Unknown("door key generation"))
    }

    pub(super) fn all<T: DeserializeOwned>(&self, t: Table) -> Result<Vec<T>> {
        read_all(self.sealer, t, &self.tx.open_table(definition(t))?)
    }

    pub(super) fn put<T: Serialize>(&self, t: Table, id: &[u8], value: &T) -> Result<()> {
        debug_assert!(!matches!(t, Table::Inbox | Table::Outbox));
        self.insert(t, id, value)
    }

    fn insert<T: Serialize>(&self, t: Table, id: &[u8], value: &T) -> Result<()> {
        let k = self.sealer.record_key(t, id);
        let plain =
            Zeroizing::new(serde_json::to_vec(value).map_err(|_| Error::Malformed(t.name()))?);
        let blob = self.sealer.seal(t, &k, &plain)?;
        let mut table = self.tx.open_table(definition(t))?;
        let old = table.insert(k.as_slice(), blob.as_slice())?.map(|v| v.value().len());
        let change = match old {
            Some(old) => blob.len() as i64 - old as i64,
            None => (k.len() + blob.len()) as i64,
        };
        // redb joins pages only on a removal: a shrunk row would keep its own
        if old.is_some_and(|old| old > 2 * blob.len()) {
            table.remove(k.as_slice())?;
            table.insert(k.as_slice(), blob.as_slice())?;
        }
        if !Table::INDEX.contains(&t) {
            self.delta.set(self.delta.get() + change);
        }
        self.has_news.set(true);
        Ok(())
    }

    pub(super) fn remove(&self, t: Table, id: &[u8]) -> Result<()> {
        debug_assert!(!matches!(t, Table::Inbox | Table::Outbox));
        self.delete(t, id)
    }

    fn delete(&self, t: Table, id: &[u8]) -> Result<()> {
        let k = self.sealer.record_key(t, id);
        let mut table = self.tx.open_table(definition(t))?;
        if Table::INDEX.contains(&t) {
            table.remove(k.as_slice())?;
            return Ok(());
        }
        self.remove_key(&mut table, &k)
    }

    fn remove_key(&self, table: &mut redb::Table<&[u8], &[u8]>, k: &[u8]) -> Result<()> {
        if let Some(v) = table.remove(k)? {
            self.delta.set(self.delta.get() - (k.len() + v.value().len()) as i64);
            self.has_news.set(true);
        }
        Ok(())
    }

    pub(super) fn clear(&self, t: Table) -> Result<()> {
        let mut table = self.tx.open_table(definition(t))?;
        let mut keys = Vec::new();
        for row in table.iter()? {
            keys.push(row?.0.value().to_vec());
        }
        for k in keys {
            if Table::INDEX.contains(&t) {
                table.remove(k.as_slice())?;
            } else {
                self.remove_key(&mut table, &k)?;
            }
        }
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
            self.remove_key(&mut table, &k)?;
        }
        Ok(())
    }

    /// See `Store::redeem_invite`.
    fn redeem(&self, code: &str, now: i64, user_id: TelegramId, profile: &Profile) -> Result<Redeemed> {
        if self.get::<ExportNote>(Table::Meta, EXPORTED)?.is_some() {
            return Ok(Redeemed::Invalid);
        }
        let id = user_id.0.to_le_bytes();
        match self.get::<Invite>(Table::Invites, code.as_bytes())? {
            Some(i) if now < i.expires_at => {}
            _ => return Ok(Redeemed::Invalid),
        }
        let old = self.customer(user_id)?;
        match old.as_ref().map(|r| r.customer.state) {
            Some(CustomerState::Active) => return Ok(Redeemed::AlreadyActive),
            Some(CustomerState::Blocked) => return Ok(Redeemed::Blocked),
            Some(CustomerState::Left) | None => {}
        }
        self.remove(Table::Invites, code.as_bytes())?;
        let customer = Customer { user_id, profile: profile.clone(), state: CustomerState::Active };
        let new = match old {
            Some(old) => CustomerRecord { customer, signs: old.signs + 1, ..old },
            None => CustomerRecord::new(customer),
        };
        self.put(Table::Customers, &id, &new)?;
        Ok(Redeemed::Admitted)
    }

    fn intake(&self, cursor: Cursor, steps: &[IntakeStep], mut apply: impl FnMut(&IntakeStep) -> Result<()>) -> Result<()> {
        let mut seen: Vec<Seen> = self.get(Table::Meta, SEEN)?.unwrap_or_default();
        for step in steps {
            let this = Seen { update_id: step.update_id, at: step.at };
            if seen.contains(&this) {
                continue;
            }
            seen.push(this);
            apply(step)?;
        }
        seen.drain(..seen.len().saturating_sub(SEEN_MAX));
        self.put(Table::Meta, SEEN, &seen)?;
        self.put(Table::Meta, CURSOR, &cursor)
    }

    fn apply(&self, bot: i64, op: &IntakeOp, cap: WaitingCap, result: &mut IntakeResult) -> Result<()> {
        use CustomerState::{Active, Left};
        match op {
            IntakeOp::Profile { user_id, profile } => {
                self.update_customer(*user_id, Active, |c| c.profile = profile.clone())?;
            }
            IntakeOp::Left(id) => self.update_customer(*id, Active, |c| c.state = Left)?,
            IntakeOp::Returned(id) => {
                self.update_customer(*id, Left, |c| c.state = Active)?;
                // a sign of life even if they never seemed gone
                if let Some(r) = self.customer(*id)? {
                    self.put(Table::Customers, &id.0.to_le_bytes(), &CustomerRecord { signs: r.signs + 1, ..r })?;
                }
            }
            IntakeOp::Redeem { user_id, code, at, profile } => {
                if self.redeem(code.expose(), *at, *user_id, profile)? == Redeemed::Admitted {
                    result.admitted.push(*user_id);
                }
            }
            IntakeOp::Message(m) => match self.add_message(bot, m, cap)? {
                Added::New => result.added += 1,
                Added::Refused => result.refused += 1,
                Added::Full => match result.dropped.iter_mut().find(|d| d.user_id == m.chat_id) {
                    Some(d) => d.count += 1,
                    None => result.dropped.push(Dropped { user_id: m.chat_id, count: 1 }),
                },
                Added::Known => {}
            },
        }
        Ok(())
    }

    /// Only a customer in the state `when`; nothing is written without a change.
    pub(super) fn update_customer(&self, id: TelegramId, when: CustomerState, f: impl FnOnce(&mut Customer)) -> Result<()> {
        let Some(old) = self.customer(id)?.filter(|r| r.customer.state == when) else { return Ok(()) };
        let mut new = old.clone();
        f(&mut new.customer);
        new.signs += u64::from(when != CustomerState::Active && new.customer.state == CustomerState::Active);
        if new != old {
            self.put(Table::Customers, &id.0.to_le_bytes(), &new)?;
        }
        Ok(())
    }

    fn map(&self, m: &mut InboxRecord, request_id: &str, received_at: i64) -> Result<()> {
        if m.state != InboxState::Submitting {
            return Err(Error::Illegal("request id on a message that is not submitting"));
        }
        if m.request_id.as_deref().is_some_and(|known| known != request_id) {
            return Err(Error::Illegal("another request id"));
        }
        match self.get::<RequestRecord>(Table::Requests, request_id.as_bytes())? {
            Some(r) if r.key != m.key => return Err(Error::Illegal("request id of another message")),
            Some(_) => {}
            None => {
                let request = RequestRecord {
                    request_id: request_id.to_owned(),
                    key: m.key.clone(),
                    chat_id: m.chat_id,
                    message_id: m.message_id,
                    answers: Vec::new(),
                };
                self.put(Table::Requests, request_id.as_bytes(), &request)?;
            }
        }
        self.stop_waiting(m)?;
        m.request_id = Some(request_id.to_owned());
        m.received_at = Some(received_at);
        m.state = InboxState::Open;
        match m.report.as_ref().and_then(|r| r.answer_id.as_deref()) {
            Some(id) => self.report_taken(id),
            None => Ok(()),
        }
    }

    /// See `Store::store_answer`.
    pub(crate) fn store_answer(&self, answer: &NewAnswer) -> Result<bool> {
        let old: Option<OutboxRecord> = self.get(Table::Outbox, answer.id.as_bytes())?;
        let to_send = old.as_ref().is_none_or(|o| o.parts.iter().any(|p| p.mark == PartMark::Dropped));
        if !to_send && !answer.closes_request {
            return Ok(false);
        }
        let request_id = answer.request_id.as_bytes();
        let mut request: RequestRecord = self.need(Table::Requests, request_id, "request")?;
        if old.is_none() {
            request.answers.push(answer.id.clone());
            self.put(Table::Requests, request_id, &request)?;
        }
        if answer.closes_request {
            let id = request.key.as_str().as_bytes();
            let mut m: InboxRecord = self.need(Table::Inbox, id, "message")?;
            self.stop_waiting(&m)?;
            m.state = InboxState::Closed;
            (m.ended, m.closing, m.missing, m.answered) = (None, None, false, false);
            m.closed_at = Some(unix_now());
            self.put_message(&m)?;
        }
        self.remove(Table::Shelf, answer.id.as_bytes())?;
        self.give_place(&answer.id)?;
        match old {
            Some(o) if !to_send => self.put_answer(OutboxRecord { holds: true, ..o })?,
            old => self.add_answer(answer, old, request.chat_id)?,
        }
        if answer.closes_request {
            self.drop_replaced(&request, &answer.id)?;
        }
        Ok(to_send)
    }

    /// Not for a customer who is not active; a report is nobody's.
    fn may_go(&self, m: &InboxRecord) -> Result<bool> {
        let active = |r: CustomerRecord| r.customer.state == CustomerState::Active;
        Ok(m.report.is_some() || self.customer(m.chat_id)?.is_some_and(active))
    }

    pub(super) fn close(&self, m: &mut InboxRecord, ended: Ended) -> Result<()> {
        if m.state == InboxState::Closed {
            return Err(Error::Illegal("message already closed"));
        }
        self.stop_waiting(m)?;
        m.state = InboxState::Closed;
        m.ended = Some(ended);
        m.closed_at = Some(unix_now());
        if let (Ended::Expired, None, Some(request_id)) = (ended, &m.report, &m.request_id) {
            self.report_expired(request_id)?;
        }
        (m.closing, m.missing, m.answered) = (None, false, false);
        (m.text, m.body) = (None, None);
        Ok(())
    }

    fn not_taken(&self, m: &mut InboxRecord) -> Result<Option<Ended>> {
        if m.request_id.is_some() {
            return Err(Error::Illegal("the door took it"));
        }
        sent_body(m)?.maybe_taken = false;
        self.close_as_wished(m)
    }

    fn close_as_wished(&self, m: &mut InboxRecord) -> Result<Option<Ended>> {
        if let Some(why) = m.closing {
            self.close(m, why)?;
        }
        Ok(m.ended)
    }

    /// Call before a message leaves its state, once the door took it or it is closed.
    pub(super) fn stop_waiting(&self, m: &InboxRecord) -> Result<()> {
        let waits = matches!(m.state, InboxState::New | InboxState::Submitting | InboxState::Undecided);
        if m.report.is_some() || !waits {
            return Ok(());
        }
        let id = m.chat_id.0.to_le_bytes();
        let mut r: CustomerRecord = self.need(Table::Customers, &id, "customer")?;
        r.waiting = r.waiting.saturating_sub(1);
        r.waiting_bytes = r.waiting_bytes.saturating_sub(text_len(&m.text));
        self.put(Table::Customers, &id, &r)
    }

    /// The opposite, for a message the door has to take again.
    fn wait_again(&self, m: &InboxRecord) -> Result<()> {
        if m.report.is_some() {
            return Ok(());
        }
        let id = m.chat_id.0.to_le_bytes();
        let mut r: CustomerRecord = self.need(Table::Customers, &id, "customer")?;
        r.waiting += 1;
        r.waiting_bytes = r.waiting_bytes.saturating_add(text_len(&m.text));
        self.put(Table::Customers, &id, &r)
    }

    /// The customer comes first: a stranger's message costs one lookup.
    fn add_message(&self, bot: i64, m: &NewMessage, cap: WaitingCap) -> Result<Added> {
        let sender = self.customer(m.chat_id)?.filter(|r| r.customer.state == CustomerState::Active);
        let Some(mut sender) = sender else { return Ok(Added::Refused) };
        let key = self.sealer.idempotency_key(bot, m);
        let id = key.as_str().as_bytes();
        if self.get::<InboxRecord>(Table::Inbox, id)?.is_some() {
            return Ok(Added::Known);
        }
        let bytes = sender.waiting_bytes.saturating_add(text_len(&m.text));
        let room = sender.waiting < cap.messages && bytes <= cap.bytes;
        let added = self.take_version(m, room)?;
        match added {
            Added::New => {
                sender.waiting += 1;
                sender.waiting_bytes = bytes;
            }
            Added::Full => sender.dropped += 1,
            Added::Known | Added::Refused => return Ok(added),
        }
        sender.signs += 1;
        self.put(Table::Customers, &m.chat_id.0.to_le_bytes(), &sender)?;
        if matches!(added, Added::Full) {
            return Ok(added);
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
            received_at: None,
            missing: false,
            answered: false,
            state: InboxState::New,
            closing: None,
            ended: None,
            closed_at: None,
            report: None,
        };
        self.put_message(&record)?;
        Ok(added)
    }

    /// Records the message's text as its latest. `Known` for an edit that changed
    /// nothing. Without room a new text is not recorded, so a later edit with it still counts.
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
        let v = Version { chat_id: m.chat_id, message_id: m.message_id, fingerprint, at: unix_now() };
        self.put(Table::Versions, &id, &v)?;
        Ok(Added::New)
    }

    pub(super) fn next_seq(&self) -> Result<u64> {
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

pub(super) fn read_all<T: DeserializeOwned>(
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

pub(super) fn decode<T: DeserializeOwned>(sealer: &Sealer, t: Table, k: &[u8], blob: &[u8]) -> Result<T> {
    // serde_json errors can quote the value, so they are not passed on
    serde_json::from_slice(&sealer.open(t, k, blob)?).map_err(|_| Error::Malformed(t.name()))
}

/// By this process's clock, Unix seconds.
pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

pub(super) fn version_id(chat: TelegramId, message: i64) -> [u8; 16] {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&chat.0.to_le_bytes());
    id[8..].copy_from_slice(&message.to_le_bytes());
    id
}

/// The door's format: `mrk_`, 16 hex digits, `_`, secret.
pub(crate) fn door_key_id(key: &str) -> Option<&str> {
    let (id, secret) = key.strip_prefix("mrk_")?.split_once('_')?;
    let ok = id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !secret.is_empty();
    ok.then_some(id)
}

/// The tables and the schema of a new store.
fn fill(db: &Database, sealer: &Sealer) -> Result<()> {
    let tx = begin_write(db)?;
    for t in Table::ALL {
        tx.open_table(definition(t))?;
    }
    tx.open_table(definition(Table::Meta))?.insert(SCHEMA_KEY, schema_value(sealer, 9)?.as_slice())?;
    Ok(tx.commit()?)
}

/// Two phases prevent fallback from a damaged sending commit to pending. Header byte 9 is still unchecked.
pub(super) fn begin_write(db: &Database) -> Result<WriteTransaction> {
    let mut tx = db.begin_write()?;
    tx.set_two_phase_commit(true);
    tx.set_quick_repair(true);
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

// Use the allocator state saved at commit so a restart need not read every page.
fn startup_builder() -> Builder {
    let mut b = Database::builder();
    b.set_cache_size(CACHE_BYTES);
    b
}

// A backup, restore or stopped doctor must find damage even on pages it would never use.
fn checked_builder() -> Builder {
    let mut b = startup_builder();
    b.set_check_integrity_on_open(true);
    b
}

fn lock(data_dir: &Path) -> Result<Lock> {
    let file = open_lock(&data_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(TryLockError::WouldBlock) => Err(Error::Locked),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Version in plain text for a later build, then the same version sealed.
fn schema_value(sealer: &Sealer, schema: u32) -> Result<Vec<u8>> {
    let version = schema.to_le_bytes();
    Ok([version.as_slice(), &sealer.seal(Table::Meta, SCHEMA_KEY, &version)?].concat())
}

pub(super) fn check_schema(tx: &redb::ReadTransaction, sealer: &Sealer, known: u32) -> Result<bool> {
    let bad = Error::Malformed("meta");
    let table = tx.open_table(definition(Table::Meta))?;
    let Some(value) = table.get(SCHEMA_KEY)? else { return Err(bad) };
    let Some((version, sealed)) = value.value().split_first_chunk::<4>() else { return Err(bad) };
    let found = u32::from_le_bytes(*version);
    if !(9..=known).contains(&found) {
        return Err(Error::Schema { found, known });
    }
    if sealer.open(Table::Meta, SCHEMA_KEY, sealed)?.as_slice() != version {
        return Err(bad);
    }
    Ok(found == 10)
}

#[cfg(test)]
#[path = "tests/full.rs"]
mod full;
