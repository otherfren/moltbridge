use std::collections::BTreeMap;

use super::{Contact, Event, File, Redemption, Report};
use crate::store::Private;

pub const EVENTS_MAX: usize = 32;
pub const PAGE_MAX: usize = 100;
pub const AHEAD_MS: u64 = 600_000;
pub const REPLY_WAIT_MAX: u64 = 30 * 86_400;
/// The longest wait in seconds that is taken from the door; then it is asked again.
pub const WAIT_MAX: u64 = 3600;
/// The most bytes of a reply's file the bridge takes: it holds one whole file in memory.
pub const FILE_OUT_MAX: u64 = 20_000_000;
/// The most bytes of a customer's file the bridge brings, whatever the DAO would take.
pub const FILE_IN_MAX: u64 = 5_000_000;

impl File {
    /// Whether `bytes` are this file: its size and its digest.
    pub fn holds(&self, bytes: &[u8]) -> bool {
        use sha2::Digest;
        bytes.len() as u64 == self.size && crate::store::hex(&sha2::Sha256::digest(bytes)) == self.sha256
    }
}

pub struct ByMachine<T> {
    pub said: T,
    pub pk: String,
    pub sig: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("DAO refused the call - {0}")]
    Refused(BridgeRefusal),
    #[error("DAO call not sent")]
    NotSent,
    #[error("DAO call may have arrived")]
    MaybeSent,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BridgeRefusal {
    #[error("invalid_key")]
    InvalidKey,
    #[error("forbidden")]
    Forbidden,
    #[error("rate_limited")]
    RateLimited,
    #[error("too_large")]
    TooLarge,
    #[error("bad_request")]
    BadRequest,
    /// A word this version does not know, taken by its status.
    #[error("other")]
    Other { status: u16 },
    #[error("no_bridge")]
    NoBridge,
    #[error("not_synced")]
    NotSynced,
    #[error("busy")]
    Busy,
    #[error("not_your_bot")]
    NotYourBot,
    #[error("machine")]
    Machine,
    #[error("malformed")]
    Malformed { why: Private },
    #[error("not_found")]
    NotFound,
    #[error("conflict")]
    Conflict,
    #[error("wrong_gen")]
    WrongGen { gen: u32 },
    #[error("op_reused")]
    OpReused,
    #[error("ahead")]
    Ahead,
    #[error("unknown_customer")]
    UnknownCustomer,
    #[error("not_begun")]
    NotBegun,
    #[error("part_before")]
    PartBefore { part: u32 },
    #[error("stopped")]
    Stopped { stop: Stop },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionState {
    Pending, Admitted { generation: u32 }, Used, Ended, Expired, WrongCode, Blocked, Declined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventResult {
    Stored,
    Duplicate,
    Conflict,
    Limit { retry_after: u64 },
    TooLarge,
    Held { until: u64 },
    Paused,
    UnknownCustomer,
    StaleGeneration,
    FileMissing,
    AfterEarlier,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactResult {
    Stored,
    Outdated { at_ms: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportResult {
    Stored, Duplicate, Contradicts,
    /// A word this version does not know: not stored, asked again.
    Unknown,
}

/// What became of a report, and why nothing more of its reply may be sent now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportTold {
    pub result: ReportResult,
    pub stop: Option<Stop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BotState {
    On, Paused, Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CustomerState {
    Active, Blocked, Ended, Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryState {
    Waiting, Begun, Uncertain, Done, Cancelled, Expired, CustomerLeft, Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartResult {
    Accepted { reference: String },
    Refused { reason: Private },
    Uncertain { reason: Private },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Waits, Displaced, Held { until: u64 }, Paused, GenerationOver, Earlier, Uncertain, Contradicts, Ended, Unknown,
    /// Fewer than `need` seats hold what comes before the next part.
    Seats { have: u32, need: u32 },
}

/// The `begun` that counts for a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BegunBy {
    pub machine: String,
    pub at: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct InviteRow {
    pub invite: String,
    pub code: Private,
    pub until: u64,
}

pub struct Bots {
    /// The DAO's id, in everything a machine key signs.
    pub rid: String,
    /// Calls a minute for the key; a look at one action and a report count under `checks_per_min`.
    pub polls_per_min: u32,
    pub checks_per_min: u32,
    pub bots: Vec<BotRow>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct BotRow {
    pub bot: String,
    pub provider: String,
    pub account: String,
    pub pk: String,
    pub state: BotState,
    pub secret: Option<Private>,
    pub invites: Vec<InviteRow>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct CustomerRow {
    pub customer: String,
    pub context_id: Option<String>,
    /// The chat id, once a contact told it.
    pub context: Option<Private>,
    #[serde(alias = "gen")]
    pub generation: u32,
    pub state: CustomerState,
    pub held_until: Option<u64>,
}

pub struct ActionRow {
    pub action: String,
    pub customer: String,
    pub state: DeliveryState,
    pub stop: Option<Stop>,
    /// Messenger ids of the messages this reply closes; empty when the seat no longer has them.
    pub answers: Vec<String>,
    /// The bot's machine key of now, `None` if the bot has none.
    pub machine: Option<String>,
}

/// `next` is the `after` of the page that follows; `None` on the last.
pub struct Page<T> {
    pub rows: Vec<T>,
    pub next: Option<String>,
}

impl<T> std::ops::Deref for Page<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.rows
    }
}

pub struct ActionView {
    pub action: String,
    pub bot: String,
    pub customer: String,
    pub gen: u32,
    pub state: DeliveryState,
    pub until: Option<u64>,
    pub stop: Option<Stop>,
    pub next: Option<u32>,
    pub parts: Option<Vec<String>>,
    pub results: BTreeMap<u32, PartResult>,
    pub contradicted: bool,
    pub text: Option<Private>,
    pub files: Vec<File>,
    pub answers: Vec<String>,
    pub begun: Option<BegunBy>,
    /// The bot's machine key of now, if the node tells it; within, `None` if the bot has none.
    pub machine: Option<Option<String>>,
}

/// One bridge's authenticated connection to the DAO.
#[allow(async_fn_in_trait)]
pub trait Dao {
    async fn bots(&self) -> Result<Bots, Error>;
    async fn customers(&self, bot: &str, after: &str) -> Result<Page<CustomerRow>, Error>;
    async fn contact(&self, contact: ByMachine<Contact>) -> Result<ContactResult, Error>;
    async fn redeem(&self, redemption: ByMachine<Redemption>) -> Result<AdmissionState, Error>;
    async fn events(&self, events: Vec<ByMachine<Event>>) -> Result<Vec<EventResult>, Error>;
    async fn actions(&self, bot: &str, after: Option<&str>) -> Result<Page<ActionRow>, Error>;
    async fn action(&self, id: &str) -> Result<ActionView, Error>;
    async fn report(&self, report: ByMachine<Report>) -> Result<ReportTold, Error>;
    /// The bytes of a released reply's file, unchecked, at most `max`: `TooLarge` beyond. Given while the reply has no stop.
    async fn file(&self, action: &str, sha256: &str, max: u64) -> Result<Vec<u8>, Error>;
    /// Brings a customer's file before its event; the DAO keeps it an hour.
    async fn upload(&self, bytes: Vec<u8>) -> Result<(), Error>;
    /// The most bytes of a file the DAO takes for this key; 0 if it takes none.
    async fn files_max(&self) -> Result<u64, Error>;

    /// How long the DAO asked to be left alone, by its last refusal that named a wait.
    fn rest(&self) -> Option<std::time::Duration> {
        None
    }
}
