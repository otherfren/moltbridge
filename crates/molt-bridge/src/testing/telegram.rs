//! A Bot API on loopback. Queue rules after TQueue.cpp and Client.cpp of
//! tdlib/telegram-bot-api, `do_get_updates`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::{fmt, io};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use http::{Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

pub const TOKEN: &str = "110201543:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
pub const BOT_ID: i64 = 110_201_543;
const DAY: i64 = 24 * 60 * 60;
const CONFLICT: &str = "Conflict: terminated by other getUpdates request; make sure that only one bot instance is running";

/// What goes wrong with one call, before or after the server acted on it.
#[derive(Debug, Clone)]
pub enum Fault {
    /// Nothing: a later call is meant.
    Pass,
    Before(Break),
    After(Break),
}

#[derive(Debug, Clone)]
pub enum Break {
    /// The connection ends without a reply.
    Cut,
    Reply { status: u16, body: String },
}

impl Fault {
    pub fn error(code: u16, description: &str) -> Fault {
        let body = json!({"ok": false, "error_code": code, "description": description});
        Fault::Before(Break::Reply { status: code, body: body.to_string() })
    }

    pub fn retry_after(seconds: u64) -> Fault {
        let body = json!({
            "ok": false,
            "error_code": 429,
            "description": format!("Too Many Requests: retry after {seconds}"),
            "parameters": {"retry_after": seconds},
        });
        Fault::Before(Break::Reply { status: 429, body: body.to_string() })
    }

    pub fn blocked() -> Fault {
        Fault::error(403, "Forbidden: bot was blocked by the user")
    }

    pub fn conflict() -> Fault {
        Fault::error(409, CONFLICT)
    }

    pub fn bad_token() -> Fault {
        Fault::error(401, "Unauthorized")
    }
}

/// One `getUpdates` call as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    pub offset: Option<i64>,
    pub limit: i64,
    pub timeout: i64,
    pub allowed_updates: Vec<String>,
}

/// A document: name, type and bytes.
pub type Document = (String, String, Vec<u8>);

/// One message Telegram accepted.
#[derive(Clone, PartialEq)]
pub struct Sent {
    pub chat_id: i64,
    pub message_id: i64,
    pub text: String,
    /// The whole request; of a document its fields.
    pub params: Value,
    pub file: Option<Document>,
}

// a failed assertion prints these

impl fmt::Debug for Sent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sent(message {}, {} bytes)", self.message_id, self.text.len())
    }
}

impl fmt::Debug for Person {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Person(..)")
    }
}

#[derive(Clone)]
pub struct Person {
    pub id: i64,
    pub first_name: String,
    pub last_name: Option<String>,
    pub username: Option<String>,
}

impl Person {
    pub fn new(id: i64, first_name: &str) -> Person {
        Person { id, first_name: first_name.into(), last_name: None, username: None }
    }

    fn json(&self, extra: Value) -> Value {
        let mut v = json!({"id": self.id, "first_name": self.first_name});
        for (key, value) in [("last_name", &self.last_name), ("username", &self.username)] {
            if let Some(value) = value {
                v[key] = json!(value);
            }
        }
        merge(&mut v, extra);
        v
    }
}

struct Queued {
    id: i64,
    expires: i64,
    update: Value,
}

struct State {
    connections: usize,
    sends: usize,
    token: String,
    bot: i64,
    now: i64,
    next_update: i64,
    next_message: i64,
    queue: VecDeque<Queued>,
    /// Kept between calls, as Telegram does.
    allowed: Option<Vec<String>>,
    blocked: HashSet<i64>,
    /// Who has written: a bot cannot open a chat.
    met: HashSet<i64>,
    faults: HashMap<String, VecDeque<Fault>>,
    polls: Vec<Poll>,
    /// Number of the long poll that may still answer.
    poller: u64,
    sent: Vec<Sent>,
    /// Files of customers by their id; `None` is one over the size a bot may fetch.
    files: HashMap<String, Option<Vec<u8>>>,
    /// Paths asked for below the file root.
    downloads: Vec<String>,
    /// Where the next download is sent to instead.
    redirect: Option<String>,
    /// Chats whose messages wait before they have any effect.
    stalled: HashSet<i64>,
    unanswered: HashSet<i64>,
    /// `getMe` with this token waits as well.
    check_stalled: Option<String>,
    /// Calls that wait.
    held: usize,
}

type Watcher = Arc<dyn Fn(&Poll) + Send + Sync>;

#[derive(Clone)]
struct Shared {
    watcher: Arc<Mutex<Option<Watcher>>>,
    state: Arc<Mutex<State>>,
    news: Arc<Notify>,
}

pub struct FakeTelegram {
    addr: SocketAddr,
    shared: Shared,
    server: JoinHandle<()>,
}

impl Drop for FakeTelegram {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeTelegram {
    pub async fn start() -> FakeTelegram {
        Self::start_at(0).await
    }

    /// At a port of this machine; 0 takes a free one.
    pub async fn start_at(port: u16) -> FakeTelegram {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = State {
            connections: 0,
            sends: 0,
            token: TOKEN.into(),
            bot: BOT_ID,
            now: 1_790_000_000,
            next_update: 870_000_001,
            next_message: 1,
            queue: VecDeque::new(),
            allowed: None,
            blocked: HashSet::new(),
            met: HashSet::new(),
            faults: HashMap::new(),
            polls: Vec::new(),
            poller: 0,
            sent: Vec::new(),
            files: HashMap::new(),
            downloads: Vec::new(),
            redirect: None,
            stalled: HashSet::new(),
            unanswered: HashSet::new(),
            check_stalled: None,
            held: 0,
        };
        let shared = Shared { watcher: Arc::default(), state: Arc::new(Mutex::new(state)), news: Arc::new(Notify::new()) };
        let server = tokio::spawn(serve(listener, shared.clone()));
        FakeTelegram { addr, shared, server }
    }

    pub fn connections(&self) -> usize {
        self.shared.lock().connections
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// From now on only this token is good, and it is this bot's.
    pub fn set_token(&self, token: &str, bot: i64) {
        let mut s = self.shared.lock();
        (s.token, s.bot) = (token.into(), bot);
    }

    /// Queues one more fault for the method; each call uses up one.
    pub fn fault(&self, method: &str, fault: Fault) {
        self.shared.lock().faults.entry(method.to_ascii_lowercase()).or_default().push_back(fault);
    }

    pub fn now(&self) -> i64 {
        self.shared.lock().now
    }

    /// The fake's time for whoever is under test.
    pub fn clock(&self) -> impl Fn() -> i64 + Send + Sync + 'static {
        let shared = self.shared.clone();
        move || shared.lock().now
    }

    /// Called for every poll as it arrives, before it has any effect.
    pub fn on_poll(&self, watcher: impl Fn(&Poll) + Send + Sync + 'static) {
        *self.shared.watcher.lock().expect("watcher") = Some(Arc::new(watcher));
    }

    pub fn advance(&self, by: Duration) {
        self.shared.lock().now += by.as_secs() as i64;
    }

    /// Everything unread expires and the ids start again at `next_id`.
    pub fn quiet_week(&self, next_id: i64) {
        self.advance(Duration::from_secs(8 * DAY as u64));
        self.restart_ids(next_id);
    }

    /// What a week without an update does to the ids.
    pub fn restart_ids(&self, next_id: i64) {
        let mut s = self.shared.lock();
        s.expire();
        s.next_update = next_id;
    }

    pub fn polls(&self) -> Vec<Poll> {
        self.shared.lock().polls.clone()
    }

    /// A file a customer's message can name by `id`; `None` is one over the size a bot may fetch.
    pub fn hold_file(&self, id: &str, bytes: Option<&[u8]>) {
        self.shared.lock().files.insert(id.into(), bytes.map(<[u8]>::to_vec));
    }

    pub fn drop_file(&self, id: &str) {
        self.shared.lock().files.remove(id);
    }

    /// The next download is answered with a redirect to `to`.
    pub fn redirect(&self, to: &str) {
        self.shared.lock().redirect = Some(to.into());
    }

    /// The paths asked for below the file root, without the token.
    pub fn downloads(&self) -> Vec<String> {
        self.shared.lock().downloads.clone()
    }

    pub fn send_calls(&self) -> usize {
        self.shared.lock().sends
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.shared.lock().sent.clone()
    }

    /// Holds `getMe` with the token that is good now.
    pub fn stall_check(&self, on: bool) {
        let mut s = self.shared.lock();
        s.check_stalled = on.then(|| s.token.clone());
        drop(s);
        self.shared.news.notify_waiters();
    }

    /// Calls read but held by a stall.
    pub fn held(&self) -> usize {
        self.shared.lock().held
    }

    /// Messages to this chat wait until it is lifted.
    pub fn stall(&self, chat_id: i64, on: bool) {
        let mut s = self.shared.lock();
        if on {
            s.stalled.insert(chat_id);
        } else {
            s.stalled.remove(&chat_id);
        }
        drop(s);
        self.shared.news.notify_waiters();
    }

    /// Messages to this chat arrive, but their replies wait until it is lifted.
    pub fn stall_reply(&self, chat_id: i64, on: bool) {
        let mut s = self.shared.lock();
        if on {
            s.unanswered.insert(chat_id);
        } else {
            s.unanswered.remove(&chat_id);
        }
        drop(s);
        self.shared.news.notify_waiters();
    }

    /// As if this person had written to the bot.
    pub fn meet(&self, chat_id: i64) {
        self.shared.lock().met.insert(chat_id);
    }

    /// Ids of the updates not yet confirmed or expired.
    pub fn pending(&self) -> Vec<i64> {
        let mut s = self.shared.lock();
        s.expire();
        s.queue.iter().map(|q| q.id).collect()
    }

    /// Queues an update as given, plus its id. Returns the id, also when the kind is not
    /// among the allowed ones and nothing is queued.
    pub fn push(&self, update: Value) -> i64 {
        let id = self.shared.lock().push(update);
        self.shared.news.notify_waiters();
        id
    }

    /// A text message; returns its message id.
    pub fn message(&self, from: &Person, text: &str) -> i64 {
        self.post(from, json!({"text": text}))
    }

    /// A message with the given content fields; returns its message id.
    pub fn post(&self, from: &Person, content: Value) -> i64 {
        let (id, now) = {
            let mut s = self.shared.lock();
            (s.take_message_id(), s.now)
        };
        self.push(json!({"message": private(from, id, now, content)}));
        id
    }

    /// An edit at the present second of the clock.
    pub fn edit(&self, from: &Person, message_id: i64, content: Value) {
        let now = self.now();
        let mut edited = private(from, message_id, now - 60, content);
        edited["edit_date"] = json!(now);
        self.push(json!({"edited_message": edited}));
    }

    /// The person blocks the bot: sends fail from now on.
    pub fn block(&self, who: &Person) {
        self.shared.lock().blocked.insert(who.id);
        self.standing(who, "member", "kicked");
    }

    pub fn unblock(&self, who: &Person) {
        self.shared.lock().blocked.remove(&who.id);
        self.standing(who, "kicked", "member");
    }

    fn standing(&self, who: &Person, old: &str, new: &str) {
        let bot = |status| json!({"status": status, "user": {"id": BOT_ID, "is_bot": true, "first_name": "Bridge"}});
        self.push(json!({"my_chat_member": {
            "chat": who.json(json!({"type": "private"})),
            "from": who.json(json!({"is_bot": false})),
            "date": self.now(),
            "old_chat_member": bot(old),
            "new_chat_member": bot(new),
        }}));
    }
}

fn private(from: &Person, message_id: i64, date: i64, content: Value) -> Value {
    let mut m = json!({
        "message_id": message_id,
        "from": from.json(json!({"is_bot": false, "language_code": "en"})),
        "chat": from.json(json!({"type": "private"})),
        "date": date,
    });
    merge(&mut m, content);
    m
}

fn merge(into: &mut Value, extra: Value) {
    let (Value::Object(into), Value::Object(extra)) = (into, extra) else { panic!("not an object") };
    into.extend(extra);
}

impl State {
    fn expire(&mut self) {
        let now = self.now;
        self.queue.retain(|q| q.expires > now);
    }

    fn push(&mut self, mut update: Value) -> i64 {
        let id = self.next_update;
        self.next_update += 1;
        let chat = &update["message"]["chat"];
        if let (Some("private"), Some(chat)) = (chat["type"].as_str(), chat["id"].as_i64()) {
            self.met.insert(chat);
        }
        let wanted = |allowed: &Vec<String>| {
            let fields = update.as_object().expect("update is an object");
            fields.keys().any(|kind| allowed.contains(kind))
        };
        if self.allowed.as_ref().is_none_or(wanted) {
            merge(&mut update, json!({"update_id": id}));
            self.queue.push_back(Queued { id, expires: self.now + DAY, update });
        }
        id
    }

    fn take_message_id(&mut self) -> i64 {
        self.next_message += 1;
        self.next_message - 1
    }

    /// Forgets what the offset confirms and returns the rest.
    fn take(&mut self, offset: i64, limit: usize) -> Vec<Value> {
        self.expire();
        // an offset far beyond the queue is ignored; that is how restarted ids get through
        if offset > 0 && offset <= self.next_update + 10 {
            self.queue.retain(|q| q.id >= offset);
        }
        self.queue.iter().take(limit).map(|q| q.update.clone()).collect()
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("fake state")
    }
}

async fn serve(listener: TcpListener, shared: Shared) {
    // dropped with this task, and every connection with it
    let mut open = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        shared.lock().connections += 1;
        let shared = shared.clone();
        open.spawn(async move {
            let service = service_fn(move |r| call(shared.clone(), r));
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

type Reply = Result<Response<Full<Bytes>>, io::Error>;

fn reply(status: u16, body: String) -> Reply {
    let r = Response::builder().status(status).header("content-type", "application/json");
    Ok(r.body(Full::from(body)).expect("reply"))
}

fn broken(b: Break) -> Reply {
    match b {
        // an error from the service closes the connection without a reply
        Break::Cut => Err(io::ErrorKind::ConnectionAborted.into()),
        Break::Reply { status, body } => reply(status, body),
    }
}

fn error(code: u16, description: &str) -> Reply {
    match Fault::error(code, description) {
        Fault::Before(b) | Fault::After(b) => broken(b),
        Fault::Pass => unreachable!("an error"),
    }
}

async fn call(shared: Shared, request: Request<Incoming>) -> Reply {
    let path = request.uri().path().to_owned();
    let form = request.headers().get("content-type").and_then(|v| v.to_str().ok()?.strip_prefix("multipart/form-data; boundary="))
        .map(str::to_owned);
    let body = request.into_body().collect().await.map_err(io::Error::other)?.to_bytes();
    if let Some((token, file)) = path.strip_prefix("/file/bot").and_then(|p| p.split_once('/')) {
        let mut s = shared.lock();
        if token != s.token {
            return error(401, "Unauthorized");
        }
        s.downloads.push(file.to_owned());
        // a fault queued for `download` breaks the file's own call
        if let Some(Fault::Before(b) | Fault::After(b)) = s.faults.get_mut("download").and_then(VecDeque::pop_front) {
            return broken(b);
        }
        if let Some(to) = s.redirect.take() {
            return Ok(Response::builder().status(302).header("location", to).body(Full::default()).expect("reply"));
        }
        return match file.strip_prefix("documents/").and_then(|id| s.files.get(id)) {
            Some(Some(bytes)) => Ok(Response::builder().status(200).body(Full::from(bytes.clone())).expect("reply")),
            _ => error(404, "Not Found"),
        };
    }
    let Some((token, method)) = path.strip_prefix("/bot").and_then(|p| p.split_once('/')) else {
        return error(404, "Not Found");
    };
    if token != shared.lock().token {
        return error(401, "Unauthorized");
    }
    let method = method.to_ascii_lowercase();
    let mut file = None;
    let params: Value = match form {
        Some(boundary) => {
            let Some((fields, document)) = read_form(&boundary, &body) else { return error(400, "Bad Request: form not read") };
            file = document;
            fields
        }
        None if body.is_empty() => json!({}),
        None => serde_json::from_slice(&body)?,
    };
    if method == "sendmessage" || method == "senddocument" {
        shared.lock().sends += 1;
        let chat_id = params["chat_id"].as_i64();
        shared.pass(|s| chat_id.is_some_and(|id| s.stalled.contains(&id))).await;
    }
    if method == "getme" {
        shared.pass(|s| s.check_stalled.as_deref() == Some(token)).await;
    }
    let fault = shared.lock().faults.get_mut(&method).and_then(VecDeque::pop_front);
    let after = match fault {
        Some(Fault::Before(b)) => {
            if method == "getupdates" {
                shared.record_poll(&params);
            }
            return broken(b);
        }
        Some(Fault::After(b)) => Some(b),
        Some(Fault::Pass) | None => None,
    };
    let done = match method.as_str() {
        "getme" => reply(200, ok(json!({"id": shared.lock().bot, "is_bot": true, "first_name": "Bridge", "username": "bridge_bot"}))),
        "getupdates" => get_updates(&shared, &params, after.is_some()).await,
        "sendmessage" => {
            let chat_id = params["chat_id"].as_i64();
            let done = send_message(&mut shared.lock(), params);
            shared.pass(|s| chat_id.is_some_and(|id| s.unanswered.contains(&id))).await;
            done
        }
        "getfile" => {
            let id = params["file_id"].as_str().unwrap_or_default();
            match shared.lock().files.get(id) {
                Some(Some(bytes)) => reply(200, ok(json!({"file_id": id, "file_size": bytes.len(), "file_path": format!("documents/{id}")}))),
                Some(None) => error(400, "Bad Request: file is too big"),
                None => error(400, "Bad Request: wrong file_id or the file is temporarily unavailable"),
            }
        }
        "senddocument" => {
            let chat_id = params["chat_id"].as_i64();
            let done = send_document(&mut shared.lock(), params, file);
            shared.pass(|s| chat_id.is_some_and(|id| s.unanswered.contains(&id))).await;
            done
        }
        _ => error(404, "Not Found: method not found"),
    };
    after.map_or(done, broken)
}

fn ok(result: Value) -> String {
    json!({"ok": true, "result": result}).to_string()
}

impl Shared {
    async fn pass(&self, stalled: impl Fn(&State) -> bool) {
        /// Counted out also when the caller hangs up.
        struct Held<'a>(&'a Shared);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                self.0.lock().held -= 1;
            }
        }
        self.lock().held += 1;
        let _held = Held(self);
        loop {
            let news = self.news.notified();
            tokio::pin!(news);
            news.as_mut().enable();
            if !stalled(&self.lock()) {
                return;
            }
            news.await;
        }
    }

    fn record_poll(&self, params: &Value) -> Poll {
        let poll = record_poll(&mut self.lock(), params);
        let watcher = self.watcher.lock().expect("watcher").clone();
        if let Some(watcher) = watcher {
            watcher(&poll);
        }
        poll
    }
}

fn record_poll(s: &mut State, params: &Value) -> Poll {
    let number = |key: &str, default| params[key].as_i64().unwrap_or(default);
    if let Some(kinds) = params["allowed_updates"].as_array() {
        s.allowed = Some(kinds.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect());
    }
    let poll = Poll {
        offset: params["offset"].as_i64(),
        limit: number("limit", 100).clamp(1, 100),
        timeout: number("timeout", 0).clamp(0, 50),
        allowed_updates: s.allowed.clone().unwrap_or_default(),
    };
    s.polls.push(poll.clone());
    poll
}

async fn get_updates(shared: &Shared, params: &Value, at_once: bool) -> Reply {
    let poll = shared.record_poll(params);
    let me = {
        let mut s = shared.lock();
        s.poller += 1;
        s.poller
    };
    shared.news.notify_waiters();
    let end = tokio::time::Instant::now() + Duration::from_secs(poll.timeout as u64);
    loop {
        let news = shared.news.notified();
        tokio::pin!(news);
        // registered before the look at the queue, or a push in between is missed
        news.as_mut().enable();
        {
            let mut s = shared.lock();
            if s.poller != me {
                return error(409, CONFLICT);
            }
            let updates = s.take(poll.offset.unwrap_or(0), poll.limit as usize);
            if !updates.is_empty() || at_once || tokio::time::Instant::now() >= end {
                return reply(200, ok(Value::Array(updates)));
            }
        }
        let _ = tokio::time::timeout_at(end, news).await;
    }
}

fn send_message(s: &mut State, params: Value) -> Reply {
    let (Some(chat_id), Some(text)) = (params["chat_id"].as_i64(), params["text"].as_str()) else {
        return error(400, "Bad Request: chat_id or text is missing");
    };
    let text = text.to_owned();
    if text.trim().is_empty() {
        return error(400, "Bad Request: message text is empty");
    }
    if text.encode_utf16().count() > 4096 {
        return error(400, "Bad Request: message is too long");
    }
    if !s.met.contains(&chat_id) {
        return error(400, "Bad Request: chat not found");
    }
    if s.blocked.contains(&chat_id) {
        return error(403, "Forbidden: bot was blocked by the user");
    }
    let message_id = s.take_message_id();
    let message = json!({
        "message_id": message_id,
        "chat": {"id": chat_id, "type": "private"},
        "date": s.now,
        "text": text,
    });
    s.sent.push(Sent { chat_id, message_id, text, params, file: None });
    reply(200, ok(message))
}

/// The fields of a form as an object, numbers and objects read as such, and its one file. Strict: this is what the bridge writes.
fn read_form(boundary: &str, body: &[u8]) -> Option<(Value, Option<Document>)> {
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let first = format!("--{boundary}\r\n");
    let last = format!("\r\n--{boundary}--\r\n");
    let between = format!("\r\n--{boundary}\r\n");
    let mut rest = body.strip_prefix(first.as_bytes())?.strip_suffix(last.as_bytes())?;
    let mut fields = serde_json::Map::new();
    let mut file = None;
    loop {
        let (part, more) = match find(rest, between.as_bytes()) {
            Some(at) => (&rest[..at], Some(&rest[at + between.len()..])),
            None => (rest, None),
        };
        let at = find(part, b"\r\n\r\n")?;
        let head = std::str::from_utf8(&part[..at]).ok()?;
        let content = &part[at + 4..];
        let mut lines = head.split("\r\n");
        let disposition = lines.next()?.strip_prefix("Content-Disposition: form-data; name=\"")?;
        match disposition.split_once("\"; filename=\"") {
            Some((name, filename)) => {
                let mime = lines.next()?.strip_prefix("Content-Type: ")?;
                if name != "document" || file.is_some() || lines.next().is_some() { return None; }
                file = Some((filename.strip_suffix('"')?.to_owned(), mime.to_owned(), content.to_vec()));
            }
            None => {
                let text = std::str::from_utf8(content).ok()?;
                if lines.next().is_some() { return None; }
                fields.insert(disposition.strip_suffix('"')?.to_owned(), serde_json::from_str(text).unwrap_or_else(|_| json!(text)));
            }
        }
        match more {
            Some(more) => rest = more,
            None => return Some((Value::Object(fields), file)),
        }
    }
}

fn send_document(s: &mut State, params: Value, file: Option<Document>) -> Reply {
    let (Some(chat_id), Some(file)) = (params["chat_id"].as_i64(), file) else {
        return error(400, "Bad Request: chat_id or document is missing");
    };
    if file.2.is_empty() {
        return error(400, "Bad Request: file must be non-empty");
    }
    if file.2.len() > 50_000_000 {
        return error(413, "Request Entity Too Large");
    }
    if !s.met.contains(&chat_id) {
        return error(400, "Bad Request: chat not found");
    }
    if s.blocked.contains(&chat_id) {
        return error(403, "Forbidden: bot was blocked by the user");
    }
    let message_id = s.take_message_id();
    let message = json!({
        "message_id": message_id,
        "chat": {"id": chat_id, "type": "private"},
        "date": s.now,
        "document": {"file_id": format!("sent-{message_id}"), "file_name": file.0, "mime_type": file.1, "file_size": file.2.len()},
    });
    s.sent.push(Sent { chat_id, message_id, text: String::new(), params, file: Some(file) });
    reply(200, ok(message))
}
