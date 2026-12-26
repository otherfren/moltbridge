use serde::{Deserialize, Serialize};

use super::seal::{IdempotencyKey, Private, TelegramId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bot {
    pub id: i64,
    pub token: Private,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoorKey {
    pub generation: u32,
    /// Stable part of `mrk_<id>_<secret>`; the same across renewals.
    pub id: String,
    pub secret: Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomerState {
    Active,
    Blocked,
    Left,
}

/// What Telegram last said about the customer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub first_name: Private,
    pub last_name: Option<Private>,
    pub username: Option<Private>,
}

impl Profile {
    /// The full name cut to what a contact may carry, and the username if it can be one.
    pub fn named(&self) -> (Private, Option<Private>) {
        let mut name = self.first_name.expose().to_owned();
        if let Some(last) = self.last_name.as_ref().map(Private::expose).filter(|s| !s.is_empty()) {
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(last);
        }
        let mut end = name.len().min(1024);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
        let username = self.username.clone().filter(|u| {
            let u = u.expose();
            (1..=64).contains(&u.len()) && !u.starts_with('@')
        });
        (Private::new(name), username)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Customer {
    pub user_id: TelegramId,
    pub profile: Profile,
    pub state: CustomerState,
}

/// One Telegram message or edit, as intake hands it over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMessage {
    /// Tells apart two edits within one second, which carry the same `edit_date`.
    pub update_id: i64,
    /// Private chat, so this is also the sender's user id.
    pub chat_id: TelegramId,
    pub message_id: i64,
    /// Telegram's send time, Unix seconds.
    pub date: i64,
    pub edit_date: Option<i64>,
    /// Message id this one replies to.
    pub reply_to: Option<i64>,
    /// Text or caption.
    pub text: Option<Private>,
    /// Kind of content that is not passed on, such as `photo`.
    pub omitted: Option<String>,
}

/// What became of the messages of a batch. Known messages and edits without a new
/// text count as neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchResult {
    pub added: usize,
    /// From senders who are not active customers. Nothing of them is stored.
    pub refused: usize,
}

/// One step of intake. What does not fit the stored customer changes nothing: a batch
/// must never fail on its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntakeOp {
    /// Refreshes the profile of an active customer.
    Profile { user_id: TelegramId, profile: Profile },
    /// The customer blocked the bot.
    Left(TelegramId),
    /// The customer can be reached again. Does not lift an operator's block.
    Returned(TelegramId),
    /// `at` is compared with the expiry, Unix seconds.
    Redeem { user_id: TelegramId, code: Private, at: i64, profile: Profile },
    Message(NewMessage),
}

/// One update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeStep {
    pub update_id: i64,
    /// When it happened, Unix seconds. Ids restart, so an id alone can return.
    pub at: i64,
    pub ops: Vec<IntakeOp>,
}

/// How far Telegram was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// For the next `getUpdates`.
    pub offset: i64,
    /// Local time of the last received update, Unix seconds.
    pub received_at: i64,
}

/// What one customer may have waiting before the door took it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitingCap {
    pub messages: usize,
    /// Of text.
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntakeResult {
    pub added: usize,
    /// From senders who are not active customers. Nothing of them is stored.
    pub refused: usize,
    pub admitted: Vec<TelegramId>,
    /// Messages over the cap in this batch.
    pub dropped: Vec<Dropped>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    pub user_id: TelegramId,
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redeemed {
    Admitted,
    /// Already an active customer; the code stays valid.
    AlreadyActive,
    /// A blocked customer; the code stays valid.
    Blocked,
    /// Unknown, used or expired.
    Invalid,
}

/// Stored under the HMAC of its code, which is kept nowhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Invite {
    pub expires_at: i64,
}

/// The last known text of one Telegram message, as a keyed fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Version {
    pub chat_id: TelegramId,
    pub message_id: i64,
    pub fingerprint: [u8; 32],
    /// When it was stored, Unix seconds.
    pub at: i64,
}

/// One update of the replay window, whatever became of it. Says nothing about whose it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Seen {
    pub update_id: i64,
    pub at: i64,
}

/// A customer with the totals that intake must not have to add up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CustomerRecord {
    pub customer: Customer,
    /// Messages and text bytes the door has not taken yet.
    pub waiting: usize,
    pub waiting_bytes: usize,
    /// Messages dropped over the cap.
    pub dropped: u64,
    /// Counts what shows that the customer can be reached.
    pub signs: u64,
}

impl CustomerRecord {
    pub fn new(customer: Customer) -> Self {
        Self { customer, waiting: 0, waiting_bytes: 0, dropped: 0, signs: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxState {
    New,
    /// Sent, or about to be; the door has not said what became of it.
    Submitting,
    /// Maybe taken, and the key it was sent with is dead. Repeating it with another could
    /// make a second request, so an operator decides.
    Undecided,
    Open,
    Closed,
}

/// Why a message got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    /// The members decided not to answer.
    Discarded,
    Withdrawn,
    /// Answered, but the text was deleted before it was read.
    Expired,
    /// Answered with nothing a customer could read.
    NoText,
    /// The door does not know it, not even after a repeat.
    Lost,
    TooLarge,
    BadRequest,
    Conflict,
}

/// The request body, repeated byte for byte with the key it was first sent with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredBody {
    pub json: Private,
    pub key_generation: u32,
    /// False only while every try so far was refused for certain.
    pub maybe_taken: bool,
}

/// No Telegram user has it. The chat of a [`Report`].
pub const NOBODY: TelegramId = TelegramId(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Uncertain,
    Failed,
    /// The door deleted it before the bridge read it.
    Expired,
}

/// Tells the DAO that an answer may not have reached its customer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub outcome: Outcome,
    pub request_id: String,
    /// Answer or DAO message id. The door does not name an expired one.
    pub answer_id: Option<String>,
    /// False for a DAO message.
    pub is_answer: bool,
}

/// A customer's message, or a report of the bridge's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxRecord {
    /// Arrival order across all customers.
    pub seq: u64,
    pub key: IdempotencyKey,
    pub chat_id: TelegramId,
    pub message_id: i64,
    /// Telegram's send time, Unix seconds.
    pub date: i64,
    pub edit_date: Option<i64>,
    /// Message id this one replies to.
    pub reply_to: Option<i64>,
    /// Text or caption.
    pub text: Option<Private>,
    /// Kind of content that is not passed on, such as `photo`.
    pub omitted: Option<String>,
    pub body: Option<StoredBody>,
    /// Stays once known.
    pub request_id: Option<String>,
    /// When the door took it, Unix seconds.
    pub received_at: Option<i64>,
    /// The door did not know the request, and has not shown since that it does.
    pub missing: bool,
    /// The door said so, and no answer is stored yet.
    pub answered: bool,
    pub state: InboxState,
    /// To be closed for this reason once it is known whether the door took it.
    pub closing: Option<Ended>,
    pub ended: Option<Ended>,
    /// Unix seconds.
    pub closed_at: Option<i64>,
    pub report: Option<Report>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRecord {
    pub request_id: String,
    pub key: IdempotencyKey,
    pub chat_id: TelegramId,
    pub message_id: i64,
    /// Ids of the stored answers and DAO messages, oldest first.
    pub answers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAnswer {
    /// Answer or DAO message id.
    pub id: String,
    pub request_id: String,
    /// True for an answer, false for a DAO message about a request still open.
    pub closes_request: bool,
    pub parts: Vec<Private>,
}

/// Read, but its request is not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shelved {
    pub answer: NewAnswer,
    /// In the order of reading.
    pub seq: u64,
    /// Unix seconds.
    pub read_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartMark {
    Pending,
    Sending,
    /// `None` when an operator resolved an uncertain part.
    Sent { message_id: Option<i64> },
    Uncertain,
    Failed,
    /// Never sent, because the answer no longer holds.
    Dropped,
}

impl PartMark {
    pub fn is_settled(self) -> bool {
        matches!(self, PartMark::Sent { .. } | PartMark::Failed | PartMark::Dropped)
    }

    pub fn may_become(self, next: PartMark) -> bool {
        use PartMark::*;
        matches!(
            (self, next),
            (Pending, Sending | Failed | Dropped)
                // the same answer holds again
                | (Dropped, Pending)
                // back to pending only when it is certain that nothing was sent
                | (Sending, Pending | Sent { .. } | Uncertain | Failed)
                | (Uncertain, Sent { .. } | Failed)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub text: Option<Private>,
    pub mark: PartMark,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxRecord {
    pub seq: u64,
    pub id: String,
    pub request_id: String,
    pub chat_id: TelegramId,
    /// False for a DAO message.
    pub is_answer: bool,
    pub parts: Vec<Part>,
    /// False once the door showed that it was withdrawn or replaced.
    pub holds: bool,
    /// The customer's `signs` when the last part began.
    pub signs: u64,
    /// The door took it off the queue, or no longer has it.
    pub confirmed: bool,
    pub reported: bool,
    /// The door took its report.
    pub told: bool,
}

impl OutboxRecord {
    pub fn is_settled(&self) -> bool {
        self.parts.iter().all(|p| p.mark.is_settled())
    }

    /// Sent whole, or failed and reported.
    pub fn to_confirm(&self) -> bool {
        let failed = || self.is_settled() && self.parts.iter().any(|p| p.mark == PartMark::Failed);
        !self.confirmed && (self.parts.iter().all(|p| matches!(p.mark, PartMark::Sent { .. })) || (self.told && failed()))
    }

    /// Failed, and the DAO does not know.
    pub fn is_untold(&self) -> bool {
        !self.confirmed && !self.told && self.is_settled() && self.parts.iter().any(|p| p.mark == PartMark::Failed)
    }

    /// Nothing is left to do, so the record may go.
    pub fn is_done(&self) -> bool {
        self.is_settled() && !self.to_confirm() && !self.is_untold()
    }

    /// Something of it went out and something has yet to.
    pub fn is_begun(&self) -> bool {
        !self.is_settled() && self.parts.iter().any(|p| !matches!(p.mark, PartMark::Pending | PartMark::Dropped))
    }

    /// The next part to send. `None` while an earlier one is not settled.
    pub fn next_part(&self) -> Option<usize> {
        let next = self.parts.iter().position(|p| !p.mark.is_settled())?;
        (self.parts[next].mark == PartMark::Pending).then_some(next)
    }

    pub fn uncertain_part(&self) -> Option<usize> {
        self.parts.iter().position(|p| p.mark == PartMark::Uncertain)
    }

    pub fn has_pending(&self) -> bool {
        self.parts.iter().any(|p| p.mark == PartMark::Pending)
    }
}

/// Why an entry of the door's queue reaches no customer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unclaimed {
    /// It has no text a customer could read.
    NoText,
    /// A DAO message that names no request.
    NoRequest,
    /// Its request did not become known while the shelf kept it.
    UnknownRequest,
}

/// Stays while the queue lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub why: Unclaimed,
    /// The request it names, if the queue did not.
    pub about: Option<String>,
}
