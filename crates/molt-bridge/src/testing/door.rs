//! A Consulate door on loopback, after the "Client guide" in MoltRepublic's
//! `docs_archive/consulate/consulate.md` and the code behind it.

use std::collections::{HashSet, VecDeque};
use std::{fmt, io};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::request::Parts;
use http::{header, Method, Request, Response};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::de::{Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};


pub const KEY_ID: &str = "0123456789abcdef";
const CONTENT_MAX: usize = 65_536;
const BODY_MAX: usize = 512 * 1024;
const HEADERS_MAX: usize = 16 * 1024;
const CALLS_PER_KEY: usize = 4;
const QUEUE_MAX: usize = 256;
const MINUTE: u64 = 60;
const HOUR: u64 = 3600;

/// A key of [`KEY_ID`]; `n` tells its renewals apart.
pub fn key(n: u8) -> String {
    format!("mrk_{KEY_ID}_{}", char::from(b'a' + n).to_string().repeat(43))
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub open: usize,
    pub bytes: usize,
    pub per_minute: usize,
    pub per_hour: usize,
    pub polls_per_minute: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { open: 5, bytes: CONTENT_MAX, per_minute: 5, per_hour: 20, polls_per_minute: 60 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    On,
    /// Refuses submits.
    Paused,
    /// Refuses every call and closes what is open.
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Submit,
    Status,
    Result,
    Cancel,
    Queue,
    Message,
    Confirm,
    /// Unknown until [`FakeDoor::set_report`], as in an older version.
    Capabilities,
}

/// What goes wrong with one call, before or after the door acted on it.
#[derive(Clone, Debug)]
pub enum Fault {
    Before(Break),
    After(Break),
}

#[derive(Clone, Debug)]
pub enum Break {
    /// The connection ends without a reply.
    Cut,
    Reply { status: u16, retry_after: Option<u64>, body: String },
}

impl Fault {
    /// A refusal as the door words it.
    pub fn refusal(status: u16, code: &str, retry_after: Option<u64>) -> Fault {
        let r = Refusal { status, code: code.into(), message: "scripted".into(), retry_after };
        Fault::Before(Break::Reply { status, retry_after, body: r.body().to_string() })
    }
}

/// Where a call is held: read but without effect, or done but not answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    Before,
    After,
}

struct Held {
    route: Route,
    point: Point,
    here: oneshot::Sender<()>,
    go: oneshot::Receiver<()>,
}

/// Holds one call at the door. Dropped, it cuts the call there.
pub struct Barrier {
    here: Option<oneshot::Receiver<()>>,
    go: oneshot::Sender<()>,
}

impl Barrier {
    /// Until a call is held here.
    pub async fn reached(&mut self) {
        let Some(here) = self.here.take() else { return };
        tokio::time::timeout(Duration::from_secs(5), here).await.expect("no call came").expect("door");
    }

    /// Lets the call go on.
    pub fn open(self) {
        let _ = self.go.send(());
    }
}

/// One request the door took.
#[derive(Clone, PartialEq)]
pub struct Taken {
    pub id: String,
    pub idempotency_key: String,
    pub text: Option<String>,
    pub json: Option<Value>,
    pub received_at: u64,
    /// The key it came with.
    pub key: String,
}

/// One call as it arrived.
#[derive(Clone, PartialEq, Eq)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub key: String,
    pub body: Vec<u8>,
    /// `None` for a cut connection or a call still running.
    pub status: Option<u16>,
}

// a failed assertion prints these

impl fmt::Debug for Taken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Taken({} as {}, at {})", self.idempotency_key, self.id, self.received_at)
    }
}

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Call({} {}, {} bytes: {:?})", self.method, self.path, self.body.len(), self.status)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Closed {
    Answered { answer_id: String, content: Content },
    Discarded,
    Withdrawn,
}

#[derive(Clone, PartialEq, Eq)]
struct Content {
    text: Option<String>,
    json: Option<Value>,
}

/// Content is a customer's or the DAO's.
impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Content(..)")
    }
}

impl Content {
    /// Adds the parts there are, as the door leaves out the others.
    fn put(&self, v: &mut Value) {
        if let Some(text) = &self.text {
            v["text"] = json!(text);
        }
        if let Some(json) = &self.json {
            v["json"] = json.clone();
        }
    }
}

impl Closed {
    fn word(&self) -> &'static str {
        match self {
            Closed::Answered { .. } => "answered",
            Closed::Discarded => "discarded",
            Closed::Withdrawn => "withdrawn",
        }
    }
}

struct Root {
    taken: Taken,
    salt: [u8; 32],
    about: Option<String>,
    digest: [u8; 32],
    closed: Option<(Closed, u64)>,
    /// Number of the decision that closed it.
    decision: u64,
    cancel: bool,
    /// Answers let out, the one that holds included.
    released: Vec<String>,
    confirmed: HashSet<String>,
}

struct Message {
    id: String,
    content: Content,
    about: Option<String>,
    sent: u64,
    decision: u64,
    confirmed: bool,
}

/// What stays of a closed request after the retention period: no salt.
struct Tomb {
    id: String,
    idempotency_key: String,
    status: &'static str,
}

struct State {
    connections: usize,
    ahead: u64,
    secret: String,
    /// Good until then.
    previous: Option<(String, u64)>,
    limits: Limits,
    mode: Mode,
    rest: bool,
    synced: bool,
    behind: HashSet<String>,
    broken: HashSet<String>,
    terse: bool,
    retention: u64,
    slow: Duration,
    /// What the queue says.
    poll_after: u64,
    faults: Vec<(Route, VecDeque<Fault>)>,
    report: Option<Value>,
    roots: Vec<Root>,
    messages: Vec<Message>,
    tombs: Vec<Tomb>,
    submissions: VecDeque<u64>,
    polls: VecDeque<u64>,
    confirms: VecDeque<u64>,
    in_flight: usize,
    barriers: Vec<Held>,
    calls: Vec<Call>,
    minted: u64,
    decisions: u64,
}

pub struct FakeDoor {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    server: JoinHandle<()>,
}

impl Drop for FakeDoor {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeDoor {
    /// Knows `key(0)`.
    pub async fn start() -> FakeDoor {
        FakeDoor::start_at("127.0.0.1:0").await
    }

    /// At an address where nothing listened so far.
    pub async fn start_at(addr: &str) -> FakeDoor {
        let listener = TcpListener::bind(addr).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(Mutex::new(State {
            connections: 0,
            ahead: 0,
            secret: key(0),
            previous: None,
            limits: Limits::default(),
            mode: Mode::On,
            rest: true,
            synced: true,
            behind: HashSet::new(),
            broken: HashSet::new(),
            terse: false,
            retention: 3 * 24 * HOUR,
            slow: Duration::ZERO,
            poll_after: 60,
            faults: Vec::new(),
            report: None,
            roots: Vec::new(),
            messages: Vec::new(),
            tombs: Vec::new(),
            submissions: VecDeque::new(),
            polls: VecDeque::new(),
            confirms: VecDeque::new(),
            in_flight: 0,
            barriers: Vec::new(),
            calls: Vec::new(),
            minted: 0,
            decisions: 0,
        }));
        let server = tokio::spawn(serve(listener, state.clone(), addr.port()));
        FakeDoor { addr, state, server }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn connections(&self) -> usize {
        self.lock().connections
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Unix seconds, `advance` included.
    pub fn now(&self) -> u64 {
        self.lock().now()
    }

    pub fn advance(&self, by: Duration) {
        self.lock().ahead += by.as_secs();
    }

    /// Queues one more fault for the route; each call uses up one.
    pub fn fault(&self, route: Route, fault: Fault) {
        let mut s = self.lock();
        match s.faults.iter_mut().find(|(r, _)| *r == route) {
            Some((_, all)) => all.push_back(fault),
            None => s.faults.push((route, VecDeque::from([fault]))),
        }
    }

    /// Holds the next call on the route that is neither refused at once nor cut before.
    pub fn barrier(&self, route: Route, point: Point) -> Barrier {
        let ((here, reached), (go, wait)) = (oneshot::channel(), oneshot::channel());
        self.lock().barriers.push(Held { route, point, here, go: wait });
        Barrier { here: Some(reached), go }
    }

    pub fn set_limits(&self, limits: Limits) {
        self.lock().limits = limits;
    }

    pub fn set_mode(&self, mode: Mode) {
        let mut s = self.lock();
        s.mode = mode;
        if mode == Mode::Off {
            let now = s.now();
            s.roots.iter_mut().filter(|r| r.closed.is_none()).for_each(|r| r.closed = Some((Closed::Discarded, now)));
        }
    }

    /// What the node says of its check. `consulate` follows the mode.
    pub fn set_report(&self, report: Option<Value>) {
        self.lock().report = report;
    }

    /// Whether REST is served at all; without it every path is unknown.
    pub fn set_rest(&self, rest: bool) {
        self.lock().rest = rest;
    }

    pub fn set_poll_after(&self, seconds: u64) {
        self.lock().poll_after = seconds;
    }

    pub fn set_synced(&self, synced: bool) {
        self.lock().synced = synced;
    }

    /// The others have released a decision on this request that this door has not.
    pub fn set_behind(&self, id: &str, behind: bool) {
        let mut s = self.lock();
        if behind {
            s.behind.insert(id.into());
        } else {
            s.behind.remove(id);
        }
    }

    /// Nothing about this request can be read.
    pub fn set_broken(&self, id: &str, broken: bool) {
        let mut s = self.lock();
        if broken {
            s.broken.insert(id.into());
        } else {
            s.broken.remove(id);
        }
    }

    /// The queue lists messages without the request they are about, as it is allowed to.
    pub fn set_terse(&self, terse: bool) {
        self.lock().terse = terse;
    }

    /// The answers and messages that were confirmed.
    pub fn confirmed(&self) -> Vec<String> {
        let s = self.lock();
        let answers = s.roots.iter().flat_map(|r| r.confirmed.iter());
        answers.chain(s.messages.iter().filter(|m| m.confirmed).map(|m| &m.id)).cloned().collect()
    }

    /// Every call takes this long.
    pub fn set_slow(&self, slow: Duration) {
        self.lock().slow = slow;
    }

    /// How long what is closed stays.
    pub fn set_retention(&self, keep: Duration) {
        self.lock().retention = keep.as_secs();
    }

    /// The key now good, and the one before for `overlap` more.
    pub fn renew(&self, secret: &str, overlap: Duration) {
        let mut s = self.lock();
        let until = s.now() + overlap.as_secs();
        let old = std::mem::replace(&mut s.secret, secret.into());
        s.previous = Some((old, until));
    }

    /// The key is gone for good, and what is open under it.
    pub fn revoke(&self) {
        let mut s = self.lock();
        (s.secret, s.previous) = (String::new(), None);
        let now = s.now();
        s.roots.iter_mut().filter(|r| r.closed.is_none()).for_each(|r| r.closed = Some((Closed::Discarded, now)));
    }

    pub fn discard(&self, id: &str) {
        self.close(id, Closed::Discarded);
    }

    /// Returns the answer id.
    pub fn answer(&self, id: &str) -> String {
        self.answer_with(id, Some("Five."), None)
    }

    pub fn answer_with(&self, id: &str, text: Option<&str>, json: Option<Value>) -> String {
        let answer_id = self.lock().mint("answer");
        self.answer_as(id, &answer_id, text, json);
        answer_id
    }

    /// The same version decided once more has the id it had.
    pub fn answer_as(&self, id: &str, answer_id: &str, text: Option<&str>, json: Option<Value>) {
        let content = Content { text: text.map(str::to_owned), json };
        self.close(id, Closed::Answered { answer_id: answer_id.into(), content });
        let mut s = self.lock();
        let released = &mut s.root(id).released;
        if !released.iter().any(|v| v == answer_id) {
            released.push(answer_id.into());
        }
    }

    /// The decision lost its block: the request is open again.
    pub fn displace(&self, id: &str) {
        self.lock().root(id).closed = None;
    }

    /// The members confirm a withdrawal.
    pub fn withdraw(&self, id: &str) {
        self.close(id, Closed::Withdrawn);
    }

    fn close(&self, id: &str, how: Closed) {
        let mut s = self.lock();
        let (now, decision) = (s.now(), s.decide());
        let r = s.root(id);
        (r.closed, r.decision) = (Some((how, now)), decision);
    }

    /// A message of the DAO's own; returns its id.
    pub fn message(&self, about: Option<&str>) -> String {
        self.message_with(about, Some("We are closed tomorrow."), None)
    }

    pub fn message_with(&self, about: Option<&str>, text: Option<&str>, json: Option<Value>) -> String {
        let content = Content { text: text.map(str::to_owned), json };
        let mut s = self.lock();
        let (id, sent, decision) = (s.mint("message"), s.now(), s.decide());
        s.messages.push(Message { id: id.clone(), content, about: about.map(str::to_owned), sent, decision, confirmed: false });
        id
    }

    /// The door loses a request without a trace.
    pub fn forget(&self, id: &str) {
        self.lock().roots.retain(|r| r.taken.id != id);
    }

    /// Everything the door took and has not deleted.
    pub fn requests(&self) -> Vec<Taken> {
        self.lock().roots.iter().map(|r| r.taken.clone()).collect()
    }

    /// Every call as it arrived, also one still running.
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    /// Bodies of all submits, refused ones included.
    pub fn submits(&self) -> Vec<Vec<u8>> {
        self.calls().into_iter().filter(|c| c.path == "/v1/requests").map(|c| c.body).collect()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().expect("fake state")
}

struct Refusal {
    status: u16,
    code: String,
    message: String,
    retry_after: Option<u64>,
}

impl Refusal {
    fn new(status: u16, code: &str) -> Refusal {
        Refusal { status, code: code.into(), message: code.replace('_', " "), retry_after: None }
    }

    fn after(status: u16, code: &str, secs: u64) -> Refusal {
        Refusal { retry_after: Some(secs), ..Refusal::new(status, code) }
    }

    fn malformed(why: &str) -> Refusal {
        Refusal { message: why.into(), ..Refusal::new(400, "bad_request") }
    }

    fn not_synced() -> Refusal {
        Refusal::after(503, "not_synced", 60)
    }

    fn body(&self) -> Value {
        let mut v = json!({"error": self.code, "message": self.message});
        if let Some(secs) = self.retry_after {
            v["retry_after_seconds"] = json!(secs);
        }
        v
    }
}

type Done<T> = Result<T, Refusal>;

/// Counts a call of the last minute, or says when the next passes.
fn admit(seen: &mut VecDeque<u64>, max: usize, now: u64) -> Done<()> {
    wait_for(seen.iter().copied().collect(), max, MINUTE, now)?;
    seen.push_back(now);
    Ok(())
}

fn wait_for(mut times: Vec<u64>, max: usize, span: u64, now: u64) -> Done<()> {
    times.retain(|at| now.saturating_sub(*at) < span);
    times.sort_unstable();
    let Some(over) = times.len().checked_sub(max) else { return Ok(()) };
    let frees = times.get(over).map_or(1, |at| (at + span).saturating_sub(now));
    Err(Refusal { message: "too many calls".into(), ..Refusal::after(429, "rate_limited", frees.max(1)) })
}

fn hash(fields: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for f in fields {
        h.update((f.len() as u64).to_le_bytes());
        h.update(f);
    }
    h.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn salt(secret: &str, idem: &str) -> [u8; 32] {
    hash(&[b"salt", secret.as_bytes(), idem.as_bytes()])
}

fn request_id(idem: &str, about: Option<&str>, salt: &[u8; 32], digest: &[u8; 32]) -> String {
    hex(&hash(&[KEY_ID.as_bytes(), idem.as_bytes(), about.unwrap_or("").as_bytes(), salt, digest]))
}

fn is_id(t: &str) -> bool {
    t.len() == 64 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission<'a> {
    idempotency_key: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, borrow)]
    json: Option<&'a RawValue>,
    #[serde(default)]
    about: Option<String>,
}

impl State {
    fn now(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() + self.ahead
    }

    fn mint(&mut self, what: &str) -> String {
        self.minted += 1;
        hex(&hash(&[what.as_bytes(), &self.minted.to_le_bytes()]))
    }

    fn decide(&mut self) -> u64 {
        self.decisions += 1;
        self.decisions
    }

    fn root(&mut self, id: &str) -> &mut Root {
        self.roots.iter_mut().find(|r| r.taken.id == id).expect("a request of this door")
    }

    /// Deletes what is past the retention period.
    fn expire(&mut self) {
        let (now, keep) = (self.now(), self.retention);
        let over = |at: u64| at + keep <= now;
        for r in self.roots.iter() {
            if let Some((how, at)) = &r.closed {
                if over(*at) {
                    let status = how.word();
                    let (id, idempotency_key) = (r.taken.id.clone(), r.taken.idempotency_key.clone());
                    self.tombs.push(Tomb { id, idempotency_key, status });
                }
            }
        }
        self.roots.retain(|r| r.closed.as_ref().is_none_or(|(_, at)| !over(*at)));
        self.messages.retain(|m| !over(m.sent));
    }

    fn serves(&self, route: Route) -> bool {
        self.rest && (route != Route::Capabilities || self.report.is_some())
    }

    fn check_key(&self, key: &str) -> Done<()> {
        let old = self.previous.as_ref().is_some_and(|(k, until)| k == key && self.now() < *until);
        if key == self.secret || old { Ok(()) } else { Err(Refusal::new(401, "invalid_key")) }
    }

    fn read(body: &[u8]) -> Done<Submission<'_>> {
        // the real one also takes the fields as an array, by position
        serde_json::from_slice(body).map_err(|_| Refusal::malformed("malformed"))
    }

    /// The order of the checks is part of the contract.
    fn act(&mut self, route: Route, id: &str, key: &str, body: &[u8]) -> Done<(u16, Value)> {
        self.expire();
        self.check_key(key)?;
        if !self.synced {
            return Err(Refusal::not_synced());
        }
        if route == Route::Submit {
            State::read(body)?;
        }
        if self.mode == Mode::Off || (self.mode == Mode::Paused && route == Route::Submit) {
            return Err(Refusal::after(503, "paused", HOUR));
        }
        let (now, polls) = (self.now(), self.limits.polls_per_minute);
        match route {
            Route::Submit => admit(&mut self.submissions, polls.max(self.limits.per_minute), now)?,
            Route::Confirm => admit(&mut self.confirms, polls, now)?,
            Route::Cancel => {}
            Route::Status | Route::Result | Route::Queue | Route::Message | Route::Capabilities => admit(&mut self.polls, polls, now)?,
        }
        match route {
            Route::Submit => self.submit(key, body),
            Route::Status => self.status(id).map(|v| (200, v)),
            Route::Result => self.result(id).map(|v| (200, v)),
            Route::Cancel => self.cancel(id).map(|v| (200, v)),
            Route::Queue => Ok((200, self.queue())),
            Route::Message => self.read_message(id).map(|v| (200, v)),
            Route::Confirm => self.confirm(id).map(|v| (200, v)),
            Route::Capabilities => {
                let mut v = self.report.clone().ok_or_else(|| Refusal::new(404, "not_found"))?;
                if self.mode == Mode::Paused {
                    v["consulate"] = json!("paused");
                }
                Ok((200, v))
            }
        }
    }

    fn submit(&mut self, key: &str, body: &[u8]) -> Done<(u16, Value)> {
        let s = State::read(body)?;
        let idem = s.idempotency_key;
        if !(1..=128).contains(&idem.len()) || !idem.bytes().all(|b| matches!(b, 0x20..=0x7e)) {
            return Err(Refusal::malformed("idempotency_key: 1 to 128 printable ASCII characters"));
        }
        if s.about.as_deref().is_some_and(|a| !is_id(a)) {
            return Err(Refusal::new(404, "not_found"));
        }
        let too_large = || Refusal::new(413, "too_large");
        let text = s.text.filter(|t| !t.is_empty());
        let raw = s.json.map(RawValue::get);
        let text_len = text.as_ref().map_or(0, String::len);
        if text_len > CONTENT_MAX || raw.map_or(0, str::len) > 8 * CONTENT_MAX {
            return Err(too_large());
        }
        let json: Option<Value> = match raw {
            Some(raw) => {
                serde_json::from_str::<Unique>(raw).map_err(|_| Refusal::malformed("json: a key twice in one object"))?;
                if rounds_a_whole_number(raw) {
                    return Err(Refusal::malformed("json: a whole number beyond 64 bits"));
                }
                Some(serde_json::from_str(raw).map_err(|_| Refusal::malformed("json: not valid JSON"))?)
            }
            None => None,
        };
        let json = json.filter(|j| !j.is_null());
        if text.is_none() && json.is_none() {
            return Err(Refusal::malformed("text or json is required"));
        }
        let canonical = json.as_ref().map(Value::to_string);
        let size = text_len + canonical.as_ref().map_or(0, String::len);
        if size > CONTENT_MAX {
            return Err(too_large());
        }
        let part = |p: Option<&str>| hash(&[&[p.is_some().into()], p.unwrap_or("").as_bytes()]);
        let digest = hash(&[&part(text.as_deref()), &part(canonical.as_deref())]);
        let about = s.about.as_deref();
        if let Some(r) = self.roots.iter().find(|r| r.taken.idempotency_key == idem) {
            // the stored salt: a renewed key derives another
            if request_id(&idem, about, &r.salt, &digest) != r.taken.id {
                return Err(Refusal::new(409, "conflict"));
            }
            return self.held(r).map(|v| (200, v));
        }
        let fresh = salt(key, &idem);
        let id = request_id(&idem, about, &fresh, &digest);
        if let Some(t) = self.tombs.iter().find(|t| t.idempotency_key == idem) {
            return if t.id == id { Ok((200, tomb_status(t))) } else { Err(Refusal::new(409, "conflict")) };
        }
        if about.is_some_and(|a| !self.messages.iter().any(|m| m.id == a)) {
            return Err(Refusal::new(404, "not_found"));
        }
        if size > self.limits.bytes {
            return Err(too_large());
        }
        if self.roots.iter().filter(|r| r.closed.is_none()).count() >= self.limits.open {
            return Err(Refusal::new(429, "limit_open"));
        }
        let now = self.now();
        let times: Vec<u64> = self.roots.iter().map(|r| r.taken.received_at).collect();
        wait_for(times.clone(), self.limits.per_minute, MINUTE, now)?;
        wait_for(times, self.limits.per_hour, HOUR, now)?;
        let taken = Taken { id, idempotency_key: idem, text, json, received_at: now, key: key.into() };
        let about = s.about;
        self.roots.push(Root { taken, salt: fresh, about, digest, closed: None, decision: 0, cancel: false, released: Vec::new(), confirmed: HashSet::new() });
        let r = self.roots.last().expect("just added");
        self.held(r).map(|v| (201, v))
    }

    fn held(&self, r: &Root) -> Done<Value> {
        if self.behind.contains(&r.taken.id) {
            return Err(Refusal::not_synced());
        }
        if self.broken.contains(&r.taken.id) {
            return Err(Refusal::new(500, "internal"));
        }
        debug_assert_eq!(request_id(&r.taken.idempotency_key, r.about.as_deref(), &r.salt, &r.digest), r.taken.id);
        let status = match &r.closed {
            None if r.cancel => "cancel_requested",
            None => "open",
            Some((how, _)) => how.word(),
        };
        let mut v =
            json!({"id": r.taken.id, "intake": "stored", "received_at": r.taken.received_at, "status": status});
        if r.closed.is_none() {
            v["poll_after_seconds"] = json!(if r.cancel { 10 } else { 60 });
            if !r.released.is_empty() {
                v["revised"] = json!(true);
            }
        }
        Ok(v)
    }

    fn result(&self, id: &str) -> Done<Value> {
        let mut v = self.status(id)?;
        let Some(r) = self.roots.iter().find(|r| r.taken.id == id) else { return Ok(v) };
        if let Some((Closed::Answered { answer_id, content }, at)) = &r.closed {
            v["answer_id"] = json!(answer_id);
            v["available_until"] = json!(at + self.retention);
            content.put(&mut v);
            let replaces: Vec<&String> = r.released.iter().filter(|v| *v != answer_id).collect();
            if !replaces.is_empty() {
                v["replaces"] = json!(replaces);
            }
        }
        Ok(v)
    }

    fn cancel(&mut self, id: &str) -> Done<Value> {
        self.status(id)?;
        if let Some(r) = self.roots.iter_mut().find(|r| r.taken.id == id && r.closed.is_none()) {
            r.cancel = true;
        }
        self.status(id)
    }

    fn read_message(&self, id: &str) -> Done<Value> {
        let m = self.messages.iter().find(|m| m.id == id).ok_or_else(|| Refusal::new(404, "not_found"))?;
        let mut v = json!({"id": m.id, "available_until": m.sent + self.retention});
        if let Some(about) = &m.about {
            v["about"] = json!(about);
        }
        m.content.put(&mut v);
        Ok(v)
    }

    fn status(&self, id: &str) -> Done<Value> {
        if let Some(t) = self.tombs.iter().find(|t| t.id == id) {
            return Ok(tomb_status(t));
        }
        let r = self.roots.iter().find(|r| r.taken.id == id).ok_or_else(|| Refusal::new(404, "not_found"))?;
        self.held(r)
    }

    fn queue(&self) -> Value {
        let mut found: Vec<(u64, Value)> = Vec::new();
        for r in &self.roots {
            if let Some((Closed::Answered { answer_id, .. }, at)) = &r.closed {
                if r.confirmed.contains(answer_id) {
                    continue;
                }
                let until = at + self.retention;
                found.push((r.decision, json!({
                    "answer_id": answer_id, "available_until": until, "id": r.taken.id, "type": "answer",
                })));
            }
        }
        for m in self.messages.iter().filter(|m| !m.confirmed) {
            let mut v = json!({"available_until": m.sent + self.retention, "id": m.id, "type": "message"});
            if let Some(about) = m.about.as_ref().filter(|_| !self.terse) {
                v["about"] = json!(about);
            }
            found.push((m.decision, v));
        }
        found.sort_by_key(|(decision, _)| *decision);
        let entries: Vec<Value> = found.into_iter().map(|(_, v)| v).take(QUEUE_MAX).collect();
        json!({"entries": entries, "poll_after_seconds": self.poll_after})
    }

    fn confirm(&mut self, id: &str) -> Done<Value> {
        let answered = |r: &&mut Root| matches!(&r.closed, Some((Closed::Answered { answer_id, .. }, _)) if answer_id == id);
        if let Some(r) = self.roots.iter_mut().find(answered) {
            r.confirmed.insert(id.into());
        } else if let Some(m) = self.messages.iter_mut().find(|m| m.id == id) {
            m.confirmed = true;
        } else {
            return Err(Refusal::new(404, "not_found"));
        }
        Ok(json!({"id": id}))
    }
}

fn tomb_status(t: &Tomb) -> Value {
    json!({"id": t.id, "status": t.status, "expired": true})
}

async fn serve(listener: TcpListener, state: Arc<Mutex<State>>, port: u16) {
    // dropped with this task, and every connection with it
    let mut open = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        lock(&state).connections += 1;
        let state = state.clone();
        open.spawn(async move {
            let service = service_fn(move |r| call(state.clone(), r, port));
            let _ = http1::Builder::new()
                .max_buf_size(HEADERS_MAX)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

type Reply = Result<Response<Full<Bytes>>, io::Error>;

/// For any method anywhere.
fn wrong_method(allow: &str) -> Reply {
    let body = Refusal::malformed("method not allowed").body().to_string();
    let mut r = reply(405, None, body)?;
    r.headers_mut().insert(header::ALLOW, allow.parse().expect("methods"));
    Ok(r)
}

fn reply(status: u16, retry_after: Option<u64>, body: String) -> Reply {
    let mut r = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    if let Some(secs) = retry_after {
        r = r.header(header::RETRY_AFTER, secs);
    }
    if status == 401 {
        r = r.header(header::WWW_AUTHENTICATE, "Bearer");
    }
    Ok(r.body(Full::from(body)).expect("reply"))
}

fn broken(b: Break) -> Reply {
    match b {
        // an error from the service closes the connection without a reply
        Break::Cut => Err(io::ErrorKind::ConnectionAborted.into()),
        Break::Reply { status, retry_after, body } => reply(status, retry_after, body),
    }
}

async fn call(state: Arc<Mutex<State>>, request: Request<Incoming>, port: u16) -> Reply {
    let (head, body) = request.into_parts();
    let mut all = head.headers.get_all(header::AUTHORIZATION).iter();
    let one = all.next().filter(|_| all.next().is_none()).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let key = one.split_once(' ').filter(|(s, _)| s.eq_ignore_ascii_case("bearer")).map_or("", |(_, k)| k.trim()).to_owned();
    let (method, path) = (head.method.to_string(), head.uri.path().to_owned());
    let n = {
        let mut s = lock(&state);
        s.calls.push(Call { method, path, key: key.clone(), body: Vec::new(), status: None });
        s.calls.len() - 1
    };
    let out = answer(&state, &head, body, &key, port, n).await;
    lock(&state).calls[n].status = out.as_ref().ok().map(|r| r.status().as_u16());
    out
}

async fn hold(state: &Mutex<State>, route: Route, point: Point) -> io::Result<()> {
    let held = {
        let mut s = lock(state);
        let i = s.barriers.iter().position(|h| h.route == route && h.point == point);
        i.map(|i| s.barriers.remove(i))
    };
    if let Some(h) = held {
        let _ = h.here.send(());
        h.go.await.map_err(|_| io::ErrorKind::ConnectionAborted)?;
    }
    Ok(())
}

/// Gives back its place among the calls of the key.
struct Slot(Arc<Mutex<State>>);

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.0).in_flight -= 1;
    }
}

async fn answer(
    state: &Arc<Mutex<State>>,
    head: &Parts,
    body: Incoming,
    key: &str,
    port: u16,
    n: usize,
) -> Reply {
    let refuse = |r: Refusal| reply(r.status, r.retry_after, r.body().to_string());
    if head.method == Method::OPTIONS {
        return wrong_method("GET, POST");
    }
    if !from_here(head, port) {
        return refuse(Refusal::new(403, "forbidden"));
    }
    let (allow, route, id) = match route(head.uri.path()).filter(|(_, r, _)| lock(state).serves(*r)) {
        Some(found) => found,
        None => return refuse(Refusal::new(404, "not_found")),
    };
    if head.method != allow {
        return wrong_method(allow.as_str());
    }
    let fault = lock(state).faults.iter_mut().find(|(r, _)| *r == route).and_then(|(_, all)| all.pop_front());
    let after = match fault {
        Some(Fault::Before(b)) => {
            let body = body.collect().await.map_err(io::Error::other)?.to_bytes().to_vec();
            lock(state).calls[n].body = body;
            return broken(b);
        }
        Some(Fault::After(b)) => Some(b),
        None => None,
    };
    let done = match admitted(state, head, body, key, route).await {
        Ok((_slot, body)) => {
            lock(state).calls[n].body = body.clone();
            hold(state, route, Point::Before).await?;
            let done = lock(state).act(route, &id, key, &body);
            hold(state, route, Point::After).await?;
            done
        }
        Err(r) => Err(r),
    };
    match (after, done) {
        (Some(b), _) => broken(b),
        (None, Ok((status, v))) => reply(status, None, v.to_string()),
        (None, Err(r)) => refuse(r),
    }
}

/// What the listener checks before the engine sees the call.
async fn admitted(
    state: &Arc<Mutex<State>>,
    head: &Parts,
    body: Incoming,
    key: &str,
    route: Route,
) -> Done<(Slot, Vec<u8>)> {
    let (slot, slow) = {
        let mut s = lock(state);
        s.check_key(key)?;
        if !s.synced {
            return Err(Refusal::not_synced());
        }
        if s.in_flight >= CALLS_PER_KEY {
            return Err(Refusal::after(503, "busy", 10));
        }
        s.in_flight += 1;
        (Slot(state.clone()), s.slow)
    };
    if head.uri.query().is_some() {
        return Err(Refusal::malformed("no query here"));
    }
    let mut read = Vec::new();
    if route != Route::Submit {
        if !body.is_end_stream() {
            return Err(Refusal::malformed("no body here"));
        }
    } else {
        let kind = head.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !kind.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json") {
            return Err(Refusal::malformed("Content-Type: application/json"));
        }
        read = match Limited::new(body, BODY_MAX).collect().await {
            Ok(all) => all.to_bytes().to_vec(),
            Err(e) if e.is::<LengthLimitError>() => return Err(Refusal::new(413, "too_large")),
            Err(_) => return Err(Refusal::malformed("incomplete body")),
        };
    }
    tokio::time::sleep(slow).await;
    Ok((slot, read))
}

fn route(path: &str) -> Option<(Method, Route, String)> {
    Some(match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", "v1", "requests"] => (Method::POST, Route::Submit, String::new()),
        ["", "v1", "requests", id, "status"] => (Method::GET, Route::Status, (*id).into()),
        ["", "v1", "requests", id, "result"] => (Method::GET, Route::Result, (*id).into()),
        ["", "v1", "requests", id, "cancel"] => (Method::POST, Route::Cancel, (*id).into()),
        ["", "v1", "messages", id] => (Method::GET, Route::Message, (*id).into()),
        ["", "v1", "queue"] => (Method::GET, Route::Queue, String::new()),
        ["", "v1", "capabilities"] => (Method::GET, Route::Capabilities, String::new()),
        ["", "v1", "queue", id, "confirm"] => (Method::POST, Route::Confirm, (*id).into()),
        _ => return None,
    })
}

fn from_here(head: &Parts, port: u16) -> bool {
    let port = format!(":{port}");
    let ours = |name: &str| {
        let name = name.to_ascii_lowercase();
        ["127.0.0.1", "localhost", "[::1]"].iter().any(|own| {
            name.strip_prefix(own).is_some_and(|rest| rest.is_empty() || rest == port)
        })
    };
    let mut hosts = head.headers.get_all(header::HOST).iter();
    let host = hosts.next().filter(|_| hosts.next().is_none()).and_then(|v| v.to_str().ok());
    host.is_some_and(ours)
        && head.uri.authority().is_none_or(|a| ours(a.as_str()))
        && !head.headers.contains_key(header::ORIGIN)
        && head.headers.get_all("sec-fetch-site").iter().all(|v| v == "none")
}

/// Whether a whole number in `raw` does not fit 64 bits. `raw` is valid JSON.
fn rounds_a_whole_number(raw: &str) -> bool {
    let mut outside = String::new();
    let (mut quoted, mut escaped) = (false, false);
    for c in raw.chars() {
        match (quoted, escaped, c) {
            (true, true, _) => escaped = false,
            (true, false, '\\') => escaped = true,
            (_, _, '"') => quoted = !quoted,
            (true, ..) => {}
            _ => outside.push(c),
        }
    }
    let number = |c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E');
    outside.split(|c| !number(c)).any(|n| {
        let whole = n.bytes().any(|b| b.is_ascii_digit()) && !n.contains(['.', 'e', 'E']);
        whole && n.parse::<u64>().is_err() && n.parse::<i64>().is_err()
    })
}

/// JSON in which no object names a key twice.
struct Unique;

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Unique, D::Error> {
        d.deserialize_any(Unique)
    }
}

impl<'de> Visitor<'de> for Unique {
    type Value = Unique;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_str<E>(self, _: &str) -> Result<Unique, E> {
        Ok(Unique)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(Unique)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
        let mut names = HashSet::new();
        while let Some((name, _)) = map.next_entry::<String, Unique>()? {
            if !names.insert(name) {
                return Err(A::Error::custom("a key twice"));
            }
        }
        Ok(Unique)
    }
}
