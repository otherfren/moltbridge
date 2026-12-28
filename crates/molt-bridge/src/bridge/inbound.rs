//! What a messenger's connector hands to the store. The connector builds the ids; the store does not read them.

use serde::{Deserialize, Serialize};

use crate::store::Private;

/// One thing that happened, in order. Skipped when `id` and `at` were seen before.
pub struct Inbound {
    /// The messenger's id of it.
    pub id: String,
    /// The private chat it happened in, as the messenger names it.
    pub context: Private,
    /// The messenger's time, Unix seconds; 0 when it gave none.
    pub at: u64,
    /// The time a changed contact is told with.
    pub contact_ms: u64,
    pub ops: Vec<InboundOp>,
}

pub enum InboundOp {
    /// Where answers go from now on.
    Place(Place),
    Contact { name: Private, username: Option<Private> },
    Left,
    Returned,
    /// The last of its step. The name is the redeemer's.
    Redeem { code: Private, name: Private, username: Option<Private> },
    Message(Incoming),
}

/// The chat as a messenger needs it to be written to, where the context alone does not say it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub conversation: Private,
    /// The address its messenger is reached at.
    pub service: Private,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Incoming {
    /// The messenger's id of the message or of this edit of it.
    pub event: String,
    /// The first version, for an edit.
    pub edits: Option<String>,
    pub reply_to: Option<ReplyTo>,
    pub at: u64,
    pub text: Option<Private>,
    /// One of the DAO's words.
    pub omitted: Option<String>,
    /// The file `omitted` names, if the messenger gives it.
    #[serde(default)]
    pub file: Option<Carried>,
}

/// A file the messenger holds for a message: where to get it and what it said of it. No bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Carried {
    /// The messenger's references of it, each with its size if it said one; the best last.
    pub sources: Vec<(Private, Option<u64>)>,
    pub name: Private,
    pub mime: Private,
}

impl Carried {
    /// Whether an event can name it.
    pub fn valid(&self) -> bool {
        self.valid_for("")
    }

    pub(crate) fn valid_for(&self, provider: &str) -> bool {
        let max = if provider == "teams" { 8192 } else { 512 };
        let fits = |s: &Private| (1..=256).contains(&s.expose().len());
        (1..=8).contains(&self.sources.len()) && fits(&self.name) && fits(&self.mime)
            && self.sources.iter().all(|(reference, _)| (1..=max).contains(&reference.expose().len()))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ReplyTo {
    /// A message of the customer, by its `event`.
    Theirs(String),
    /// A message of the bot, by the messenger's reference.
    Ours(String),
}

/// How far the messenger was read; one commit with the steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mark {
    Telegram { offset: i64, received_at: i64 },
    /// It calls by itself, so there is nothing to go on from.
    Teams,
}
