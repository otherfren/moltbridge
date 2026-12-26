use std::collections::BTreeMap;

use super::{Contact, Event, File, Redemption, Report};
use crate::store::Private;

pub const EVENTS_MAX: usize = 32;
pub const PAGE_MAX: usize = 100;
pub const AHEAD_MS: u64 = 600_000;
pub const REPLY_WAIT_MAX: u64 = 30 * 86_400;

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
    Waiting, Begun, Uncertain, Done, Cancelled, Expired, CustomerLeft,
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
}

/// One bridge's authenticated connection to the DAO.
#[allow(async_fn_in_trait)]
pub trait Dao {
    async fn bots(&self) -> Result<Bots, Error>;
    async fn customers(&self, bot: &str, after: &str) -> Result<Vec<CustomerRow>, Error>;
    async fn contact(&self, contact: ByMachine<Contact>) -> Result<ContactResult, Error>;
    async fn redeem(&self, redemption: ByMachine<Redemption>) -> Result<AdmissionState, Error>;
    async fn events(&self, events: Vec<ByMachine<Event>>) -> Result<Vec<EventResult>, Error>;
    async fn actions(&self, bot: &str, after: Option<&str>) -> Result<Vec<ActionRow>, Error>;
    async fn action(&self, id: &str) -> Result<ActionView, Error>;
    async fn report(&self, report: ByMachine<Report>) -> Result<ReportTold, Error>;
}
