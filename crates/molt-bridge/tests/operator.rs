//! The real binary against the fakes, as an operator uses it.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use molt_bridge::testing::door::{self, key, FakeDoor};
use molt_bridge::testing::telegram::{Break, Fault, FakeTelegram, Person, BOT_ID, TOKEN};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};

const TOKEN_2: &str = "110201543:BBSecondTokenOfTheSameBotAfterRenewal";
const ANNA: i64 = 7_314_159_265;
const FIRST: &str = "Aurelia";
const LAST: &str = "Quarzstein";
const USERNAME: &str = "aurelia_q_77";
const QUESTION: &str = "Where is my turquoise parcel?";
const ANSWER: &str = "It waits in the vermilion hall.";
const MANY: usize = 100_000;

struct Bench {
    program: PathBuf,
    tmp: tempfile::TempDir,
    door: FakeDoor,
    telegram: FakeTelegram,
    /// Everything the binary printed, but for `customers`.
    printed: Vec<u8>,
}

struct Running {
    child: Child,
    log: PathBuf,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Running {
    fn log(&self) -> String {
        fs::read_to_string(&self.log).expect("log")
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).expect("signal");
    }

    async fn code(&mut self, within: Duration) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status.code().unwrap_or(-1);
            }
            assert!(start.elapsed() < within, "still running:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn stop(mut self) {
        self.signal(Signal::TERM);
        assert_eq!(self.code(Duration::from_secs(5)).await, 0, "{}", self.log());
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

impl Bench {
    async fn new() -> Bench {
        let (door, telegram) = (open_door("127.0.0.1:0").await, FakeTelegram::start().await);
        // a finished program, such as the one to release
        let program = std::env::var_os("BRIDGE").unwrap_or_else(|| env!("CARGO_BIN_EXE_molt-bridge").into()).into();
        let b = Bench { program, tmp: tempfile::tempdir().expect("tempdir"), door, telegram, printed: Vec::new() };
        b.configure(&b.door.origin(), &b.telegram.origin(), "off");
        b.write("token", TOKEN);
        b.write("api-key", &key(0));
        b
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.path(name), format!("{content}\n")).expect("write");
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o600)).expect("mode");
    }

    fn configure(&self, door: &str, telegram: &str, tor: &str) {
        self.write("config.toml", &format!(
            "door = \"{door}\"\ntelegram = \"{telegram}\"\ntor = \"{tor}\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n\
             [limits]\nper_minute = {MANY}\nper_hour = {MANY}\npolls_per_minute = {MANY}",
            self.path("data").display(), self.path("keys/store.key").display(),
        ));
    }

    /// More lines for the config, before its limits.
    fn also(&self, lines: &str) {
        let config = fs::read_to_string(self.path("config.toml")).expect("config");
        self.write("config.toml", &config.replace("[limits]", &format!("{lines}\n[limits]")));
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.program);
        c.arg("--config").arg(self.path("config.toml")).args(args).stdin(Stdio::null());
        c
    }

    async fn call(&self, args: &[&str], stdin: &str) -> Output {
        let (mut c, stdin) = (self.command(args), stdin.to_owned());
        // the fakes run on this thread
        tokio::task::spawn_blocking(move || {
            let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
            let _ = child.stdin.take().expect("stdin").write_all(stdin.as_bytes());
            child.wait_with_output().expect("output")
        })
        .await
        .expect("join")
    }

    async fn run(&mut self, args: &[&str]) -> Output {
        let out = self.call(args, "").await;
        if args[0] != "customers" {
            self.printed.extend([&out.stdout[..], &out.stderr[..]].concat());
        }
        out
    }

    async fn good(&mut self, args: &[&str]) -> String {
        let out = self.run(args).await;
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        String::from_utf8(out.stdout).expect("utf-8")
    }

    async fn bad(&mut self, args: &[&str], code: i32, says: &str) {
        let out = self.run(args).await;
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {said}");
        assert!(said.contains(says), "{args:?}: {said}");
        assert!(!said.contains('\u{2014}'), "{said}");
    }

    async fn setup(&mut self) -> String {
        let (token, api_key) = (self.path("token"), self.path("api-key"));
        let (token, api_key) = (token.to_string_lossy().into_owned(), api_key.to_string_lossy().into_owned());
        self.good(&["setup", "--token-file", &token, "--api-key-file", &api_key]).await
    }

    fn spawn(&self, name: &str, args: &[&str]) -> Running {
        let log = self.path(name);
        let child = self.command(args).stdout(Stdio::null()).stderr(fs::File::create(&log).expect("log")).spawn();
        Running { child: child.expect("spawn"), log }
    }

    async fn start(&self, name: &str) -> Running {
        let mut r = self.spawn(name, &["run"]);
        until("ready", || {
            assert!(r.child.try_wait().expect("wait").is_none(), "ended:\n{}", r.log());
            r.log().contains("event=ready")
        })
        .await;
        r
    }

    fn socket(&self) -> PathBuf {
        self.path("data/control.sock")
    }

    /// Bytes to the socket, and all it says.
    async fn raw(&self, bytes: &[u8]) -> String {
        let (socket, bytes) = (self.socket(), bytes.to_vec());
        tokio::task::spawn_blocking(move || {
            let mut s = UnixStream::connect(socket).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(15))).expect("timeout");
            // refused before it is read to its end
            let _ = s.write_all(&bytes);
            let mut said = String::new();
            BufReader::new(s).read_line(&mut said).expect("reply");
            said
        })
        .await
        .expect("join")
    }

    async fn ask(&mut self, request: Value) -> Value {
        let said = self.raw(format!("{request}\n").as_bytes()).await;
        if request["command"] != "customers" {
            self.printed.extend(said.as_bytes());
        }
        serde_json::from_str(&said).expect("json")
    }

    async fn status(&mut self) -> Value {
        self.ask(json!({"command": "status"})).await
    }

    async fn until_status(&mut self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let s = self.status().await;
            if done(&s) {
                return s;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}: {s}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn anna(&self) -> Person {
        Person { last_name: Some(LAST.into()), username: Some(USERNAME.into()), ..Person::new(ANNA, FIRST) }
    }

    async fn admit(&mut self) {
        let link = self.good(&["invite"]).await;
        self.redeem(&link).await;
    }

    async fn redeem(&mut self, link: &str) {
        let code = link.trim().strip_prefix("https://t.me/bridge_bot?start=").expect("link").to_owned();
        self.telegram.message(&self.anna(), &format!("/start {code}"));
        let start = Instant::now();
        while self.ask(json!({"command": "customers"})).await["customers"].as_array().expect("list").is_empty() {
            assert!(start.elapsed() < Duration::from_secs(20), "not admitted");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A message of the customer at the door, as its request id.
    async fn question(&mut self) -> String {
        let before = self.door.requests().len();
        self.telegram.message(&self.anna(), QUESTION);
        until("taken", || self.door.requests().len() > before).await;
        self.door.requests()[before].id.clone()
    }

    fn sent(&self) -> usize {
        self.telegram.sent().len()
    }
}

fn example(name: &str) -> Value {
    let examples: Value = serde_json::from_str(include_str!("capabilities.json")).expect("json");
    let all = examples["examples"].as_array().expect("examples");
    all.iter().find(|e| e["name"] == name).expect("an example")["body"].clone()
}

async fn open_door(addr: &str) -> FakeDoor {
    let door = FakeDoor::start_at(addr).await;
    door.set_report(Some(example("protection active")));
    door.set_poll_after(1);
    door.set_limits(door::Limits { per_minute: MANY, per_hour: MANY, polls_per_minute: MANY, ..Default::default() });
    door
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("dir");
    fs::set_permissions(to, fs::Permissions::from_mode(0o700)).expect("mode");
    for f in fs::read_dir(from).expect("read") {
        let f = f.expect("entry");
        if f.file_type().expect("type").is_file() {
            fs::copy(f.path(), to.join(f.file_name())).expect("copy");
        }
    }
}

fn find(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[tokio::test]
async fn a_whole_life_leaks_no_secret_no_name_and_no_text() {
    let mut b = Bench::new().await;
    let done = b.setup().await;
    assert!(done.contains("@bridge_bot"), "{done}");
    b.good(&["identity"]).await;
    let run = b.start("run.log").await;
    assert_eq!(fs::metadata(b.socket()).expect("socket").permissions().mode() & 0o777, 0o600);
    b.admit().await;

    let id = b.question().await;
    b.door.answer_with(&id, Some(ANSWER), None);
    until("answered", || b.sent() == 1).await;
    assert_eq!(b.telegram.sent()[0].text, ANSWER);

    // the reply to the send is lost
    b.telegram.fault("sendMessage", Fault::After(Break::Cut));
    let id = b.question().await;
    let answer = b.door.answer_with(&id, Some(ANSWER), None);
    let s = b.until_status("uncertain", |s| s["answers"]["uncertain"] == 1).await;
    assert!(b.switch_check().await[3]["detail"].as_str().expect("answers").contains("1 uncertain"));
    assert_eq!(s["uncertain"], json!([{"answer": answer, "part": 1, "parts": 1}]));
    let shown = b.good(&["status"]).await;
    assert!(shown.contains(&answer) && !shown.contains(&ANNA.to_string()), "{shown}");
    until("reported", || b.door.requests().iter().any(|r| r.json.as_ref().is_some_and(|j| j["kind"] == "delivery"))).await;
    b.good(&["resolve", &answer, "1", "sent"]).await;
    b.until_status("resolved", |s| s["answers"]["uncertain"] == 0).await;
    b.bad(&["resolve", &answer, "1", "sent"], 1, "not uncertain").await;
    assert_eq!(b.sent(), 2, "never repeated");

    b.door.renew(&key(1), Duration::ZERO);
    b.write("api-key-2", &key(1));
    let file = b.path("api-key-2").to_string_lossy().into_owned();
    b.good(&["new-key", "--api-key-file", &file]).await;
    b.question().await;
    assert_eq!(b.door.requests().last().expect("taken").key, key(1));

    b.telegram.set_token(TOKEN_2, BOT_ID);
    let out = b.call(&["new-token"], &format!("{TOKEN_2}\n")).await;
    assert!(out.status.success(), "{}", text(&out));
    b.printed.extend([out.stdout, out.stderr].concat());
    b.question().await;

    // only `customers` names anyone, and still no text
    let named = b.good(&["customers"]).await;
    assert!(named.contains(FIRST) && named.contains(USERNAME) && named.contains(&ANNA.to_string()), "{named}");
    let named = [named, b.good(&["customers", "--json"]).await].concat();
    for command in [&["status", "--json"][..], &["block", &ANNA.to_string()], &["unblock", &ANNA.to_string()]] {
        b.good(command).await;
    }
    let log = run.log.clone();
    run.stop().await;
    assert!(!b.socket().exists());

    let log = fs::read(log).expect("log");
    assert!(find(&log, "event=stopped"), "the whole log");
    let mut places = vec![("printed", b.printed.clone()), ("log", log)];
    for dir in ["data", "keys"] {
        for f in fs::read_dir(b.path(dir)).expect("dir") {
            places.push((dir, fs::read(f.expect("entry").path()).expect("read")));
        }
    }
    let secret = |t: &str| t.split([':', '_']).next_back().expect("part").to_owned();
    let secrets = [TOKEN.to_owned(), TOKEN_2.into(), secret(TOKEN), secret(TOKEN_2), key(0), key(1), secret(&key(0)), secret(&key(1))];
    let texts = [QUESTION, "turquoise", ANSWER, "vermilion"].map(str::to_owned);
    let names = [FIRST, LAST, USERNAME, &ANNA.to_string()].map(str::to_owned);
    for (place, bytes) in &places {
        assert!(*place != "printed" || find(bytes, "bridge_bot"), "nothing was kept");
        for needle in secrets.iter().chain(&texts).chain(&names) {
            // the operator typed the id of `block`; its reply does not repeat it
            assert!(!find(bytes, needle), "{needle} in {place}");
        }
        assert!(!find(bytes, "/bot") && !find(bytes, "getMe"), "a path in {place}");
    }
    for needle in secrets.iter().chain(&texts) {
        assert!(!find(named.as_bytes(), needle), "{needle} in customers");
    }
}

impl Bench {
    /// The door has `key(n)` from now on, and the bridge is told.
    async fn renew(&mut self, n: u8) {
        self.door.renew(&key(n), Duration::ZERO);
        self.new_key(n).await;
    }

    async fn new_key(&mut self, n: u8) -> String {
        self.write("next", &key(n));
        let file = self.path("next").to_string_lossy().into_owned();
        self.good(&["new-key", "--api-key-file", &file]).await
    }

    /// The one undecided message, once it goes from the first to the second key.
    async fn undecided(&mut self, keys: &str) -> String {
        let s = self.until_status(keys, |s| s["undecided"][0]["keys"] == keys).await;
        s["undecided"][0]["message"].as_str().expect("id").to_owned()
    }

    /// The keys a message's body arrived with, one per try.
    fn tries(&self, message: &str) -> Vec<String> {
        let calls = self.door.calls().into_iter().filter(|c| c.path == "/v1/requests" && find(&c.body, message));
        calls.map(|c| c.key).collect()
    }
}

#[tokio::test]
async fn a_message_in_doubt_is_the_operators_decision() {
    use door::{Point::{After, Before}, Route::Submit};
    let mut b = Bench::new().await;
    b.setup().await;
    b.good(&["identity"]).await;
    let run = b.start("run.log").await;
    b.admit().await;

    // taken, but the key dies before the reply, which is lost
    let mut held = b.door.barrier(Submit, After);
    b.telegram.message(&b.anna(), QUESTION);
    held.reached().await;
    b.renew(1).await;
    drop(held);
    let m = b.undecided("1-2").await;
    assert!(b.switch_check().await[3]["detail"].as_str().expect("answers").contains("1 undecided"));
    assert!(b.good(&["status"]).await.contains(&format!("{m} 1-2")));
    b.bad(&["decide", &m, "1-1", "again"], 1, "1-2").await;
    assert_eq!(b.tries(&m), [key(0)]);
    assert!(b.good(&["decide", &m, "1-2", "again"]).await.contains("twice"));
    b.until_status("sent again", |s| s["messages"]["open"] == 1).await;
    assert_eq!(b.tries(&m), [key(0), key(1)]);
    assert_eq!(b.door.requests().len(), 1, "the door knew it");
    b.bad(&["decide", &m, "1-2", "again"], 1, "not undecided").await;

    // lost under one key, sent again, lost under the next one
    let mut held = b.door.barrier(Submit, Before);
    b.telegram.message(&b.anna(), QUESTION);
    held.reached().await;
    b.renew(2).await;
    drop(held);
    let m = b.undecided("2-3").await;
    let mut held = b.door.barrier(Submit, Before);
    b.good(&["decide", &m, "2-3", "again"]).await;
    held.reached().await;
    b.renew(3).await;
    drop(held);
    b.undecided("3-4").await;
    // the word on the first try says nothing about the second
    for what in ["again", "close"] {
        b.bad(&["decide", &m, "2-3", what], 1, "3-4").await;
    }
    assert_eq!(b.status().await["messages"]["undecided"], 1);
    b.good(&["decide", &m, "3-4", "close"]).await;
    b.until_status("closed", |s| s["messages"]["undecided"] == 0).await;
    b.bad(&["decide", "tg1:00", "1-2", "close"], 1, "unknown message").await;
    run.stop().await;
    assert_eq!(b.tries(&m), [key(1), key(2)]);
    assert!(b.door.requests().iter().all(|r| r.idempotency_key != m));
}

#[tokio::test]
async fn a_repeated_resolve_does_not_decide_the_next_part() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    b.admit().await;
    let request = b.question().await;
    for _ in 0..2 {
        b.telegram.fault("sendMessage", Fault::After(Break::Cut));
    }
    let answer = b.door.answer_with(&request, Some(&format!("{} {}", "a".repeat(4000), "b".repeat(4000))), None);
    b.until_status("the first", |s| s["uncertain"][0]["part"] == 1).await;
    b.bad(&["resolve", &answer, "2", "sent"], 1, "not uncertain").await;
    b.good(&["resolve", &answer, "1", "sent"]).await;
    b.until_status("the second", |s| s["uncertain"][0]["part"] == 2).await;
    b.bad(&["resolve", &answer, "1", "sent"], 1, "not uncertain").await;
    b.bad(&["settle", &answer], 1, "no failure").await;
    assert_eq!(b.status().await["uncertain"], json!([{"answer": answer, "part": 2, "parts": 2}]));
    run.stop().await;
}

#[tokio::test]
async fn renewals_do_not_overtake_each_other() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    let hour = Duration::from_secs(3600);
    b.door.renew(&key(1), hour);
    b.door.set_slow(Duration::from_secs(2));
    b.write("one", &key(1));
    b.write("two", &key(2));
    let (one, two) = (b.path("one").to_string_lossy().into_owned(), b.path("two").to_string_lossy().into_owned());
    let first = b.command(&["new-key", "--api-key-file", &one]).stderr(Stdio::null()).stdout(Stdio::null()).spawn();
    let mut first = Running { child: first.expect("spawn"), log: run.log.clone() };
    until("the first check", || b.door.calls().iter().any(|c| c.key == key(1))).await;
    b.door.renew(&key(2), hour);
    b.bad(&["new-key", "--api-key-file", &two], 1, "renewal is running").await;
    assert_eq!(first.code(Duration::from_secs(10)).await, 0);
    b.door.set_slow(Duration::ZERO);
    b.new_key(2).await;
    assert!(b.new_key(2).await.contains("already in use"));
    // still good at the door, but older
    b.bad(&["new-key", "--api-key-file", &one], 1, "replaced").await;
    let renewed = |log: &str| log.lines().filter(|l| l.contains("event=key_renewed")).count();
    assert_eq!(renewed(&run.log()), 2);
    run.stop().await;
}

#[tokio::test]
async fn a_failure_the_dao_cannot_be_told_of_is_settled_by_the_operator() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.good(&["identity"]).await;
    let run = b.start("run.log").await;
    b.admit().await;
    let request = b.question().await;
    b.telegram.fault("sendMessage", Fault::error(400, "Bad Request: chat not found"));
    b.door.fault(door::Route::Submit, door::Fault::refusal(409, "conflict", None));
    let answer = b.door.answer(&request);
    let s = b.until_status("untold", |s| s["untold"] == json!([answer])).await;
    assert_eq!(s["answers"]["failed"], 1);
    assert!(b.good(&["status"]).await.contains("the DAO does not know"));
    b.bad(&["remove", &ANNA.to_string()], 1, "does not know").await;
    for outcome in ["sent", "failed"] {
        b.bad(&["resolve", &answer, "1", outcome], 1, "not uncertain").await;
    }
    b.good(&["settle", &answer]).await;
    b.bad(&["settle", &answer], 1, "no failure").await;
    let confirmed = format!("/v1/queue/{answer}/confirm");
    until("confirmed", || b.door.calls().iter().any(|c| c.path == confirmed)).await;
    b.until_status("settled", |s| s["untold"] == json!([]) && s["answers"]["unconfirmed"] == 0).await;
    b.good(&["remove", &ANNA.to_string()]).await;
    run.stop().await;
}

#[tokio::test]
async fn customers_are_blocked_and_removed() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.good(&["identity"]).await;
    let run = b.start("run.log").await;
    b.admit().await;
    let anna = ANNA.to_string();
    let request = b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 1).await;
    b.bad(&["remove", &anna], 1, "open at the DAO").await;
    b.good(&["block", &anna]).await;
    assert!(b.good(&["customers"]).await.contains("blocked"));
    let answer = b.door.answer(&request);
    b.until_status("held", |s| s["held"]["customer_blocked"] == 1).await;
    assert_eq!(b.sent(), 0);
    // arrived, but the bridge does not know yet
    b.telegram.stall_reply(ANNA, true);
    b.good(&["unblock", &anna]).await;
    until("sent", || b.sent() == 1).await;
    b.bad(&["remove", &anna], 1, "being sent").await;
    b.telegram.stall_reply(ANNA, false);
    until("confirmed", || b.door.confirmed().contains(&answer)).await;
    b.until_status("confirmed", |s| s["answers"]["unconfirmed"] == 0).await;
    b.good(&["remove", &anna]).await;
    assert!(!b.good(&["customers"]).await.contains(&anna));
    b.bad(&["block", &anna], 1, "unknown customer").await;
    b.bad(&["resolve", &answer, "1", "failed"], 1, "unknown answer").await;
    b.bad(&["settle", &answer], 1, "unknown answer").await;
    run.stop().await;
}

#[tokio::test]
async fn setup_reads_stdin_and_takes_no_secret_as_an_argument() {
    let mut b = Bench::new().await;
    let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(0))).await;
    assert!(out.status.success(), "{}", text(&out));
    for args in [&["new-token", TOKEN][..], &["new-key", &key(0)], &["setup", "--token", TOKEN]] {
        let out = b.run(args).await;
        assert_eq!(out.status.code(), Some(2));
        assert!(!text(&out).contains(TOKEN) && !text(&out).contains(&key(0)), "{}", text(&out));
    }
}

#[tokio::test]
async fn setup_leaves_nothing_behind_when_a_check_fails() {
    let mut b = Bench::new().await;
    let out = b.call(&["setup"], &format!("{TOKEN_2}\n{}\n", key(0))).await;
    assert!(text(&out).contains("token refused"), "{}", text(&out));
    let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(5))).await;
    assert!(text(&out).contains("API key refused"), "{}", text(&out));
    assert!(!b.path("data").exists() && !b.path("keys").exists());
    b.bad(&["run"], 2, "setup").await;
}

#[tokio::test]
async fn setup_refuses_another_bot_and_another_key_id() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.setup().await;
    let other_key = key(0).replace(door::KEY_ID, "fedcba9876543210");
    b.door.renew(&other_key, Duration::ZERO);
    let out = b.call(&["setup"], &format!("{TOKEN}\n{other_key}\n")).await;
    assert!(!out.status.success() && text(&out).contains("another id"), "{}", text(&out));
    b.door.renew(&key(0), Duration::ZERO);
    let other_bot = "77:AnotherBotsToken";
    b.telegram.set_token(other_bot, 77);
    let out = b.call(&["setup"], &format!("{other_bot}\n{}\n", key(0))).await;
    assert!(!out.status.success() && text(&out).contains("another bot"), "{}", text(&out));
    b.telegram.set_token(TOKEN, BOT_ID);
    b.start("run.log").await.stop().await;
}

#[tokio::test]
async fn errors_in_the_config_are_named_without_its_values() {
    let mut b = Bench::new().await;
    let good = fs::read_to_string(b.path("config.toml")).expect("config");
    let cases = [
        (good.replace("[limits]", "bot_token = \"77:hidden\"\n[limits]"), "unknown field `bot_token`"),
        (good.replace("per_minute", "per_second"), "unknown field `per_second`"),
        (good.replace(&format!("polls_per_minute = {MANY}"), "polls_per_minute = 2"), "at least 3"),
        (good.replace(&format!("per_hour = {MANY}"), "per_hour = 0"), "per_hour"),
        (good.replace("[limits]", "[limits]\nopen = 1"), "at least 2"),
        (good.replace(&format!("per_hour = {MANY}"), "per_hour = \"77:hidden\""), "line 8"),
        (good.replace("tor = \"off\"\n", ""), "missing field `tor`"),
        (good.replace("tor = \"off\"", "tor = \"localhost:9050\""), "tor"),
        (good.replace(&b.door.origin(), "http://192.0.2.1:4050"), "loopback"),
        (good.replace(&b.door.origin(), "http://localhost:4050"), "loopback"),
        (good.replace(&b.telegram.origin(), "https://77.hidden.example"), "telegram"),
        (good.replace("tor = \"off\"", "tor = \"127.0.0.1:9050\""), "telegram"),
        (good.replace(&format!("{}/data", b.tmp.path().display()), "data"), "data_dir"),
        ("77:hidden".into(), "line 1"),
    ];
    for (config, says) in cases {
        assert_ne!(config, good, "{says}");
        b.write("config.toml", &config);
        for command in ["run", "setup", "status"] {
            b.bad(&[command], 2, says).await;
        }
    }
    assert!(!find(&b.printed, "hidden"));
    fs::write(b.path("config.toml"), b"\xff").expect("write");
    b.bad(&["status"], 2, "config").await;
    // it may come back, as with a mount
    fs::remove_file(b.path("config.toml")).expect("remove");
    b.bad(&["status"], 1, "config").await;
}

#[tokio::test]
async fn garbage_and_too_much_input_change_nothing() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    let garbage: [&[u8]; 6] = [
        b"\n", b"\xff\x00\xfe\n", b"[]\n", b"{\"command\":\"nothing\"}\n",
        b"{\"command\":\"block\",\"customer\":\"77:hidden\"}\n", b"{\"command\":\"status\",\"more\":1}\n",
    ];
    for bytes in garbage {
        let said: Value = serde_json::from_str(&b.raw(bytes).await).expect("json");
        assert_eq!(said, json!({"ok": false, "error": "malformed request"}), "{bytes:?}");
    }
    let said = b.raw(&vec![b'x'; 1 << 20]).await;
    assert!(said.contains("too large"), "{said}");
    // one that never finishes holds nobody up and is cut
    let start = Instant::now();
    let idle = b.raw(b"{\"command\"");
    let quick = b.raw(b"{\"command\":\"status\"}\n");
    let (idle, quick) = tokio::join!(idle, async { (quick.await, start.elapsed()) });
    assert!(quick.0.contains("\"ok\":true") && quick.1 < Duration::from_secs(3), "{quick:?}");
    assert!(idle.contains("too slow") && start.elapsed() < Duration::from_secs(10), "{idle}");
    assert!(!run.log().contains("hidden"));
    run.stop().await;
}

#[tokio::test]
async fn a_second_instance_is_refused_and_a_stale_socket_replaced() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.bad(&["status"], 1, "not running").await;
    let mut run = b.start("run.log").await;
    b.bad(&["run"], 1, "already running").await;
    b.bad(&["setup"], 1, "already running").await;
    assert_eq!(b.status().await["ok"], true, "the first one still answers");
    run.signal(Signal::KILL);
    run.code(Duration::from_secs(5)).await;
    assert!(fs::symlink_metadata(b.socket()).expect("left behind").file_type().is_socket());
    b.bad(&["status"], 1, "not running").await;
    let run = b.start("again.log").await;
    b.good(&["status"]).await;
    run.stop().await;
    fs::write(b.socket(), "a file").expect("write");
    b.bad(&["run"], 2, "socket").await;
    assert_eq!(fs::read(b.socket()).expect("kept"), b"a file");
}

/// `run`, asked to end before it could read its config, and then given it.
async fn stopped_before_its_config(b: &Bench) -> String {
    let path = b.path("config.toml");
    let config = fs::read(&path).expect("config");
    fs::remove_file(&path).expect("remove");
    // a read of it waits for the writer
    assert!(Command::new("mkfifo").arg(&path).status().expect("mkfifo").success());
    let mut run = b.spawn("run.log", &["run"]);
    let status = format!("/proc/{}/status", run.child.id());
    until("a handler for SIGTERM", || {
        let status = fs::read_to_string(&status).expect("status");
        let caught = status.lines().find_map(|l| l.strip_prefix("SigCgt:")).expect("caught");
        u64::from_str_radix(caught.trim(), 16).expect("mask") & (1 << 14) != 0
    }).await;
    run.signal(Signal::TERM);
    fs::write(&path, &config).expect("write");
    assert_eq!(run.code(Duration::from_secs(20)).await, 0, "{}", run.log());
    fs::remove_file(&path).expect("remove");
    fs::write(&path, config).expect("write");
    assert!(!run.log().contains("event=ready"), "too late:\n{}", run.log());
    assert!(b.telegram.polls().is_empty() && b.door.submits().is_empty());
    run.log()
}

/// As the first process of a container a signal without a handler would be ignored.
#[tokio::test]
async fn a_stop_before_the_config_is_read_ends_with_0() {
    let mut b = Bench::new().await;
    b.setup().await;
    assert_eq!(stopped_before_its_config(&b).await, "level=info event=stopped\n");
}

#[tokio::test]
async fn a_stop_cuts_the_making_of_the_index_short() {
    let mut b = Bench::new().await;
    b.setup().await;
    let db = redb::Database::open(b.path("data/bridge.redb")).expect("open");
    let tx = db.begin_write().expect("write");
    tx.delete_table(redb::TableDefinition::<&[u8], &[u8]>::new("totals")).expect("drop");
    tx.commit().expect("commit");
    db.close().expect("close");

    let log = stopped_before_its_config(&b).await;
    assert!(log.starts_with("level=info event=making_index_stopped done=") && log.lines().count() == 1, "{log}");
    assert_eq!(b.doctor(true, 0).await["index"]["detail"], "made anew at the next start");
    b.start("again.log").await.stop().await;
    assert_eq!(b.doctor(true, 0).await["index"]["detail"], "matches the messages");
}

#[tokio::test]
async fn a_stop_during_a_send_is_bounded_and_leaves_it_uncertain() {
    let mut b = Bench::new().await;
    b.setup().await;
    let mut run = b.start("run.log").await;
    b.admit().await;
    b.telegram.stall(ANNA, true);
    let request = b.question().await;
    let answer = b.door.answer(&request);
    until("a send at Telegram", || b.telegram.held() == 1).await;
    run.signal(Signal::INT);
    assert_eq!(run.code(Duration::from_secs(28)).await, 0, "{}", run.log());
    // else the fake may still take it
    until("hung up", || b.telegram.held() == 0).await;
    b.telegram.stall(ANNA, false);
    let run = b.start("again.log").await;
    let s = b.status().await;
    assert_eq!(s["uncertain"][0]["answer"], json!(answer));
    b.good(&["resolve", &answer, "1", "failed"]).await;
    run.stop().await;
    assert_eq!(b.sent(), 0);
}

#[tokio::test]
async fn a_send_that_ends_during_a_stop_counts() {
    let mut b = Bench::new().await;
    b.setup().await;
    let mut run = b.start("run.log").await;
    b.admit().await;
    b.telegram.stall(ANNA, true);
    let request = b.question().await;
    b.door.answer(&request);
    until("a send at Telegram", || b.telegram.held() == 1).await;
    run.signal(Signal::TERM);
    until("stopping", || run.log().contains("event=stopping")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(run.child.try_wait().expect("wait").is_none(), "it waits for the send");
    b.telegram.stall(ANNA, false);
    assert_eq!(run.code(Duration::from_secs(5)).await, 0, "{}", run.log());
    let run = b.start("again.log").await;
    let s = b.until_status("confirmed", |s| s["answers"]["unconfirmed"] == 0).await;
    assert_eq!((&s["answers"]["uncertain"], &s["answers"]["waiting"]), (&json!(0), &json!(0)));
    run.stop().await;
    assert_eq!(b.sent(), 1);
}

#[tokio::test]
async fn it_starts_without_telegram_and_door_and_goes_on_once_they_are_there() {
    let mut b = Bench::new().await;
    b.setup().await;
    let (door, telegram) = (TcpListener::bind("127.0.0.1:0").expect("bind"), TcpListener::bind("127.0.0.1:0").expect("bind"));
    let origin = |l: &TcpListener| format!("http://{}", l.local_addr().expect("addr"));
    let (at_door, at_telegram) = (origin(&door), origin(&telegram));
    drop((door, telegram));
    b.configure(&at_door, &at_telegram, "off");
    let run = b.start("run.log").await;
    let s = b.until_status("both down", |s| s["waits"].as_array().is_some_and(|w| w.len() >= 2)).await;
    assert_eq!((&s["telegram"]["last_contact"], &s["door"]["last_contact"]), (&Value::Null, &Value::Null));
    assert!(b.good(&["status"]).await.contains("connection failed"));
    // the link needs no Telegram: the name is known since the setup
    b.bad(&["invite"], 1, "--unproven").await;
    let link = b.good(&["invite", "--valid", "2h", "--unproven"]).await;
    forward(&at_telegram, &b.telegram.origin()).await;
    b.door = open_door(at_door.strip_prefix("http://").expect("http")).await;
    b.redeem(&link).await;
    b.question().await;
    let start = Instant::now();
    let s = loop {
        let s = b.status().await;
        if s["waits"] == json!([]) && s["door"]["last_contact"].is_i64() {
            break s;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{s}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(s["telegram"]["last_contact"].is_i64() && s["door"]["last_contact"].is_i64());
    run.stop().await;
}

/// A listener at `from` that leads to `to`.
async fn forward(from: &str, to: &str) {
    let listener = tokio::net::TcpListener::bind(from.strip_prefix("http://").expect("http")).await.expect("bind");
    let to = to.strip_prefix("http://").expect("http").to_owned();
    tokio::spawn(async move {
        while let Ok((mut a, _)) = listener.accept().await {
            let mut b = tokio::net::TcpStream::connect(&to).await.expect("fake");
            tokio::spawn(async move { tokio::io::copy_bidirectional(&mut a, &mut b).await });
        }
    });
}

#[tokio::test]
async fn another_bot_behind_the_token_ends_the_run() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.telegram.set_token(TOKEN, 77);
    let mut run = b.spawn("run.log", &["run"]);
    assert_eq!(run.code(Duration::from_secs(10)).await, 2);
    assert!(run.log().contains("another bot"), "{}", run.log());
}

#[tokio::test]
async fn nothing_is_sent_before_the_bot_is_known_to_be_the_same() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    b.admit().await;
    b.telegram.fault("sendMessage", Fault::retry_after(3600));
    let request = b.question().await;
    let answer = b.door.answer(&request);
    until("put off", || run.log().contains("event=not_sent")).await;
    b.until_status("waits", |s| s["answers"]["waiting"] == 1).await;
    run.stop().await;

    b.telegram.set_token(TOKEN, 77);
    b.telegram.stall_check(true);
    let calls = b.door.calls().len();
    let mut run = b.start("again.log").await;
    until("getMe", || b.telegram.held() == 1).await;
    // the door has said that the answer still holds
    until("the queue", || b.door.calls()[calls..].iter().filter(|c| c.path.starts_with("/v1/queue")).count() > 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.status().await["answers"]["waiting"], 1, "{answer}");
    b.telegram.stall_check(false);
    assert_eq!(run.code(Duration::from_secs(10)).await, 2);
    assert_eq!(b.sent(), 0);

    b.telegram.set_token(TOKEN, BOT_ID);
    let run = b.start("same.log").await;
    until("sent", || b.sent() == 1).await;
    run.stop().await;
}

#[tokio::test]
async fn a_restored_or_copied_state_starts_only_when_told() {
    let mut b = Bench::new().await;
    b.setup().await;
    let data = b.path("data");
    let backup = b.path("backup");
    b.start("one.log").await.stop().await;
    copy(&data, &backup);
    let run = b.start("two.log").await;
    // no restart in between: the commits count
    b.admit().await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    run.stop().await;
    b.start("three.log").await.stop().await;

    fs::remove_dir_all(&data).expect("remove");
    copy(&backup, &data);
    for _ in 0..3 {
        b.bad(&["run"], 2, "--accept-restored-state").await;
        b.bad(&["setup"], 2, "--accept-restored-state").await;
    }
    let r = b.spawn("accepted.log", &["run", "--accept-restored-state"]);
    until("ready", || r.log().contains("event=ready")).await;
    r.stop().await;
    b.start("four.log").await.stop().await;
    // what was made before is not newer than what goes on now
    fs::remove_dir_all(&data).expect("remove");
    copy(&backup, &data);
    b.bad(&["run"], 2, "--accept-restored-state").await;

    // a copy elsewhere has no marker
    fs::remove_file(b.path("keys/store.key.state")).expect("marker");
    b.bad(&["run"], 2, "--accept-restored-state").await;
    fs::remove_file(b.path("keys/store.key")).expect("key");
    b.bad(&["run"], 2, "key file is missing").await;
}

/// Speaks SOCKS5 far enough to see the target, then refuses it.
fn proxy(at: &str) -> (SocketAddr, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind(at).expect("bind");
    let (seen, targets) = std::sync::mpsc::channel();
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let mut s = s.expect("accept");
            let mut buf = [0u8; 512];
            let mut read = |s: &mut std::net::TcpStream, n: usize| { s.read_exact(&mut buf[..n]).expect("read"); buf[..n].to_vec() };
            let n = read(&mut s, 2)[1];
            read(&mut s, n.into());
            s.write_all(&[5, 0]).expect("method");
            let head = read(&mut s, 5);
            let name = read(&mut s, usize::from(head[4]) + 2);
            let _ = s.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]);
            let (name, port) = name.split_at(name.len() - 2);
            let port = u16::from_be_bytes([port[0], port[1]]);
            if seen.send(format!("{}:{port}", String::from_utf8_lossy(name))).is_err() {
                return;
            }
        }
    });
    (addr, targets)
}

#[tokio::test]
async fn with_tor_every_call_to_telegram_goes_over_it() {
    let mut b = Bench::new().await;
    b.setup().await;
    let (addr, targets) = proxy("127.0.0.1:0");
    b.configure(&b.door.origin(), "https://api.telegram.org", &addr.to_string());
    let run = b.start("run.log").await;
    let next = || targets.try_iter().next();
    let mut target = None;
    until("getMe over Tor", || { target = next(); target.is_some() }).await;
    assert_eq!(target.as_deref(), Some("api.telegram.org:443"));
    b.bad(&["new-token", "--token-file", &b.path("token").to_string_lossy()], 1, "Tor proxy refused").await;
    assert!(next().is_some_and(|t| t == "api.telegram.org:443"));
    assert!(b.status().await["telegram"]["last_contact"].is_null());
    run.stop().await;
}

#[tokio::test]
async fn tor_away_is_named_and_tried_again() {
    let mut b = Bench::new().await;
    b.setup().await;
    let at = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").to_string();
    b.configure(&b.door.origin(), "https://api.telegram.org", &at);
    let run = b.start("run.log").await;
    let s = b.until_status("waits", |s| s["waits"].as_array().is_some_and(|w| !w.is_empty())).await;
    let shown = b.good(&["status"]).await;
    assert!(shown.contains("Tor") && s["door"]["last_contact"].is_i64(), "{shown}");
    let (_, targets) = proxy(&at);
    until("over Tor", || targets.try_iter().next().is_some()).await;
    run.stop().await;
}

#[tokio::test]
async fn a_refused_removal_changes_nothing_and_a_discard_says_what_goes() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    b.admit().await;
    let anna = ANNA.to_string();
    // a third one waits: a customer has two open requests at most
    let open = [b.question().await, b.question().await];
    b.telegram.message(&b.anna(), QUESTION);
    b.until_status("the third", |s| s["messages"]["new"] == 1 && s["messages"]["open"] == 2).await;
    b.bad(&["remove", &anna, "--discard"], 1, "open at the DAO").await;
    b.good(&["block", &anna]).await;
    let answers = open.map(|id| b.door.answer(&id));
    let mut before = b.until_status("held", |s| s["held"]["customer_blocked"] == 3).await;
    b.bad(&["remove", &anna], 1, "--discard").await;
    let mut after = b.status().await;
    for what in ["messages", "answers", "held"] {
        // the clock goes on between the two
        for s in [&mut before, &mut after] {
            s[what].as_object_mut().expect("counts").remove("oldest_waiting_s");
        }
        assert_eq!(before[what], after[what]);
    }
    let said = b.good(&["remove", &anna, "--discard"]).await;
    assert!(said.contains("1 message") && said.contains("2 answers") && said.contains("again"), "{said}");
    b.bad(&["remove", &anna, "--discard"], 1, "does not know").await;
    // it gets one report at a time, the next once it has answered
    let mut answered = std::collections::HashSet::new();
    until("the DAO knows", || {
        let reports = b.door.requests().into_iter().filter(|r| r.json.as_ref().is_some_and(|j| j["kind"] == "delivery"));
        for r in reports.filter(|r| answered.insert(r.id.clone())) {
            b.door.answer(&r.id);
        }
        answers.iter().all(|a| b.door.confirmed().contains(a))
    })
    .await;
    b.until_status("confirmed", |s| s["answers"]["unconfirmed"] == 0).await;
    b.good(&["remove", &anna]).await;
    assert!(!b.good(&["customers"]).await.contains(&anna));
    run.stop().await;
    assert_eq!(b.sent(), 0);
}

#[tokio::test]
async fn a_block_says_what_it_does_not_hold() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    b.admit().await;
    let mut held = b.door.barrier(door::Route::Submit, door::Point::Before);
    b.telegram.message(&b.anna(), QUESTION);
    held.reached().await;
    assert!(b.good(&["block", &ANNA.to_string()]).await.contains("on its way"));
    let s = b.status().await;
    assert_eq!(s["blocked_on_the_way"], 1);
    assert!(b.good(&["status"]).await.contains("on its way"));
    drop(held);
    until("taken", || b.door.requests().len() == 1).await;
    b.until_status("open", |s| s["blocked_on_the_way"] == 0).await;
    run.stop().await;
}

#[tokio::test]
async fn status_counts_what_waits_for_an_unknown_request() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    assert_eq!(b.status().await["shelf"], json!({"waiting": 0, "full": false}));
    assert!(!b.good(&["status"]).await.contains("shelf"));
    b.door.message(Some(&"f".repeat(64)));
    let s = b.until_status("on the shelf", |s| s["shelf"]["waiting"] == 1).await;
    assert_eq!((&s["shelf"]["full"], &s["unclaimed"]), (&json!(false), &json!([])));
    assert!(b.good(&["status"]).await.contains("shelf      1 from the DAO to an unknown request"));
    run.stop().await;
}

#[tokio::test]
async fn paths_that_fall_together_are_refused_before_anything_is_written() {
    let mut b = Bench::new().await;
    let good = fs::read_to_string(b.path("config.toml")).expect("config");
    std::os::unix::fs::symlink(b.tmp.path(), b.path("link")).expect("link");
    fs::create_dir(b.path("keys")).expect("dir");
    let (store_key, dir) = (b.path("keys/store.key"), b.tmp.path().display().to_string());
    let store_key = store_key.display();
    for line in [
        format!("marker_file = \"{store_key}\""),
        format!("marker_file = \"{dir}/link/keys/store.key\""),
        format!("marker_file = \"{dir}/keys/none/../store.key\""),
        format!("socket = \"{store_key}\""),
        format!("socket = \"{store_key}.state\""),
        format!("marker_file = \"{dir}/config.toml\""),
        format!("marker_file = \"{dir}/data/marker\""),
    ] {
        b.write("config.toml", &good);
        b.also(&line);
        let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(0))).await;
        assert_eq!(out.status.code(), Some(2), "{line}: {}", text(&out));
        assert!(!b.path("data").exists() && !b.path("keys/store.key").exists(), "{line}");
    }
    // a link to a directory that setup would make
    fs::remove_dir(b.path("keys")).expect("remove");
    std::os::unix::fs::symlink(b.path("keys"), b.path("alias")).expect("link");
    b.write("config.toml", &good);
    b.also(&format!("marker_file = \"{dir}/alias/store.key\""));
    let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(0))).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!b.path("data").exists() && !b.path("keys/store.key").exists());
    // nor is a file of somebody else's replaced
    b.write("precious", "mine");
    b.write("config.toml", &good);
    b.also(&format!("marker_file = \"{dir}/precious\""));
    let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(0))).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert_eq!(fs::read(b.path("precious")).expect("kept"), b"mine\n");
    assert!(!b.path("data").exists());
    b.write("config.toml", &good);
    b.setup().await;
}

fn damage_leaf(path: &Path, table: &str) {
    let rows = sealed_rows(path);
    let (_, key) = rows.keys().find(|(t, _)| t == table).expect("row");
    let mut bytes = fs::read(path).expect("file");
    // A one-record redb leaf has two end offsets before its key. Make the value run off the page.
    let mut changed = false;
    for page in bytes.chunks_exact_mut(4096) {
        if page[12..].starts_with(key) {
            page[8..12].fill(0xff);
            changed = true;
        }
    }
    assert!(changed);
    fs::write(path, bytes).expect("damage");
}

#[tokio::test]
async fn damage_at_open_is_an_operator_error() {
    let mut b = Bench::new().await;
    b.setup().await;
    damage_leaf(&b.path("data/bridge.redb"), "totals");
    assert_eq!(b.switch_check().await[0]["result"], "failed");
    let out = b.run(&["run"]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(find(&out.stderr, "store: database: DB corrupted"));
    assert!(!find(&out.stderr, "panicked") && !find(&out.stderr, "backtrace"));
}

fn add_anna(b: &Bench) {
    use molt_bridge::store::{Customer, CustomerState, Private, Profile, Store, TelegramId};
    let store = Store::open(&b.path("data"), &b.path("keys/store.key")).expect("open");
    let profile = Profile { first_name: Private::new(FIRST), last_name: None, username: None };
    store.add_customer(&Customer { user_id: TelegramId(ANNA), state: CustomerState::Active, profile }).expect("add");
}

#[tokio::test]
async fn a_late_panic_is_private() {
    let mut b = Bench::new().await;
    b.setup().await;
    add_anna(&b);
    damage_leaf(&b.path("data/bridge.redb"), "customers");
    let out = b.run(&["run"]).await;
    assert_eq!(out.status.code(), Some(101));
    assert!(find(&out.stderr, "level=alert event=panic"));
    assert!(!find(&out.stderr, "panicked") && !find(&out.stderr, "backtrace"));
}

#[tokio::test]
async fn what_only_the_operator_can_repair_ends_with_2() {
    let mut b = Bench::new().await;
    b.setup().await;
    let file = b.path("keys/store.key");
    let mode = |m| fs::set_permissions(&file, fs::Permissions::from_mode(m)).expect("mode");
    let key = fs::read(&file).expect("key");
    mode(0o644);
    b.bad(&["run"], 2, "0600").await;
    mode(0o600);
    fs::write(&file, [7u8; 32]).expect("write");
    b.bad(&["run"], 2, "wrong key").await;
    fs::write(&file, key).expect("write");
    let data = b.path("data");
    fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).expect("mode");
    b.bad(&["run"], 2, "0700").await;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("mode");
    fs::write(b.path("data/bridge.redb"), "not a database").expect("write");
    b.bad(&["run"], 2, "store").await;
}

#[tokio::test]
async fn two_bridges_do_not_share_a_socket() {
    let (mut a, mut b) = (Bench::new().await, Bench::new().await);
    let socket = a.path("shared.sock");
    for x in [&a, &b] {
        x.also(&format!("socket = \"{}\"", socket.display()));
    }
    a.setup().await;
    b.setup().await;
    let run = a.start("run.log").await;
    b.bad(&["run"], 1, "in use").await;
    // not even while its listener cannot be reached
    fs::rename(&socket, a.path("aside")).expect("rename");
    b.bad(&["run"], 1, "in use").await;
    fs::rename(a.path("aside"), &socket).expect("rename");
    a.good(&["status"]).await;
    run.stop().await;
    assert!(!socket.exists());
    b.start("other.log").await.stop().await;
}

#[tokio::test]
async fn two_instances_in_the_same_directories_stay_apart() {
    let (mut a, mut b) = (Bench::new().await, Bench::new().await);
    let own = fs::read_to_string(b.path("config.toml")).expect("config");
    let place = |b: &Bench, data: PathBuf, key: PathBuf, marker: Option<PathBuf>| {
        let config = own.replace(&b.path("data").display().to_string(), &data.display().to_string());
        b.write("config.toml", &config.replace(&b.path("keys/store.key").display().to_string(), &key.display().to_string()));
        if let Some(marker) = marker {
            b.also(&format!("marker_file = \"{}\"", marker.display()));
        }
    };
    let (key_a, key_b, marker_b) = (a.path("keys/store.key"), a.path("keys/second.key"), a.path("keys/second.key.state"));
    place(&b, a.path("data-2"), key_b.clone(), None);
    a.setup().await;
    b.setup().await;
    assert_ne!(fs::read(&key_a).expect("key"), fs::read(&key_b).expect("key"));
    let (run_a, run_b) = (a.start("run.log").await, b.start("run.log").await);
    let names = |dir: &str| {
        let files = fs::read_dir(a.path(dir)).expect("dir").map(|f| f.expect("entry").file_name().into_string().expect("name"));
        // a marker is replaced once a second, over a name of its own
        files.filter(|f| !f.ends_with(".new")).collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(names("data"), names("data-2"));
    assert!(names("data").contains("control.sock"));
    let keys = ["second.key", "second.key.state", "second.key.state.lock", "store.key", "store.key.state", "store.key.state.lock"];
    assert_eq!(names("keys"), keys.map(String::from).into());

    a.admit().await;
    let customers = |o: Output| serde_json::from_slice::<Value>(&o.stdout).expect("json")["customers"].as_array().expect("list").len();
    assert_eq!(customers(a.run(&["customers", "--json"]).await), 1);
    assert_eq!(customers(b.run(&["customers", "--json"]).await), 0);

    // the second config on the store of the first, running and stopped
    run_b.stop().await;
    place(&b, a.path("data"), key_b.clone(), None);
    b.bad(&["run"], 1, "already running").await;
    a.good(&["status"]).await;
    run_a.stop().await;
    let marker = fs::read(&marker_b).expect("marker");
    for command in ["run", "setup"] {
        b.bad(&[command], 2, "wrong key").await;
    }
    for marker_file in [marker_b.clone(), b.path("no-marker")] {
        place(&b, a.path("data"), key_a.clone(), Some(marker_file));
        for command in ["run", "setup"] {
            b.bad(&[command], 2, "--accept-restored-state").await;
        }
    }
    assert_eq!(fs::read(&marker_b).expect("marker"), marker);

    place(&b, a.path("data-2"), key_b, None);
    let (run_a, run_b) = (a.start("again.log").await, b.start("again.log").await);
    assert_eq!(customers(a.run(&["customers", "--json"]).await), 1);
    run_a.stop().await;
    b.good(&["status"]).await;
    run_b.stop().await;
}

#[tokio::test]
async fn the_marker_follows_a_running_bridge() {
    let mut b = Bench::new().await;
    b.setup().await;
    let (data, backup, marker) = (b.path("data"), b.path("backup"), b.path("keys/store.key.state"));
    b.start("one.log").await.stop().await;
    copy(&data, &backup);
    let mut run = b.start("two.log").await;
    let before = fs::read(&marker).expect("marker");
    b.admit().await;
    until("the marker moves", || fs::read(&marker).expect("marker") != before).await;
    run.signal(Signal::KILL);
    run.code(Duration::from_secs(5)).await;
    fs::remove_dir_all(&data).expect("remove");
    copy(&backup, &data);
    b.bad(&["run"], 2, "--accept-restored-state").await;
}

#[tokio::test]
async fn a_state_without_its_marker_starts_only_when_told() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.start("one.log").await.stop().await;
    fs::remove_file(b.path("keys/store.key.state")).expect("marker");
    b.bad(&["run"], 2, "--accept-restored-state").await;
}

#[tokio::test]
async fn the_process_leaves_no_core_dump() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    // the kernel gives these files to root for a process that must not be dumped
    let environ = format!("/proc/{}/environ", run.child.id());
    let owner = std::os::unix::fs::MetadataExt::uid(&fs::metadata(environ).expect("environ"));
    assert_eq!(owner, 0);
    run.stop().await;
}

#[tokio::test]
async fn a_secret_file_others_can_read_is_refused() {
    let mut b = Bench::new().await;
    let (token, api_key) = (b.path("token").to_string_lossy().into_owned(), b.path("api-key").to_string_lossy().into_owned());
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).expect("mode");
    b.bad(&["setup", "--token-file", &token, "--api-key-file", &api_key], 2, "0600").await;
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).expect("mode");
    b.bad(&["setup", "--token-file", "/dev/null", "--api-key-file", &api_key], 2, "neither a file nor a pipe").await;
    // a pipe has no reader but this one
    let out = b.call(&["setup", "--token-file", "/dev/stdin", "--api-key-file", &api_key], &format!("{TOKEN}\n")).await;
    assert!(out.status.success(), "{}", text(&out));
}

#[tokio::test]
async fn two_setups_do_not_share_a_marker() {
    let (mut a, mut b) = (Bench::new().await, Bench::new().await);
    let marker = a.path("marker");
    let config = fs::read_to_string(b.path("config.toml")).expect("config");
    for x in [&a, &b] {
        x.also(&format!("marker_file = \"{}\"", marker.display()));
    }
    a.setup().await;
    let out = b.call(&["setup"], &format!("{TOKEN}\n{}\n", key(0))).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("another state") && !b.path("data").exists(), "{}", text(&out));
    a.start("one.log").await.stop().await;
    // nor is a name next to it anybody's temporary file
    b.write("config.toml", &config);
    b.also(&format!("marker_file = \"{}.new\"", marker.display()));
    b.setup().await;
    a.start("two.log").await.stop().await;
    b.start("one.log").await.stop().await;
    let left = fs::read_dir(a.tmp.path()).expect("dir").filter_map(|f| f.ok()?.file_name().into_string().ok());
    let left = left.filter(|n| n.starts_with("marker") && !n.ends_with(".lock"));
    assert_eq!(left.count(), 2, "no temporary file stays");
}

#[tokio::test]
async fn setups_at_the_same_time_do_not_both_claim_a_marker() {
    let (a, b) = (Bench::new().await, Bench::new().await);
    let marker = a.path("marker");
    for x in [&a, &b] {
        x.also(&format!("marker_file = \"{}\"", marker.display()));
    }
    // while another one is between its check and its marker
    let lock = fs::File::create(a.path("marker.lock")).expect("lock");
    lock.try_lock().expect("free");
    let secrets = format!("{TOKEN}\n{}\n", key(0));
    let out = a.call(&["setup"], &secrets).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("in use") && !a.path("data").exists() && !marker.exists(), "{}", text(&out));
    drop(lock);

    let (one, two) = tokio::join!(a.call(&["setup"], &secrets), b.call(&["setup"], &secrets));
    assert_eq!([&one, &two].iter().filter(|o| o.status.success()).count(), 1, "{}{}", text(&one), text(&two));
    let winner = if one.status.success() { &a } else { &b };
    winner.start("run.log").await.stop().await;
}

#[tokio::test]
async fn an_older_key_comes_back_once_the_one_in_use_is_dead() {
    for by_setup in [false, true] {
        let mut b = Bench::new().await;
        // the DAO went from key 1 to key 0, and still takes both
        b.door.renew(&key(1), Duration::ZERO);
        b.door.renew(&key(0), Duration::from_secs(3600));
        b.setup().await;
        let mut run = b.start("run.log").await;
        b.admit().await;
        b.new_key(1).await;
        let file = b.path("api-key").to_string_lossy().into_owned();
        b.bad(&["new-key", "--api-key-file", &file], 1, "replaced").await;
        // key 1 dies
        b.door.renew(&key(0), Duration::ZERO);
        if by_setup {
            run.stop().await;
            b.setup().await;
            run = b.start("again.log").await;
        } else {
            b.good(&["new-key", "--api-key-file", &file]).await;
        }
        b.question().await;
        assert_eq!(b.door.requests()[0].key, key(0));
        run.stop().await;
    }
}

#[tokio::test]
async fn a_renewed_token_replaces_the_check_at_the_start() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.write("token-2", TOKEN_2);
    let file = b.path("token-2").to_string_lossy().into_owned();
    b.telegram.stall_check(true);
    let run = b.start("run.log").await;
    until("getMe", || b.telegram.held() == 1).await;
    b.telegram.set_token(TOKEN_2, BOT_ID);
    b.good(&["new-token", "--token-file", &file]).await;
    // the late reply to the old token names another bot
    b.telegram.set_token(TOKEN_2, 77);
    b.telegram.stall_check(false);
    tokio::time::sleep(Duration::from_millis(500)).await;
    b.telegram.set_token(TOKEN_2, BOT_ID);
    b.admit().await;
    run.stop().await;

    // nor does a wait the old token was told hold up the new one
    b.telegram.fault("getMe", Fault::retry_after(3600));
    let run = b.start("again.log").await;
    until("told to wait", || run.log().contains("event=bot_not_checked")).await;
    b.good(&["new-token", "--token-file", &file]).await;
    let request = b.question().await;
    b.door.answer(&request);
    until("sent", || b.sent() == 1).await;
    b.until_status("no wait", |s| s["waits"] == json!([])).await;
    run.stop().await;
}

#[tokio::test]
async fn a_missing_socket_directory_may_come_back() {
    let mut b = Bench::new().await;
    b.also(&format!("socket = \"{}\"", b.path("runtime/s").display()));
    b.setup().await;
    b.bad(&["run"], 1, "socket").await;
    fs::create_dir(b.path("runtime")).expect("dir");
    b.start("run.log").await.stop().await;
}

#[tokio::test]
async fn a_pipe_in_place_of_the_socket_lock_does_not_block() {
    let mut b = Bench::new().await;
    b.setup().await;
    let mode = rustix::fs::Mode::from_raw_mode(0o600);
    rustix::fs::mkfifoat(rustix::fs::CWD, b.path("data/control.sock.lock"), mode).expect("mkfifo");
    let mut run = b.spawn("run.log", &["run"]);
    assert_eq!(run.code(Duration::from_secs(10)).await, 2);
    assert!(run.log().contains("something else is there"), "{}", run.log());
}

mod prompt {
    use std::os::fd::OwnedFd;

    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
    use rustix::termios::{tcgetattr, LocalModes};

    use super::*;

    /// A terminal, and the side the binary gets.
    fn terminal() -> (fs::File, OwnedFd) {
        let ours = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
        grantpt(&ours).expect("grantpt");
        unlockpt(&ours).expect("unlockpt");
        let name = ptsname(&ours, Vec::new()).expect("ptsname");
        let theirs = rustix::fs::open(name, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).expect("open");
        (ours.into(), theirs)
    }

    fn echoes(t: &OwnedFd) -> bool {
        tcgetattr(t).expect("tcgetattr").local_modes.contains(LocalModes::ECHO)
    }

    enum Act {
        Type(String),
        Send(Signal),
    }

    /// Acts at the first prompt. The exit code, all the terminal showed, and whether it
    /// echoes again. `by_name`: the terminal is given as the token file.
    async fn prompted(b: &Bench, by_name: bool, act: Act) -> (Option<i32>, String, bool) {
        let (mut ours, theirs) = terminal();
        let side = || Stdio::from(theirs.try_clone().expect("clone"));
        let name = ptsname(&ours, Vec::new()).expect("ptsname").into_string().expect("utf-8");
        let api_key = b.path("api-key").to_string_lossy().into_owned();
        let mut c = b.command(&["setup"]);
        if by_name {
            c.args(["--token-file", &name, "--api-key-file", &api_key]);
        } else {
            c.stdin(side());
        }
        let mut child = c.stdout(side()).stderr(side()).spawn().expect("spawn");
        tokio::task::spawn_blocking(move || {
            let mut shown = Vec::new();
            let mut buf = [0u8; 1024];
            while !find(&shown, "Bot token: ") {
                let n = ours.read(&mut buf).expect("read");
                shown.extend(&buf[..n]);
            }
            assert!(!echoes(&theirs), "echo after the prompt");
            match act {
                Act::Type(text) => ours.write_all(text.as_bytes()).expect("type"),
                Act::Send(signal) => kill_process(Pid::from_child(&child), signal).expect("signal"),
            }
            let start = Instant::now();
            let code = loop {
                if let Some(status) = child.try_wait().expect("wait") {
                    break status.code();
                }
                if start.elapsed() > Duration::from_secs(15) {
                    let _ = child.kill();
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let restored = echoes(&theirs);
            // marks the end of what there is to read
            rustix::io::write(&theirs, b"END").expect("write");
            while !find(&shown, "END") {
                let n = ours.read(&mut buf).expect("read");
                shown.extend(&buf[..n]);
            }
            (code, String::from_utf8_lossy(&shown).into_owned(), restored)
        })
        .await
        .expect("join")
    }

    #[tokio::test]
    async fn a_terminal_never_shows_a_secret() {
        let b = Bench::new().await;
        let (code, shown, restored) = prompted(&b, false, Act::Type(format!("{TOKEN}x\x7f\r{}\r", key(0)))).await;
        assert_eq!(code, Some(0), "{shown}");
        assert!(shown.contains("API key: ") && !shown.contains(TOKEN) && !shown.contains(&key(0)), "{shown}");
        assert!(restored);
        let (code, shown, restored) = prompted(&b, true, Act::Type(format!("{TOKEN}\r"))).await;
        assert_eq!(code, Some(0), "{shown}");
        assert!(restored && !shown.contains(TOKEN), "{shown}");
    }

    #[tokio::test]
    async fn an_interrupted_prompt_leaves_the_terminal_as_it_was() {
        let b = Bench::new().await;
        let acts = [Act::Type("half\x03".into()), Act::Send(Signal::TERM), Act::Send(Signal::HUP), Act::Send(Signal::INT)];
        for act in acts {
            let (code, shown, restored) = prompted(&b, false, act).await;
            assert_eq!(code, Some(1), "{shown}");
            assert!(restored && !shown.contains("half"), "{shown}");
        }
        assert!(!b.path("data").exists());
    }
}

fn sealed_rows(path: &Path) -> std::collections::BTreeMap<(String, Vec<u8>), Vec<u8>> {
    use redb::{ReadableDatabase, ReadableTable, TableDefinition, TableHandle};
    let db = redb::ReadOnlyDatabase::open(path).expect("database");
    let tx = db.begin_read().expect("read");
    let mut rows = std::collections::BTreeMap::new();
    for t in tx.list_tables().expect("tables") {
        let table: TableDefinition<&[u8], &[u8]> = TableDefinition::new(t.name());
        for row in tx.open_table(table).expect("table").iter().expect("rows") {
            let (k, v) = row.expect("row");
            rows.insert((t.name().to_owned(), k.value().to_vec()), v.value().to_vec());
        }
    }
    rows
}

#[tokio::test]
async fn backup_verification_is_isolated() {
    let mut b = Bench::new().await;
    b.setup().await;
    let archive = b.path("archive");
    let file = archive.to_str().expect("path");
    let verify = ["restore", file, "--verify", "--json"];
    b.bad(&["backup", b.path("data/copy").to_str().expect("path")], 2, "outside").await;
    b.good(&["backup", file]).await;
    assert_eq!(archive.metadata().expect("archive").permissions().mode() & 0o777, 0o600);
    let paths = [b.path("data/bridge.redb"), b.path("keys/store.key"), b.path("keys/store.key.state"), archive.clone()];
    let snapshot = || paths.each_ref().map(|p| {
        let modified = p.metadata().expect("file").modified().expect("time");
        (fs::read(p).expect("read"), modified)
    });
    let before = snapshot();
    let mut live = sealed_rows(&paths[0]);
    assert!(live.keys().any(|(t, _)| t == "totals"));
    live.retain(|(t, _), _| !matches!(t.as_str(), "totals" | "unfinished" | "refs" | "waiting"));
    let report: Value = serde_json::from_str(&b.good(&verify).await).expect("report");
    assert_eq!(report["state"], "current");
    assert!(report["made_at"].as_i64().expect("time") > 0);
    let wrong = b.path("wrong");
    molt_bridge::store::create_key_file(&wrong).expect("other key");
    b.bad(&["restore", file, "--verify", "--key-file", wrong.to_str().expect("path")], 2, "wrong key").await;
    assert!(before == snapshot());
    fs::remove_dir_all(b.path("data")).expect("lose original");
    let restored: Value = serde_json::from_str(&b.good(&["restore", file, "--json"]).await).expect("restore");
    assert_eq!(restored["next"], "molt-bridge run");
    assert!(sealed_rows(&paths[0]) == live, "restore must leave out the completion record");
    b.bad(&["backup", file], 2, "exists").await;
    b.bad(&["restore", file], 2, "exists").await;
    assert!(fs::read(file).expect("kept") == before[3].0);
    let run = b.start("live.log").await;
    b.bad(&["backup", file], 1, "already running").await;
    b.bad(&["restore", file], 1, "already running").await;
    b.good(&verify).await;
    run.stop().await;
    fs::remove_dir_all(b.path("data")).expect("lose store");
    fs::remove_file(&paths[2]).expect("lose marker");
    fs::rename(&paths[1], &wrong).expect("separate key");
    let checked = b.good(&["restore", file, "--verify", "--key-file", wrong.to_str().expect("path")]).await;
    assert!(checked.contains("no marker"));
    assert!(!b.path("data").exists());
    fs::set_permissions(&wrong, fs::Permissions::from_mode(0o644)).expect("mode");
    b.bad(&["restore", file, "--verify", "--key-file", wrong.to_str().expect("path")], 2, "0600").await;
}

#[tokio::test]
async fn backup_damage_is_never_silent() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("run.log").await;
    b.admit().await;
    b.good(&["invite"]).await;
    let request = b.question().await;
    b.good(&["block", &ANNA.to_string()]).await;
    b.door.answer(&request);
    b.until_status("held", |s| s["answers"]["waiting"] == 1).await;
    run.stop().await;
    let file = b.path("archive");
    let name = file.to_str().expect("path");
    let verify = ["restore", name, "--verify", "--json"];
    fs::copy(b.path("data/bridge.redb"), &file).expect("ordinary store");
    b.bad(&verify, 2, "not a backup").await;
    fs::remove_file(&file).expect("remove");
    b.good(&["backup", name]).await;
    let expected = b.good(&verify).await;
    let rows = sealed_rows(&file);
    let mut bytes = fs::read(&file).expect("archive");
    for n in [0, 9, 320, bytes.len() / 2, bytes.len() - 1] {
        fs::write(&file, &bytes[..n]).expect("truncate");
        b.bad(&verify, 2, "damaged").await;
    }
    let mut offsets = vec![0, 9, 12, 64, 319, 512, bytes.len() - 1];
    offsets.extend((0..bytes.len()).step_by(bytes.len() / 24));
    let samples = offsets.len();
    for value in rows.values() {
        let start = bytes.windows(value.len()).position(|v| v == value).expect("sealed value");
        offsets.push(start + value.len() / 2);
    }
    for (n, i) in offsets.into_iter().enumerate() {
        bytes[i] ^= 1;
        fs::write(&file, &bytes).expect("change");
        bytes[i] ^= 1;
        let out = b.run(&verify).await;
        if out.status.success() {
            assert!(n < samples, "accepted a changed row at {i}");
            assert_eq!(out.stdout, expected.as_bytes(), "report at {i}");
            assert!(sealed_rows(&file) == rows, "rows at {i}");
        } else {
            assert_eq!(out.status.code(), Some(2), "byte {i}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(["damaged", "not a backup", "wrong key", "newer"].iter().any(|e| err.contains(e)), "byte {i}: {err}");
        }
    }
}

#[tokio::test]
async fn backup_drill_repeats_one_delivery() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("first.log").await;
    b.admit().await;
    let request = b.question().await;
    b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 2).await;
    let anna = ANNA.to_string();
    b.good(&["block", &anna]).await;
    b.door.answer(&request);
    b.until_status("held", |s| s["answers"]["waiting"] == 1).await;
    run.stop().await;
    let archive = b.path("archive");
    let file = archive.to_str().expect("path");
    let current: Value = serde_json::from_str(&b.good(&["backup", file, "--json"]).await).expect("backup");
    assert_eq!(current["may_repeat"]["answers"], 0);
    let run = b.start("original.log").await;
    b.good(&["unblock", &anna]).await;
    until("first delivery", || b.sent() == 1).await;
    run.stop().await;
    let marker = b.path("keys/store.key.state");
    let saved = fs::read(&marker).expect("marker");
    fs::remove_dir_all(b.path("data")).expect("loss");
    let old: Value = serde_json::from_str(&b.good(&["restore", file, "--json"]).await).expect("recovery");
    assert_eq!(old["state"], "older");
    assert!(old["commits"].as_u64().expect("behind") > 0);
    assert_eq!(old["customers"], 1);
    assert_eq!(old["messages"]["open"], 1);
    assert_eq!(old["may_repeat"], json!({"answers": 1, "messages": 0}));
    assert_eq!(old["next"], "molt-bridge run --accept-restored-state");
    assert_eq!(fs::read(&marker).expect("unchanged"), saved);
    b.bad(&["run"], 2, "--accept-restored-state").await;
    let run = b.spawn("accepted.log", &["run", "--accept-restored-state"]);
    until("ready", || run.log().contains("event=ready")).await;
    b.good(&["unblock", &anna]).await;
    until("duplicate", || b.sent() == 2).await;
    let sent = b.telegram.sent();
    assert!(sent[0].text == sent[1].text && sent[0].chat_id == sent[1].chat_id);
    run.stop().await;
    let other: Value = serde_json::from_str(&b.good(&["restore", file, "--verify", "--json"]).await).expect("check");
    assert_eq!(other["state"], "other");
    b.good(&["backup", b.path("second").to_str().expect("path")]).await;
}

#[tokio::test]
async fn backup_killed_while_writing_never_appears() {
    use std::os::unix::process::ExitStatusExt;
    let mut b = Bench::new().await;
    b.setup().await;
    let file = b.path("archive");
    let command = b.command(&["backup", file.to_str().expect("path")]);
    let out = Command::new("bash").args(["-c", "ulimit -f 8; exec \"$@\"", "child"])
        .arg(command.get_program()).args(command.get_args()).output().expect("child");
    assert_eq!(out.status.signal(), Some(Signal::XFSZ.as_raw()), "{}", text(&out));
    assert!(!file.exists());
    for entry in fs::read_dir(b.tmp.path()).expect("directory") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "new") {
            b.bad(&["restore", path.to_str().expect("path"), "--verify"], 2, "damaged").await;
        }
    }
}

#[tokio::test]
async fn backup_preserves_sending_and_lineage() {
    use molt_bridge::store::{Customer, CustomerState, NewAnswer, NewMessage, PartMark, Private, Profile, Store, TelegramId};
    let mut b = Bench::new().await;
    b.setup().await;
    let data = b.path("data");
    let key = b.path("keys/store.key");
    let store = Store::open(&data, &key).expect("open");
    let chat = TelegramId(ANNA);
    let profile = Profile { first_name: Private::new(FIRST), last_name: None, username: None };
    store.add_customer(&Customer { user_id: chat, state: CustomerState::Active, profile }).expect("customer");
    let message = |id| NewMessage {
        update_id: id, chat_id: chat, message_id: id, date: 1, edit_date: None, reply_to: None,
        text: Some(Private::new(QUESTION)), omitted: None,
    };
    store.commit_batch(4, &[message(1), message(2), message(3)]).expect("batch");
    let inbox = store.inbox().expect("messages");
    for m in &inbox[..2] {
        store.store_body(&m.key, &Private::new("{}"), 1).expect("body");
    }
    store.store_request_id(&inbox[0].key, "request", 2).expect("taken");
    store.store_answer(&NewAnswer {
        id: "answer".into(), request_id: "request".into(), closes_request: true, parts: vec![Private::new(ANSWER)],
    }).expect("answer");
    store.mark_part("answer", 0, PartMark::Sending).expect("sending");
    let lineage = store.lineage().expect("lineage");
    drop(store);
    fs::remove_file(b.path("keys/store.key.state")).expect("lose marker");
    let file = b.path("archive");
    let report = b.good(&["backup", file.to_str().expect("path"), "--json"]).await;
    let report: Value = serde_json::from_str(&report).expect("json");
    assert_eq!(report["index"], "ok");
    assert_eq!(report["answers"]["uncertain"], 1);
    assert_eq!(report["state"], "no_marker");
    assert_eq!(report["messages"]["new"], 1);
    assert_eq!(report["may_repeat"], json!({"answers": 1, "messages": 2}));
    for path in [file, data.join("bridge.redb")] {
        use redb::{ReadableDatabase, ReadableTableMetadata, TableDefinition};
        let db = redb::ReadOnlyDatabase::open(path).expect("read only");
        let table: TableDefinition<&[u8], &[u8]> = TableDefinition::new("inbox");
        assert_eq!(db.begin_read().expect("read").open_table(table).expect("inbox").len().expect("rows"), 3);
    }
    assert_eq!(Store::open(&data, &key).expect("open").lineage().expect("lineage"), lineage);
}

#[tokio::test]
async fn backup_missing_inputs_need_an_operator() {
    let mut b = Bench::new().await;
    let path = b.path("archive");
    let file = path.to_str().expect("path");
    b.bad(&["backup", file], 2, "no store").await;
    b.setup().await;
    b.bad(&["restore", file, "--verify"], 2, "missing").await;
    b.good(&["backup", file]).await;
    fs::remove_file(b.path("keys/store.key")).expect("remove");
    b.bad(&["restore", file, "--verify"], 2, "key file is missing").await;
}

#[tokio::test]
async fn backup_reports_live_store_errors() {
    let mut b = Bench::new().await;
    b.setup().await;
    let file = b.path("archive");
    let args = ["backup", file.to_str().expect("path")];
    let key = b.path("keys/store.key");
    fs::remove_file(&key).expect("remove");
    molt_bridge::store::create_key_file(&key).expect("other key");
    b.bad(&args, 2, "store: record in meta does not open").await;
    let db = b.path("data/bridge.redb");
    let mut bytes = fs::read(&db).expect("read");
    bytes[0] ^= 1;
    fs::write(&db, bytes).expect("damage");
    b.bad(&args, 2, "store: database").await;
    assert!(!file.exists());
}

#[tokio::test]
async fn backup_names_inconsistent_live_records() {
    let mut b = Bench::new().await;
    b.setup().await;
    let file = b.path("archive");
    fs::remove_file(b.path("data/bridge.redb")).expect("remove");
    drop(molt_bridge::store::Store::create(&b.path("data"), &b.path("keys/store.key")).expect("unfinished"));
    b.bad(&["backup", file.to_str().expect("path")], 2, "store: records do not fit together").await;
    assert!(!file.exists());
}

#[tokio::test]
async fn revoke_invitation_before_start() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.good(&["identity"]).await;
    let run = b.start("run.log").await;
    let made: Value = serde_json::from_str(&b.good(&["invite", "--json"]).await).expect("invitation");
    let id = made["id"].as_str().expect("public id");
    let code = made["link"].as_str().expect("link").split_once("?start=").expect("start").1;
    let text = b.good(&["invites"]).await;
    assert!(!text.contains(code));
    assert!(text.starts_with(id) && text.contains("left") && text.lines().count() == 1);
    let list = b.good(&["invites", "--json"]).await;
    assert!(!list.contains(code));
    let list: Value = serde_json::from_str(&list).expect("list");
    let now = list["now"].as_i64().expect("now");
    assert_eq!(list, json!({"ok": true, "now": now, "invites": [{"id": id, "expires_at": made["expires_at"]}]}));
    assert_eq!(b.good(&["revoke-invite", id]).await.trim(), "Revoked. The link admits nobody any more.");
    assert_eq!(b.good(&["invites"]).await.trim(), "No open invitations.");
    b.bad(&["revoke-invite", id], 1, "used, revoked or has expired").await;
    b.telegram.message(&b.anna(), &format!("/start {code}"));
    until("start processed", || b.telegram.pending().is_empty()).await;
    assert_eq!(b.ask(json!({"command": "customers"})).await["customers"], json!([]));
    b.admit().await;
    let log = run.log();
    assert!(!log.contains(code));
    assert!(log.lines().any(|l| l.contains("event=invite_revoked") && l.contains(&format!("id={id}"))));
    run.stop().await;
}

/// Setup works even when the node does not withhold.
#[tokio::test]
async fn setup_and_status_say_how_this_node_treats_customers_text() {
    let mut b = Bench::new().await;
    b.door.set_report(None);
    let said = b.setup().await;
    assert!(said.starts_with("Bot @") && said.contains("checked and stored.\nThis node: protection unknown: "), "{said}");
    assert!(said.contains("speaks for no other"), "{said}");
    b.door.set_report(Some(example("check switched off")));
    let said = b.setup().await;
    assert!(said.contains("This node: protection off: "), "{said}");
    let (token, api_key) = (b.path("token").display().to_string(), b.path("api-key").display().to_string());
    let line = b.good(&["setup", "--json", "--token-file", &token, "--api-key-file", &api_key]).await;
    let line: Value = serde_json::from_str(&line).expect("json");
    assert_eq!((&line["ok"], &line["node"]["scope"], &line["node"]["protection"]), (&json!(true), &json!("this_node"), &json!("off")));

    let run = b.start("a.log").await;
    let node = b.status().await["node"].clone();
    assert_eq!((&node["protection"], node["asked_at"].is_i64()), (&json!("off"), true), "{node}");
    assert!(b.good(&["status"]).await.contains("this node  protection off: "));
    let link = b.good(&["invite", "--unproven"]).await;
    b.redeem(&link).await;
    b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 1).await;
    // asked once a minute however often the operator looks
    let asked = b.door.calls().iter().filter(|c| c.path == "/v1/capabilities").count();
    assert_eq!(asked, 4, "three setups, one status");
    let node = b.status().await["node"].clone();
    assert_eq!(node["protection"], "off");
    run.stop().await;
}

#[tokio::test]
async fn protection_socket() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.door.set_report(None);
    let run = b.start("run.log").await;
    let new = b.ask(json!({"command": "invite", "seconds": 3600, "unproven": false})).await;
    assert_eq!(b.ask(json!({"command": "invite", "seconds": 3600, "future": false})).await["error"], "malformed request");
    let old = b.ask(json!({"command": "invite", "seconds": 3600})).await;
    assert_eq!(old["ok"], false);
    assert!(new == old);
    let before = b.status().await["node"].clone();
    assert_eq!(before["why"], "not_reported");
    b.door.set_report(Some(example("protection active")));
    b.door.fault(door::Route::Capabilities, door::Fault::Before(door::Break::Cut));
    tokio::time::sleep(Duration::from_secs(10)).await;
    b.bad(&["invite"], 1, "no reply from the node").await;
    let after = b.status().await["node"].clone();
    assert_eq!(after["why"], "unreachable");
    assert_ne!(before["asked_at"], after["asked_at"]);
    assert_eq!(b.ask(json!({"command": "invites"})).await["invites"], json!([]));
    run.stop().await;
}

#[tokio::test]
async fn protection_refusals() {
    for (status, error, code) in [
        (401, "invalid_key", 2), (403, "forbidden", 2), (503, "busy", 1), (503, "not_synced", 1),
        (429, "rate_limited", 1), (503, "paused", 1),
    ] {
        let mut b = Bench::new().await;
        b.setup().await;
        b.door.fault(door::Route::Capabilities, door::Fault::refusal(status, error, None));
        let run = b.start("run.log").await;
        b.bad(&["invite"], code, "--unproven").await;
        assert_eq!(b.ask(json!({"command": "invites"})).await["invites"], json!([]));
        run.stop().await;
    }
}

#[tokio::test]
async fn protection_override_is_for_one_link() {
    for (report, why) in [
        (None, "not_reported"), (Some(example("check switched off")), "off"),
        (Some(example("unknown schema")), "unknown_schema"), (Some(json!({})), "unreadable"),
    ] {
        let mut b = Bench::new().await;
        b.setup().await;
        b.door.set_report(report);
        let run = b.start("run.log").await;
        let made = b.run(&["invite", "--unproven"]).await;
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let link = String::from_utf8(made.stdout).expect("link");
        assert!(link.starts_with("https://t.me/bridge_bot?start=") && link.split_whitespace().count() == 1);
        let s = b.status().await;
        assert_eq!(s["warnings"], json!([]));
        let line = s["node"]["text"].as_str().expect("node");
        let warning = String::from_utf8(made.stderr).expect("warning");
        assert!(warning.contains(line) && warning.lines().count() == 1);
        let out = b.run(&["invite", "--unproven", "--json"]).await;
        assert_eq!(out.stderr, warning.as_bytes());
        let reply: Value = serde_json::from_slice(&out.stdout).expect("reply");
        assert_eq!(reply["unproven"], why);
        assert!(reply["link"].is_string());
        let log = run.log();
        let invited = log.lines().filter(|l| l.contains("event=invited ") && l.contains(&format!("unproven={why}")));
        assert_eq!(invited.count(), 2);
        assert!(!log.contains(link.trim()));
        let out = b.run(&["invite"]).await;
        assert_eq!(out.status.code(), Some(2));
        let error = String::from_utf8(out.stderr).expect("error");
        assert!(out.stdout.is_empty() && error.contains(line) && error.lines().count() == 1);
        assert_eq!(error.matches("--unproven").count(), 1);
        run.stop().await;
    }
}

#[tokio::test]
async fn protection_withholds_even_without_a_checker() {
    for name in ["model unavailable", "checker missing", "no run seen yet", "paused"] {
        let mut b = Bench::new().await;
        b.setup().await;
        b.door.set_report(Some(example(name)));
        let run = b.start("run.log").await;
        b.admit().await;
        let out = b.run(&["invite", "--unproven", "--json"]).await;
        assert!(out.status.success() && out.stderr.is_empty());
        let reply: Value = serde_json::from_slice(&out.stdout).expect("reply");
        assert!(reply.get("unproven").is_none() && !run.log().contains("unproven"));
        assert_eq!(b.status().await["warnings"], json!([]));
        run.stop().await;
    }
}

#[tokio::test]
async fn protection_keeps_the_answer_without_a_spare_poll() {
    let mut b = Bench::new().await;
    b.setup().await;
    let config = fs::read_to_string(b.path("config.toml")).expect("config");
    b.write("config.toml", &config.replace(&format!("polls_per_minute = {MANY}"), "polls_per_minute = 3"));
    b.door.set_report(None);
    let mut queue = b.door.barrier(door::Route::Queue, door::Point::Before);
    let run = b.start("run.log").await;
    queue.reached().await;
    let node = b.status().await["node"].clone();
    assert_eq!(node["why"], "not_reported");
    queue.open();
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(b.status().await["node"], node);
    b.bad(&["invite"], 2, "--unproven").await;
    assert_eq!(b.door.calls().iter().filter(|c| c.path == "/v1/queue").count(), 3, "setup and two polls");
    run.stop().await;
}

#[tokio::test]
async fn protection_changes_leave_customers_and_links_alone() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("first.log").await;
    b.admit().await;
    let link = b.good(&["invite"]).await;
    run.stop().await;
    b.door.set_report(Some(example("check switched off")));
    let run = b.start("off.log").await;
    let mut submit = b.door.barrier(door::Route::Submit, door::Point::Before);
    b.telegram.message(&b.anna(), QUESTION);
    submit.reached().await;
    b.bad(&["invite"], 2, "protection off").await;
    submit.open();
    until("submitted", || !b.door.requests().is_empty()).await;
    b.door.answer(&b.door.requests()[0].id);
    until("delivered", || b.sent() == 1).await;
    let code = link.trim().split_once("?start=").expect("link").1;
    b.telegram.message(&Person::new(72, "Beryl"), &format!("/start {code}"));
    until("redeemed", || b.telegram.pending().is_empty()).await;
    let customers = b.ask(json!({"command": "customers"})).await;
    assert_eq!(customers["customers"].as_array().expect("customers").len(), 2);
    assert_eq!(b.status().await["warnings"], json!(["unproven"]));
    assert!(b.good(&["status"]).await.contains("existing customers continue - new invitations refused"));
    b.door.set_report(Some(example("protection active")));
    tokio::time::sleep(Duration::from_secs(60)).await;
    b.good(&["invite"]).await;
    assert_eq!(b.status().await["warnings"], json!([]));
    run.stop().await;
    b.door.set_report(None);
    let run = b.start("unknown.log").await;
    assert_eq!(b.status().await["warnings"], json!(["unproven"]));
    b.question().await;
    run.stop().await;
}

#[tokio::test]
async fn storage_warning_allows_intake() {
    let mut b = Bench::new().await;
    b.also("[storage]\nmin_free_mb = 1000000000\n");
    b.setup().await;
    let run = b.start("warning").await;
    b.admit().await;
    b.question().await;
    let s = b.until_status("open", |s| s["messages"]["open"] == 1).await;
    assert_eq!(s["storage"]["state"], "warning");
    assert_eq!(s["storage"]["budget"], 10240u64 << 20);
    assert!(s["storage"]["reason"].is_null());
    let file = s["storage"]["file"].as_u64().expect("blocks");
    let payload = s["storage"]["payload"].as_u64().expect("payload");
    assert_eq!(s["storage"]["used"], file.min(3 * payload));
    assert_eq!(s["storage"]["disk_min_free"], 1000000000u64 << 20);
    assert!(s["storage"]["disk_free"].is_u64());
    assert_eq!(s["dropped_since_start"], 0);
    assert_eq!(s["messages"]["oldest_waiting_s"], Value::Null);
    let shown = b.good(&["status"]).await;
    assert!(shown.contains("storage") && shown.contains("warning") && !shown.contains("oldest"));
    assert_eq!(run.log().matches("storage_warning").count(), 1);
    run.stop().await;
}

#[tokio::test]
async fn storage_backlog_and_run_drops() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("first").await;
    b.admit().await;
    b.question().await;
    b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 2).await;
    let now = b.status().await["now"].as_i64().expect("clock");
    b.telegram.post(&b.anna(), json!({"date": now + 3600, "text": "later"}));
    let s = b.until_status("waiting", |s| s["messages"]["new"] == 1).await;
    assert_eq!(s["messages"]["oldest_waiting_s"], 0);
    b.telegram.post(&b.anna(), json!({"date": now - 900, "edit_date": now - 60, "text": "edited"}));
    for _ in 0..99 {
        b.telegram.post(&b.anna(), json!({"date": now - 10, "text": "waiting"}));
    }
    let s = b.until_status("cap", |s| s["dropped"] == 1).await;
    assert_eq!(s["dropped_since_start"], 1);
    assert_eq!(s["messages"]["oldest_waiting_s"], s["now"].as_i64().expect("clock") - now + 60);
    assert!(b.good(&["status"]).await.contains("oldest"));
    run.stop().await;
    let run = b.start("second").await;
    let s = b.status().await;
    assert_eq!(s["dropped"], 1);
    assert_eq!(s["dropped_since_start"], 0);
    run.stop().await;
}

impl Bench {
    async fn doctor(&mut self, offline: bool, code: i32) -> Value {
        let mut args = vec!["doctor", "--json"];
        if offline {
            args.push("--offline");
        }
        let out = self.run(&args).await;
        assert_eq!(out.status.code(), Some(code), "{}", text(&out));
        assert!(out.stderr.is_empty(), "{}", text(&out));
        for secret in [TOKEN, &key(0), &BOT_ID.to_string(), FIRST, LAST, USERNAME, QUESTION, ANSWER, "https://t.me/"] {
            assert!(!find(&out.stdout, secret));
        }
        let report: Value = serde_json::from_slice(&out.stdout).expect("doctor report");
        assert_eq!(report["ok"], code == 0);
        let mut checks = json!({});
        for row in report["checks"].as_array().expect("checks") {
            assert!(!row["detail"].as_str().expect("detail").is_empty());
            checks[row["check"].as_str().expect("name")] = row.clone();
        }
        assert_eq!(checks.as_object().expect("checks").len(), 9);
        assert_eq!(report["checks"][5]["check"], "index");
        checks
    }
}

#[tokio::test]
async fn doctor_stopped() {
    let mut b = Bench::new().await;
    b.setup().await;
    let files = ["data/bridge.redb", "keys/store.key", "keys/store.key.state"].map(|p| b.path(p));
    let read = || files.each_ref().map(|p| fs::read(p).expect("state"));
    let before = read();
    let report = b.good(&["doctor"]).await;
    assert_eq!(report.lines().count(), 9);
    assert!(report.lines().all(|l| l.starts_with("ok ")), "{report}");
    assert!(report.contains("@bridge_bot") && report.contains("this node only"));
    let counts = (b.telegram.connections(), b.door.connections());
    let checks = b.doctor(true, 0).await;
    assert_eq!(checks["index"]["result"], "ok");
    for name in ["telegram", "door", "protection"] {
        assert_eq!(checks[name]["result"], "skipped");
    }
    assert_eq!(counts, (b.telegram.connections(), b.door.connections()));
    assert!(b.telegram.polls().is_empty() && b.telegram.send_calls() == 0);
    assert!(before == read());
}

#[tokio::test]
async fn doctor_running() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.door.set_poll_after(60);
    let run = b.start("doctor.log").await;
    until("first poll", || !b.telegram.polls().is_empty() && b.door.calls().len() > 2).await;
    let polls = b.telegram.polls().len();
    let checks = b.doctor(false, 0).await;
    for name in ["store", "storage", "index", "telegram", "door", "protection"] {
        assert_eq!(checks[name]["result"], "ok", "{checks}");
    }
    let counts = (b.telegram.connections(), b.door.connections());
    assert_eq!(b.doctor(true, 0).await["door"]["result"], "skipped");
    assert_eq!(counts, (b.telegram.connections(), b.door.connections()));
    b.door.revoke();
    assert_eq!(b.doctor(false, 2).await["door"]["result"], "failed");
    let calls = b.door.calls().len();
    b.doctor(false, 2).await;
    assert_eq!(calls, b.door.calls().len());
    assert_eq!(polls, b.telegram.polls().len());
    assert_eq!(b.telegram.send_calls(), 0);
    run.stop().await;
}

#[tokio::test]
async fn doctor_index_rebuild_is_harmless() {
    let mut b = Bench::new().await;
    b.setup().await;
    let path = b.path("data/bridge.redb");
    let db = redb::Database::open(&path).expect("open");
    let tx = db.begin_write().expect("write");
    let table: redb::TableDefinition<&[u8], &[u8]> = redb::TableDefinition::new("refs");
    tx.delete_table(table).expect("drop");
    tx.commit().expect("commit");
    db.close().expect("close");
    let before = fs::read(&path).expect("before");
    let checks = b.doctor(true, 0).await;
    assert_eq!(checks["index"]["result"], "ok");
    assert_eq!(checks["index"]["detail"], "made anew at the next start");
    assert!(fs::read(path).expect("after") == before);
}

#[tokio::test]
async fn doctor_index_mismatch_stopped_and_running() {
    let mut b = Bench::new().await;
    b.setup().await;
    let db = redb::Database::open(b.path("data/bridge.redb")).expect("open");
    let tx = db.begin_write().expect("write");
    let table: redb::TableDefinition<&[u8], &[u8]> = redb::TableDefinition::new("refs");
    tx.open_table(table).expect("refs").insert(b"extra".as_slice(), b"broken".as_slice()).expect("extra row");
    tx.commit().expect("commit");
    db.close().expect("close");
    let check = |checks: Value| {
        assert_eq!(checks["index"]["result"], "failed");
        let detail = checks["index"]["detail"].as_str().expect("reason");
        assert!(detail.contains("refs") && detail.contains("make a backup and restore it"));
    };
    check(b.doctor(true, 2).await);
    assert_eq!(b.switch_check().await[0]["result"], "failed");
    let run = b.start("doctor.log").await;
    check(b.doctor(true, 2).await);
    assert_eq!(b.switch_check().await[0]["result"], "failed");
    run.stop().await;
}

#[tokio::test]
async fn doctor_before_setup() {
    let mut b = Bench::new().await;
    let checks = b.doctor(false, 0).await;
    assert_eq!(checks["store"]["detail"], "not set up yet");
    assert!(!b.path("data").exists());
    fs::create_dir(b.path("data")).expect("data");
    fs::set_permissions(b.path("data"), fs::Permissions::from_mode(0o755)).expect("mode");
    assert_eq!(b.doctor(true, 2).await["permissions"]["result"], "failed");
    b.write("config.toml", "invalid");
    let report = b.doctor(false, 2).await;
    let run = b.run(&["run"]).await;
    assert!(text(&run).contains(&format!("error={}", report["config"]["detail"])));
    assert_eq!(report["paths"]["result"], "skipped");
    fs::remove_file(b.path("config.toml")).expect("remove");
    assert_eq!(b.doctor(false, 1).await["config"]["result"], "failed");
    assert_eq!((b.telegram.connections(), b.door.connections()), (0, 0));
}

#[tokio::test]
async fn doctor_local_failures() {
    let mut b = Bench::new().await;
    b.setup().await;
    let lock = fs::File::open(b.path("data/lock")).expect("lock");
    lock.try_lock().expect("free");
    assert_eq!(b.doctor(true, 1).await["store"]["result"], "failed");
    drop(lock);
    let key = b.path("keys/store.key");
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).expect("mode");
    assert_eq!(b.doctor(true, 2).await["permissions"]["result"], "failed");
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).expect("mode");
    let old = fs::read(&key).expect("key");
    fs::write(&key, [9; 32]).expect("replace");
    assert_eq!(b.doctor(true, 2).await["store"]["result"], "failed");
    fs::write(&key, old).expect("put back");
    fs::remove_file(b.path("keys/store.key.state")).expect("marker");
    let report = b.doctor(false, 2).await;
    assert!(report["store"]["detail"].as_str().expect("detail").contains("restored"));
    assert!(!b.path("keys/store.key.state").exists());
}

#[tokio::test]
async fn doctor_remote_failures() {
    let mut b = Bench::new().await;
    b.setup().await;
    for why in ["busy", "paused", "not_synced"] {
        b.door.fault(door::Route::Queue, door::Fault::refusal(503, why, None));
        assert_eq!(b.doctor(false, 0).await["door"]["detail"], why);
    }
    b.door.fault(door::Route::Capabilities, door::Fault::refusal(503, "busy", None));
    assert_eq!(b.doctor(false, 1).await["protection"]["result"], "failed");
    b.door.set_report(None);
    assert_eq!(b.doctor(false, 2).await["protection"]["result"], "failed");
    b.door.set_report(Some(example("check switched off")));
    assert_eq!(b.doctor(false, 2).await["protection"]["result"], "failed");
    b.door.set_report(Some(example("protection active")));
    b.telegram.set_token(TOKEN, BOT_ID + 1);
    assert_eq!(b.doctor(false, 2).await["telegram"]["result"], "failed");
    b.telegram.set_token(TOKEN, BOT_ID);
    let addr = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("address");
    b.configure(&format!("http://{addr}"), &b.telegram.origin(), "off");
    let report = b.doctor(false, 1).await;
    assert_eq!(report["door"]["result"], "failed");
    assert_eq!(report["protection"]["result"], "failed");
    b.configure(&b.door.origin(), &b.telegram.origin(), "off");
    b.door.revoke();
    assert_eq!(b.doctor(false, 2).await["door"]["result"], "failed");
    assert!(b.telegram.polls().is_empty() && b.telegram.send_calls() == 0);
}

#[tokio::test]
async fn doctor_proxy_down() {
    let mut b = Bench::new().await;
    b.setup().await;
    let before = b.telegram.connections();
    let (addr, targets) = proxy("127.0.0.1:0");
    b.configure(&b.door.origin(), "https://api.telegram.org", &addr.to_string());
    assert_eq!(b.doctor(false, 1).await["telegram"]["result"], "failed");
    assert_eq!(targets.try_recv().expect("proxy"), "api.telegram.org:443");
    assert_eq!(before, b.telegram.connections());
}

#[tokio::test]
async fn doctor_after_crash() {
    let mut b = Bench::new().await;
    b.setup().await;
    let mut run = b.start("crash.log").await;
    b.good(&["invite"]).await;
    run.child.kill().expect("kill");
    run.child.wait().expect("wait");
    let path = b.path("data/bridge.redb");
    let before = fs::read(&path).expect("dirty");
    let report = b.doctor(true, 0).await;
    assert_eq!(report["store"]["result"], "skipped");
    assert!(report["store"]["detail"].as_str().expect("detail").contains("start the bridge once"));
    assert!(before == fs::read(path).expect("unchanged"));
    // the way it names: this one checks every page and may repair
    let file = b.path("archive");
    let report = b.good(&["backup", file.to_str().expect("path"), "--json"]).await;
    assert_eq!(serde_json::from_str::<Value>(&report).expect("json")["index"], "ok");
}

#[tokio::test]
async fn doctor_old_bridge() {
    let mut b = Bench::new().await;
    b.setup().await;
    let lock = fs::File::open(b.path("data/lock")).expect("lock");
    lock.try_lock().expect("free");
    let listener = tokio::net::UnixListener::bind(b.socket()).expect("socket");
    let old = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut client, _) = listener.accept().await.expect("client");
        let mut line = String::new();
        BufReader::new(&mut client).read_line(&mut line).await.expect("request");
        client.write_all(b"{\"ok\":false,\"error\":\"malformed request\"}\n").await.expect("reply");
    });
    let report = b.doctor(true, 0).await;
    assert_eq!(report["store"]["result"], "skipped");
    assert!(report["store"]["detail"].as_str().expect("detail").contains("older"));
    old.await.expect("reply");
}

#[tokio::test]
async fn doctor_unlocks_before_dialling() {
    let mut b = Bench::new().await;
    b.setup().await;
    b.telegram.stall_check(true);
    let mut child = b.command(&["doctor"]).stdout(Stdio::null()).spawn().expect("spawn");
    until("getMe", || b.telegram.held() > 0 || child.try_wait().expect("wait").is_some()).await;
    assert!(b.telegram.held() > 0);
    let lock = fs::File::open(b.path("data/lock")).expect("lock");
    lock.try_lock().expect("released");
    b.telegram.stall_check(false);
    assert!(tokio::task::spawn_blocking(move || child.wait().expect("wait")).await.expect("join").success());
}

#[tokio::test]
async fn doctor_does_not_repeat_a_credential_as_a_config_field() {
    let mut b = Bench::new().await;
    for field in [TOKEN, &key(0)] {
        b.also(&format!("{field:?} = true"));
        b.doctor(true, 2).await;
        b.configure(&b.door.origin(), &b.telegram.origin(), "off");
    }
}

#[tokio::test]
#[ignore = "needs OLD_BRIDGE, the program of an earlier version"]
async fn an_older_program_and_back() {
    let old: PathBuf = std::env::var_os("OLD_BRIDGE").expect("OLD_BRIDGE").into();
    let mut b = Bench::new().await;
    let new = std::mem::replace(&mut b.program, old.clone());
    b.setup().await;
    let run = b.start("old.log").await;
    b.admit().await;
    b.telegram.message(&b.anna(), QUESTION);
    b.until_status("first", |s| s["messages"]["open"] == 1).await;
    run.stop().await;

    b.program = new.clone();
    assert_eq!(b.doctor(true, 0).await["index"]["detail"], "made anew at the next start");
    let run = b.start("new.log").await;
    b.telegram.message(&b.anna(), QUESTION);
    b.until_status("second", |s| s["messages"]["open"] == 2).await;
    run.stop().await;
    assert_eq!(b.doctor(true, 0).await["index"]["detail"], "matches the messages");
    let machine = b.good(&["identity"]).await;

    b.program = old;
    let mut run = b.start("back.log").await;
    // a customer has two places, so this one waits
    b.telegram.message(&b.anna(), QUESTION);
    b.until_status("third", |s| s["messages"]["open"] == 2 && s["messages"]["new"] == 1).await;
    run.child.kill().expect("kill");
    run.child.wait().expect("wait");

    b.program = new;
    let run = b.start("again.log").await;
    b.until_status("all three", |s| s["messages"]["open"] == 2 && s["messages"]["new"] == 1).await;
    assert_eq!(b.doctor(true, 0).await["index"]["detail"], "matches the messages");
    run.stop().await;
    assert_eq!(b.door.requests().len(), 2);
    assert_eq!(b.good(&["identity"]).await, machine);
}

/// Only the tests' build knows another Microsoft: the client secret would go there.
#[tokio::test]
#[ignore = "needs BRIDGE, a program built without `testing`"]
async fn a_finished_program_knows_one_microsoft_and_public_authorities_only() {
    assert!(std::env::var_os("BRIDGE").is_some(), "BRIDGE");
    let mut b = Bench::new().await;
    let teams = "[teams]\ntenant = \"11111111-2222-4333-8444-555555555555\"\napp = \"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee\"\n\
                 listen = \"127.0.0.1:3978\"\npublic = \"https://bot.example.org/api/messages\"\nsecret_ends = \"2999-12-31\"\ntrial = true";
    b.also(teams);
    b.bad(&["setup", "--bridge"], 2, "Run identity first.").await;
    b.configure(&b.door.origin(), &b.telegram.origin(), "off");
    b.also(&format!("{teams}\nmicrosoft = \"http://127.0.0.1:1\""));
    b.bad(&["setup", "--bridge"], 2, "microsoft").await;
    // nor another authority for the mail server's certificate
    let email = "[email]\naddress = \"noreply@example.org\"\ndisplay_name = \"Example\"\nsubject = \"Example\"\n\
                 closing = \"This address is not read.\"\nsmtp = \"mail.example.org:465\"\ntrial = true";
    b.configure(&b.door.origin(), &b.telegram.origin(), "off");
    b.also(email);
    b.bad(&["setup", "--bridge"], 2, "Run identity first.").await;
    b.configure(&b.door.origin(), &b.telegram.origin(), "off");
    b.also(&format!("{email}\nauthority = \"/root.der\""));
    b.bad(&["setup", "--bridge"], 2, "authority").await;
}

/// The places of the Containerfile, with `bwrap` in place of a container engine.
#[tokio::test]
#[ignore = "needs bwrap and BRIDGE, a static program"]
async fn the_layout_of_the_container() {
    assert!(std::env::var_os("BRIDGE").is_some(), "BRIDGE");
    let mut b = Bench::new().await;
    for dir in ["data", "keys", "secrets", "backup"] {
        fs::create_dir(b.path(dir)).expect("dir");
        fs::set_permissions(b.path(dir), fs::Permissions::from_mode(0o700)).expect("mode");
    }
    for secret in ["token", "api-key"] {
        fs::copy(b.path(secret), b.path("secrets").join(secret)).expect("copy");
    }
    b.write("config.toml", &format!(
        "door = \"{}\"\ntelegram = \"{}\"\ntor = \"off\"\ndata_dir = \"/var/lib/molt-bridge\"\n\
         key_file = \"/var/lib/molt-bridge-key/store.key\"\nmarker_file = \"/var/lib/molt-bridge-key/marker\"\n\
         [limits]\nper_minute = {MANY}\nper_hour = {MANY}\npolls_per_minute = {MANY}",
        b.door.origin(), b.telegram.origin(),
    ));
    let (bridge, dir) = (b.program.display().to_string(), b.tmp.path().display().to_string());
    let engine = |mounts: &str| format!(
        "#!/bin/sh\nshift 2\nexec bwrap --unshare-all --share-net --uid 65532 --gid 65532 --clearenv --as-pid-1 --die-with-parent \\\n\
         --ro-bind '{bridge}' /usr/local/bin/molt-bridge --ro-bind '{dir}/config.toml' /etc/molt-bridge/config.toml --ro-bind '{dir}/secrets' /secrets --bind '{dir}/backup' /backup \\\n\
         {mounts} --remount-ro / /usr/local/bin/molt-bridge \"$@\"\n",
    );
    let (data, keys) = (format!("--bind '{dir}/data' /var/lib/molt-bridge"), format!("--bind '{dir}/keys' /var/lib/molt-bridge-key"));
    let (script, setup) = (b.path("engine"), ["setup", "--token-file", "/secrets/token", "--api-key-file", "/secrets/api-key"]);
    let write = |mounts: &str| {
        fs::write(&script, engine(mounts)).expect("script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("mode");
    };
    b.program = script.clone();

    // a mount that was forgotten
    for mounts in [&data, &keys] {
        write(mounts);
        let out = b.call(&setup, "").await;
        assert!(!out.status.success() && text(&out).contains("Read-only file system"), "{}", text(&out));
        assert_eq!(fs::read_dir(b.path("data")).expect("dir").count(), 0);
        for f in fs::read_dir(b.path("keys")).expect("dir") {
            fs::remove_file(f.expect("entry").path()).expect("remove");
        }
    }
    write(&format!("{data} {keys}"));
    b.good(&setup).await;
    b.good(&["doctor"]).await;
    let mut run = b.start("run.log").await;
    b.admit().await;
    b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 1).await;
    assert!(b.path("data/bridge.redb").exists() && b.path("keys/store.key").exists() && b.path("keys/marker").exists());

    // the first process of its namespace gets no default for a signal
    let bwrap = run.child.id();
    let inner = fs::read_to_string(format!("/proc/{bwrap}/task/{bwrap}/children")).expect("children");
    let inner = Pid::from_raw(inner.trim().parse().expect("one child")).expect("pid");
    kill_process(inner, Signal::TERM).expect("signal");
    assert_eq!(run.code(Duration::from_secs(5)).await, 0, "{}", run.log());
    let mut run = b.start("again.log").await;
    b.until_status("still open", |s| s["messages"]["open"] == 1).await;
    b.good(&["status"]).await;
    // --die-with-parent takes the bridge along
    run.child.kill().expect("kill");
    run.child.wait().expect("wait");

    b.good(&["backup", "/backup/one"]).await;
    b.good(&["restore", "/backup/one", "--verify", "--key-file", "/var/lib/molt-bridge-key/store.key"]).await;
    fs::rename(b.path("keys/marker"), b.path("marker")).expect("rename");
    b.bad(&["run"], 2, "--accept-restored-state").await;
    fs::rename(b.path("marker"), b.path("keys/marker")).expect("rename");
    fs::rename(b.path("keys/store.key"), b.path("store.key")).expect("rename");
    b.bad(&["run"], 2, "key file is missing").await;
    fs::rename(b.path("store.key"), b.path("keys/store.key")).expect("rename");
    fs::rename(b.path("data/bridge.redb"), b.path("lost")).expect("rename");
    b.good(&["restore", "/backup/one"]).await;
    let _run = b.start("restored.log").await;
    b.until_status("still open", |s| s["messages"]["open"] == 1).await;
}

struct Unit(&'static str, PathBuf);

impl Unit {
    fn systemctl(&self, args: &[&str]) -> Output {
        Command::new("systemctl").arg("--user").args(args).output().expect("systemctl")
    }

    fn show(&self, property: &str) -> String {
        text(&self.systemctl(&["show", "--value", "-p", property, self.0])).trim().to_owned()
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        self.systemctl(&["stop", self.0]);
        self.systemctl(&["reset-failed", self.0]);
        let _ = fs::remove_file(&self.1);
        self.systemctl(&["daemon-reload"]);
    }
}

#[tokio::test]
#[ignore = "needs a systemd user session, takes minutes"]
async fn the_service_outlasts_an_outage_and_stays_down_on_damage() {
    let mut b = Bench::new().await;
    b.setup().await;
    add_anna(&b);
    // nobody listens there
    b.configure("http://127.0.0.1:9", "http://127.0.0.1:9", "off");
    // what only root's systemd can do
    let root = ["User=", "StateDirectory", "IPAddress", "CapabilityBoundingSet", "ProtectHome", "WantedBy"];
    let run = format!("ExecStart={} --config {} run", b.program.display(), b.path("config.toml").display());
    let unit = include_str!("../../../scripts/molt-bridge.service").lines().filter(|l| !root.iter().any(|r| l.starts_with(r)));
    let unit = unit.map(|l| match l {
        "ExecStart=/usr/local/bin/molt-bridge run" => format!("{run}\nReadWritePaths={}", b.tmp.path().display()),
        l => l.to_owned(),
    });
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR")).join("systemd/user");
    fs::create_dir_all(&dir).expect("directory");
    let s = Unit("molt-bridge-rehearsal.service", dir.join("molt-bridge-rehearsal.service"));
    fs::write(&s.1, unit.collect::<Vec<_>>().join("\n")).expect("unit");
    s.systemctl(&["daemon-reload"]);

    let started = s.systemctl(&["start", s.0]);
    assert!(started.status.success(), "{}", text(&started));
    until("socket", || UnixStream::connect(b.socket()).is_ok()).await;
    b.until_status("both down", |s| s["waits"].as_array().is_some_and(|w| w.len() >= 2)).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!((s.show("ActiveState"), s.show("NRestarts")), ("active".into(), "0".into()));
    s.systemctl(&["stop", s.0]);
    assert_eq!(s.show("Result"), "success");

    let whole = fs::read(b.path("data/bridge.redb")).expect("store");
    damage_leaf(&b.path("data/bridge.redb"), "customers");
    s.systemctl(&["reset-failed", s.0]);
    s.systemctl(&["start", s.0]);
    let start = Instant::now();
    while s.show("ActiveState") != "failed" {
        assert!(start.elapsed() < Duration::from_secs(120), "{} {}", s.show("ActiveState"), s.show("NRestarts"));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!((s.show("NRestarts"), s.show("ExecMainStatus")), ("5".into(), "101".into()));
    let to = b.path("copy").to_string_lossy().into_owned();
    b.bad(&["backup", &to], 2, "DB corrupted").await;

    fs::write(b.path("data/bridge.redb"), whole).expect("repair");
    assert!(!s.systemctl(&["start", s.0]).status.success());
    s.systemctl(&["reset-failed", s.0]);
    assert!(s.systemctl(&["start", s.0]).status.success());
    until("socket", || UnixStream::connect(b.socket()).is_ok()).await;
    b.until_status("up again", |s| s["ok"] == true).await;
}

#[tokio::test]
async fn identity_survives_restart_and_restore() {
    let mut b = Bench::new().await;
    // before the setup: the DAO names the machine first
    let first = b.good(&["identity"]).await;
    b.setup().await;
    let key = b.good(&["identity"]).await;
    assert_eq!(first, key);
    b.setup().await;
    assert_eq!(key.len(), 65);
    let public = key.strip_suffix('\n').expect("one line");
    assert!(public.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    for log in ["one.log", "two.log"] {
        let run = b.start(log).await;
        let reply: Value = serde_json::from_str(&b.good(&["identity", "--json"]).await).expect("identity");
        assert_eq!(reply, json!({"ok": true, "machine_key": public}));
        b.good(&["status"]).await;
        b.good(&["doctor", "--offline"]).await;
        run.stop().await;
        assert!(!fs::read_to_string(b.path(log)).expect("log").contains(public));
    }
    b.good(&["doctor", "--offline"]).await;
    let archive = b.path("archive");
    let file = archive.to_str().expect("path");
    b.good(&["backup", file]).await;
    b.good(&["restore", file, "--verify"]).await;
    fs::remove_dir_all(b.path("data")).expect("remove data");
    fs::remove_file(b.path("keys/store.key.state")).expect("remove marker");
    b.good(&["restore", file]).await;
    assert_eq!(b.good(&["identity"]).await, key);
    b.bad(&["run"], 2, "--accept-restored-state").await;

    let store = molt_bridge::store::Store::open(&b.path("data"), &b.path("keys/store.key")).expect("open");
    let machine = store.machine_key().expect("read").expect("machine");
    assert_eq!(machine.public(), public);
    drop(store);
    let seed = machine.test_seed();
    let hex: String = seed.iter().map(|b| format!("{b:02x}")).collect();
    let json = serde_json::to_vec(seed).expect("seed bytes");
    let mut seen = b.printed.clone();
    for path in ["one.log", "two.log", "data/bridge.redb", "archive"] {
        seen.extend(fs::read(b.path(path)).expect("read"));
    }
    for secret in [seed.as_slice(), hex.as_bytes(), &json] {
        assert!(!seen.windows(secret.len()).any(|w| w == secret), "machine secret escaped");
    }

    let mut other = Bench::new().await;
    other.setup().await;
    let run = other.start("other.log").await;
    let second = other.good(&["identity"]).await;
    run.stop().await;
    assert_ne!(second, key);
    assert_eq!(other.good(&["identity"]).await, second);
}

#[tokio::test]
async fn identity_never_creates_a_key_on_an_unaccepted_copy() {
    let mut b = Bench::new().await;
    b.setup().await;
    fs::remove_file(b.path("keys/store.key.state")).expect("remove marker");
    for _ in 0..2 {
        b.bad(&["identity"], 2, "--accept-restored-state").await;
    }
}

#[tokio::test]
async fn export_running_and_stopped() {
    let mut b = Bench::new().await;
    b.setup().await;
    let key = b.good(&["identity"]).await;
    let run = b.start("first.log").await;
    b.admit().await;
    let link = b.good(&["invite"]).await;
    let file = b.path("list");
    let reply = b.good(&["export", file.to_str().expect("path"), "--json"]).await;
    let list: Value = serde_json::from_slice(&fs::read(&file).expect("file")).expect("list");
    assert_eq!(fs::metadata(&file).expect("mode").permissions().mode() & 0o777, 0o600);
    assert_eq!(list["customers"][0]["name"], format!("{FIRST} {LAST}"));
    let digest = list["digest"].as_str().expect("digest");
    assert_eq!(serde_json::from_str::<Value>(&reply).expect("summary"), json!({"ok":true,"customers":1,"digest":digest}));
    let refused = b.run(&["invite", "--unproven"]).await;
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(text(&refused).lines().count(), 1);
    let status = b.good(&["status"]).await;
    assert!(status.contains("export --undo"));
    assert_eq!(b.status().await["exported_at"], list["made_at"]);
    let code = link.trim().split_once("?start=").expect("link").1;
    let person = Person::new(78912345, "Neroli");
    b.telegram.message(&person, &format!("/start {code}"));
    until("start processed", || b.telegram.pending().is_empty()).await;
    assert_eq!(b.ask(json!({"command":"customers"})).await["customers"].as_array().expect("list").len(), 1);
    assert!(run.log().contains("event=exported customers=1"));
    let seen = format!("{}{}{}{}", run.log(), status, b.status().await, text(&refused));
    for private in [FIRST, LAST, USERNAME, &ANNA.to_string(), "78912345", "Neroli", digest, code, key.trim()] {
        assert!(!seen.contains(private));
    }
    b.good(&["block", &ANNA.to_string()]).await;
    run.stop().await;
    b.good(&["doctor", "--offline"]).await;
    let archive = b.path("archive");
    let archive = archive.to_str().expect("path");
    b.good(&["backup", archive]).await;
    b.good(&["restore", archive, "--verify"]).await;
    let second = b.path("second");
    let summary = b.good(&["export", second.to_str().expect("path")]).await;
    let next: Value = serde_json::from_slice(&fs::read(second).expect("file")).expect("list");
    assert_ne!(list["salt"], next["salt"]);
    assert_eq!(next["customers"][0]["state"], "blocked");
    assert!(summary.contains(next["digest"].as_str().expect("digest")));
    let run = b.start("again.log").await;
    b.bad(&["invite"], 2, "export --undo").await;
    b.good(&["export", "--undo"]).await;
    assert!(run.log().contains("event=export_undone customers=1"));
    assert!(b.status().await["exported_at"].is_null());
    b.telegram.message(&person, &format!("/start {code}"));
    until("start processed", || b.telegram.pending().is_empty()).await;
    assert_eq!(b.ask(json!({"command":"customers"})).await["customers"].as_array().expect("list").len(), 2);
    run.stop().await;
    b.good(&["export", "--undo"]).await;
    b.good(&["doctor", "--offline"]).await;
}

#[tokio::test]
async fn export_refused_paths_and_old_state() {
    let mut b = Bench::new().await;
    b.setup().await;
    let path = b.path("list");
    let file = path.to_str().expect("path");
    b.bad(&["export", b.path("data/list").to_str().expect("path")], 2, "outside").await;
    b.write("list", "untouched");
    b.bad(&["export", file], 2, "exists").await;
    assert_eq!(fs::read_to_string(&path).expect("read"), "untouched\n");
    let run = b.start("run.log").await;
    b.good(&["invite"]).await;
    let missing = b.path("missing/list");
    b.bad(&["export", missing.to_str().expect("path")], 1, "file:").await;
    b.good(&["invite"]).await;
    run.stop().await;
    let left = fs::read_dir(b.tmp.path()).expect("list").filter(|f| f.as_ref().expect("file").file_name().to_string_lossy().ends_with(".new"));
    assert_eq!(left.count(), 0);
    b.good(&["export", "--undo"]).await;
    fs::remove_file(b.path("keys/store.key.state")).expect("marker");
    fs::remove_file(&path).expect("remove");
    b.bad(&["export", file], 2, "--accept-restored-state").await;
    assert!(!path.exists());
}

#[tokio::test]
async fn export_undo_without_a_list_leaves_the_marker_alone() {
    use std::os::unix::fs::MetadataExt;

    let mut b = Bench::new().await;
    b.setup().await;
    let marker = b.path("keys/store.key.state");
    let before = fs::metadata(&marker).expect("before");
    b.good(&["export", "--undo"]).await;
    assert_eq!(before.ino(), fs::metadata(marker).expect("after").ino());
}

impl Bench {
    async fn switch_check(&mut self) -> Value {
        let out = self.run(&["switch", "--check", "--json"]).await;
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stderr.is_empty());
        for private in [TOKEN, &key(0), &ANNA.to_string(), FIRST, LAST, USERNAME, QUESTION, ANSWER, "https://t.me/"] {
            assert!(!find(&out.stdout, private));
        }
        let report: Value = serde_json::from_slice(&out.stdout).expect("switch report");
        assert_eq!(report["ok"], false);
        let rows = report["checks"].as_array().expect("checks");
        let names = rows.iter().map(|r| r["check"].as_str().expect("name")).collect::<Vec<_>>();
        assert_eq!(names, ["store", "machine", "customers", "answers", "requests", "dao", "compare"]);
        report["checks"].clone()
    }
}

#[tokio::test]
async fn switch_check_stopped() {
    let mut b = Bench::new().await;
    b.bad(&["switch"], 2, "run setup first").await;
    assert_eq!(b.switch_check().await[0]["result"], "failed");
    b.setup().await;
    let files = ["data/bridge.redb", "keys/store.key", "keys/store.key.state"].map(|p| b.path(p));
    let read = || files.each_ref().map(|p| fs::read(p).expect("state"));
    let before = read();
    let checks = b.switch_check().await;
    assert_eq!(checks[0]["result"], "ok");
    assert_eq!(checks[1]["detail"], "run identity first");
    assert_eq!(checks[2]["detail"], "0 customers");
    assert_eq!(checks[3]["result"], "ok");
    assert_eq!(checks[4]["result"], "ok");
    assert_eq!(checks[5]["detail"], "--api-key-file not given");
    assert_eq!(checks[6]["result"], "skipped");
    assert!(read() == before);
    let pk = b.good(&["identity"]).await;
    let before = read();
    let out = b.run(&["switch", "--check"]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stderr.is_empty() && !find(&out.stdout, pk.trim()));
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 7);
    assert_eq!(b.switch_check().await[1]["result"], "ok");
    assert!(read() == before);
    fs::remove_file(&files[2]).expect("remove marker");
    assert_eq!(b.switch_check().await[0]["result"], "failed");
}

#[tokio::test]
async fn switch_check_running() {
    let mut b = Bench::new().await;
    b.setup().await;
    let pk = b.good(&["identity"]).await;
    let run = b.start("check.log").await;
    assert_eq!(b.switch_check().await[0]["result"], "ok");
    b.admit().await;
    b.question().await;
    b.until_status("open", |s| s["messages"]["open"] == 1).await;
    let checks = b.switch_check().await;
    assert_eq!(checks[2]["detail"], "1 customer");
    assert_eq!((&checks[4]["result"], &checks[4]["detail"]), (&json!("failed"), &json!("1 message, 0 answers unfinished")));
    assert!(!checks.to_string().contains(pk.trim()));
    let file = b.path("list");
    b.good(&["export", file.to_str().expect("path")]).await;
    let at = b.status().await["exported_at"].to_string();
    let out = b.run(&["switch", "--check"]).await;
    for private in [TOKEN, &key(0), &ANNA.to_string(), FIRST, LAST, USERNAME, QUESTION, pk.trim()] {
        assert!(!find(&out.stdout, private));
    }
    assert!(find(&out.stdout, &format!("admission stopped since {at}")));
    // with a key the running bridge asks the DAO: this door does not know the key
    b.write("bridge-key", "mrk_fedcba9876543210_InventedSecretOfTheBotsOwnKey");
    let new = b.path("bridge-key").to_string_lossy().into_owned();
    let out = b.run(&["switch", "--check", "--api-key-file", &new, "--json"]).await;
    let report: Value = serde_json::from_slice(&out.stdout).expect("report");
    assert_eq!((&report["checks"][5]["check"], &report["checks"][5]["result"]), (&json!("dao"), &json!("failed")));
    assert_eq!(report["checks"][5]["detail"], "DAO: invalid_key");
    assert!(!find(&out.stdout, "InventedSecret"));
    run.stop().await;
    // `switch` is refused for the same, before it asks for anything
    let out = b.run(&["switch", "--api-key-file", &new]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(find(&out.stderr, "1 message, 0 answers unfinished"));
}

#[tokio::test]
async fn switch_check_doctor_unchanged() {
    let mut b = Bench::new().await;
    b.setup().await;
    let expected = "ok config valid\nok paths separate files\nok permissions checked\n\
        ok store setup complete, marker current\nok storage within limits\nok index matches the messages\n\
        skipped telegram offline\nskipped door offline\nskipped protection offline\n";
    assert_eq!(b.good(&["doctor", "--offline"]).await, expected);
}

#[tokio::test]
async fn the_switch_takes_a_customer_along_whose_name_is_too_long() {
    use molt_bridge::store::{Customer, CustomerState, Private, Profile, Store, TelegramId};
    let mut b = Bench::new().await;
    b.setup().await;
    let pk = b.good(&["identity"]).await;
    let open = |b: &Bench| Store::open(&b.path("data"), &b.path("keys/store.key")).expect("store");
    let c = Customer {
        user_id: TelegramId(ANNA), state: CustomerState::Active,
        profile: Profile {
            first_name: Private::new(format!("x{}", "é".repeat(512))), last_name: Some(Private::new("y")),
            username: Some(Private::new("u".repeat(65))),
        },
    };
    let store = open(&b);
    store.add_customer(&c).expect("add");
    drop(store);
    assert_eq!(b.switch_check().await[2]["result"], "ok");
    let mut store = open(&b);
    let bot = || molt_bridge::bridge::BotRow {
        bot: "b".repeat(16), provider: "telegram".into(), account: BOT_ID.to_string(), pk: pk.trim().into(),
        state: molt_bridge::bridge::BotState::On, secret: Some(Private::new("c".repeat(64))), invites: vec![],
    };
    let key = Private::new("mrk_0123456789abcdef_bridge");
    // a list of the DAO that lacks a customer of the store is not switched to
    assert!(store.begin_bridge(&"a".repeat(64), bot(), &key, &[], 0).is_err());
    let context = molt_bridge::bridge::context_id(&[0xcc; 32], "telegram", &BOT_ID.to_string(), &c.user_id.0.to_string());
    let row = molt_bridge::bridge::CustomerRow {
        customer: molt_bridge::bridge::customer_id(&bot().bot, &context), context_id: None, context: None, generation: 1,
        state: molt_bridge::bridge::CustomerState::Active, held_until: None,
    };
    // nor to one that names a customer the store does not know
    let other = molt_bridge::bridge::CustomerRow { customer: "d".repeat(16), ..row.clone() };
    assert!(store.begin_bridge(&"a".repeat(64), bot(), &key, &[row.clone(), other], 0).is_err());
    store.begin_bridge(&"a".repeat(64), bot(), &key, std::slice::from_ref(&row), 0).expect("switch");
    drop(store);
    // the store opens again, with the name cut at a character and no username
    let told = open(&b).due(0, "").expect("due").contacts.remove(0);
    assert_eq!((told.customer, told.context.expose().to_owned()), (row.customer, ANNA.to_string()));
    assert_eq!((told.name.expose().to_owned(), told.username.is_none()), (format!("x{}", "é".repeat(511)), true));
    assert_eq!(b.switch_check().await[0]["detail"], "already switched");
}

#[tokio::test]
async fn switch_check_counts_unfinished_answers() {
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("check.log").await;
    b.admit().await;
    b.telegram.fault("sendMessage", Fault::After(Break::Cut));
    let id = b.question().await;
    b.door.answer_with(&id, Some(ANSWER), None);
    b.until_status("uncertain", |s| s["answers"]["uncertain"] == 1).await;
    let checks = b.switch_check().await;
    assert!(checks[4]["detail"].as_str().expect("counts").ends_with(", 1 answer unfinished"));
    run.stop().await;
}

#[tokio::test]
async fn switch_check_after_crash() {
    let mut b = Bench::new().await;
    b.setup().await;
    let mut run = b.start("crash.log").await;
    b.good(&["invite"]).await;
    run.child.kill().expect("kill");
    run.child.wait().expect("wait");
    let checks = b.switch_check().await;
    assert_eq!(checks[0]["result"], "failed");
    assert_eq!(checks[0]["detail"], b.doctor(true, 0).await["store"]["detail"]);
}

#[tokio::test]
async fn the_switch_refuses_a_customer_blocked_here_and_active_at_the_dao() {
    use molt_bridge::bridge::CustomerState;
    use molt_bridge::testing::dao::FakeDao;
    use molt_bridge::testing::dao_http::FakeDaoServer;

    const NEW_KEY: &str = "mrk_fedcba9876543210_InventedSecretOfTheBotsOwnKey";
    const DAO_BOT: &str = "00000000000000aa";
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("log").await;
    b.admit().await;
    b.good(&["block", &ANNA.to_string()]).await;
    run.stop().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    let dao = std::sync::Arc::new(FakeDao::new(&"a".repeat(64), NEW_KEY));
    dao.bot(DAO_BOT, &BOT_ID.to_string(), [3; 32], NEW_KEY, &pk);
    dao.import(DAO_BOT, ANNA, CustomerState::Active);
    let server = FakeDaoServer::start(dao.clone()).await;
    b.configure(&server.origin(), &b.telegram.origin(), "off");
    b.write("bridge-key", NEW_KEY);
    let new = b.path("bridge-key").to_string_lossy().into_owned();
    // the words of the check: src/control/doctor.rs, `switch_compare_pages`
    let id = molt_bridge::bridge::customer_id(DAO_BOT, &molt_bridge::bridge::context_id(&[3; 32], "telegram", &BOT_ID.to_string(), &ANNA.to_string()));
    let differs = format!("1 blocked on one side only: {id} - the DAO votes on them");
    b.bad(&["switch", "--api-key-file", &new], 2, &differs).await;
    let out = b.run(&["switch", "--check", "--api-key-file", &new]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(find(&out.stdout, &format!("failed compare {differs}")));
}

#[tokio::test]
async fn the_switch_takes_the_customers_along_under_a_key_of_the_bots_own() {
    use molt_bridge::bridge::{context_id, customer_id, CustomerState, Dao, DeliveryState};
    use molt_bridge::testing::dao::{Call, FakeDao};
    use molt_bridge::testing::dao_http::FakeDaoServer;

    const NEW_KEY: &str = "mrk_fedcba9876543210_InventedSecretOfTheBotsOwnKey";
    const DAO_BOT: &str = "00000000000000aa";
    const STRANGER: i64 = 7_314_159_299;
    let mut b = Bench::new().await;
    b.setup().await;
    let run = b.start("log").await;
    b.admit().await;
    run.stop().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();

    let dao = std::sync::Arc::new(FakeDao::new(&"a".repeat(64), NEW_KEY));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("time").as_secs();
    dao.advance(now);
    dao.bot(DAO_BOT, &BOT_ID.to_string(), [3; 32], NEW_KEY, &pk);
    let server = FakeDaoServer::start(dao.clone()).await;
    b.configure(&server.origin(), &b.telegram.origin(), "off");
    b.write("bridge-key", NEW_KEY);
    let (old, new) = (b.path("api-key"), b.path("bridge-key"));
    let (old, new) = (old.to_string_lossy().into_owned(), new.to_string_lossy().into_owned());
    // the DAO has to have the customers the bridge has
    b.bad(&["switch", "--api-key-file", &new], 2, "1 of this store not at the DAO - export again").await;
    dao.import(DAO_BOT, ANNA, CustomerState::Active);
    // and no other: the refusal names them
    let id = |chat: i64| customer_id(DAO_BOT, &context_id(&[3; 32], "telegram", &BOT_ID.to_string(), &chat.to_string()));
    dao.import(DAO_BOT, STRANGER + 1, CustomerState::Active);
    let named = format!("1 at the DAO not in this store: {} - the DAO ends them, or export again", id(STRANGER + 1));
    b.bad(&["switch", "--api-key-file", &new], 2, &named).await;
    // the check says the same, and a clean one means the switch goes through
    let check = async |b: &mut Bench, key: &str| {
        let out = b.run(&["switch", "--check", "--api-key-file", key]).await;
        assert!(out.stderr.is_empty() && !find(&out.stdout, NEW_KEY) && !find(&out.stdout, &ANNA.to_string()));
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (code, said) = check(&mut b, &new).await;
    assert!(code == Some(2) && said.contains(&format!("failed compare {named}")), "{said}");
    dao.end(&id(STRANGER + 1));
    b.bad(&["switch", "--api-key-file", &old], 2, "new key of its own").await;
    let (code, said) = check(&mut b, &old).await;
    assert!(code == Some(2) && said.contains("new key of its own"), "{said}");
    let (code, said) = check(&mut b, &new).await;
    assert!(code == Some(0) && said.contains("ok compare the same on both sides"), "{said}");
    assert!(b.good(&["switch", "--api-key-file", &new]).await.contains("Switched"));
    b.bad(&["switch", "--api-key-file", &new], 2, "already switched").await;
    // a customer the DAO takes in later, of a chat this store never saw
    dao.import(DAO_BOT, STRANGER, CustomerState::Active);

    let run = b.start("log2").await;
    // the chat the store knew is told to the DAO, and no other
    until("contact", || dao.calls().contains(&Call::Contact)).await;
    b.telegram.message(&b.anna(), QUESTION);
    until("event", || dao.heard(&id(ANNA)) == 1).await;
    let reply = dao.reply(&id(ANNA), ANSWER, now + 5000);
    dao.advance(600);
    until("sent", || b.telegram.sent().iter().any(|s| s.chat_id == ANNA && s.text == ANSWER)).await;
    let start = Instant::now();
    while dao.action(&reply).await.expect("action").state != DeliveryState::Done {
        assert!(start.elapsed() < Duration::from_secs(60), "not done:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // a reply an earlier machine called ended: shown to the operator, and ended on their word alone
    use molt_bridge::bridge::{BridgeRefusal, Error};
    b.telegram.message(&b.anna(), QUESTION);
    until("second event", || dao.heard(&id(ANNA)) == 2).await;
    let doubted = dao.reply(&id(ANNA), ANSWER, now + 5000);
    dao.said_ended(&doubted);
    dao.advance(600);
    let line = format!("{doubted} said ended - customer {}", id(ANNA));
    let start = Instant::now();
    while !b.good(&["status"]).await.contains(&line) {
        assert!(start.elapsed() < Duration::from_secs(60), "not shown:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let reports = dao.calls().iter().filter(|c| **c == Call::Report).count();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(dao.calls().iter().filter(|c| **c == Call::Report).count(), reports);
    assert_eq!(dao.action(&doubted).await.expect("action").state, DeliveryState::Uncertain);
    // a word the DAO does not take is tried again by hand
    dao.fault_at(Call::Report, Error::Refused(BridgeRefusal::NotSynced));
    let told = || dao.calls().iter().filter(|c| **c == Call::Report).count();
    b.bad(&["settle", &doubted], 2, "Not ended - try again.").await;
    assert!(b.good(&["status"]).await.contains(&line));
    // one try a command, and none after it
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(told(), reports + 1);
    dao.no_fault();
    assert!(b.good(&["settle", &doubted]).await.contains("Ended."));
    assert_eq!(told(), reports + 2);
    // an id the list did not name so is no reply to end
    b.bad(&["settle", &doubted], 2, "not possible").await;
    assert_eq!(told(), reports + 2);
    assert_eq!(dao.action(&doubted).await.expect("action").state, DeliveryState::Cancelled);
    assert!(!b.good(&["status"]).await.contains(&line));
    assert_eq!(b.telegram.sent().iter().filter(|s| s.chat_id == ANNA && s.text == ANSWER).count(), 1);
    let log = run.log();
    run.stop().await;
    assert_eq!(dao.calls().iter().filter(|c| **c == Call::Contact).count(), 1, "{log}");
    assert_eq!(dao.heard(&id(STRANGER)), 0);
    assert!(!dao.broken(), "{log}");
}

/// A stopped bridge of the API key mode with one customer, a backup of it, and a DAO that names it.
async fn before_switch(b: &mut Bench, bot: &str, key: &str) -> (std::sync::Arc<molt_bridge::testing::dao::FakeDao>, String) {
    b.setup().await;
    let run = b.start("log").await;
    b.admit().await;
    run.stop().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.good(&["backup", b.path("before").to_str().expect("path")]).await;
    let dao = std::sync::Arc::new(molt_bridge::testing::dao::FakeDao::new(&"a".repeat(64), key));
    dao.advance(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("time").as_secs());
    dao.bot(bot, &BOT_ID.to_string(), [3; 32], key, &pk);
    dao.import(bot, ANNA, molt_bridge::bridge::CustomerState::Active);
    b.write("bridge-key", key);
    (dao, pk)
}

#[tokio::test]
async fn the_first_run_ends_the_api_key_mode_once_the_dao_names_the_machine() {
    use molt_bridge::bridge::{context_id, customer_id};
    use molt_bridge::testing::dao::Call;
    use molt_bridge::testing::dao_http::FakeDaoServer;

    const NEW_KEY: &str = "mrk_fedcba9876543210_InventedSecretOfTheBotsOwnKey";
    const DAO_BOT: &str = "00000000000000aa";
    let mut b = Bench::new().await;
    let (dao, pk) = before_switch(&mut b, DAO_BOT, NEW_KEY).await;
    let server = FakeDaoServer::start(dao.clone()).await;
    b.configure(&server.origin(), &b.telegram.origin(), "off");
    let new = b.path("bridge-key").to_string_lossy().into_owned();
    let said = b.good(&["switch", "--api-key-file", &new]).await;
    assert!(said.contains("Until the first run a backup from before is the way back."), "{said}");
    // a message that comes before the first run, and one of somebody the DAO took in meanwhile
    const LATER: i64 = 7_314_159_299;
    b.telegram.message(&b.anna(), QUESTION);
    dao.import(DAO_BOT, LATER, molt_bridge::bridge::CustomerState::Active);
    b.telegram.message(&molt_bridge::testing::telegram::Person::new(LATER, "Aurelia"), QUESTION);
    let id = |chat: i64| customer_id(DAO_BOT, &context_id(&[3; 32], "telegram", &BOT_ID.to_string(), &chat.to_string()));
    let anna = id(ANNA);
    // another DAO at the door ends the run, and nothing is read
    let other = std::sync::Arc::new(molt_bridge::testing::dao::FakeDao::new(&"b".repeat(64), NEW_KEY));
    other.bot(DAO_BOT, &BOT_ID.to_string(), [3; 32], NEW_KEY, &pk);
    let elsewhere = FakeDaoServer::start(other.clone()).await;
    b.configure(&elsewhere.origin(), &b.telegram.origin(), "off");
    let polls = b.telegram.polls().len();
    b.bad(&["run"], 2, "Another DAO answers at the door.").await;
    assert_eq!(b.telegram.polls().len(), polls);
    b.configure(&server.origin(), &b.telegram.origin(), "off");
    // while the DAO names another machine nothing is read and nothing told
    dao.machine(DAO_BOT, NEW_KEY, &"c".repeat(64));
    let polls = b.telegram.polls().len();
    let run = b.start("log2").await;
    until("waits", || run.log().contains("event=api_mode_waits")).await;
    assert!(b.telegram.polls().len() == polls && !dao.calls().contains(&Call::Contact) && dao.heard(&anna) == 0);
    dao.machine(DAO_BOT, NEW_KEY, &pk);
    until("ended", || run.log().contains("event=api_mode_ended")).await;
    until("event", || dao.heard(&anna) == 1).await;
    until("event of the later one", || dao.heard(&id(LATER)) == 1).await;
    let status = b.good(&["status"]).await;
    assert!(status.contains("old key") && status.contains(" - have it revoked in the DAO"), "{status}");
    assert!(status.contains("none from before the switch may be started"), "{status}");
    run.stop().await;
    let run = b.start("log3").await;
    until("checked", || run.log().contains("event=bot_checked")).await;
    b.telegram.message(&b.anna(), "Second");
    until("event", || dao.heard(&anna) == 2).await;
    let log = run.log();
    run.stop().await;
    assert!(!log.contains("api_mode") && !dao.broken(), "{log}");
}

#[tokio::test]
async fn a_backup_from_before_the_switch_starts_in_the_old_mode_until_the_first_run() {
    use molt_bridge::testing::dao_http::FakeDaoServer;

    const NEW_KEY: &str = "mrk_fedcba9876543210_InventedSecretOfTheBotsOwnKey";
    let mut b = Bench::new().await;
    let (dao, _) = before_switch(&mut b, "00000000000000aa", NEW_KEY).await;
    let server = FakeDaoServer::start(dao.clone()).await;
    let old = fs::read_to_string(b.path("config.toml")).expect("config");
    b.configure(&server.origin(), &b.telegram.origin(), "off");
    let new = b.path("bridge-key").to_string_lossy().into_owned();
    b.good(&["switch", "--api-key-file", &new]).await;
    b.write("config.toml", &old);
    fs::remove_dir_all(b.path("data")).expect("remove");
    b.good(&["restore", b.path("before").to_str().expect("path")]).await;
    let run = b.spawn("back.log", &["run", "--accept-restored-state"]);
    until("ready", || run.log().contains("event=ready")).await;
    let status = b.status().await;
    assert!(status["mode"] != "bridge", "{status}");
    assert_eq!(b.ask(json!({"command": "customers"})).await["customers"].as_array().expect("list").len(), 1);
    b.telegram.message(&b.anna(), QUESTION);
    b.until_status("open", |s| s["messages"]["open"] == 1).await;
    run.stop().await;
}

