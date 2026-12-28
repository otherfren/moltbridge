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
use molt_bridge::testing::telegram::{Break, FakeTelegram, Fault, Person, BOT_ID, TOKEN};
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
        self.started(name, &["run"]).await
    }

    async fn started(&self, name: &str, args: &[&str]) -> Running {
        let log = self.path(name);
        let child = self.command(args).stdout(Stdio::null()).stderr(fs::File::create(&log).expect("log")).spawn();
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
    b.bad(&["settle", &id], 2, "0 of 1 parts sent - the rest waits. To end it: settle").await;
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
async fn a_new_token_and_a_new_key_are_taken_for_this_bot_and_this_machine_only() {
    const TOKEN_2: &str = "110201543:InventedSecondTokenOfTheSameBot";
    const TOKEN_3: &str = "110201543:InventedThirdTokenOfTheSameBot";
    const KEY_2: &str = "mrk_0123456789abcdef_InventedSecondSecretOfTheKey";
    const KEY_3: &str = "mrk_fedcba9876543210_InventedSecretOfAnotherKey";
    let b = Bench::new().await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.dao.bot(BOT, &BOT_ID.to_string(), SECRET, KEY, &pk);
    b.dao.invite(BOT, "0000000000000001", &Private::new(CODE), b.now.get() + 90_000);
    b.setup().await;
    let token = b.path("token").to_string_lossy().into_owned();
    let key = b.path("api-key").to_string_lossy().into_owned();

    // stopped: the token of another bot is not taken, the same bot's is
    b.telegram.set_token(TOKEN_2, BOT_ID + 1);
    b.write("token", TOKEN_2);
    b.bad(&["new-token", "--token-file", &token], 2, "another bot").await;
    b.bad(&["doctor"], 2, "").await;
    b.telegram.set_token(TOKEN_2, BOT_ID);
    assert!(b.good(&["new-token", "--token-file", &token]).await.contains("Bot token checked and stored."));
    // stopped: a key the DAO does not know, one that names another machine, and the right one
    b.write("api-key", KEY_2);
    b.bad(&["new-key", "--api-key-file", &key], 2, "").await;
    b.dao.rekey(KEY_2);
    // the key names this machine, for another bot only
    b.dao.bot("00000000000000bb", &(BOT_ID + 1).to_string(), SECRET, KEY_2, &pk);
    b.dao.machine(BOT, KEY, &pk);
    b.bad(&["new-key", "--api-key-file", &key], 2, "does not name this machine").await;
    b.dao.machine(BOT, KEY_2, &"c".repeat(64));
    b.bad(&["new-key", "--api-key-file", &key], 2, "does not name this machine").await;
    b.dao.machine(BOT, KEY_2, &pk);
    // another DAO at the door, with the same bot, machine and key
    b.dao.set_rid(&"e".repeat(64));
    b.bad(&["new-key", "--api-key-file", &key], 2, "Another DAO answers").await;
    b.dao.set_rid(RID);
    assert!(b.good(&["new-key", "--api-key-file", &key]).await.contains("API key checked and stored."));
    let doctor = b.good(&["doctor"]).await;
    assert!(doctor.contains("ok telegram") && doctor.contains("ok dao bot on"), "{doctor}");

    // running: both again, and the customer's messages go on
    let run = b.start("log").await;
    b.telegram.message(&b.anna(), &format!("/start {CODE}"));
    until("redemption", || !b.dao.pending(BOT).is_empty()).await;
    b.dao.admit(BOT, &b.dao.pending(BOT).remove(0));
    b.pass(600);
    b.telegram.message(&b.anna(), QUESTION);
    until("event", || b.dao.heard(&customer()) == 1).await;
    b.telegram.set_token(TOKEN_3, BOT_ID);
    b.telegram.message(&b.anna(), "Second.");
    let start = Instant::now();
    while !b.good(&["status"]).await.contains("telegram   failing for") {
        assert!(start.elapsed() < Duration::from_secs(60), "not shown:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    b.write("token", TOKEN_2);
    b.bad(&["new-token", "--token-file", &token], 2, "token refused").await;
    b.write("token", TOKEN_3);
    assert!(b.good(&["new-token", "--token-file", &token]).await.contains("Bot token checked and stored."));
    until("second event", || b.dao.heard(&customer()) == 2).await;
    let start = Instant::now();
    while b.good(&["status"]).await.contains("telegram   failing") {
        assert!(start.elapsed() < Duration::from_secs(60), "still failing:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    b.dao.rekey(KEY_3);
    b.telegram.message(&b.anna(), "Third.");
    let start = Instant::now();
    while !b.good(&["status"]).await.contains("API key refused") {
        assert!(start.elapsed() < Duration::from_secs(60), "not shown:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    b.write("api-key", KEY_3);
    assert!(b.good(&["new-key", "--api-key-file", &key]).await.contains("API key checked and stored."));
    until("third event", || b.dao.heard(&customer()) == 3).await;
    let start = Instant::now();
    while b.good(&["status"]).await.contains("API key refused") {
        assert!(start.elapsed() < Duration::from_secs(60), "still refused:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let log = run.stop().await;
    assert!(!b.dao.broken(), "{log}");
    for secret in [&TOKEN_2[10..], &TOKEN_3[10..], &KEY_2[21..], &KEY_3[21..]] {
        assert!(!log.contains(secret), "{secret} in the log:\n{log}");
    }
}

#[tokio::test]
async fn a_reply_of_an_accepted_old_state_goes_on_by_the_operators_word_only() {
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
    let (sent, calls) = (|| b.telegram.sent().iter().filter(|s| s.text == ANSWER).count(), b.telegram.send_calls());
    b.telegram.fault("sendMessage", Fault::retry_after(600));
    let id = b.dao.reply(&customer(), ANSWER, b.now.get() + 5000);
    b.pass(600);
    until("the first try", || b.telegram.send_calls() > calls).await;
    run.stop().await;
    let backup = b.path("backup").to_string_lossy().into_owned();
    b.good(&["backup", &backup]).await;
    // it leaves after the backup, and the DAO never hears of it
    b.dao.fault_at(Call::Report, molt_bridge::bridge::Error::MaybeSent);
    let run = b.start("log").await;
    until("sent", || sent() == 1).await;
    run.stop().await;
    b.dao.no_fault();
    fs::remove_dir_all(b.path("data")).expect("lost");
    b.good(&["restore", &backup]).await;
    b.bad(&["run"], 2, "--accept-restored-state").await;
    let run = b.started("log", &["run", "--accept-restored-state"]).await;
    let start = Instant::now();
    while b.state(&id).await != DeliveryState::Uncertain {
        assert!(start.elapsed() < Duration::from_secs(60), "not in doubt:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(b.good(&["status"]).await.contains(&id));
    b.good(&["resolve", &id, "1", "sent"]).await;
    let start = Instant::now();
    while b.state(&id).await != DeliveryState::Done {
        assert!(start.elapsed() < Duration::from_secs(60), "not done:\n{}", run.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = run.stop().await;
    assert_eq!(sent(), 1);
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
    // the first download breaks off in the middle: its address, which holds the token, is shown nowhere
    b.telegram.fault("download", Fault::After(Break::Cut));
    let message = b.telegram.post(&b.anna(), json!({"caption": QUESTION, "document": document}));
    until("download", || b.telegram.downloads().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let shown = format!("{}{}", b.good(&["status"]).await, b.good(&["status", "--json"]).await);
    assert!(b.dao.files_of(&customer()).is_empty());
    for secret in ["InventedFileId", "/file/bot", &TOKEN[..9], &TOKEN[10..]] {
        assert!(!shown.contains(secret), "{secret} in status:\n{shown}");
    }
    b.pass(600);
    until("file", || !b.dao.files_of(&customer()).is_empty()).await;
    assert_eq!(b.dao.files_of(&customer()), [("parcel.pdf".to_owned(), b"turquoise bytes".to_vec())]);
    assert_eq!(b.dao.told(&customer()), [(Some(QUESTION.to_owned()), None, 1)]);
    // the customer exchanges the file by an edit: its word says a file is not shown, and none is brought
    b.telegram.hold_file("InventedOtherId", Some(b"other bytes"));
    let other = json!({"file_id": "InventedOtherId", "file_name": "other.pdf", "mime_type": "application/pdf", "file_size": 11});
    b.telegram.edit(&b.anna(), message, json!({"caption": "Edited.", "document": other}));
    until("edit", || b.dao.told(&customer()).len() == 2).await;
    assert_eq!(b.dao.told(&customer())[1], (Some("Edited.".to_owned()), Some("document".to_owned()), 0));
    assert_eq!(b.dao.files_of(&customer()).len(), 1);
    assert_eq!(b.telegram.downloads().len(), 2);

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
    for secret in [QUESTION, ANSWER, "InventedSecret", "InventedFileId", "parcel", "hall.txt", &ANNA.to_string(), &TOKEN[10..], "/file/bot"] {
        assert!(!log.contains(secret), "{secret} in the log:\n{log}");
    }
}

#[tokio::test]
async fn a_new_bridge_takes_a_customer_in_and_carries_a_reply_out() {
    let b = Bench::new().await;
    b.bad(&["setup", "--bridge", "--token-file", "/dev/null", "--api-key-file", "/dev/null"], 2, "Run identity first").await;
    let pk = b.good(&["identity"]).await.trim().to_owned();
    // before the members voted the bot: nothing to wait for
    let (token, key) = (b.path("token").to_string_lossy().into_owned(), b.path("api-key").to_string_lossy().into_owned());
    b.bad(&["setup", "--bridge", "--token-file", &token, "--api-key-file", &key], 2, "The DAO names no bot for this key.").await;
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
