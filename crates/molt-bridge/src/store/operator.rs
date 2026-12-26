//! What only the operator's commands need.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use redb::ReadableDatabase;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::bridge::{export::Export, MachineKey};

use super::db::{index, definition, read_all, unix_now, version_id, Store, Tx, BOT};
use super::records::{
    Bot, Customer, CustomerRecord, Ended, InboxRecord, InboxState, Outcome, OutboxRecord, PartMark, RequestRecord, Version,
};
use super::seal::{Private, Table, TelegramId};
use super::{Error, Result, Unfinished};

pub(super) const LINEAGE: &[u8] = b"lineage";
/// Of a setup that has not got to its end.
pub(super) const FIRST_LINEAGE: &[u8] = b"first_lineage";
pub(super) const BOT_NAME: &[u8] = b"bot_name";
pub(super) const MACHINE: &[u8] = b"machine";
pub(super) const EXPORTED: &[u8] = b"exported";

#[derive(Serialize, Deserialize)]
pub(super) struct ExportNote {
    pub(super) made_at: i64,
    digest: String,
    count: usize,
}

impl Store {
    pub(crate) fn export(&self) -> Result<Export> {
        self.write(|tx| {
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let rows = tx.all::<CustomerRecord>(Table::Customers)?;
            let mut salt = [0; 32];
            getrandom::getrandom(&mut salt).map_err(|_| Error::Random)?;
            let customers = rows.into_iter().map(|r| r.customer).collect();
            let list = Export::build(bot.id, unix_now(), salt, customers).map_err(Error::Export)?;
            let note = ExportNote { made_at: list.made_at, digest: list.digest.clone(), count: list.customers.len() };
            tx.put(Table::Meta, EXPORTED, &note)?;
            Ok(list)
        })
    }

    pub(crate) fn exported_at(&self) -> Result<Option<i64>> {
        Ok(self.get::<ExportNote>(Table::Meta, EXPORTED)?.map(|n| n.made_at))
    }

    pub(crate) fn undo_export(&self) -> Result<Option<usize>> {
        self.reply(|tx| {
            let note = tx.get::<ExportNote>(Table::Meta, EXPORTED)?;
            tx.remove(Table::Meta, EXPORTED)?;
            Ok(note.map(|n| n.count))
        })
    }
}

/// Tells one state from an older copy of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lineage {
    /// 32 hex digits. A new one starts when an operator accepts an old state.
    pub id: String,
    /// Commits since then, but for the one that may happen at open.
    pub commits: u64,
}

impl Lineage {
    pub fn new() -> Result<Lineage> {
        let mut id = [0u8; 16];
        getrandom::getrandom(&mut id).map_err(|_| Error::Random)?;
        Ok(Lineage { id: id.iter().map(|b| format!("{b:02x}")).collect(), commits: 0 })
    }
}

impl Store {
    pub fn machine_key(&self) -> Result<Option<MachineKey>> {
        let seed: Option<Zeroizing<[u8; 32]>> = self.meta(MACHINE)?;
        Ok(seed.map(|s| MachineKey::from_seed(&s)))
    }

    pub(crate) fn ensure_machine_key(&self) -> Result<MachineKey> {
        self.transaction(false, |tx| {
            let mut seed = match tx.get::<Zeroizing<[u8; 32]>>(Table::Meta, MACHINE)? {
                Some(seed) => return Ok(MachineKey::from_seed(&seed)),
                None => Zeroizing::new([0u8; 32]),
            };
            getrandom::getrandom(&mut *seed).map_err(|_| Error::Random)?;
            tx.put(Table::Meta, MACHINE, &seed)?;
            Ok(MachineKey::from_seed(&seed))
        })
    }

    /// `None` until the setup is done.
    pub fn lineage(&self) -> Result<Option<Lineage>> {
        self.meta(LINEAGE)
    }

    pub fn start_lineage(&self, lineage: &Lineage) -> Result<()> {
        self.transaction(true, |tx| {
            tx.remove(Table::Meta, FIRST_LINEAGE)?;
            tx.put(Table::Meta, LINEAGE, lineage)
        })
    }

    /// The lineage a setup chose and has not started yet. It is known here before anywhere
    /// else, so a repeated setup finds its own.
    pub fn first_lineage(&self) -> Result<Option<Lineage>> {
        self.meta(FIRST_LINEAGE)
    }

    /// The bot's user name, for links.
    pub fn bot_name(&self) -> Result<Option<String>> {
        self.meta(BOT_NAME)
    }

    pub fn set_bot_name(&self, name: &str) -> Result<()> {
        if self.bot_name()?.as_deref() == Some(name) {
            return Ok(());
        }
        self.transaction(true, |tx| tx.put(Table::Meta, BOT_NAME, &name))
    }

    /// Bot, name and key of a setup. Refuses another bot or key id. `current_dead` as for
    /// [`Store::renew_door_key`].
    pub fn set_up(&self, bot: &Bot, name: &str, door_key: &Private, current_dead: bool) -> Result<()> {
        self.write(|tx| {
            tx.set_bot(bot)?;
            tx.put(Table::Meta, BOT_NAME, &name)?;
            let has = |id| tx.get::<Lineage>(Table::Meta, id).map(|l| l.is_some());
            if !has(LINEAGE)? && !has(FIRST_LINEAGE)? {
                tx.put(Table::Meta, FIRST_LINEAGE, &Lineage::new()?)?;
            }
            tx.add_door_key(door_key, current_dead).map(|_| ())
        })
    }

    /// A renewed token with the bot's name.
    pub fn renew_bot(&self, bot: &Bot, name: &str) -> Result<()> {
        self.transaction(true, |tx| {
            tx.set_bot(bot)?;
            tx.put(Table::Meta, BOT_NAME, &name)
        })
    }

    /// Unfinished work, totals and customers at one commit.
    pub fn overview(&self) -> Result<Overview> {
        self.api_mode()?;
        let tx = self.db.begin_read()?;
        let inbox = index::unfinished(&tx, &self.sealer)?;
        let outbox = index::outgoing(&tx, &self.sealer)?;
        let totals = index::totals(&tx, &self.sealer)?;
        let customers: Vec<CustomerRecord> =
            read_all(&self.sealer, Table::Customers, &tx.open_table(definition(Table::Customers))?)?;
        let customers = customers.into_iter().map(|r| (r.customer, r.dropped)).collect();
        let mut waiting = HashMap::new();
        let mut oldest = None;
        let active = inbox.iter().filter_map(|m| m.report.as_ref());
        let mut reports = active.clone().count();
        let mut on_their_way: HashSet<_> = active.filter_map(|r| r.answer_id.clone()).collect();
        index::each_waiting(&tx, &self.sealer, |row| {
            for m in row.into_values() {
                if let Some(report) = m.report {
                    reports += 1;
                    on_their_way.extend(report.answer_id);
                } else {
                    *waiting.entry(m.chat_id).or_default() += 1;
                    let at = m.edit_date.unwrap_or(m.date);
                    oldest = Some(oldest.map_or(at, |t: i64| t.min(at)));
                }
            }
        })?;
        Ok(Overview { inbox, outbox, customers, totals, waiting, oldest, reports, on_their_way })
    }

    /// Removes everything about a customer. Refused, and nothing changed, while anything
    /// about them is not finished.
    ///
    /// `discard` gives up what is not sent yet: messages the door never got, and answers. The
    /// DAO has to be told of such an answer first, so the customer then stays for now. A text
    /// on the shelf whose request is theirs is one as well.
    pub fn remove(&self, user_id: TelegramId, discard: bool) -> Result<Removal> {
        let id = user_id.0.to_le_bytes();
        self.write(|tx| {
            tx.customer(user_id)?.ok_or(Error::Unknown("customer"))?;
            let mut requests: Vec<RequestRecord> = tx.all(Table::Requests)?;
            requests.retain(|r| r.chat_id == user_id);
            for new in tx.shelf()?.into_iter().map(|s| s.answer) {
                if requests.iter().any(|r| r.request_id == new.request_id) {
                    tx.store_answer(&new)?;
                }
            }
            let mut messages: Vec<InboxRecord> = tx.all(Table::Inbox)?;
            messages.retain(|m| m.chat_id == user_id);
            let mut answers: Vec<OutboxRecord> = tx.all(Table::Outbox)?;
            answers.retain(|o| o.chat_id == user_id);
            check_finished(&messages, &answers, discard)?;

            let mut done = Removal::default();
            for m in messages.iter_mut().filter(|m| m.state != InboxState::Closed) {
                tx.close(m, Ended::Withdrawn)?;
                tx.put_message(m)?;
                done.messages += 1;
            }
            for o in answers.iter_mut().filter(|o| o.has_pending()) {
                o.parts.iter_mut().filter(|p| p.mark == PartMark::Pending).for_each(|p| p.mark = PartMark::Failed);
                tx.report(o, Outcome::Failed)?;
                tx.put_answer(o.clone())?;
                done.answers += 1;
            }
            if done.answers > 0 {
                return Ok(done);
            }
            for m in &messages {
                tx.remove_message(m)?;
            }
            for o in &answers {
                tx.remove_answer(&o.id)?;
            }
            for r in &requests {
                tx.remove(Table::Requests, r.request_id.as_bytes())?;
            }
            for v in tx.all::<Version>(Table::Versions)?.iter().filter(|v| v.chat_id == user_id) {
                tx.remove(Table::Versions, &version_id(v.chat_id, v.message_id))?;
            }
            tx.remove(Table::Customers, &id)?;
            done.removed = true;
            Ok(done)
        })
    }

    /// The operator's word on an uncertain part; later parts then go on. Refused for any
    /// part but the uncertain one, so a repeated command decides nothing new.
    pub fn resolve(&self, id: &str, part: usize, arrived: bool) -> Result<()> {
        self.write(|tx| {
            let mut o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
            if o.uncertain_part() != Some(part) {
                return Err(Error::Illegal("this part is not uncertain"));
            }
            o.parts[part].mark = if arrived { PartMark::Sent { message_id: None } } else { PartMark::Failed };
            o.drop_unless_held();
            tx.put_answer(o)
        })
    }

    /// The operator's word on a failed answer the DAO will not be told of, because its report
    /// ended as well: the door may drop it.
    pub fn settle_untold(&self, id: &str) -> Result<()> {
        self.write(|tx| {
            let o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
            if !o.is_untold() {
                return Err(Error::Illegal("no failure to settle"));
            }
            let bot: Bot = tx.need(Table::Meta, BOT, "bot")?;
            let report = tx.sealer.report_key(bot.id, id);
            match tx.get::<InboxRecord>(Table::Inbox, report.as_str().as_bytes())?.map(|m| m.state) {
                Some(InboxState::Undecided) => Err(Error::Illegal("decide the undecided report on it first")),
                Some(InboxState::Closed) | None => tx.report_taken(id),
                Some(_) => Err(Error::Illegal("its report is still on the way to the DAO")),
            }
        })
    }

    /// The operator's word on an undecided message: `again` sends it with the newest key,
    /// else it is closed, and of a report the answer is settled with it. Refused unless
    /// `keys` still are its [`Keys`].
    pub fn decide(&self, message: &str, keys: Keys, again: bool) -> Result<()> {
        let id = message.as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            let newest = tx.door_keys()?.last().map_or(0, |k| k.generation);
            let now = m.undecided_keys(newest).ok_or(Error::Illegal("message not undecided"))?;
            if now != keys {
                return Err(Error::Stale(now));
            }
            if again {
                tx.rekey(&mut m, keys.next)?;
                return tx.put_message(&m);
            }
            tx.close(&mut m, Ended::Lost)?;
            tx.put_message(&m)?;
            match m.report.and_then(|r| r.answer_id) {
                Some(answer) => tx.report_taken(&answer),
                None => Ok(()),
            }
        })
    }
}

/// What the operator's lists are made of.
pub struct Overview {
    /// Messages in progress, in the order of arrival.
    pub inbox: Vec<Unfinished>,
    pub(crate) totals: index::Totals,
    pub(crate) waiting: HashMap<TelegramId, usize>,
    pub(crate) oldest: Option<i64>,
    pub(crate) reports: usize,
    on_their_way: HashSet<String>,
    pub outbox: Vec<OutboxRecord>,
    /// With the number of messages dropped over the cap.
    pub customers: Vec<(Customer, u64)>,
}

impl Overview {
    /// Failed answers the DAO will not be told of, because their report ended as well. The
    /// door lists them until an operator settles them.
    pub(crate) fn untold(&self) -> impl Iterator<Item = &index::Failure> {
        self.totals.failed.values().filter(|o| o.untold && !self.on_their_way.contains(&o.id))
    }
}

/// What a removal did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removal {
    /// False while the DAO has to be told of the discarded answers.
    pub removed: bool,
    /// Discarded.
    pub messages: usize,
    pub answers: usize,
}

/// Numbers of the key an undecided message was sent with and of the one it would go with
/// now. They name what an operator decides on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Keys {
    pub sent: u32,
    pub next: u32,
}

impl fmt::Display for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.sent, self.next)
    }
}

impl From<Keys> for String {
    fn from(k: Keys) -> String {
        k.to_string()
    }
}

impl TryFrom<String> for Keys {
    type Error = &'static str;

    fn try_from(text: String) -> std::result::Result<Keys, &'static str> {
        text.parse()
    }
}

impl FromStr for Keys {
    type Err = &'static str;

    fn from_str(text: &str) -> std::result::Result<Keys, &'static str> {
        let keys = text.split_once('-').and_then(|(a, b)| Some(Keys { sent: a.parse().ok()?, next: b.parse().ok()? }));
        keys.ok_or("two key numbers as status shows them, such as 1-2")
    }
}

impl Unfinished {
    pub fn undecided_keys(&self, newest: u32) -> Option<Keys> {
        (self.state == InboxState::Undecided).then_some(Keys { sent: self.key_generation?, next: newest })
    }
}

impl InboxRecord {
    /// `None` unless it is undecided.
    pub fn undecided_keys(&self, newest: u32) -> Option<Keys> {
        let body = self.body.as_ref().filter(|_| self.state == InboxState::Undecided)?;
        Some(Keys { sent: body.key_generation, next: newest })
    }
}

/// Whether a customer with these can go. `discard`: what is not sent yet may go with them.
fn check_finished(messages: &[InboxRecord], answers: &[OutboxRecord], discard: bool) -> Result<()> {
    for m in messages {
        match m.state {
            InboxState::Undecided => return Err(Error::Illegal("customer with an undecided message")),
            InboxState::Open => return Err(Error::Illegal("customer with a request open at the DAO")),
            InboxState::Submitting if m.body.as_ref().is_none_or(|b| b.maybe_taken) => {
                return Err(Error::Illegal("customer with a message on its way to the DAO"));
            }
            _ => {}
        }
    }
    for o in answers {
        if o.parts.iter().any(|p| p.mark == PartMark::Sending) {
            return Err(Error::Illegal("customer with an answer just being sent"));
        }
        if o.uncertain_part().is_some() {
            return Err(Error::Illegal("customer with an uncertain answer"));
        }
        if o.to_confirm() {
            return Err(Error::Illegal("customer with an answer the DAO does not know to be sent yet"));
        }
        if o.is_untold() {
            return Err(Error::Illegal("customer with a failed answer the DAO does not know of yet"));
        }
    }
    let unsent = messages.iter().any(|m| m.state != InboxState::Closed) || answers.iter().any(|o| o.has_pending());
    if unsent && !discard {
        return Err(Error::Illegal("customer with messages or answers not sent yet, which only --discard gives up"));
    }
    Ok(())
}

impl Tx<'_> {
    /// Nothing before the first [`Lineage`].
    pub(super) fn count_commit(&self) -> Result<()> {
        match self.get::<Lineage>(Table::Meta, LINEAGE)? {
            Some(l) => self.put(Table::Meta, LINEAGE, &Lineage { commits: l.commits + 1, ..l }),
            None => Ok(()),
        }
    }
}
