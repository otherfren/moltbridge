//! The real binary as the operator of an email bot runs it. No mail leaves: its server is a closed port of this machine.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::fs;

use molt_bridge::bridge::Dao;
use molt_bridge::email::{self, Cert, MainKey, Request};
use molt_bridge::store::mode::Access;
use molt_bridge::store::{Lineage, Private, Store};
use molt_bridge::testing::dao::FakeDao;
use molt_bridge::testing::dao_http::FakeDaoServer;
use serde_json::Value;
use zeroize::Zeroizing;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_InventedSecretOfTheBotsOwnKey";
const BOT: &str = "00000000000000aa";
const OFFICE: &str = "office@example.org";
const PASSWORD: &str = "InventedPasswordOfTheOffice";

struct Bench {
    tmp: tempfile::TempDir,
    dao: Arc<FakeDao>,
    _server: FakeDaoServer,
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Bench {
    /// A bridge set up for the office's bot.
    async fn new() -> Bench {
        let dao = Arc::new(FakeDao::new(RID, KEY));
        dao.advance(SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_secs());
        let server = FakeDaoServer::start(dao.clone()).await;
        let b = Bench { tmp: tempfile::tempdir().expect("tempdir"), dao, _server: server };
        fs::create_dir(b.path("work")).expect("folder");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("port");
        b.write("config.toml", &format!(
            "door = \"{}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n[email]\naddress = \"{OFFICE}\"\n\
             display_name = \"Example\"\nsubject = \"Message from Example\"\nclosing = \"This address is not read.\"\nsmtp = \"{closed}\"\ntrial = true",
            b._server.origin(), b.path("data").display(), b.path("keys/store.key").display(),
        ));
        let pk = b.good(&["identity"]).await.trim().to_owned();
        b.dao.bot_of("email", BOT, OFFICE, [3; 32], KEY, &pk);
        let row = b.dao.bots().await.expect("bots").bots.pop().expect("bot");
        let mut store = Store::open(&b.path("data"), &b.path("keys/store.key")).expect("open");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("lineage");
        store.found_bridge(RID, row, Access { key: Private::new(KEY), credential: Private::new(PASSWORD) }).expect("bridge");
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
        let mut c = Command::new(env!("CARGO_BIN_EXE_molt-bridge"));
        c.arg("--config").arg(self.path("config.toml")).args(args).current_dir(self.path("work")).stdin(Stdio::null());
        c
    }

    async fn call(&self, args: &[&str], stdin: &str) -> Output {
        let (mut c, stdin) = (self.command(args), stdin.to_owned());
        // the DAO runs on this thread
        tokio::task::spawn_blocking(move || {
            let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
            let _ = child.stdin.take().expect("stdin").write_all(stdin.as_bytes());
            child.wait_with_output().expect("output")
        }).await.expect("join")
    }

    async fn good(&self, args: &[&str]) -> String {
        let out = self.call(args, "").await;
        assert!(out.status.success(), "{args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("utf-8")
    }

    async fn bad(&self, args: &[&str], code: i32, says: &str) {
        let out = self.call(args, "").await;
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {said}");
        assert!(said.contains(says), "{args:?}: {said}");
    }

    async fn status(&self) -> Value {
        serde_json::from_str(&self.good(&["--json", "status"]).await).expect("json")
    }

    async fn start(&self) -> Running {
        let log = self.path("log");
        let child = self.command(&["run", "--accept-restored-state"]).stdout(Stdio::null()).stderr(fs::File::create(&log).expect("log")).spawn();
        let mut r = Running(child.expect("spawn"));
        self.until("ready", || {
            let said = fs::read_to_string(&log).expect("log");
            assert!(r.0.try_wait().expect("wait").is_none(), "ended:\n{said}");
            said.contains("event=ready")
        }).await;
        r
    }

    async fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(60), "never: {what}\n{}", fs::read_to_string(self.path("log")).unwrap_or_default());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn work(&self, name: &str) -> PathBuf {
        self.path("work").join(name)
    }

    /// What the holder of the main key does with the request.
    fn certify(&self, main: &MainKey) -> Cert {
        let asked = fs::read_to_string(self.work("request.pub")).expect("request");
        let asked = Request::from_armored(&asked).expect("request");
        let cert = email::certify(main, &asked, SystemTime::now()).expect("certify");
        self.public("key.pub", &cert);
        cert
    }

    fn public(&self, name: &str, cert: &Cert) {
        fs::write(self.work(name), cert.armored().expect("armored")).expect("write");
    }

    fn tidy(&self) {
        for name in ["request.pub", "key.pub"] { let _ = fs::remove_file(self.work(name)); }
        let _ = fs::remove_dir_all(self.work("openpgpkey"));
    }
}

fn main_key(account: &str, seed: u8) -> MainKey {
    email::main("Example", account, SystemTime::now(), &Zeroizing::new([seed; 32])).expect("main")
}

/// Stopped, and over the socket of the running bridge.
#[tokio::test]
async fn the_signing_key_is_asked_for_taken_and_published() {
    let b = Bench::new().await;
    let main = main_key(OFFICE, 1);
    b.public("main.pub", &main.cert());
    b.public("other.pub", &main_key("eve@example.org", 2).cert());
    let running = b.start().await;
    for round in 0..2 {
        b.bad(&["pgp", "request", "other.pub"], 2, "another mailbox's").await;
        if round == 0 {
            b.bad(&["pgp", "wkd"], 2, "No signing key yet").await;
            b.bad(&["pgp", "accept", "main.pub"], 2, "no signing key of this bridge").await;
        }
        let said = b.good(&["pgp", "request", if round == 0 { "main.pub" } else { "now.pub" }]).await;
        let cert = b.certify(&main);
        let made = cert.signing(SystemTime::now()).expect("keys");
        // what the operator reads aloud is what the holder certifies
        assert!(said.contains(&main.fingerprint()) && said.contains(made.last().expect("a key")), "{said}");
        b.bad(&["pgp", "request", "main.pub"], 2, "already exists").await;
        let said = b.good(&["pgp", "accept", "key.pub"]).await;
        assert!(said.contains("runs out") && said.contains(made.last().expect("a key")), "{said}");
        b.good(&["pgp", "wkd"]).await;
        // SHA-1 of `office` in z-base-32, as gpg-wks-client names it
        let hu = fs::read_dir(b.work("openpgpkey/hu")).expect("hu").map(|f| f.expect("file").path()).collect::<Vec<_>>();
        assert_eq!(hu.len(), 1);
        let same = b.work("openpgpkey/example.org/hu").join(hu[0].file_name().expect("name"));
        assert_eq!(fs::read(&hu[0]).expect("key"), cert.bytes().expect("bytes"));
        assert_eq!(fs::read(same).expect("key"), cert.bytes().expect("bytes"));
        assert!(b.work("openpgpkey/policy").exists() && b.work("openpgpkey/example.org/policy").exists());
        assert_eq!(fs::metadata(&hu[0]).expect("meta").permissions().mode() & 0o444, 0o444);
        b.tidy();
        b.public("now.pub", &cert);
        if round == 0 {
            // an older public key would lose the one in use
            b.bad(&["pgp", "request", "main.pub"], 2, "missing").await;
        } else {
            assert_eq!(made.len(), 2);
        }
    }
    // the end of the signing key reaches the bridge with no other one ready
    let now = Cert::from_armored(&fs::read_to_string(b.work("now.pub")).expect("now")).expect("cert");
    let used = now.signing(SystemTime::now()).expect("keys").pop().expect("a key");
    b.public("now.pub", &email::revoke(&main, &now, &used, SystemTime::now()).expect("revoked"));
    assert!(b.good(&["pgp", "accept", "now.pub"]).await.contains("Nothing is sent until there is another"));
    // the end of the main key too
    let end = email::revocation(&main, SystemTime::now()).expect("revocation");
    let now = Cert::from_armored(&fs::read_to_string(b.work("now.pub")).expect("now")).expect("cert");
    b.public("ended.pub", &email::end(&now, &end).expect("ended"));
    assert!(b.good(&["pgp", "accept", "ended.pub"]).await.contains("Nothing is sent from now on."));
    b.bad(&["pgp", "accept", "now.pub"], 2, "ended").await;
    b.bad(&["pgp", "request", "now.pub"], 2, "ended").await;
    // the website gets the ended key, and the next main key begins
    b.tidy();
    assert!(b.good(&["pgp", "wkd"]).await.contains(&now.fingerprint()));
    b.public("next.pub", &main_key(OFFICE, 9).cert());
    b.good(&["pgp", "request", "next.pub"]).await;
    drop(running);
}

#[tokio::test]
async fn a_running_email_bot_says_what_keeps_it() {
    let b = Bench::new().await;
    let anna = b.dao.list(BOT, "anna@example.net");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_secs();
    b.dao.reply(&anna, "On its way.", now + 90_000);
    b.dao.advance(700);
    let _running = b.start().await;
    let shown = |s: &Value, name: &str| s["sending"][name].clone();
    for _ in 0..200 {
        if shown(&b.status().await, "waits") == "no signing key" { break; }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let s = b.status().await;
    assert_eq!((shown(&s, "waits"), &s["provider"], &s["telegram"]), ("no signing key".into(), &"email".into(), &Value::Null));
    // with a key it tries, and says where it gets stuck
    let main = main_key(OFFICE, 1);
    b.public("main.pub", &main.cert());
    b.good(&["pgp", "request", "main.pub"]).await;
    b.certify(&main);
    b.good(&["pgp", "accept", "key.pub"]).await;
    for _ in 0..200 {
        if shown(&b.status().await, "trouble").is_object() { break; }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let said = b.good(&["status"]).await;
    assert!(said.lines().any(|l| l.starts_with("sending    failing for")), "{said}");
    b.bad(&["reachable", &anna], 2, "not possible").await;
    // neither the password nor an address is in what is said or logged
    let log = fs::read_to_string(b.path("log")).expect("log");
    for secret in [PASSWORD, "anna@example.net", OFFICE] {
        assert!(!said.contains(secret) && !log.contains(secret), "{secret}");
    }
}

/// The password goes to the mailbox's own server, which is not there: to no messenger's.
#[tokio::test]
async fn doctor_and_new_token_ask_the_mail_server() {
    let b = Bench::new().await;
    let _running = b.start().await;
    let out = b.call(&["doctor"], "").await;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("failed mail server mail server: connect") && !said.contains("telegram"), "{said}");
    let out = b.call(&["new-token"], "another password\n").await;
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success() && said.contains("mail server: connect"), "{said}");
}
