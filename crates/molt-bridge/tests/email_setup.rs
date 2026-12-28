//! The real binary from its setup to the first mails, beside a DAO and a mail server on this machine.

mod authority;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use authority::certified;
use molt_bridge::bridge::{Dao as _, DeliveryState as D, PartResult};
use molt_bridge::email::{self, MainKey, Request};
use molt_bridge::testing::dao::FakeDao;
use molt_bridge::testing::dao_http::FakeDaoServer;
use molt_bridge::testing::mail::{Do, Host, Plan, When, PASSWORD, USER};
use rustls::version::{TLS12, TLS13};
use serde_json::Value;
use zeroize::Zeroizing;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_InventedSecretOfTheBotsOwnKey";
const BOT: &str = "00000000000000aa";
const ANNA: &str = "anna@example.org";
const CLOSING: &str = "This address is not read. To reply: https://example.org/contact";
const SETUP: [&str; 6] = ["setup", "--bridge", "--token-file", "password", "--api-key-file", "apikey"];

struct Bench {
    tmp: tempfile::TempDir,
    dao: Arc<FakeDao>,
    server: FakeDaoServer,
    mail: Host,
    /// Where the good mail server listens.
    at: String,
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_secs()
}

fn text(out: &Output) -> String {
    [String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)].concat()
}

impl Bench {
    /// A machine the DAO names for its email bot, before the setup.
    async fn new() -> Bench {
        let dao = Arc::new(FakeDao::new(RID, KEY));
        dao.advance(now());
        let (root, tls) = certified(1, &TLS13, "127.0.0.1", 2100);
        let mail = Host::default();
        let (at, _) = mail.clone().listen(tls).await;
        let b = Bench { tmp: tempfile::tempdir().expect("tempdir"), server: FakeDaoServer::start(dao.clone()).await, dao, mail, at: at.to_string() };
        fs::write(b.path("root.der"), &root).expect("root");
        b.config(&b.at, "trial = true");
        let pk = b.good(&["identity"]).await.trim().to_owned();
        b.dao.bot_of("email", BOT, USER, [3; 32], KEY, &pk);
        b.write("password", PASSWORD);
        b.write("wrong", "another password");
        b.write("apikey", KEY);
        b
    }

    fn config(&self, smtp: &str, more: &str) {
        self.write("config.toml", &format!(
            "door = \"{}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n[email]\naddress = \"{USER}\"\n\
             display_name = \"Example\"\nsubject = \"Message from Example\"\nclosing = \"{CLOSING}\"\nsmtp = \"{smtp}\"\n\
             authority = \"{}\"\n{more}",
            self.server.origin(), self.path("data").display(), self.path("keys/store.key").display(), self.path("root.der").display(),
        ));
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.path(name), format!("{content}\n")).expect("write");
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o600)).expect("mode");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_molt-bridge"));
        c.arg("--config").arg(self.path("config.toml")).args(args).current_dir(self.tmp.path()).stdin(Stdio::null());
        c
    }

    async fn call(&self, args: &[&str]) -> Output {
        let mut c = self.command(args);
        // the fakes run on this thread
        tokio::task::spawn_blocking(move || c.output().expect("output")).await.expect("join")
    }

    async fn good(&self, args: &[&str]) -> String {
        let out = self.call(args).await;
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        String::from_utf8(out.stdout).expect("utf-8")
    }

    /// One line, and with neither the password nor an address in it.
    async fn bad(&self, args: &[&str], code: i32, says: &str) {
        let out = self.call(args).await;
        let said = text(&out);
        assert!(out.status.code() == Some(code) && said.contains(says), "{says}: {:?} {said}", out.status.code());
        assert_eq!(said.trim_end().lines().count(), 1, "{said}");
        for hidden in [PASSWORD, "another password", USER] { assert!(!said.contains(hidden), "{said}"); }
    }

    async fn status(&self) -> Value {
        serde_json::from_str(&self.good(&["--json", "status"]).await).expect("json")
    }

    /// The checks by name, whatever their results.
    async fn doctor(&self) -> Value {
        let said: Value = serde_json::from_slice(&self.call(&["--json", "doctor"]).await.stdout).expect("json");
        let checks = said["checks"].as_array().expect("checks").iter();
        checks.map(|c| (c["check"].as_str().expect("check").to_owned(), c.clone())).collect::<serde_json::Map<_, _>>().into()
    }

    async fn start(&self) -> Running {
        let log = fs::OpenOptions::new().append(true).create(true).open(self.path("log")).expect("log");
        let r = Running(self.command(&["run"]).stdout(Stdio::null()).stderr(log).spawn().expect("spawn"));
        self.until("the start", async |b| b.call(&["status"]).await.status.success()).await;
        r
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("log")).unwrap_or_default()
    }

    /// Waits up to a minute.
    async fn until(&self, what: &str, done: impl AsyncFn(&Self) -> bool) {
        for _ in 0..300 {
            if done(self).await { return; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("never: {what}\n{}", self.log());
    }

    /// Set up, with a signing key.
    async fn ready(&self) {
        self.good(&SETUP).await;
        self.key().await;
    }

    async fn key(&self) {
        let main: MainKey = email::main("Example", USER, SystemTime::now(), &Zeroizing::new([1; 32])).expect("main");
        fs::write(self.path("main.pub"), main.cert().armored().expect("armored")).expect("write");
        self.good(&["pgp", "request", "main.pub"]).await;
        let asked = Request::from_armored(&fs::read_to_string(self.path("request.pub")).expect("request")).expect("request");
        let cert = email::certify(&main, &asked, SystemTime::now()).expect("certify");
        fs::write(self.path("key.pub"), cert.armored().expect("armored")).expect("write");
        self.good(&["pgp", "accept", "key.pub"]).await;
    }

    /// A voted reply that may leave now.
    fn reply(&self, customer: &str, text: &str) -> String {
        let id = self.dao.reply(customer, text, now() + 900_000);
        self.dao.advance(700);
        id
    }

    async fn state(&self, id: &str) -> D {
        self.dao.action(id).await.expect("action").state
    }

    async fn reason(&self, id: &str) -> Option<String> {
        self.dao.action(id).await.expect("action").results.values().find_map(|r| match r {
            PartResult::Refused { reason, .. } => Some(reason.expose().to_owned()),
            _ => None,
        })
    }

    async fn until_state(&self, id: &str, state: D) {
        self.until(&format!("{state:?}"), async |b| b.state(id).await == state).await;
    }

    fn mails(&self) -> usize {
        self.mail.seen().mails.len()
    }
}

#[tokio::test]
async fn from_the_setup_to_the_first_mail() {
    let b = Bench::new().await;
    let said = b.good(&SETUP).await;
    for word in ["No mail was sent", "Write only to people who asked for it", CLOSING, "pgp request"] {
        assert!(said.contains(word), "{word}: {said}");
    }
    let seen = b.mail.seen();
    assert!(seen.commands.contains(&format!("MAIL FROM:<{USER}>")) && seen.commands.contains(&format!("RCPT TO:<{USER}>")));
    assert!(seen.mails.is_empty() && !seen.commands.iter().any(|c| c == "DATA"), "{:?}", seen.commands);
    b.bad(&SETUP, 2, "Already set up").await;

    // without a key nothing leaves, and it is said
    let d = b.doctor().await;
    assert_eq!((&d["mail server"]["result"], &d["dao"]["result"]), (&"ok".into(), &"ok".into()), "{d}");
    assert!(d["signing key"]["result"] == "failed" && d["signing key"]["detail"].as_str().expect("detail").contains("pgp request"), "{d}");
    assert!(d["mode"]["detail"].as_str().expect("detail").contains("send only"), "{d}");
    // every word a customer or their mail server sees that no program compares with a vote
    for (check, shows) in [
        ("name", "Example"), ("subject", "Message from Example"), ("closing line", CLOSING),
        ("answers", "go to noreply@example.org, where nobody here reads"), ("failure reports", "go to noreply@example.org"),
    ] {
        assert_eq!(d[check]["detail"], shows, "{d}");
    }
    b.key().await;
    let d = b.doctor().await;
    assert!(d.as_object().expect("checks").values().all(|c| c["result"] == "ok"), "{d}");

    let anna = b.dao.list(BOT, ANNA);
    let _running = b.start().await;
    let id = b.reply(&anna, "Subject: Your parcel\n\nIt is on its way.");
    b.until_state(&id, D::Done).await;
    let mails = b.mail.seen().mails;
    let mail = String::from_utf8(mails[0].bytes.clone()).expect("ascii");
    assert_eq!((mails.len(), mails[0].to.as_str()), (1, "RCPT TO:<anna@example.org>"));
    for word in ["Subject: Your parcel\r\n", "It is on its way.", CLOSING, "BEGIN PGP SIGNATURE"] {
        assert!(mail.contains(word), "{word}: {mail}");
    }
    let said = b.good(&["status"]).await;
    assert!(said.contains("send only") && said.contains("never tried"), "{said}");
    // while it runs too
    let d = b.doctor().await;
    assert!(d.as_object().expect("checks").values().all(|c| c["result"] == "ok"), "{d}");
    let log = b.log();
    assert!(log.contains("event=trial"), "{log}");
    for hidden in [PASSWORD, ANNA, USER, "parcel", "on its way"] {
        assert!(!log.contains(hidden) && !said.contains(hidden), "{hidden}");
    }
}

#[tokio::test]
async fn a_new_password_goes_out_only_for_the_address_the_dao_voted() {
    let b = Bench::new().await;
    b.ready().await;
    let new = ["new-token", "--token-file", "password"];
    let good = fs::read_to_string(b.path("config.toml")).expect("config");
    let commands = || b.mail.seen().commands.len();
    let before = commands();
    b.config(&b.at, "");
    b.bad(&new, 2, "never tried with a real mail server").await;
    let other = good.replace(&format!("address = \"{USER}\""), "address = \"office@example.org\"");
    assert_ne!(other, good);
    b.write("config.toml", other.trim_end());
    b.bad(&new, 2, "another address").await;
    assert_eq!(commands(), before);
    b.write("config.toml", good.trim_end());
    b.good(&new).await;
    assert!(commands() > before);
    let more = "trial = true\nreply_to = \"office@example.org\"\nbounces = \"postmaster@example.org\"";
    b.config(&b.at, more);
    let d = b.doctor().await;
    assert_eq!(d["answers"]["detail"], "go to office@example.org", "{d}");
    assert_eq!(d["failure reports"]["detail"], "go to postmaster@example.org", "{d}");
}

/// Each time one line, and nothing is stored: in the end the same setup is good.
#[tokio::test]
async fn setup_says_in_one_line_what_is_wrong() {
    let b = Bench::new().await;
    let answer = |when, line: &str| Plan::at(when, Do::say(line));
    let sender = "does not let this login send from";
    for (plan, code, says) in [
        (answer(When::Login, "535 5.7.8 no"), 2, "does not take this password"),
        (Plan { logins: Some("GSSAPI"), ..Plan::default() }, 2, "no login with a password"),
        (answer(When::Sender, "553 5.7.1 not yours"), 2, sender),
        (answer(When::Recipient, "553 5.7.1 not yours"), 2, sender),
        (answer(When::Recipient, "550 5.1.1 who?"), 2, "knows no mailbox"),
        (answer(When::Recipient, "451 4.3.0 later"), 1, "451 4.3.0"),
        (answer(When::Greeting, "421 4.3.2 closed"), 1, "421"),
        (Plan::at(When::Hello, Do::Cut), 1, "connection lost"),
    ] {
        b.mail.plan(plan);
        b.bad(&SETUP, code, says).await;
    }
    b.mail.plan(Plan::default());

    let certificate = "certificate is refused";
    for (seed, version, name, year, says) in [
        (1, &TLS12, "127.0.0.1", 2100, "TLS 1.3"), (2, &TLS13, "127.0.0.1", 2100, certificate),
        (1, &TLS13, "mail.example.org", 2100, certificate), (1, &TLS13, "127.0.0.1", 2020, certificate),
    ] {
        let host = Host::default();
        let (at, _) = host.clone().listen(certified(seed, version, name, year).1).await;
        b.config(&at.to_string(), "trial = true");
        b.bad(&SETUP, 2, says).await;
        assert!(host.seen().commands.is_empty(), "{says}: it saw a login");
    }
    let closed = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("port");
    b.config(&closed.to_string(), "trial = true");
    b.bad(&SETUP, 1, "connect").await;

    b.config(&b.at, "");
    b.bad(&SETUP, 2, "never tried with a real mail server").await;
    b.config(&b.at, "trial = true\nbounces = \"Postmaster\"");
    b.bad(&SETUP, 2, "email.bounces").await;
    b.config(&b.at, "trial = true");
    fs::set_permissions(b.path("password"), fs::Permissions::from_mode(0o644)).expect("mode");
    b.bad(&SETUP, 2, "Mailbox password").await;
    fs::set_permissions(b.path("password"), fs::Permissions::from_mode(0o600)).expect("mode");
    b.bad(&["setup", "--bridge", "--token-file", "wrong", "--api-key-file", "apikey"], 2, "does not take this password").await;
    b.bad(&["setup", "--token-file", "password", "--api-key-file", "apikey"], 2, "setup --bridge").await;

    // the address is what the DAO voted on
    let pk = b.good(&["identity"]).await.trim().to_owned();
    b.dao.bot_of("email", BOT, "office@example.org", [3; 32], KEY, &pk);
    b.bad(&SETUP, 2, "another address").await;
    // one that ended there earlier is in nobody's way
    b.dao.bot_of("email", "00000000000000ab", "office@example.org", [4; 32], KEY, &pk);
    b.dao.end_bot("00000000000000ab");
    b.dao.bot_of("email", BOT, USER, [3; 32], KEY, &pk);
    assert!(b.good(&SETUP).await.contains("No mail was sent"));
    assert_eq!(b.mails(), 0);
}

#[tokio::test]
async fn a_server_that_says_nothing_ends_the_setup() {
    let b = Bench::new().await;
    b.mail.plan(Plan::at(When::Greeting, Do::Silence));
    let start = std::time::Instant::now();
    b.bad(&SETUP, 1, "deadline passed").await;
    b.mail.plan(Plan::default());
    b.good(&SETUP).await;
    b.mail.plan(Plan::at(When::Greeting, Do::Silence));
    b.bad(&["new-token", "--token-file", "password"], 1, "deadline passed").await;
    assert!(start.elapsed() < Duration::from_secs(90));
}

/// The server has the mail and its answer is lost: by a broken line, and by a kill of the bridge.
#[tokio::test]
async fn a_mail_in_doubt_is_never_sent_again_by_itself() {
    for killed in [false, true] {
        let b = Bench::new().await;
        b.ready().await;
        let anna = b.dao.list(BOT, ANNA);
        let running = b.start().await;
        b.mail.plan(Plan::at(When::End, if killed { Do::Silence } else { Do::Cut }));
        let id = b.reply(&anna, "It is on its way.");
        b.until("the mail", async |b| b.mails() == 1).await;
        if !killed { b.until_state(&id, D::Uncertain).await; }
        drop(running);
        b.mail.plan(Plan::default());
        let _running = b.start().await;
        b.until_state(&id, D::Uncertain).await;
        let later = b.reply(&anna, "One more thing.");
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!((b.mails(), b.state(&later).await), (1, D::Waiting));
        let s = b.status().await;
        // what the operator looks for in the server's log
        let named = s["uncertain"][0]["message_id"].as_str().expect("Message-ID").to_owned();
        assert!(String::from_utf8_lossy(&b.mail.seen().mails[0].bytes).contains(&named));
        b.good(&["resolve", &id, "1", "sent"]).await;
        b.until_state(&id, D::Done).await;
        b.until_state(&later, D::Done).await;
        assert_eq!(b.mails(), 2);
    }
}

#[tokio::test]
async fn what_the_server_refuses_is_told_and_what_it_postpones_waits() {
    let b = Bench::new().await;
    b.ready().await;
    let customers: Vec<String> = ["anna", "ben", "cora", "dora"].iter().map(|n| b.dao.list(BOT, &format!("{n}@example.org"))).collect();
    let running = b.start().await;
    b.mail.plan(Plan::at(When::Recipient, Do::say("550 5.1.1 who?")));
    let gone = b.reply(&customers[0], "One.");
    b.until_state(&gone, D::Done).await;
    b.until("the contact", async |b| b.dao.contact_of(&customers[0]).is_some_and(|c| !c.reachable)).await;
    assert_eq!(b.reason(&gone).await.as_deref(), Some("no such mailbox"));
    b.mail.plan(Plan::at(When::End, Do::say("554 5.7.1 spam")));
    let refused = b.reply(&customers[1], "Two.");
    b.until_state(&refused, D::Done).await;
    assert_eq!(b.reason(&refused).await.as_deref(), Some("the mail server refused the mail"));

    // postponed, over a restart too, and it holds up nobody else
    b.mail.plan(Plan::at(When::Recipient, Do::say("451 4.7.1 later")));
    let postponed = b.reply(&customers[2], "Three.");
    b.until("the pause", async |b| b.status().await["later"][0]["reply"] == postponed.as_str()).await;
    b.mail.plan(Plan::default());
    drop(running);
    let running = b.start().await;
    let other = b.reply(&customers[3], "Four.");
    b.until_state(&other, D::Done).await;
    assert_eq!(b.status().await["later"][0]["reply"], postponed.as_str());

    // another password at the server: one try, then nothing until the operator acts
    let tries = |b: &Bench| b.mail.seen().commands.iter().filter(|c| c.starts_with("AUTH")).count();
    b.mail.plan(Plan::at(When::Login, Do::say("535 5.7.8 no")));
    let before = tries(&b);
    let waits = b.reply(&customers[3], "Five.");
    b.until("nothing leaves", async |b| b.status().await["sending"]["waits"].as_str().is_some_and(|w| w.contains("new-token"))).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((tries(&b), b.state(&waits).await == D::Done), (before + 1, false));
    // nor after a restart: servers lock a mailbox after some refusals
    drop(running);
    let _running = b.start().await;
    b.until("still nothing", async |b| b.status().await["sending"]["waits"].as_str().is_some_and(|w| w.contains("new-token"))).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!((tries(&b), b.state(&waits).await == D::Done), (before + 1, false));
    b.bad(&["new-token", "--token-file", "wrong"], 2, "does not take this password").await;
    b.mail.plan(Plan::default());
    b.good(&["new-token", "--token-file", "password"]).await;
    b.until_state(&waits, D::Done).await;
}
