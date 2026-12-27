//! The DAO's bridge calls over HTTP, version `molt-bridge-v1`.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::*;
use crate::json::object_bytes;
use crate::net::{Client, Limits, Outcome, Reply, Request};
use crate::store::Private;
use BridgeRefusal as No;

pub const PROTOCOL: &str = "molt-bridge-v1";

/// A page of 100 rows with contacts, or a reply with 1,024 results, stays far below.
const LIMITS: Limits = Limits { connect: Duration::from_secs(5), total: Duration::from_secs(20), reply: 4 << 20 };
const EVENTS_BYTES: usize = 4 << 20;
const OTHER_BYTES: usize = 256 << 10;
/// A file of 20 MB at a megabit a second.
const FILE: Limits = Limits { connect: Duration::from_secs(5), total: Duration::from_secs(180), reply: 0 };

/// Never shows the key, nor anything the door wrote.
pub struct Api {
    http: Client,
    key: Mutex<Private>,
    rest: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Api({:?})", self.http)
    }
}

#[derive(Deserialize)]
struct Refusal {
    error: String,
    message: Option<Private>,
    retry_after_seconds: Option<u64>,
    gen: Option<u32>,
    part: Option<u32>,
    stop: Option<StopTold>,
}

#[derive(Deserialize)]
struct StopTold {
    why: String,
    until: Option<u64>,
    have: Option<u32>,
    need: Option<u32>,
}

/// `null` is no stop; a missing field is no answer.
#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeStop {
    Some(StopTold),
    None(()),
}

#[derive(Serialize)]
struct Said<'a, T> {
    pk: &'a str,
    said: &'a T,
    sig: &'a str,
}

#[derive(Serialize)]
struct Events<'a> {
    events: Vec<Said<'a, Event>>,
}

#[derive(Deserialize)]
struct BotsTold {
    republic: String,
    polls_per_min: u32,
    checks_per_min: u32,
    bots: Vec<BotTold>,
}

#[derive(Deserialize)]
struct BotTold {
    bot: String,
    provider: String,
    account: String,
    pk: String,
    state: String,
    secret: Option<Private>,
    invites: Vec<InviteRow>,
}

#[derive(Deserialize)]
struct CustomersTold {
    customers: Vec<CustomerTold>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct CustomerTold {
    customer: String,
    context_id: Option<String>,
    context: Option<Private>,
    generation: u32,
    state: String,
    held_until: Option<u64>,
}

#[derive(Deserialize)]
struct ContactTold {
    result: String,
    at_ms: Option<u64>,
}

#[derive(Deserialize)]
struct AdmissionTold {
    state: String,
    generation: Option<u32>,
}

#[derive(Deserialize)]
struct ResultsTold {
    results: Vec<EventTold>,
}

#[derive(Deserialize)]
struct EventTold {
    result: String,
    retry_after: Option<u64>,
    until: Option<u64>,
}

#[derive(Deserialize)]
struct ActionsTold {
    actions: Vec<RowTold>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct RowTold {
    action: String,
    customer: String,
    state: String,
    stop: MaybeStop,
    answers: Vec<String>,
    #[serde(deserialize_with = "told")]
    machine: Option<Option<String>>,
}

#[derive(Deserialize)]
struct ViewTold {
    action: String,
    bot: String,
    customer: String,
    gen: u32,
    state: String,
    until: Option<u64>,
    stop: MaybeStop,
    next: Option<u32>,
    parts: Option<Vec<String>>,
    results: BTreeMap<u32, PartTold>,
    contradicted: bool,
    text: Option<Private>,
    files: Vec<FileTold>,
    answers: Vec<String>,
    begun: MaybeBegun,
    #[serde(deserialize_with = "told")]
    machine: Option<Option<String>>,
}

/// As `File`, but a field a later node adds is no fault.
#[derive(Deserialize)]
struct FileTold {
    name: Private,
    mime: Private,
    size: u64,
    sha256: String,
}

/// A field that is there, `null` included.
fn told<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct BegunTold {
    machine: String,
    at: u64,
}

/// `null` is none that counts; a missing field is no answer.
#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeBegun {
    Some(BegunTold),
    None(()),
}

#[derive(Deserialize)]
struct PartTold {
    result: String,
    reference: Option<String>,
    reason: Option<Private>,
}

#[derive(Deserialize)]
struct ReportAnswer {
    result: String,
    stop: MaybeStop,
}

#[derive(Deserialize)]
struct Capabilities {
    #[serde(default)]
    bridge_protocols: Vec<String>,
    files: Option<FilesTold>,
}

#[derive(Deserialize)]
struct FilesTold {
    accepted: bool,
    max_bytes: u64,
}

#[derive(Deserialize)]
struct UploadTold {
    sha256: String,
    size: u64,
}

fn stop(told: MaybeStop) -> Option<Stop> {
    let MaybeStop::Some(s) = told else { return None };
    if let ("seats", Some(have), Some(need)) = (s.why.as_str(), s.have, s.need) {
        return Some(Stop::Seats { have, need });
    }
    Some(match (s.why.as_str(), s.until) {
        ("waits", _) => Stop::Waits,
        ("displaced", _) => Stop::Displaced,
        ("held", Some(until)) => Stop::Held { until },
        ("paused", _) => Stop::Paused,
        ("generation_over", _) => Stop::GenerationOver,
        ("earlier", _) => Stop::Earlier,
        ("uncertain", _) => Stop::Uncertain,
        ("contradicts", _) => Stop::Contradicts,
        ("ended", _) => Stop::Ended,
        _ => Stop::Unknown,
    })
}

fn delivery(word: &str) -> DeliveryState {
    match word {
        "waiting" => DeliveryState::Waiting,
        "begun" => DeliveryState::Begun,
        "uncertain" => DeliveryState::Uncertain,
        "done" => DeliveryState::Done,
        "cancelled" => DeliveryState::Cancelled,
        "expired" => DeliveryState::Expired,
        "customer_left" => DeliveryState::CustomerLeft,
        _ => DeliveryState::Unknown,
    }
}

pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl Api {
    pub fn new(http: Client, key: Private) -> Api {
        Api { http, key: Mutex::new(key), rest: Mutex::new(None) }
    }

    /// Takes effect with the next call. The caller checks that the DAO names this machine under it.
    pub fn set_key(&self, key: Private) {
        *self.key.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = key;
    }

    fn key(&self) -> Private {
        self.key.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Whether this node speaks the bridge's protocol; without it no other call is made.
    pub async fn speaks(&self) -> Result<bool, Error> {
        let c: Capabilities = self.get("/v1/capabilities".into()).await?;
        Ok(c.bridge_protocols.iter().any(|p| p == PROTOCOL))
    }

    async fn get<T: for<'a> Deserialize<'a>>(&self, path: String) -> Result<T, Error> {
        self.call(Request::get(path)).await
    }

    async fn post<T: for<'a> Deserialize<'a>>(&self, path: &str, body: &impl Serialize, max: usize) -> Result<T, Error> {
        let json = serde_json::to_vec(body).map_err(|_| Error::NotSent)?;
        if json.len() > max {
            return Err(Error::Refused(No::TooLarge));
        }
        self.call(Request::post(path, json)).await
    }

    async fn call<T: for<'a> Deserialize<'a>>(&self, request: Request) -> Result<T, Error> {
        match self.http.exchange(&request.bearer(self.key().expose()), LIMITS).await {
            Outcome::NotSent(_) => Err(Error::NotSent),
            Outcome::MaybeSent(_) => Err(Error::MaybeSent),
            Outcome::Reply(reply) if reply.status >= 400 => Err(self.refused(&reply)),
            Outcome::Reply(reply) if reply.status == 200 => object_bytes(&reply.body).ok_or(Error::MaybeSent),
            Outcome::Reply(_) => Err(Error::MaybeSent),
        }
    }

    fn refused(&self, reply: &Reply) -> Error {
        let r = object_bytes::<Refusal>(&reply.body);
        let told = r.as_ref().and_then(|r| r.retry_after_seconds).map(Duration::from_secs);
        // what stands before the DAO speaks, not the DAO: nothing else is to be asked right behind it
        let fault = (r.is_none() && reply.status >= 500).then_some(Duration::from_secs(1));
        if let Some(wait) = told.or(reply.retry_after).or(fault) {
            *self.rest.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now() + wait.min(Duration::from_secs(WAIT_MAX)));
        }
        let Some(r) = r else { return Error::MaybeSent };
        Error::Refused(match (reply.status, r.error.as_str()) {
            (401, "invalid_key") => No::InvalidKey,
            (403, "forbidden") => No::Forbidden,
            (429, "rate_limited") => No::RateLimited,
            (413, "too_large") => No::TooLarge,
            (400, "bad_request") => No::BadRequest,
            (403, "no_bridge") => No::NoBridge,
            (503, "not_synced") => No::NotSynced,
            (503, "busy") => No::Busy,
            (403, "not_your_bot") => No::NotYourBot,
            (403, "machine") => No::Machine,
            (400, "malformed") => No::Malformed { why: r.message.unwrap_or_else(|| Private::new("")) },
            (404, "not_found") => No::NotFound,
            (409, "conflict") => No::Conflict,
            (409, "ahead") => No::Ahead,
            (409, "op_reused") => No::OpReused,
            (404, "unknown_customer") => No::UnknownCustomer,
            (409, "not_begun") => No::NotBegun,
            (409, "wrong_gen") => match r.gen {
                Some(gen) if gen > 0 => No::WrongGen { gen },
                _ => No::Other { status: 409 },
            },
            (409, "part_before") => match r.part {
                Some(part) => No::PartBefore { part },
                None => No::Other { status: 409 },
            },
            (409, "stopped") => No::Stopped { stop: stop(r.stop.map_or(MaybeStop::None(()), MaybeStop::Some)).unwrap_or(Stop::Unknown) },
            (status, _) => No::Other { status },
        })
    }
}

fn said<'a, T>(m: &'a ByMachine<T>) -> Said<'a, T> {
    Said { pk: &m.pk, said: &m.said, sig: &m.sig }
}

impl Dao for Api {
    fn rest(&self) -> Option<Duration> {
        let until = (*self.rest.lock().unwrap_or_else(PoisonError::into_inner))?;
        Some(until.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero())
    }

    async fn bots(&self) -> Result<Bots, Error> {
        let b: BotsTold = self.get("/v1/bridge/bots".into()).await?;
        let bots = b.bots.into_iter().map(|b| BotRow {
            bot: b.bot, provider: b.provider, account: b.account, pk: b.pk, secret: b.secret, invites: b.invites,
            state: match b.state.as_str() {
                "on" => BotState::On,
                "ended" => BotState::Ended,
                // a word not known lets nothing out
                _ => BotState::Paused,
            },
        }).collect();
        Ok(Bots { rid: b.republic, polls_per_min: b.polls_per_min, checks_per_min: b.checks_per_min, bots })
    }

    async fn customers(&self, bot: &str, after: &str) -> Result<Page<CustomerRow>, Error> {
        if !is_hex(bot, 16) { return Err(Error::Refused(No::NotYourBot)); }
        if !after.is_empty() && !is_hex(after, 16) {
            return Err(Error::Refused(No::Malformed { why: Private::new("") }));
        }
        let after = if after.is_empty() { String::new() } else { format!("&after={after}") };
        let c: CustomersTold = self.get(format!("/v1/bridge/customers?bot={bot}{after}")).await?;
        let rows = c.customers.into_iter().map(|c| CustomerRow {
            customer: c.customer, context_id: c.context_id, context: c.context, generation: c.generation,
            held_until: c.held_until,
            state: match c.state.as_str() {
                "active" => CustomerState::Active,
                "blocked" => CustomerState::Blocked,
                "ended" => CustomerState::Ended,
                _ => CustomerState::Unknown,
            },
        }).collect();
        Ok(Page { rows, next: c.next })
    }

    async fn contact(&self, contact: ByMachine<Contact>) -> Result<ContactResult, Error> {
        let c: ContactTold = self.post("/v1/bridge/contacts", &said(&contact), OTHER_BYTES).await?;
        match (c.result.as_str(), c.at_ms) {
            ("stored", _) => Ok(ContactResult::Stored),
            ("outdated", Some(at_ms)) => Ok(ContactResult::Outdated { at_ms }),
            _ => Err(Error::MaybeSent),
        }
    }

    async fn redeem(&self, redemption: ByMachine<Redemption>) -> Result<AdmissionState, Error> {
        let a: AdmissionTold = self.post("/v1/bridge/redemptions", &said(&redemption), OTHER_BYTES).await?;
        Ok(match (a.state.as_str(), a.generation) {
            ("admitted", Some(generation)) if generation > 0 => AdmissionState::Admitted { generation },
            ("used", _) => AdmissionState::Used,
            ("ended", _) => AdmissionState::Ended,
            ("expired", _) => AdmissionState::Expired,
            ("wrong_code", _) => AdmissionState::WrongCode,
            ("blocked", _) => AdmissionState::Blocked,
            ("declined", _) => AdmissionState::Declined,
            // also a word not known: ask again
            _ => AdmissionState::Pending,
        })
    }

    async fn events(&self, events: Vec<ByMachine<Event>>) -> Result<Vec<EventResult>, Error> {
        if events.is_empty() { return Ok(Vec::new()); }
        if events.len() > EVENTS_MAX { return Err(Error::Refused(No::TooLarge)); }
        let body = Events { events: events.iter().map(said).collect() };
        let r: ResultsTold = self.post("/v1/bridge/events", &body, EVENTS_BYTES).await?;
        if r.results.len() != events.len() { return Err(Error::MaybeSent); }
        Ok(r.results.into_iter().map(|r| match (r.result.as_str(), r.retry_after, r.until) {
            ("stored", ..) => EventResult::Stored,
            ("duplicate", ..) => EventResult::Duplicate,
            ("conflict", ..) => EventResult::Conflict,
            ("limit", Some(retry_after), _) => EventResult::Limit { retry_after },
            ("too_large", ..) => EventResult::TooLarge,
            ("held", _, Some(until)) => EventResult::Held { until },
            ("paused", ..) => EventResult::Paused,
            ("unknown_customer", ..) => EventResult::UnknownCustomer,
            ("stale_generation", ..) => EventResult::StaleGeneration,
            ("file_missing", ..) => EventResult::FileMissing,
            ("after_earlier", ..) => EventResult::AfterEarlier,
            _ => EventResult::Unknown,
        }).collect())
    }

    async fn actions(&self, bot: &str, after: Option<&str>) -> Result<Page<ActionRow>, Error> {
        if !is_hex(bot, 16) { return Err(Error::Refused(No::NotYourBot)); }
        // one that is gone, or no id at all, starts anew at the door
        let after = after.filter(|a| is_hex(a, 64)).map(|a| format!("&after={a}")).unwrap_or_default();
        let a: ActionsTold = self.get(format!("/v1/bridge/actions?bot={bot}{after}")).await?;
        if a.actions.iter().any(|r| r.machine.iter().flatten().any(|pk| !is_hex(pk, 64))) { return Err(Error::MaybeSent); }
        let rows = a.actions.into_iter().map(|r| ActionRow {
            action: r.action, customer: r.customer, state: delivery(&r.state), stop: stop(r.stop), answers: r.answers,
            machine: r.machine.flatten(),
        }).collect();
        Ok(Page { rows, next: a.next })
    }

    async fn action(&self, id: &str) -> Result<ActionView, Error> {
        if !is_hex(id, 64) { return Err(Error::Refused(No::NotFound)); }
        let v: ViewTold = self.get(format!("/v1/bridge/actions/{id}")).await?;
        if v.action != id { return Err(Error::MaybeSent); }
        let state = delivery(&v.state);
        let mut results = BTreeMap::new();
        for (part, r) in v.results {
            let reason = || r.reason.clone().unwrap_or_else(|| Private::new(""));
            results.insert(part, match (r.result.as_str(), &r.reference) {
                ("accepted", Some(reference)) => PartResult::Accepted { reference: reference.clone() },
                ("refused", _) => PartResult::Refused { reason: reason() },
                // nothing is sent past a result that does not read
                _ => PartResult::Uncertain { reason: reason() },
            });
        }
        let unknown = state == DeliveryState::Unknown;
        if v.machine.iter().flatten().any(|pk| !is_hex(pk, 64)) { return Err(Error::MaybeSent); }
        Ok(ActionView {
            machine: v.machine,
            action: v.action, bot: v.bot, customer: v.customer, gen: v.gen, state, until: v.until,
            stop: if unknown { Some(Stop::Unknown) } else { stop(v.stop) },
            next: v.next, parts: v.parts, results, contradicted: v.contradicted,
            text: v.text.filter(|_| !unknown), answers: v.answers,
            files: v.files.into_iter().map(|f| File { name: f.name, mime: f.mime, size: f.size, sha256: f.sha256 }).collect(),
            begun: match v.begun {
                MaybeBegun::Some(b) => Some(BegunBy { machine: b.machine, at: b.at }),
                MaybeBegun::None(()) => None,
            },
        })
    }

    async fn file(&self, action: &str, sha256: &str, max: u64) -> Result<Vec<u8>, Error> {
        if !is_hex(action, 64) || !is_hex(sha256, 64) { return Err(Error::Refused(No::NotFound)); }
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        let request = Request::get(format!("/v1/bridge/actions/{action}/files/{sha256}")).bearer(self.key().expose()).whole(max);
        let limits = Limits { reply: OTHER_BYTES, ..FILE };
        match self.http.exchange(&request, limits).await {
            Outcome::NotSent(_) => Err(Error::NotSent),
            Outcome::MaybeSent(e) if e.kind == crate::net::Kind::TooLarge => Err(Error::Refused(No::TooLarge)),
            Outcome::MaybeSent(_) => Err(Error::MaybeSent),
            Outcome::Reply(reply) if reply.status >= 400 => Err(self.refused(&reply)),
            Outcome::Reply(reply) if reply.status == 200 => Ok(reply.body),
            Outcome::Reply(_) => Err(Error::MaybeSent),
        }
    }

    async fn upload(&self, bytes: Vec<u8>) -> Result<(), Error> {
        use sha2::Digest;
        if bytes.is_empty() { return Err(Error::Refused(No::Malformed { why: Private::new("") })); }
        let (size, digest) = (bytes.len() as u64, crate::store::hex(&sha2::Sha256::digest(&bytes)));
        let request = Request::post_as("/v1/files", "application/octet-stream", bytes).bearer(self.key().expose());
        match self.http.exchange(&request, Limits { reply: OTHER_BYTES, ..FILE }).await {
            Outcome::NotSent(_) => Err(Error::NotSent),
            Outcome::MaybeSent(_) => Err(Error::MaybeSent),
            Outcome::Reply(reply) if reply.status >= 400 => Err(self.refused(&reply)),
            Outcome::Reply(reply) if reply.status == 201 => match object_bytes::<UploadTold>(&reply.body) {
                Some(told) if told.sha256 == digest && told.size == size => Ok(()),
                // the DAO holds other bytes than were sent
                _ => Err(Error::MaybeSent),
            },
            Outcome::Reply(_) => Err(Error::MaybeSent),
        }
    }

    async fn files_max(&self) -> Result<u64, Error> {
        let c: Capabilities = self.get("/v1/capabilities".into()).await?;
        Ok(c.files.filter(|f| f.accepted).map_or(0, |f| f.max_bytes))
    }

    async fn report(&self, report: ByMachine<Report>) -> Result<ReportTold, Error> {
        let a: ReportAnswer = self.post("/v1/bridge/receipts", &said(&report), OTHER_BYTES).await?;
        let result = match a.result.as_str() {
            "stored" => ReportResult::Stored,
            "duplicate" => ReportResult::Duplicate,
            "contradicts" => ReportResult::Contradicts,
            _ => ReportResult::Unknown,
        };
        Ok(ReportTold { result, stop: stop(a.stop) })
    }
}
