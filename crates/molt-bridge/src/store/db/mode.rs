mod delivery;
mod intake;

use redb::{ReadableDatabase, ReadableTableMetadata};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use intake::{contact, person};

use crate::bridge::{
    self as b, decode, BotRow, BotState, Contact, CustomerRow, CustomerState, Event, Incoming, Mark, Place, Redemption, Report,
};
use crate::store::operator::{FIRST_LINEAGE, LINEAGE};
use crate::store::{Bot, Cursor, Lineage, Private};
use super::{
    backup::each, definition, index::get, schema_value, text_len, Error, Result, Store, Table, Tx, BOT, CURSOR, SCHEMA, SCHEMA_KEY,
    SEEN, SEEN_MAX,
};
use delivery::Delivery;
pub use delivery::Standing;

const ID: &[u8] = b"bridge";
const ORDER: Error = Error::Illegal("unexpected bridge step");

#[derive(Serialize, Deserialize)]
pub struct Bridge {
    pub rid: String,
    pub row: BotRow,
    conflicts: u64,
    /// How far the messenger was read.
    mark: Option<Mark>,
    /// Id and time of the last steps taken.
    seen: Vec<(String, u64)>,
    access: Access,
    /// The DAO's customers were read to their end once: before that an unknown chat may be a customer.
    #[serde(default)]
    pub synced: bool,
    /// Polls and checks a minute, as the DAO last named them.
    #[serde(default)]
    pub budgets: Option<(u32, u32)>,
    /// What the API key mode left is still in its tables.
    #[serde(default)]
    pub leftovers: Option<Leftovers>,
    /// The id of the API key of that mode: the DAO's members revoke it.
    #[serde(default)]
    pub old_key: Option<String>,
    /// Starts with a code the list did not name when they came: an invitation may be newer than the list.
    #[serde(default)]
    starts: Vec<Start>,
    /// Counts the starts ever kept, so that a list is known to be newer than a start.
    #[serde(default)]
    starts_seq: u64,
    /// Starts that went unjudged because more waited than are kept.
    #[serde(default)]
    starts_dropped: u64,
    /// What blocked customers wrote: the block may be lifted, and the list older than that.
    #[serde(default)]
    blocked: Vec<Wait>,
    #[serde(default)]
    blocked_dropped: u64,
    /// What an email bot signs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mail_key: Option<MailKey>,
    /// A subkey whose holder waits for the main key's word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_key: Option<Private>,
    /// The messenger refused the credential for good: it is not tried again, or the account gets locked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    refused: bool,
}

/// The most messages of blocked customers that wait for a list, of all together; with more the oldest goes.
pub(super) const BLOCKED_MAX: usize = 64;
/// And of one of them, as for a person whose invitation is pending.
pub(super) const BLOCKED_ONE: (usize, usize) = (10, 65536);

/// A message of a blocked customer that waits for a list of customers begun after it. `seq` counts with the starts.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Wait {
    pub(super) seq: u64,
    pub(super) customer: String,
    /// The chat it came from: an imported customer's is not known before they write.
    pub(super) context: Private,
    pub(super) message: Incoming,
}

/// The most starts that wait for a list; with more the oldest goes.
pub(super) const STARTS_MAX: usize = 256;

/// A start that waits for a list fetched after it. Of the person only what a redemption needs.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Start {
    pub(super) seq: u64,
    pub(super) customer: String,
    pub(super) context: Private,
    pub(super) code: Private,
    pub(super) name: Private,
    pub(super) username: Option<Private>,
    /// The messenger's id of the step, and its times.
    pub(super) step: String,
    pub(super) at: u64,
    pub(super) ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) place: Option<Place>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leftovers {
    /// A run found work in them and left them.
    pub kept: bool,
}

/// The API key mode's own tables and rows of `Meta`.
const API_TABLES: [Table; 10] = [
    Table::Customers, Table::Inbox, Table::Requests, Table::Outbox, Table::Versions, Table::Invites, Table::Shelf,
    Table::Unfinished, Table::Refs, Table::Waiting,
];

/// What the bridge shows the DAO and the messenger.
#[derive(Clone, Serialize, Deserialize)]
pub struct Access {
    /// The API key a bot names.
    pub key: Private,
    /// The messenger's, such as a bot token.
    pub credential: Private,
}

/// The signing key of an email bot.
#[derive(Clone, Serialize, Deserialize)]
pub struct MailKey {
    /// It never leaves this store.
    pub subkey: Private,
    /// The public key as customers have it, armored.
    pub cert: String,
}

#[derive(Serialize, Deserialize)]
struct Person {
    row: CustomerRow,
    contact: Option<Contact>,
    told: bool,
    waiting: Vec<(String, usize)>,
    dropped: u64,
    /// The files of waiting events that the messenger holds, by event.
    #[serde(default)]
    files: std::collections::BTreeMap<String, Held>,
    /// The chat replies go to: only one the messenger said is theirs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<Place>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    moved: Vec<Moved>,
}

/// Another chat a customer seems to write from. What came from it waits until the messenger says whose it is.
#[derive(Serialize, Deserialize)]
struct Moved {
    /// The step that began it.
    op: String,
    place: Place,
    /// By the own clock: nobody vouches for the time a message names.
    since: u64,
    messages: Vec<Incoming>,
    /// Whether they can be reached there, and since when, in milliseconds.
    reachable: Option<(bool, u64)>,
    /// The messenger was asked and did not say.
    #[serde(default)]
    asked: bool,
}

/// Such chats of one customer, and how long one waits in seconds.
const MOVED_MAX: usize = 3;
const MOVED_TIME: u64 = 86_400;
/// Messages and bytes that wait for whoever is not known yet.
const EARLY: (usize, usize) = (10, 65_536);

/// A customer's file on its way to the DAO.
#[derive(Serialize, Deserialize)]
struct Held {
    file: b::Carried,
    /// The DAO's word for what it is, which the event carries while it does not name the file.
    kind: String,
    /// The DAO has it, and the event names it.
    brought: bool,
    /// Times the messenger did not give it.
    tries: u8,
    /// Which of the sources was brought, and its digest: the event's bytes are fixed from then on.
    #[serde(default)]
    was: Option<(usize, String)>,
}

/// A file to bring before its event goes.
pub struct Bring {
    pub customer: String,
    pub event: String,
    pub file: b::Carried,
    /// Brought before: only this source, and only with this digest.
    pub was: Option<(usize, String)>,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    redemption: Redemption,
    /// The messenger's id of the step that redeemed.
    step: String,
    submitted: bool,
    contact: Contact,
    messages: Vec<Incoming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<Place>,
    /// Not known yet to belong to the organisation: nothing of it goes to the DAO.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unchecked: bool,
    /// Messages there was no room for.
    #[serde(default)]
    dropped: u64,
}

/// Whom to ask the messenger about.
pub struct Unchecked {
    /// A customer in another chat, not somebody with a code who may still be a guest.
    pub known: bool,
    pub context: Private,
    pub op: String,
    pub place: Place,
}

#[derive(Default)]
pub struct Due {
    pub redemptions: Vec<Redemption>,
    pub contacts: Vec<Contact>,
    pub events: Vec<Event>,
    /// Files to bring first; their events, and what the same customers wrote later, wait for them.
    pub bring: Vec<Bring>,
    pub reports: Vec<Report>,
    /// All reports the DAO has not stored, of which `reports` holds the next of each reply.
    pub owed: usize,
    pub stopped: Vec<(String, String)>,
    /// Of `stopped`, those with no delivery here, as the DAO's list of this run named them: action and customer.
    pub doubts: Vec<(String, String)>,
    pub uncertain: Vec<(String, u32)>,
    /// Begun replies that wait for seats: action, have, need.
    pub seats: Vec<(String, u32, u32)>,
    pub conflicts: u64,
    pub dropped: u64,
}

/// What this run met that keeps it from its work, for `status`. Nothing of it is kept.
#[derive(Clone, Default)]
pub struct Seen {
    /// Why nothing leaves, for the operator to put right.
    pub waits: Option<&'static str>,
    /// Why the messenger is not this machine's to read.
    pub unnamed: Option<&'static str>,
    /// Replies the DAO keeps back: customer, the word for it, and until when if it said.
    pub held: std::collections::BTreeMap<String, (String, &'static str, Option<u64>)>,
    /// Customers whose messages rest: until when, and why.
    pub resting: std::collections::BTreeMap<String, (u64, &'static str)>,
}

/// Tables of the API key mode that must be empty at the switch.
pub(super) const WORK: [Table; 3] = [Table::Waiting, Table::Unfinished, Table::Shelf];

impl Bridge {
    pub fn access(&self) -> Access {
        self.access.clone()
    }

    pub fn credential_refused(&self) -> bool {
        self.refused
    }

    pub fn mail_key(&self) -> Option<&MailKey> {
        self.mail_key.as_ref()
    }

    /// The count of starts kept so far: read before the list is asked for, it says which starts that list may judge.
    pub fn starts_mark(&self) -> u64 {
        self.starts_seq
    }

    /// Starts that wait for a list, and those that went unjudged.
    pub fn starts(&self) -> (usize, u64) {
        (self.starts.len(), self.starts_dropped)
    }

    /// Messages of blocked customers that wait for a list, and those that went.
    pub fn blocked(&self) -> (usize, u64) {
        (self.blocked.len(), self.blocked_dropped)
    }

    fn valid(&self) -> bool {
        let account = match self.row.provider.as_str() {
            "telegram" => self.row.account.parse::<i64>().is_ok_and(|id| id > 0 && id.to_string() == self.row.account),
            "email" => b::is_address(&self.row.account),
            "teams" => b::is_guid_pair(&self.row.account),
            _ => false,
        };
        account && !self.access.key.expose().is_empty() && !self.access.credential.expose().is_empty()
            && (self.row.provider == "email" || (self.mail_key.is_none() && self.asked_key.is_none()))
            && self.seen.len() <= SEEN_MAX && self.starts.len() <= STARTS_MAX && self.blocked.len() <= BLOCKED_MAX
            && self.blocked.iter().all(|w| w.seq <= self.starts_seq)
            && self.starts.iter().all(|s| s.seq <= self.starts_seq && decode::<32>(s.code.expose()).is_some())
            && decode::<32>(&self.rid).is_some() && decode::<8>(&self.row.bot).is_some()
            && self.secret().is_ok() && self.row.invites.iter().all(|i| {
                decode::<8>(&i.invite).is_some() && decode::<32>(i.code.expose()).is_some()
            })
    }

    fn secret(&self) -> Result<Zeroizing<[u8; 32]>> {
        self.row.secret.as_ref().and_then(|s| decode(s.expose())).map(Zeroizing::new).ok_or(Error::Inconsistent)
    }

    /// A reply cut the way this bridge's messenger takes it: the text's parts and then the files in their order, or
    /// one part of all.
    fn cut(&self, v: &b::ActionView) -> Result<Vec<delivery::Cut>> {
        use delivery::Cut;
        let text = v.text.as_ref().map(Private::expose);
        let parts = |cut: fn(&str) -> Vec<&str>| {
            Ok(text.map(cut).unwrap_or_default().into_iter().map(Cut::text).chain(v.files.iter().map(Cut::file)).collect())
        };
        match self.row.provider.as_str() {
            "telegram" => parts(crate::telegram::split::split),
            "teams" => parts(|text| crate::telegram::split::split_to(text, crate::teams::PART_MAX)),
            _ if self.whole() => Ok(vec![Cut::whole(text, &v.files)]),
            _ => Err(Error::Inconsistent),
        }
    }

    /// The `Message-ID` of a part: the same after a crash and on another machine, and not to be guessed.
    pub fn message_id(&self, action: &str, part: u32) -> Result<String> {
        let domain = self.row.account.rsplit_once('@').ok_or(Error::Inconsistent)?.1;
        Ok(format!("<{}@{domain}>", b::message_id(&*self.secret()?, &self.row.bot, action, part)))
    }

    /// Whether this version reads what the bot's customers write.
    pub fn reads(&self) -> bool {
        self.row.provider != "email"
    }

    /// Whether nothing is sent to somebody said to have left. In Teams the notice can be wrong, and Microsoft's answer to a message tells.
    pub fn believes_left(&self) -> bool {
        self.row.provider != "teams"
    }

    /// Whether the messenger takes a reply as one message, files included.
    pub fn whole(&self) -> bool {
        self.row.provider == "email"
    }

    fn takes(&self, here: &[crate::store::Customer], rows: &[CustomerRow]) -> Result<()> {
        let mut chats = std::collections::HashMap::new();
        for c in here {
            let chat = c.user_id.0.to_string();
            chats.insert(b::customer_id(&self.row.bot, &self.context(&chat)?), chat);
        }
        for row in rows {
            let known = chats.get(&row.customer).filter(|_| row.state != CustomerState::Ended);
            intake::settle(self, None, &CustomerRow { context: known.map(Private::new), ..row.clone() })?;
        }
        Ok(())
    }

    fn context(&self, chat: &str) -> Result<String> {
        let secret = self.secret()?;
        Ok(b::context_id(&secret, &self.row.provider, &self.row.account, chat))
    }
}

/// What the switch's commit asks of the DAO's rows beyond the comparison; its check asks the same without a store.
pub(crate) fn takes(rid: &str, row: BotRow, here: &[crate::store::Customer], rows: &[CustomerRow]) -> Result<()> {
    let access = Access { key: Private::new("-"), credential: Private::new("-") };
    let b = Bridge { rid: rid.into(), row, conflicts: 0, mark: None, seen: Vec::new(), access, synced: true, budgets: None, leftovers: None, old_key: None, starts: Vec::new(), starts_seq: 0, starts_dropped: 0, blocked: Vec::new(), blocked_dropped: 0, mail_key: None, asked_key: None, refused: false };
    if !b.valid() { return Err(Error::Illegal("invalid bridge")); }
    b.takes(here, rows)
}

pub(super) fn read(tx: &redb::ReadTransaction, sealer: &crate::store::seal::Sealer) -> Result<Option<Bridge>> {
    get(tx, sealer, Table::Bridge, ID)
}

/// One commit: the tables of the bridge mode, its schema and the bridge.
fn enter(tx: &Tx, b: &Bridge) -> Result<()> {
    for t in Table::BRIDGE {
        tx.tx.open_table(definition(t))?;
    }
    let schema = schema_value(tx.sealer, SCHEMA)?;
    tx.tx.open_table(definition(Table::Meta))?.insert(SCHEMA_KEY, schema.as_slice())?;
    tx.put(Table::Bridge, ID, b)
}

impl Moved {
    fn is(&self, u: &Unchecked) -> bool {
        self.op == u.op && self.place == u.place
    }

    fn lapsed(&self, now: u64) -> bool {
        self.since.saturating_add(MOVED_TIME) <= now
    }
}

fn early(messages: &[Incoming]) -> usize {
    messages.iter().map(|m| text_len(&m.text)).sum()
}

impl Person {
    fn active(&self, now: u64) -> bool {
        self.row.state == CustomerState::Active && self.row.held_until.is_none_or(|t| t <= now)
    }

    fn save(&self, tx: &Tx) -> Result<()> {
        tx.put(Table::People, self.row.customer.as_bytes(), self)
    }
}

impl Store {
    /// A new store begins in the bridge mode: it never had a key or a bot of the API key mode.
    pub fn found_bridge(&mut self, rid: &str, row: BotRow, access: Access) -> Result<()> {
        self.api_mode()?;
        let b = Bridge { rid: rid.into(), row, conflicts: 0, mark: None, seen: Vec::new(), access, synced: false, budgets: None, leftovers: None, old_key: None, starts: Vec::new(), starts_seq: 0, starts_dropped: 0, blocked: Vec::new(), blocked_dropped: 0, mail_key: None, asked_key: None, refused: false };
        self.write(|tx| {
            if tx.get::<Bot>(Table::Meta, BOT)?.is_some() || !tx.door_keys()?.is_empty()
                || !tx.tx.open_table(definition(Table::Customers))?.is_empty()?
            {
                return Err(Error::Illegal("a store of the API key mode - use switch"));
            }
            if !b.valid() || self.machine_key()?.is_none_or(|k| k.public() != b.row.pk) {
                return Err(Error::Illegal("invalid bridge"));
            }
            let has = |id| tx.get::<Lineage>(Table::Meta, id).map(|l| l.is_some());
            if !has(LINEAGE)? && !has(FIRST_LINEAGE)? {
                tx.put(Table::Meta, FIRST_LINEAGE, &Lineage::new()?)?;
            }
            enter(tx, &b)
        })?;
        self.bridge = true;
        Ok(())
    }

    /// The switch from the API key mode. `key` is the API key the bot names, `rows` all its customers
    /// as the DAO has them: they must be this store's, and the chats this store knows go with them.
    /// Without `rows` nobody is taken over, and the DAO's list is read before any message.
    pub fn begin_bridge(
        &mut self, rid: &str, row: BotRow, key: &Private, rows: &[CustomerRow], at_ms: u64,
    ) -> Result<()> {
        self.api_mode()?;
        let access = Access { key: key.clone(), credential: Private::new("") };
        let leftovers = Some(Leftovers { kept: false });
        let mut b = Bridge { rid: rid.into(), row, conflicts: 0, mark: None, seen: Vec::new(), access, synced: true, budgets: None, leftovers, old_key: None, starts: Vec::new(), starts_seq: 0, starts_dropped: 0, blocked: Vec::new(), blocked_dropped: 0, mail_key: None, asked_key: None, refused: false };
        self.write(|tx| {
            let bot: Bot = tx.get(Table::Meta, BOT)?.ok_or(ORDER)?;
            b.access.credential = bot.token.clone();
            b.old_key = tx.door_keys()?.pop().and_then(|k| crate::store::door_key_id(k.secret.expose()).map(String::from));
            // read on from where the API key mode stopped
            let cursor: Option<Cursor> = tx.get(Table::Meta, CURSOR)?;
            b.mark = cursor.map(|c| Mark::Telegram { offset: c.offset, received_at: c.received_at });
            let seen: Vec<crate::store::records::Seen> = tx.get(Table::Meta, SEEN)?.unwrap_or_default();
            b.seen = seen.iter().map(|s| (s.update_id.to_string(), u64::try_from(s.at).unwrap_or_default())).collect();
            if !b.valid() || b.row.provider != "telegram" || b.row.account != bot.id.to_string()
                || self.machine_key()?.is_none_or(|k| k.public() != b.row.pk) {
                return Err(Error::Illegal("invalid bridge"));
            }
            for t in WORK {
                if !tx.tx.open_table(definition(t))?.is_empty()? {
                    return Err(Error::Illegal("finish API key work first"));
                }
            }
            if !tx.outgoing()?.is_empty() {
                return Err(Error::Illegal("finish outgoing answers first"));
            }
            enter(tx, &b)?;
            let mut chats = std::collections::HashMap::new();
            for c in tx.all::<crate::store::records::CustomerRecord>(Table::Customers)? {
                let chat = c.customer.user_id.0.to_string();
                chats.insert(b::customer_id(&b.row.bot, &b.context(&chat)?), (chat, c.customer));
            }
            let here: Vec<_> = chats.values().map(|(_, c)| c.clone()).collect();
            b.takes(&here, rows)?;
            // the customers are compared in the commit that takes them over
            let named = |c: &crate::store::Customer| rows.iter().find(|r| {
                chats.get(&r.customer).is_some_and(|(_, known)| known.user_id == c.user_id)
            });
            for (_, c) in chats.values() {
                let blocked = c.state == crate::store::CustomerState::Blocked;
                let same = named(c).is_some_and(|r| match r.state {
                    CustomerState::Active => !blocked,
                    CustomerState::Blocked => blocked,
                    _ => false,
                });
                if !same { return Err(Error::Illegal("the DAO's customers are not the store's")); }
            }
            for row in rows {
                let known = chats.get(&row.customer).filter(|_| row.state != CustomerState::Ended);
                if known.is_none() && !matches!(row.state, CustomerState::Ended | CustomerState::Unknown) {
                    return Err(Error::Illegal("the DAO's customers are not the store's"));
                }
                let mut p = person(tx, &b, &CustomerRow { context: known.map(|(chat, _)| Private::new(chat)), ..row.clone() })?;
                if let Some((chat, c)) = known {
                    let (name, username) = c.profile.named();
                    let told = Contact {
                        reachable: c.state != crate::store::CustomerState::Left, name, username,
                        ..contact(&b, &row.customer, chat, at_ms)
                    };
                    b::Signed::signed_as(&told, &b.row.provider, &b.rid).map_err(|_| Error::Inconsistent)?;
                    p.contact = Some(told);
                }
                p.save(tx)?;
            }
            Ok(())
        })?;
        self.bridge = true;
        Ok(())
    }

    /// The DAO's customers were read to their end.
    pub fn customers_whole(&self) -> Result<()> {
        self.customers_whole_after(0)
    }

    /// The list of customers, begun after `mark` was read, is read to its end.
    pub fn customers_whole_after(&self, mark: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            // a customer the list did not name is no one's
            let before = b.blocked.len();
            b.blocked.retain(|w| w.seq > mark);
            let gone = before - b.blocked.len();
            if b.synced && gone == 0 { return Ok(()); }
            b.blocked_dropped += gone as u64;
            b.synced = true;
            tx.put(Table::Bridge, ID, b)
        })?;
        self.listed.store(true, std::sync::atomic::Ordering::Relaxed);
        self.seen_mut().unnamed = None;
        Ok(())
    }

    /// The DAO names another machine, so no list will judge what waits for one: it goes, and is counted.
    pub fn drop_waiting(&self) -> Result<()> {
        let b = self.bridge()?;
        if b.starts.is_empty() && b.blocked.is_empty() { return Ok(()); }
        self.change_bridge(|tx, b| {
            b.starts_dropped += b.starts.len() as u64;
            b.blocked_dropped += b.blocked.len() as u64;
            b.starts.clear();
            b.blocked.clear();
            tx.put(Table::Bridge, ID, b)
        })
    }

    /// What this run met, without what is over at `now`.
    pub fn seen(&self, now: u64) -> Seen {
        let mut seen = self.seen_mut().clone();
        seen.resting.retain(|_, (until, _)| *until > now);
        seen.held.retain(|_, (_, _, until)| until.is_none_or(|t| t > now));
        seen
    }

    fn seen_mut(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Why nothing leaves, or `None`. Whether that is new.
    pub fn waits(&self, why: Option<&'static str>) -> bool {
        std::mem::replace(&mut self.seen_mut().waits, why) != why
    }

    /// The customer's context at the messenger, if the DAO or the customer told it.
    pub fn context_of(&self, customer: &str) -> Result<Option<Private>> {
        self.bridge_mode()?;
        let p: Option<Person> = get(&self.db.begin_read()?, &self.sealer, Table::People, customer.as_bytes())?;
        Ok(p.and_then(|p| p.row.context))
    }

    /// Where the customer is written to, if they wrote and their messenger needs more than the context.
    pub fn place_of(&self, customer: &str) -> Result<Option<Place>> {
        self.bridge_mode()?;
        let p: Option<Person> = get(&self.db.begin_read()?, &self.sealer, Table::People, customer.as_bytes())?;
        Ok(p.and_then(|p| p.place))
    }

    /// As `place_of`, by the customer's id at the messenger.
    pub fn place_at(&self, context: &str) -> Result<Option<Place>> {
        let b = self.bridge()?;
        self.place_of(&b::customer_id(&b.row.bot, &b.context(context)?))
    }

    /// Whether something of this customer waits until the messenger says whose chat it came from.
    pub fn chat_in_check(&self, context: &str) -> Result<bool> {
        let tx = self.db.begin_read()?;
        let b: Bridge = get(&tx, &self.sealer, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
        let id = b::customer_id(&b.row.bot, &b.context(context)?);
        let p: Option<Person> = get(&tx, &self.sealer, Table::People, id.as_bytes())?;
        Ok(p.is_some_and(|p| !p.moved.is_empty()))
    }

    /// Whom to ask the messenger about at `now`. Those whose invitation is over are gone.
    pub fn unchecked(&self, now: u64) -> Result<Vec<Unchecked>> {
        self.bridge_mode()?;
        // both of one state of the store: a new invitation must not meet an old list
        let tx = self.db.begin_read()?;
        let b: Bridge = get(&tx, &self.sealer, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
        let (mut open, mut over) = (Vec::new(), Vec::new());
        each(&tx, &self.sealer, Table::Pending, |p: Pending, _| {
            if intake::lapsed(&b, &p, now) {
                over.push(p.contact.customer);
            } else if p.unchecked {
                open.push(Unchecked { known: false, context: p.redemption.context, op: p.redemption.op, place: p.place.ok_or(Error::Inconsistent)? });
            }
            Ok(())
        })?;
        let mut late = Vec::new();
        each(&tx, &self.sealer, Table::People, |p: Person, _| {
            for m in p.moved {
                if m.lapsed(now) {
                    late.push(p.row.customer.clone());
                } else {
                    let context = p.row.context.clone().ok_or(Error::Inconsistent)?;
                    open.push(Unchecked { known: true, context, op: m.op, place: m.place });
                }
            }
            Ok(())
        })?;
        if !over.is_empty() || !late.is_empty() {
            self.change_bridge(|tx, b| {
                for id in &late {
                    let Some(mut p) = tx.get::<Person>(Table::People, id.as_bytes())? else { continue };
                    p.drop_late(now);
                    p.save(tx)?;
                }
                for id in &over {
                    if tx.get::<Pending>(Table::Pending, id.as_bytes())?.is_some_and(|p| intake::lapsed(b, &p, now)) {
                        tx.remove(Table::Pending, id.as_bytes())?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(open)
    }

    /// A customer's messages rest until `until`; `None` ends it.
    pub fn rests(&self, customer: &str, rest: Option<(u64, &'static str)>) {
        let mut seen = self.seen_mut();
        match rest {
            Some(rest) => { seen.resting.insert(customer.into(), rest); }
            None => { seen.resting.remove(customer); }
        }
    }

    /// A row of the DAO's list: whether the reply is kept back there.
    pub fn held_seen(&self, row: &b::ActionRow) {
        let word = match row.stop {
            Some(b::Stop::Held { until }) => Some(("held", Some(until))),
            Some(b::Stop::Paused) => Some(("paused", None)),
            _ => None,
        };
        let mut seen = self.seen_mut();
        match word {
            Some((word, until)) => { seen.held.insert(row.action.clone(), (row.customer.clone(), word, until)); }
            None => { seen.held.remove(&row.action); }
        }
    }

    /// The whole list was read: what it no longer names is kept back no more.
    pub fn held_listed(&self, listed: &std::collections::HashSet<String>) {
        self.seen_mut().held.retain(|action, _| listed.contains(action));
    }

    /// Whether the messenger may be read: who writes is judged by the DAO's list of this run.
    pub fn listed(&self) -> bool {
        self.listed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The most bytes of a customer's file this run brings; `None` until the DAO was asked.
    pub fn files_max(&self) -> Option<u64> {
        Some(self.files_max.load(std::sync::atomic::Ordering::Relaxed)).filter(|max| *max != u64::MAX)
    }

    /// Counts the API keys this run had.
    pub fn key_count(&self) -> u64 {
        self.keys.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_files_max(&self, bytes: u64) {
        self.files_max.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// The DAO names another machine, or does not take this key: its replies are not this machine's to end either.
    pub fn unlisted(&self, why: &'static str) {
        self.seen_mut().unnamed = Some(why);
        self.listed.store(false, std::sync::atomic::Ordering::Relaxed);
        self.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    pub fn is_bridge(&self) -> bool {
        self.bridge
    }

    fn bridge_mode(&self) -> Result<()> {
        if self.bridge { Ok(()) } else { Err(Error::Illegal("requires bridge mode")) }
    }

    pub fn bridge(&self) -> Result<Bridge> {
        self.bridge_mode()?;
        get(&self.db.begin_read()?, &self.sealer, Table::Bridge, ID)?.ok_or(Error::Inconsistent)
    }

    /// The first run's commit: what the API key mode left goes, with its key. False: work was found there, and it stays.
    pub fn end_api_mode(&self) -> Result<bool> {
        use crate::store::answers::{NOTES, OUTGOING, PLACES};
        use crate::store::operator::{BOT_NAME, EXPORTED};
        self.change_bridge(|tx, b| {
            if b.leftovers.is_none() { return Ok(true); }
            let mut clean = tx.outgoing()?.is_empty() && tx.totals.borrow().idle();
            for t in WORK {
                clean &= tx.tx.open_table(definition(t))?.is_empty()?;
            }
            // nobody goes who is not a person of the bridge
            for c in tx.all::<crate::store::records::CustomerRecord>(Table::Customers)? {
                let id = b::customer_id(&b.row.bot, &b.context(&c.customer.user_id.0.to_string())?);
                clean &= tx.get::<Person>(Table::People, id.as_bytes())?.is_some();
            }
            if !clean {
                if b.leftovers != Some(Leftovers { kept: true }) {
                    b.leftovers = Some(Leftovers { kept: true });
                    tx.put(Table::Bridge, ID, b)?;
                }
                return Ok(false);
            }
            for t in API_TABLES {
                tx.clear(t)?;
            }
            for id in [BOT, BOT_NAME, CURSOR, crate::store::db::DOOR_KEYS, SEEN, OUTGOING, NOTES, PLACES, EXPORTED] {
                tx.remove(Table::Meta, id)?;
            }
            tx.totals.borrow_mut().emptied();
            b.leftovers = None;
            tx.put(Table::Bridge, ID, b)?;
            Ok(true)
        })
    }

    fn change_bridge<T>(&self, f: impl FnOnce(&Tx, &mut Bridge) -> Result<T>) -> Result<T> {
        self.bridge_mode()?;
        self.transaction(false, |tx| f(tx, &mut tx.get(Table::Bridge, ID)?.ok_or(Error::Inconsistent)?))
    }

    pub fn set_bridge(&self, rid: &str, row: BotRow) -> Result<()> {
        self.set_bridge_after(rid, row, 0)
    }

    /// The bot's row as the DAO gave it after `mark` was read: starts up to there are judged by its invitations.
    pub fn set_bridge_after(&self, rid: &str, row: BotRow, mark: u64) -> Result<()> {
        self.change_bridge(|tx, old| {
            let mut b = Bridge { rid: rid.into(), row, conflicts: old.conflicts, mark: old.mark, seen: old.seen.clone(),
                access: old.access.clone(), synced: old.synced, budgets: old.budgets, leftovers: old.leftovers,
                old_key: old.old_key.clone(), starts: Vec::new(), starts_seq: old.starts_seq, starts_dropped: old.starts_dropped,
                blocked: old.blocked.clone(), blocked_dropped: old.blocked_dropped,
                mail_key: old.mail_key.clone(), asked_key: old.asked_key.clone(), refused: old.refused,
            };
            for start in &old.starts {
                if start.seq > mark {
                    b.starts.push(start.clone());
                } else {
                    // one the list does not name either leaves nothing, as a code that fits nothing always did
                    match intake::judge(tx, &b, start) {
                        // one that cannot be judged would keep every later row from being stored
                        Err(Error::Illegal(_) | Error::Inconsistent) => b.starts_dropped += 1,
                        other => other?,
                    }
                }
            }
            if old.rid != rid || old.row.bot != b.row.bot || old.row.secret != b.row.secret || old.row.pk != b.row.pk
                || old.row.provider != b.row.provider || old.row.account != b.row.account || !b.valid()
                || (old.row.state == BotState::Ended && b.row.state != BotState::Ended)
            {
                return Err(ORDER);
            }
            tx.put(Table::Bridge, ID, &b)
        })
    }

    pub fn set_budgets(&self, polls: u32, checks: u32) -> Result<()> {
        if self.bridge()?.budgets == Some((polls, checks)) { return Ok(()); }
        self.change_bridge(|tx, b| {
            b.budgets = Some((polls, checks));
            tx.put(Table::Bridge, ID, b)
        })
    }

    pub fn bridge_access(&self) -> Result<Access> {
        Ok(self.bridge()?.access)
    }

    /// The messenger's new credential for the same account. The caller asked the messenger whose it is.
    pub fn renew_credential(&self, credential: &Private) -> Result<()> {
        self.change_bridge(|tx, b| {
            (b.access.credential, b.refused) = (credential.clone(), false);
            tx.put(Table::Bridge, ID, b)
        })?;
        // what was wrong with the old one is over
        self.waits(None);
        Ok(())
    }

    /// The messenger refused this credential; the word about an earlier one changes nothing.
    pub fn credential_refused(&self, credential: &Private) -> Result<()> {
        self.change_bridge(|tx, b| {
            if b.refused || b.access.credential.expose() != credential.expose() { return Ok(()); }
            b.refused = true;
            tx.put(Table::Bridge, ID, b)
        })
    }

    /// The signing key in use, and one that waits to be certified.
    pub fn mail_keys(&self) -> Result<(Option<MailKey>, Option<Private>)> {
        let b = self.bridge()?;
        Ok((b.mail_key, b.asked_key))
    }

    /// Keeps a new subkey until the certified key comes back. One asked for before is gone.
    pub fn ask_mail_key(&self, subkey: &Private) -> Result<()> {
        self.change_bridge(|tx, b| {
            if b.row.provider != "email" { return Err(Error::Illegal("not an email bot")); }
            b.asked_key = Some(subkey.clone());
            tx.put(Table::Bridge, ID, b)
        })
    }

    /// The caller checked that `cert` certifies the subkey, which is one of the two this store holds.
    pub fn take_mail_key(&self, key: &MailKey) -> Result<()> {
        self.change_bridge(|tx, b| {
            let same = |k: Option<&Private>| k.is_some_and(|k| k.expose() == key.subkey.expose());
            let asked = same(b.asked_key.as_ref());
            if !asked && !same(b.mail_key.as_ref().map(|k| &k.subkey)) { return Err(ORDER); }
            if asked { b.asked_key = None; }
            b.mail_key = Some(key.clone());
            tx.put(Table::Bridge, ID, b)
        })?;
        self.waits(None);
        Ok(())
    }

    /// Another API key for the same bot and machine. The caller asked the DAO with it.
    pub fn renew_key(&self, key: &Private) -> Result<()> {
        if crate::store::door_key_id(key.expose()).is_none() { return Err(Error::Illegal("not an API key")); }
        self.change_bridge(|tx, b| {
            b.access.key = key.clone();
            tx.put(Table::Bridge, ID, b)
        })?;
        // what the DAO takes of a customer is the key's: asked anew, and an answer under way is not taken
        self.keys.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.set_files_max(u64::MAX);
        Ok(())
    }

    /// How far the messenger was read.
    pub fn mark(&self) -> Result<Option<Mark>> {
        Ok(self.bridge()?.mark)
    }

    /// What waits for the DAO, told now or not: admissions, contacts, customers with messages.
    pub fn backlog(&self) -> Result<(usize, usize, usize)> {
        self.bridge_mode()?;
        let tx = self.db.begin_read()?;
        let (mut redemptions, mut contacts, mut customers) = (0, 0, 0);
        each(&tx, &self.sealer, Table::Pending, |_: Pending, _| {
            redemptions += 1;
            Ok(())
        })?;
        each(&tx, &self.sealer, Table::People, |p: Person, _| {
            contacts += usize::from(!p.told && p.contact.is_some() && p.row.state != CustomerState::Ended);
            customers += usize::from(!p.waiting.is_empty());
            Ok(())
        })?;
        Ok((redemptions, contacts, customers))
    }

    /// Pass the last customer served to rotate the next batch.
    pub fn due(&self, now: u64, after: &str) -> Result<Due> {
        self.due_without(now, after, |_| false)
    }

    /// As `due`, without the messages of the customers `rests` names.
    pub fn due_without(&self, now: u64, after: &str, rests: impl Fn(&str) -> bool) -> Result<Due> {
        self.bridge_mode()?;
        let tx = self.db.begin_read()?;
        let s = &self.sealer;
        let b: Bridge = get(&tx, s, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
        let mut due = Due { conflicts: b.conflicts, ..Due::default() };
        for (action, customer) in self.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter() {
            due.stopped.push((action.clone(), "said_ended".into()));
            due.doubts.push((action.clone(), customer.clone()));
        }
        each(&tx, s, Table::Deliveries, |d: Delivery, _| {
            d.due(&mut due);
            Ok(())
        })?;
        if b.row.state == BotState::On {
            each(&tx, s, Table::Pending, |p: Pending, _| {
                if !p.unchecked { due.redemptions.push(p.redemption); }
                Ok(())
            })?;
        }
        let mut heads = Vec::new();
        each(&tx, s, Table::People, |mut p: Person, _| {
            due.dropped += p.dropped;
            if b.row.state == BotState::On {
                if p.active(now) && !rests(&p.row.customer) {
                    if let Some((id, _)) = p.waiting.into_iter().next() {
                        let held = p.files.remove(&id).filter(|h| !h.brought);
                        heads.push((p.row.customer, id, held.map(|h| (h.file, h.was))));
                    }
                }
                if !p.told && matches!(p.row.state, CustomerState::Active | CustomerState::Blocked) {
                    due.contacts.extend(p.contact);
                }
            }
            Ok(())
        })?;
        heads.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let turn = heads.partition_point(|(c, ..)| c.as_str() <= after);
        heads.rotate_left(turn);
        for (customer, event, file) in heads {
            match file {
                Some((file, was)) => due.bring.push(Bring { customer, event, file, was }),
                None if due.events.len() < b::EVENTS_MAX => {
                    due.events.push(get(&tx, s, Table::Events, event.as_bytes())?.ok_or(Error::Inconsistent)?);
                }
                None => {}
            }
        }
        Ok(due)
    }
}

pub(super) fn check(tx: &redb::ReadTransaction, s: &super::Sealer) -> Result<()> {
    use std::collections::HashMap;
    use crate::bridge::Signed;
    use crate::flow::intake::WAITING_CAP;

    let bad = Error::Inconsistent;
    let b: Bridge = get(tx, s, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
    let seed: Zeroizing<[u8; 32]> = get(tx, s, Table::Meta, crate::store::operator::MACHINE)?
        .ok_or(Error::Inconsistent)?;
    if tx.open_table(definition(Table::Bridge))?.len()? != 1 || !b.valid()
        || b::MachineKey::from_seed(&seed).public() != b.row.pk
    {
        return Err(bad);
    }
    let contact = |c: &Contact| -> Result<()> {
        if c.bot != b.row.bot || c.signed_as(&b.row.provider, &b.rid).is_err()
            || c.customer != b::customer_id(&c.bot, &b.context(c.context.expose())?)
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    };
    let mut waiting = HashMap::new();
    let mut files = HashMap::new();
    each(tx, s, Table::People, |p: Person, key| {
        let r = p.row;
        let placed = match &r.context_id {
            Some(cid) => decode::<32>(cid).is_some() && b::customer_id(&b.row.bot, cid) == r.customer,
            None => r.context.is_none() && p.contact.is_none() && p.waiting.is_empty(),
        };
        if key != s.record_key(Table::People, r.customer.as_bytes()) || r.generation == 0 || !placed
            || p.moved.len() > MOVED_MAX || p.moved.iter().any(|m| m.messages.len() > EARLY.0 || early(&m.messages) > EARLY.1)
            || (!p.moved.is_empty() && (r.context.is_none() || r.state != CustomerState::Active))
            || p.waiting.len() > WAITING_CAP.messages || (p.told && p.contact.is_none())
            || (!p.waiting.is_empty() && matches!(r.state, CustomerState::Blocked | CustomerState::Ended))
        {
            return Err(Error::Inconsistent);
        }
        if let Some(chat) = &r.context {
            if Some(b.context(chat.expose())?) != r.context_id { return Err(Error::Inconsistent); }
        }
        if let Some(c) = p.contact {
            contact(&c)?;
            if c.customer != r.customer || Some(c.context) != r.context { return Err(Error::Inconsistent); }
        }
        let mut room = WAITING_CAP.bytes;
        for (id, held) in p.files {
            if !p.waiting.iter().any(|(event, _)| *event == id) || !held.file.valid_for(&b.row.provider) { return Err(Error::Inconsistent); }
            files.insert(id, held.brought);
        }
        for (id, bytes) in p.waiting {
            room = room.checked_sub(bytes).ok_or(Error::Inconsistent)?;
            if waiting.insert(id, (r.customer.clone(), r.generation, bytes)).is_some() { return Err(Error::Inconsistent); }
        }
        Ok(())
    })?;
    each(tx, s, Table::Events, |e: Event, key| {
        let id = e.id();
        if key != s.record_key(Table::Events, id.as_bytes()) || e.bot != b.row.bot
            || e.signed_as(&b.row.provider, &b.rid).is_err() || waiting.remove(&id) != Some((e.customer, e.gen, text_len(&e.text)))
            // an event names a file only once the DAO has it
            || e.files.len() != usize::from(files.get(&id).copied().unwrap_or(false))
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    if !waiting.is_empty() { return Err(bad); }
    each(tx, s, Table::Pending, |p: Pending, key| {
        let r = p.redemption;
        contact(&p.contact)?;
        let cid = b.context(r.context.expose())?;
        let hash = b::code_hash(&decode(r.code.expose()).ok_or(Error::Inconsistent)?);
        if Some(&r.op) != intake::operation(&b, &r, &cid, &hash, &p.step).as_ref() { return Err(Error::Inconsistent); }
        if key != s.record_key(Table::Pending, p.contact.customer.as_bytes()) || r.bot != b.row.bot
            || (p.unchecked && (p.place.is_none() || p.submitted)) || r.context != p.contact.context || r.signed_as(&b.row.provider, &b.rid).is_err() || p.messages.len() > EARLY.0
            || early(&p.messages) > EARLY.1
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    each(tx, s, Table::Deliveries, |d: Delivery, key| {
        if key != s.record_key(Table::Deliveries, d.action.as_bytes()) || !d.valid(&b) {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })
}
