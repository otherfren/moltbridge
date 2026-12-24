//! What only the operator's commands need.

use serde::{Deserialize, Serialize};

use super::db::{Store, Tx};
use super::records::{Bot, Ended, InboxRecord, InboxState, Outcome, OutboxRecord, PartMark};
use super::seal::{IdempotencyKey, Private, Table, TelegramId};
use super::{Error, Result};

const LINEAGE: &[u8] = b"lineage";
const BOT_NAME: &[u8] = b"bot_name";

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
    /// `None` until the setup is done.
    pub fn lineage(&self) -> Result<Option<Lineage>> {
        self.get(Table::Meta, LINEAGE)
    }

    pub fn start_lineage(&self, lineage: &Lineage) -> Result<()> {
        self.write(|tx| tx.put(Table::Meta, LINEAGE, lineage))
    }

    /// The bot's user name, for links.
    pub fn bot_name(&self) -> Result<Option<String>> {
        self.get(Table::Meta, BOT_NAME)
    }

    pub fn set_bot_name(&self, name: &str) -> Result<()> {
        if self.bot_name()?.as_deref() == Some(name) {
            return Ok(());
        }
        self.write(|tx| tx.put(Table::Meta, BOT_NAME, &name))
    }

    /// Bot, name and key of a setup. Refuses another bot or key id.
    pub fn set_up(&self, bot: &Bot, name: &str, door_key: &Private) -> Result<()> {
        if self.bot()?.is_some_and(|old| old.id != bot.id) {
            return Err(Error::OtherBot);
        }
        if self.current_door_key()?.is_none_or(|k| k.secret != *door_key) {
            self.add_door_key(door_key)?;
        }
        self.set_bot(bot)?;
        self.set_bot_name(name)
    }

    /// Before a customer is removed: closes what the door never got and fails what was not
    /// sent yet, which the DAO is told. Refused, and nothing changed, while anything else
    /// about them is not finished. False while the DAO still has to be told of a failed
    /// answer: without its record the door would list it on.
    pub fn drop_unsent(&self, user_id: TelegramId) -> Result<bool> {
        self.write(|tx| {
            tx.customer(user_id)?.ok_or(Error::Unknown("customer"))?;
            let messages: Vec<InboxRecord> = tx.all(Table::Inbox)?;
            let messages = messages.into_iter().filter(|m| m.chat_id == user_id && m.state != InboxState::Closed);
            let answers: Vec<OutboxRecord> = tx.all(Table::Outbox)?;
            let answers = answers.into_iter().filter(|o| o.chat_id == user_id && (!o.is_settled() || o.to_confirm() || is_untold(o)));
            let mut told = true;
            for mut m in messages {
                match m.state {
                    InboxState::Undecided => return Err(Error::Illegal("customer with an undecided message")),
                    InboxState::Open => return Err(Error::Illegal("customer with a request open at the DAO")),
                    InboxState::Submitting if m.body.as_ref().is_none_or(|b| b.maybe_taken) => {
                        return Err(Error::Illegal("customer with a message on its way to the DAO"));
                    }
                    _ => {}
                }
                tx.close(&mut m, Ended::Withdrawn)?;
                tx.put(Table::Inbox, m.key.as_str().as_bytes(), &m)?;
            }
            for mut o in answers {
                if is_untold(&o) {
                    told = false;
                    continue;
                }
                if o.to_confirm() {
                    return Err(Error::Illegal("customer with an answer the DAO does not know to be sent yet"));
                }
                if o.parts.iter().any(|p| matches!(p.mark, PartMark::Uncertain | PartMark::Sending)) {
                    return Err(Error::Illegal("customer with an uncertain answer"));
                }
                o.parts.iter_mut().filter(|p| p.mark == PartMark::Pending).for_each(|p| p.mark = PartMark::Failed);
                tx.report(&mut o, Outcome::Failed)?;
                tx.put_answer(o)?;
                told = false;
            }
            Ok(told)
        })
    }

    /// Failed answers the DAO will not be told of, because their report ended as well. The
    /// door lists them until an operator settles them.
    pub fn untold(&self) -> Result<Vec<String>> {
        let failed: Vec<OutboxRecord> = self.outbox()?.into_iter().filter(is_untold).collect();
        if failed.is_empty() {
            return Ok(Vec::new());
        }
        let inbox = self.inbox()?;
        let on_its_way = |id: &str| inbox.iter().any(|m| is_report_of(m, id) && m.state != InboxState::Closed);
        Ok(failed.into_iter().map(|o| o.id).filter(|id| !on_its_way(id)).collect())
    }

    /// The operator's word on such an answer: the door may drop it.
    pub fn settle_untold(&self, id: &str) -> Result<()> {
        self.write(|tx| {
            let o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
            if !is_untold(&o) {
                return Err(Error::Illegal("no uncertain part, nor a failure to settle"));
            }
            let inbox: Vec<InboxRecord> = tx.all(Table::Inbox)?;
            match inbox.iter().find(|m| is_report_of(m, id)).map(|m| m.state) {
                Some(InboxState::Undecided) => Err(Error::Illegal("decide the undecided report on it first")),
                Some(InboxState::Closed) | None => tx.report_taken(id),
                Some(_) => Err(Error::Illegal("its report is still on the way to the DAO")),
            }
        })
    }

    /// Closes an undecided message. Of a report, the answer is settled with it.
    pub fn close_undecided(&self, key: &IdempotencyKey) -> Result<()> {
        let id = key.as_str().as_bytes();
        self.write(|tx| {
            let mut m: InboxRecord = tx.need(Table::Inbox, id, "message")?;
            if m.state != InboxState::Undecided {
                return Err(Error::Illegal("message not undecided"));
            }
            tx.close(&mut m, Ended::Lost)?;
            tx.put(Table::Inbox, id, &m)?;
            match m.report.and_then(|r| r.answer_id) {
                Some(answer) => tx.report_taken(&answer),
                None => Ok(()),
            }
        })
    }
}

/// Failed, and the DAO does not know.
fn is_untold(o: &OutboxRecord) -> bool {
    !o.confirmed && !o.told && o.is_settled() && o.parts.iter().any(|p| p.mark == PartMark::Failed)
}

fn is_report_of(m: &InboxRecord, answer: &str) -> bool {
    m.report.as_ref().is_some_and(|r| r.answer_id.as_deref() == Some(answer))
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
