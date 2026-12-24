//! What only the operator's commands need.

use serde::{Deserialize, Serialize};

use super::db::{Store, Tx};
use super::records::{Bot, Ended, InboxRecord, InboxState, Outcome, OutboxRecord, PartMark};
use super::seal::{Private, Table, TelegramId};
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
    /// about them is not finished.
    pub fn drop_unsent(&self, user_id: TelegramId) -> Result<()> {
        self.write(|tx| {
            tx.customer(user_id)?.ok_or(Error::Unknown("customer"))?;
            let messages: Vec<InboxRecord> = tx.all(Table::Inbox)?;
            let messages = messages.into_iter().filter(|m| m.chat_id == user_id && m.state != InboxState::Closed);
            let answers: Vec<OutboxRecord> = tx.all(Table::Outbox)?;
            let answers = answers.into_iter().filter(|o| o.chat_id == user_id && (!o.is_settled() || o.to_confirm()));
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
                if o.to_confirm() {
                    return Err(Error::Illegal("customer with an answer the DAO does not know to be sent yet"));
                }
                if o.parts.iter().any(|p| matches!(p.mark, PartMark::Uncertain | PartMark::Sending)) {
                    return Err(Error::Illegal("customer with an uncertain answer"));
                }
                o.parts.iter_mut().filter(|p| p.mark == PartMark::Pending).for_each(|p| p.mark = PartMark::Failed);
                tx.report(&mut o, Outcome::Failed)?;
                tx.put_answer(o)?;
            }
            Ok(())
        })
    }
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
