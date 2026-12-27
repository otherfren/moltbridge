//! The real binary as the operator of a Teams bot runs it, beside a DAO and a Microsoft on this machine.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use molt_bridge::net::{Client, Dialer, Limits, Outcome, Request};
use molt_bridge::store::Private;
use molt_bridge::testing::dao::FakeDao;
use molt_bridge::testing::dao_http::FakeDaoServer;
use molt_bridge::testing::microsoft::{self as ms, Microsoft, APP, SECRET, TENANT};
use serde_json::{json, Value};

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_InventedSecretOfTheBotsOwnKey";
const BOT: &str = "00000000000000aa";

struct Bench {
    tmp: tempfile::TempDir,
    dao: Arc<FakeDao>,
    server: FakeDaoServer,
    microsoft: Microsoft,
    port: u16,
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

impl Bench {
    /// A machine the DAO names for its Teams bot, before the setup.
    async fn new() -> Bench {
        let dao = Arc::new(FakeDao::new(RID, KEY));
        dao.advance(now());
        let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("port").port();
        let b = Bench {
            tmp: tempfile::tempdir().expect("tempdir"), server: FakeDaoServer::start(dao.clone()).await, dao,
            microsoft: Microsoft::start().await, port,
        };
        fs::create_dir(b.path("work")).expect("folder");
        b.config(&format!("listen = \"127.0.0.1:{port}\""), "2999-12-31");
        let pk = b.good(&["identity"]).await.trim().to_owned();
        b.dao.bot_of("teams", BOT, &format!("{TENANT}/{APP}"), [3; 32], KEY, &pk);
        b.dao.invite(BOT, "00000000000000c4", &Private::new(code()), now() + 90_000);
        b.write("secret", SECRET);
        b.write("wrong", "another secret");
        b.write("apikey", KEY);
        b
    }

    fn config(&self, listen: &str, ends: &str) {
        self.write("config.toml", &format!(
            "door = \"{}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n[teams]\ntenant = \"{TENANT}\"\napp = \"{APP}\"\n{listen}\n\
             public = \"http://127.0.0.1:{}/api/messages\"\nsecret_ends = \"{ends}\"\ntrial = true\nmicrosoft = \"{}\"",
            self.server.origin(), self.path("data").display(), self.path("keys/store.key").display(), self.port, self.microsoft.origin(),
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
        assert!(out.status.success(), "{args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("utf-8")
    }

    async fn bad(&self, args: &[&str], says: &str) {
        let out = self.call(args).await;
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.code() == Some(2) && said.contains(says), "{args:?}: {:?} {said}", out.status.code());
    }

    async fn set_up(&self) -> String {
        self.good(&["setup", "--bridge", "--token-file", "secret", "--api-key-file", "apikey"]).await
    }

    fn start(&self) -> Running {
        let log = fs::File::create(self.path("log")).expect("log");
        Running(self.command(&["run"]).stdout(Stdio::null()).stderr(log).spawn().expect("spawn"))
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("log")).expect("log")
    }

    /// Waits up to a minute.
    async fn until(&self, what: &str, done: impl AsyncFn(&Self) -> bool) {
        for _ in 0..300 {
            if done(self).await { return; }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("{what}: {}", self.log());
    }

    /// Microsoft calls the bridge's address; `None` if nobody answers.
    async fn calls(&self, body: Value, token: &str) -> Option<u16> {
        let client = Client::new(&format!("http://127.0.0.1:{}", self.port), Dialer::direct()).expect("client");
        let limits = Limits { connect: Duration::from_secs(5), total: Duration::from_secs(20), reply: 1024 };
        match client.exchange(&Request::post("/api/messages", body.to_string()).bearer(token), limits).await {
            Outcome::Reply(r) => Some(r.status),
            _ => None,
        }
    }

    async fn status(&self) -> Value {
        serde_json::from_str(&self.good(&["--json", "status"]).await).expect("json")
    }

    async fn checks(&self) -> Vec<(String, String, String)> {
        let out = self.call(&["--json", "doctor"]).await;
        let v: Value = serde_json::from_slice(&out.stdout).expect("json");
        let word = |c: &Value, name: &str| c[name].as_str().expect("word").to_owned();
        v["checks"].as_array().expect("checks").iter().map(|c| (word(c, "check"), word(c, "result"), word(c, "detail"))).collect()
    }
}

fn code() -> String {
    "ab".repeat(32)
}

#[tokio::test]
async fn a_message_of_teams_reaches_the_dao_and_its_voted_reply_the_chat() {
    let b = Bench::new().await;
    b.bad(&["setup", "--bridge", "--token-file", "wrong", "--api-key-file", "apikey"], "does not take this client secret").await;
    assert!(b.set_up().await.contains("checked and stored. Bridge mode."));
    b.microsoft.members(&[(200, ms::colleague(1))]);
    let _running = b.start();
    b.until("the code", async |b| b.calls(ms::activity(1, 1, json!({"text": code()})), &ms::token()).await == Some(200)).await;
    b.until("the redemption", async |b| !b.dao.pending(BOT).is_empty()).await;
    b.dao.pending(BOT).iter().for_each(|op| b.dao.admit(BOT, op));
    b.dao.advance(700);
    assert_eq!(b.calls(ms::activity(1, 1_600_000_000_002, json!({"text": "Where is my parcel?"})), &ms::token()).await, Some(200));
    let ada = molt_bridge::bridge::customer_id(BOT, &molt_bridge::bridge::context_id(
        &[3; 32], "teams", &format!("{TENANT}/{APP}"), &format!("{TENANT}/{}", ms::person(1)),
    ));
    b.until("the message", async |b| b.dao.heard(&ada) == 1).await;
    b.dao.reply(&ada, "On its way.", now() + 90_000);
    b.dao.advance(700);
    b.until("the reply", async |b| !b.microsoft.state().posted.is_empty()).await;
    let posted = b.microsoft.state().posted.clone();
    assert_eq!((posted.len(), &posted[0].1["text"]), (1, &json!("On its way.")));

    // a call nobody signed, one of another organisation
    assert_eq!(b.calls(ms::activity(1, 3, json!({})), "nothing").await, Some(403));
    let foreign = json!({"channelData": {"tenant": {"id": "22222222-2222-4333-8444-555555555555"}}});
    assert_eq!(b.calls(ms::activity(1, 4, foreign), &ms::token()).await, Some(200));
    let s = b.status().await;
    assert_eq!((&s["provider"], &s["refused_calls"]), (&json!("teams"), &json!({"token": 1, "tenant": 1, "guest": 0})));
    let said = b.good(&["status"]).await;
    assert!(said.lines().any(|l| l == "trial      never tried with Microsoft") && b.log().contains("event=trial"), "{said}");
    assert!(said.lines().any(|l| l == "refused    calls: token 1, tenant 1, guest 0"), "{said}");
    for secret in [SECRET, KEY, "On its way.", "parcel", "Ada", "ada@example.org", &ms::person(1), &code()] {
        assert!(!said.contains(secret) && !b.log().contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn a_new_secret_is_asked_of_microsoft_before_it_is_stored() {
    let b = Bench::new().await;
    b.set_up().await;
    b.bad(&["new-token", "--token-file", "wrong"], "does not take this client secret").await;
    assert!(b.good(&["new-token", "--token-file", "secret"]).await.contains("Client secret checked and stored."));
    let _running = b.start();
    b.until("the start", async |b| b.call(&["status"]).await.status.success()).await;
    b.bad(&["new-token", "--token-file", "wrong"], "does not take this client secret").await;
    assert!(b.good(&["new-token", "--token-file", "secret"]).await.contains("Client secret checked and stored."));
}

#[tokio::test]
async fn doctor_looks_at_microsoft_the_secret_and_the_public_address() {
    let b = Bench::new().await;
    b.set_up().await;
    let find = |checks: &[(String, String, String)], name: &str| {
        let (_, result, detail) = checks.iter().find(|(check, ..)| check == name).unwrap_or_else(|| panic!("{name}: {checks:?}"));
        (result.clone(), detail.clone())
    };
    let stopped = b.checks().await;
    assert_eq!(find(&stopped, "microsoft").0, "ok");
    assert_eq!(find(&stopped, "trial"), ("ok".into(), "never tried with Microsoft".into()));
    assert_eq!(find(&stopped, "public address"), ("skipped".into(), "start the bridge first".into()));
    assert_eq!(find(&stopped, "guests").0, "skipped");
    assert_eq!(find(&stopped, "dao"), ("ok".into(), "bot on".into()));
    b.config(&format!("listen = \"127.0.0.1:{}\"", b.port), "2020-01-31");
    let _running = b.start();
    b.until("the start", async |b| b.calls(json!({}), "nothing").await.is_some()).await;
    let running = b.checks().await;
    assert_eq!(find(&running, "secret"), ("failed".into(), "ended on 2020-01-31 - make a new one, then new-token".into()));
    // no proxy stands before the bridge here
    assert_eq!(find(&running, "public address"), ("failed".into(), "the proxy passes on calls over 256 KiB".into()));
}

#[tokio::test]
async fn the_way_in_can_be_a_socket_for_the_proxys_group() {
    let b = Bench::new().await;
    b.config(&format!("listen = \"{}\"", b.path("teams.sock").display()), "2999-12-31");
    b.set_up().await;
    let _running = b.start();
    b.until("the socket", async |b| b.path("teams.sock").exists()).await;
    let mode = || fs::metadata(b.path("teams.sock")).expect("socket").permissions().mode() & 0o777;
    b.until("its rights", async |_| mode() == 0o660).await;
}

#[tokio::test]
async fn a_port_that_is_taken_ends_the_start_with_a_word() {
    let b = Bench::new().await;
    b.set_up().await;
    let _taken = std::net::TcpListener::bind(("127.0.0.1", b.port)).expect("port");
    let out = b.call(&["run"]).await;
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains(&format!("teams.listen 127.0.0.1:{}", b.port)), "{said}");
}

#[tokio::test]
async fn without_the_word_trial_a_teams_bot_is_neither_set_up_nor_run() {
    let b = Bench::new().await;
    let with = fs::read_to_string(b.path("config.toml")).expect("config");
    let without = with.replace("trial = true\n", "");
    let setup = ["setup", "--bridge", "--token-file", "secret", "--api-key-file", "apikey"];
    b.write("config.toml", &without);
    b.bad(&setup, "cannot run a bot for teams").await;
    b.write("config.toml", &with);
    b.good(&setup).await;
    b.write("config.toml", &without);
    b.bad(&["run"], "cannot run a bot for teams").await;
}

/// A mailbox's password would otherwise be asked for and taken for a bot token.
#[tokio::test]
async fn a_mailbox_is_not_set_up() {
    let b = Bench::new().await;
    let with = fs::read_to_string(b.path("config.toml")).expect("config");
    let base = with.split("[teams]").next().expect("base");
    b.write("config.toml", &format!("{base}[email]\naddress = \"office@example.org\"\ndisplay_name = \"Example\"\n\
         subject = \"Example\"\nclosing = \"This address is not read.\"\nsmtp = \"mail.example.org:465\"\n"));
    b.bad(&["setup", "--bridge", "--token-file", "secret", "--api-key-file", "apikey"], "cannot run a bot for email").await;
}

#[tokio::test]
async fn the_app_package_is_a_new_file() {
    let b = Bench::new().await;
    let args = ["teams-package", "app.zip", "--name", "Parcels", "--developer", "Example", "--website", "https://example.org",
        "--privacy", "https://example.org/privacy", "--terms", "https://example.org/terms"];
    assert!(b.good(&args).await.contains("Specific users or groups"));
    let first = fs::read(b.path("app.zip")).expect("package");
    assert!(first.starts_with(b"PK"));
    assert!(!b.call(&args).await.status.success());
    assert_eq!(fs::read(b.path("app.zip")).expect("package"), first);
}
