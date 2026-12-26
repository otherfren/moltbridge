//! The real binary in the bridge mode, against a served simulated DAO and the Telegram fake.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use molt_bridge::bridge::{context_id, customer_id, Dao, DeliveryState};
use molt_bridge::store::Private;
use molt_bridge::testing::dao::{Call, FakeDao};
use molt_bridge::testing::dao_http::FakeDaoServer;
use molt_bridge::testing::telegram::{FakeTelegram, Person, BOT_ID, TOKEN};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::json;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_InventedSecretOfTheBotsOwnKey";
const BOT: &str = "00000000000000aa";
const SECRET: [u8; 32] = [3; 32];
const CODE: &str = "00000000000000000000000000000000000000000000000000000000000000b0";
const ANNA: i64 = 7_314_159_265;
const QUESTION: &str = "Where is my turquoise parcel?";
const ANSWER: &str = "It waits in the vermilion hall.";

struct Bench {
    program: PathBuf,
    tmp: tempfile::TempDir,
    telegram: FakeTelegram,
    dao: Arc<FakeDao>,
    _server: FakeDaoServer,
    /// The DAO's clock.
    now: std::cell::Cell<u64>,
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

    async fn stop(mut self) -> String {
        kill_process(Pid::from_child(&self.child), Signal::TERM).expect("signal");
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                assert_eq!(status.code(), Some(0), "{}", self.log());
                return self.log();
            }
            assert!(start.elapsed() < Duration::from_secs(10), "still running:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn customer() -> String {
    customer_id(BOT, &context_id(&SECRET, "telegram", &BOT_ID.to_string(), &ANNA.to_string()))
}

impl Bench {
    async fn new() -> Bench {
        let dao = Arc::new(FakeDao::new(RID, KEY));
        // the bridge goes by the time of day
        let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_secs();
        dao.advance(now);
        let server = FakeDaoServer::start(dao.clone()).await;
        let telegram = FakeTelegram::start().await;
        let b = Bench {
            program: env!("CARGO_BIN_EXE_molt-bridge").into(), tmp: tempfile::tempdir().expect("tempdir"),
            telegram, dao, _server: server, now: now.into(),
        };
        b.write("config.toml", &format!(
            "door = \"{}\"\ntelegram = \"{}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"",
            b._server.origin(), b.telegram.origin(), b.path("data").display(), b.path("keys/store.key").display(),
        ));
        b.write("token", TOKEN);
        b.write("api-key", KEY);
        b
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.path(name), format!("{content}\n")).expect("write");
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o600)).expect("mode");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.program);
        c.arg("--config").arg(self.path("config.toml")).args(args).stdin(Stdio::null());
        c
    }

    async fn call(&self, args: &[&str]) -> Output {
        let mut c = self.command(args);
        // the fakes run on this thread
        tokio::task::spawn_blocking(move || {
            let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
            let _ = child.stdin.take().expect("stdin").write_all(b"");
            child.wait_with_output().expect("output")
        })
        .await
        .expect("join")
    }

    async fn good(&self, args: &[&str]) -> String {
        let out = self.call(args).await;
        assert!(out.status.success(), "{args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("utf-8")
    }

    async fn bad(&self, args: &[&str], code: i32, says: &str) {
        let out = self.call(args).await;
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {said}");
        assert!(said.contains(says), "{args:?}: {said}");
    }

    async fn setup(&self) -> String {
        let (token, key) = (self.path("token"), self.path("api-key"));
        let (token, key) = (token.to_string_lossy().into_owned(), key.to_string_lossy().into_owned());
        self.good(&["setup", "--bridge", "--token-file", &token, "--api-key-file", &key]).await
    }

    async fn start(&self, name: &str) -> Running {
        let log = self.path(name);
        let child = self.command(&["run"]).stdout(Stdio::null()).stderr(fs::File::create(&log).expect("log")).spawn();
        let mut r = Running { child: child.expect("spawn"), log };
        until("ready", || {
            assert!(r.child.try_wait().expect("wait").is_none(), "ended:\n{}", r.log());
            r.log().contains("event=ready")
        })
        .await;
        r
    }

    fn pass(&self, secs: u64) {
        self.dao.advance(secs);
        self.now.set(self.now.get() + secs);
    }

    fn anna(&self) -> Person {
        Person::new(ANNA, "Aurelia")
    }

    async fn state(&self, reply: &str) -> DeliveryState {
        self.dao.action(reply).await.expect("action").state
    }
}

#[tokio::test]
async fn a_reply_that_waits_for_seats_is_ended_on_the_operators_word() {
    let b = Bench::new().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.dao.bot(BOT, &BOT_ID.to_string(), SECRET, KEY, &pk);
    b.dao.invite(BOT, "0000000000000001", &Private::new(CODE), b.now.get() + 90_000);
    b.setup().await;
    let run = b.start("log").await;
    b.telegram.message(&b.anna(), &format!("/start {CODE}"));
    until("redemption", || !b.dao.pending(BOT).is_empty()).await;
    b.dao.admit(BOT, &b.dao.pending(BOT).remove(0));
    b.pass(600);
    b.telegram.message(&b.anna(), QUESTION);
    until("event", || b.dao.heard(&customer()) == 1).await;
    b.dao.seats(1, 2);
    let id = b.dao.reply(&customer(), ANSWER, b.now.get() + 5000);
    b.pass(600);
    let line = format!("{id} for seats, 1 of 2");
    let start = Instant::now();
    while !b.good(&["status"]).await.contains(&line) {
        assert!(start.elapsed() < Duration::from_secs(60), "not shown:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // shown first, ended only on the second word
    b.bad(&["settle", &id], 2, "0 of 1 parts sent - the rest will not be").await;
    assert_eq!(b.state(&id).await, DeliveryState::Begun);
    assert!(b.good(&["settle", &id, "--rest"]).await.contains("Ended."));
    let start = Instant::now();
    while b.state(&id).await != DeliveryState::Cancelled {
        assert!(start.elapsed() < Duration::from_secs(60), "not ended:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!b.good(&["status"]).await.contains(&id));
    b.bad(&["settle", &id, "--rest"], 2, "not possible").await;
    assert!(b.telegram.sent().iter().all(|s| s.chat_id != ANNA));
    // a reply the DAO keeps back for a hold is shown with its customer
    b.dao.seats(2, 2);
    b.dao.hold(&customer(), 3000);
    let held = b.dao.reply(&customer(), ANSWER, b.now.get() + 5000);
    b.pass(600);
    let line = format!("waiting    {held} customer held, ");
    let start = Instant::now();
    while !b.good(&["status"]).await.contains(&line) {
        assert!(start.elapsed() < Duration::from_secs(60), "not shown:\n{}\n{}", b.good(&["status"]).await, run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let log = run.stop().await;
    assert!(!b.dao.broken(), "{log}");
}

#[tokio::test]
async fn files_go_both_ways_through_a_running_bridge() {
    let b = Bench::new().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.dao.bot(BOT, &BOT_ID.to_string(), SECRET, KEY, &pk);
    b.dao.invite(BOT, "0000000000000001", &Private::new(CODE), b.now.get() + 90_000);
    b.setup().await;
    let doctor = b.good(&["doctor"]).await;
    assert!(doctor.contains("ok files from customers up to 64 KB - the DAO can raise it by vote, to customers up to 20 MB"), "{doctor}");

    let run = b.start("log").await;
    b.telegram.message(&b.anna(), &format!("/start {CODE}"));
    until("redemption", || !b.dao.pending(BOT).is_empty()).await;
    b.dao.admit(BOT, &b.dao.pending(BOT).remove(0));
    b.pass(600);
    b.telegram.hold_file("InventedFileId", Some(b"turquoise bytes"));
    let document = json!({"file_id": "InventedFileId", "file_name": "parcel.pdf", "mime_type": "application/pdf", "file_size": 15});
    b.telegram.post(&b.anna(), json!({"caption": QUESTION, "document": document}));
    until("file", || !b.dao.files_of(&customer()).is_empty()).await;
    assert_eq!(b.dao.files_of(&customer()), [("parcel.pdf".to_owned(), b"turquoise bytes".to_vec())]);
    assert_eq!(b.dao.told(&customer()), [(Some(QUESTION.to_owned()), None, 1)]);

    let id = b.dao.reply_files(&customer(), ANSWER, &[("hall.txt", "text/plain", b"vermilion bytes")], b.now.get() + 5000);
    b.pass(600);
    let start = Instant::now();
    while b.state(&id).await != DeliveryState::Done {
        assert!(start.elapsed() < Duration::from_secs(60), "not done:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sent: Vec<_> = b.telegram.sent().into_iter().filter(|s| s.chat_id == ANNA).collect();
    assert_eq!(sent.len(), 2);
    assert_eq!((sent[0].text.as_str(), &sent[0].file), (ANSWER, &None));
    assert_eq!(sent[1].file, Some(("hall.txt".to_owned(), "text/plain".to_owned(), b"vermilion bytes".to_vec())));
    let status = b.good(&["status"]).await;
    assert!(status.contains("files      from customers up to 64 KB - the DAO can raise it by vote, to customers up to 20 MB"), "{status}");

    let log = run.stop().await;
    assert!(!b.dao.broken(), "{log}");
    for secret in [QUESTION, ANSWER, "InventedSecret", "InventedFileId", "parcel", "hall.txt", &ANNA.to_string(), &TOKEN[10..]] {
        assert!(!log.contains(secret), "{secret} in the log:\n{log}");
    }
}

#[tokio::test]
async fn a_new_bridge_takes_a_customer_in_and_carries_a_reply_out() {
    let b = Bench::new().await;
    b.bad(&["setup", "--bridge", "--token-file", "/dev/null", "--api-key-file", "/dev/null"], 2, "Run identity first").await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.dao.bot(BOT, &BOT_ID.to_string(), SECRET, KEY, &pk);
    b.dao.invite(BOT, "0000000000000001", &Private::new(CODE), b.now.get() + 90_000);
    assert!(b.setup().await.contains("Bridge mode"));
    assert_eq!(b.good(&["identity"]).await.trim(), pk);
    let (token, key) = (b.path("token"), b.path("api-key"));
    b.bad(&["setup", "--bridge", "--token-file", &token.to_string_lossy(), "--api-key-file", &key.to_string_lossy()], 2, "Already set up").await;
    let doctor = b.good(&["doctor"]).await;
    assert!(doctor.contains("ok store setup complete, marker current, bridge mode") && doctor.contains("ok dao bot on"), "{doctor}");

    let run = b.start("log").await;
    b.telegram.message(&b.anna(), &format!("/start {CODE}"));
    until("redemption", || !b.dao.pending(BOT).is_empty()).await;
    b.dao.admit(BOT, &b.dao.pending(BOT).remove(0));
    b.pass(600);
    b.telegram.message(&b.anna(), QUESTION);
    until("event", || b.dao.heard(&customer()) == 1).await;
    let id = b.dao.reply(&customer(), ANSWER, b.now.get() + 5000);
    b.pass(600);
    until("sent", || b.telegram.sent().iter().any(|s| s.chat_id == ANNA && s.text == ANSWER)).await;
    let start = Instant::now();
    while b.state(&id).await != DeliveryState::Done {
        assert!(start.elapsed() < Duration::from_secs(60), "not done:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(b.telegram.sent().iter().filter(|s| s.chat_id == ANNA).count(), 1);
    let status = b.good(&["status"]).await;
    assert!(status.contains("bridge") && status.contains(BOT), "{status}");
    let doctor = b.good(&["doctor"]).await;
    assert!(doctor.contains("ok telegram") && doctor.contains("ok dao bot on"), "{doctor}");

    let log = run.stop().await;
    assert!(!b.dao.broken(), "{log}");
    assert!(!b.dao.calls().contains(&Call::Report) || log.contains("event=part"), "{log}");
    for secret in [QUESTION, ANSWER, "InventedSecret", &ANNA.to_string(), "Aurelia", &TOKEN[10..]] {
        assert!(!log.contains(secret), "{secret} in the log:\n{log}");
    }
    // after a restart the bridge goes on, and nothing is asked or sent twice
    let redeemed = b.dao.calls().iter().filter(|c| **c == Call::Redeem).count();
    let run = b.start("log").await;
    b.telegram.message(&b.anna(), "Thank you.");
    until("second event", || b.dao.heard(&customer()) == 2).await;
    let log = run.stop().await;
    assert_eq!(b.telegram.sent().iter().filter(|s| s.chat_id == ANNA).count(), 1, "{log}");
    assert_eq!(b.dao.calls().iter().filter(|c| **c == Call::Redeem).count(), redeemed, "{log}");
    assert_eq!(b.dao.pending(BOT).len(), 1);
    assert!(!b.dao.broken(), "{log}");
}
