//! The real binary as the operator of a Teams bot runs it, beside a DAO and a Microsoft on this machine.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use molt_bridge::net::{Client, Dialer, Limits, Outcome, Request};
use molt_bridge::bridge::Dao as _;
use molt_bridge::store::mode::Access;
use molt_bridge::store::{Private, Store};
use molt_bridge::testing::dao::FakeDao;
use molt_bridge::testing::dao_http::FakeDaoServer;
use molt_bridge::testing::microsoft::{self as ms, Microsoft, APP, SECRET, TENANT};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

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

/// The same config for a mailbox instead of Teams.
fn with_mailbox(config: &str) -> String {
    let base = config.split("[teams]").next().expect("base");
    format!("{base}[email]\naddress = \"office@example.org\"\ndisplay_name = \"Example\"\nsubject = \"Example\"\n\
         closing = \"This address is not read.\"\nsmtp = \"mail.example.org:465\"")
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

    let file = ms::activity(1, 1_600_000_000_003, json!({"attachments": [ms::document(ms::DOWNLOAD)]}));
    assert_eq!(b.calls(file, &ms::token()).await, Some(200));
    b.until("the file event", async |b| b.dao.heard(&ada) == 2).await;
    assert_eq!(b.dao.files_of(&ada), [("parcel.txt".into(), ms::FILE.to_vec())]);

    // a call nobody signed, one of another organisation
    assert_eq!(b.calls(ms::activity(1, 3, json!({})), "nothing").await, Some(403));
    let foreign = json!({"channelData": {"tenant": {"id": "22222222-2222-4333-8444-555555555555"}}});
    assert_eq!(b.calls(ms::activity(1, 4, foreign), &ms::token()).await, Some(200));
    let s = b.status().await;
    assert_eq!((&s["provider"], &s["refused_calls"]), (&json!("teams"), &json!({"token": 1, "tenant": 1, "guest": 0})));
    let said = b.good(&["status"]).await;
    assert!(said.contains("tempauth") && said.contains("certificate missing"), "{said}");
    assert!(said.lines().any(|l| l == "trial      never tried with Microsoft") && b.log().contains("event=trial"), "{said}");
    assert!(said.lines().any(|l| l == "refused    calls: token 1, tenant 1, guest 0"), "{said}");
    for secret in [SECRET, KEY, "ochre-marker", "sharepoint.com", "On its way.", "parcel", "Ada", "ada@example.org", &ms::person(1), &code()] {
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
    let running_bridge = b.start();
    b.until("the start", async |b| b.calls(json!({}), "nothing").await.is_some()).await;
    let running = b.checks().await;
    assert_eq!(find(&running, "secret"), ("failed".into(), "ended on 2020-01-31 - make a new one, then new-token".into()));
    // no proxy stands before the bridge here
    assert_eq!(find(&running, "public address"), ("failed".into(), "the proxy passes on calls over 256 KiB".into()));
    drop(running_bridge);
    // one as in the examples, then one that goes away after the first call
    let good = b.proxied(usize::MAX).await;
    assert_eq!(find(&good, "public address").0, "ok", "{good:?}");
    assert_eq!(find(&b.proxied(1).await, "public address"), ("failed".into(), "no answer".into()));
}

impl Bench {
    /// What `doctor` says with a proxy before the bridge that answers `calls` calls.
    async fn proxied(&self, calls: usize) -> Vec<(String, String, String)> {
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("proxy");
        let port = proxy.local_addr().expect("address").port();
        let config = fs::read_to_string(self.path("config.toml")).expect("config");
        let serve = async {
            for _ in 0..calls {
                let (mut s, _) = proxy.accept().await.expect("accept");
                let mut read = tokio::io::BufReader::new(&mut s);
                let (mut head, mut line) = (Vec::new(), String::new());
                while read.read_line(&mut line).await.expect("line") > 2 { head.push(std::mem::take(&mut line)); }
                let length = head.iter().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
                let mut body = vec![0; length.unwrap_or(0)];
                read.read_exact(&mut body).await.expect("body");
                let status = match head[0].as_str() {
                    l if !l.starts_with("POST /api/messages HTTP") => 404,
                    _ if body.len() > 256 << 10 => 413,
                    _ => self.calls(json!({}), "nothing").await.unwrap_or(502),
                };
                s.write_all(format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.expect("answer");
            }
            drop(proxy);
            std::future::pending::<()>().await;
        };
        // the bridge has read its config, so it is started anew
        self.write("config.toml", config.replace(&format!("public = \"http://127.0.0.1:{}", self.port), &format!("public = \"http://127.0.0.1:{port}")).trim_end());
        let _running = self.start();
        let checks = async {
            self.until("the start", async |b| b.calls(json!({}), "nothing").await == Some(403)).await;
            self.checks().await
        };
        let said = tokio::select! { said = checks => said, () = serve => unreachable!() };
        self.write("config.toml", config.trim_end());
        said
    }
}

#[tokio::test]
async fn the_config_has_to_be_the_one_of_the_stored_bot() {
    let b = Bench::new().await;
    b.set_up().await;
    let config = fs::read_to_string(b.path("config.toml")).expect("config");
    b.write("config.toml", &config.replace(APP, "99999999-bbbb-4ccc-8ddd-eeeeeeeeeeee"));
    let checks = b.checks().await;
    let microsoft = checks.iter().find(|c| c.0 == "microsoft").expect("microsoft");
    assert_eq!((microsoft.1.as_str(), microsoft.2.as_str()), ("failed", "The config names another bot."));
    b.write("config.toml", &with_mailbox(&config));
    for args in [&["run"][..], &["new-token", "--token-file", "secret"]] {
        b.bad(args, "The config is for another messenger than the stored bot.").await;
    }
}

#[tokio::test]
async fn a_setup_that_was_cut_off_does_not_end_without_the_trial_either() {
    let b = Bench::new().await;
    let mut store = Store::open(&b.path("data"), &b.path("keys/store.key")).expect("open");
    let row = b.dao.bots().await.expect("bots").bots.pop().expect("bot");
    store.found_bridge(RID, row, Access { key: Private::new(KEY), credential: Private::new(SECRET) }).expect("bridge");
    drop(store);
    let config = fs::read_to_string(b.path("config.toml")).expect("config");
    b.write("config.toml", &config.replace("trial = true\n", ""));
    b.bad(&["setup", "--bridge"], "cannot run a bot for teams").await;
    b.write("config.toml", config.trim_end());
    assert!(b.good(&["setup", "--bridge"]).await.contains("Setup finished"));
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
    b.write("config.toml", &with_mailbox(&with));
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

#[tokio::test]
async fn teams_file_permission_is_explicit_and_only_for_a_trial() {
    use std::io::Read;
    let b = Bench::new().await;
    let args = ["teams-package", "files.zip", "--name", "Post", "--developer", "Example", "--website", "https://example.org",
        "--privacy", "https://example.org/privacy", "--terms", "https://example.org/terms", "--file-permission"];
    b.good(&args).await;
    let bytes = fs::read(b.path("files.zip")).expect("package");
    let zip = rawzip::ZipArchive::from_slice(&bytes).expect("zip");
    let entry = zip.entries().next_entry().expect("entry").expect("manifest");
    let mut data = Vec::new();
    flate2::read::DeflateDecoder::new(zip.get_entry(entry.wayfinder()).expect("file").data()).read_to_end(&mut data).expect("read");
    let v: Value = serde_json::from_slice(&data).expect("json");
    assert_eq!(v["authorization"], json!({"permissions":{"resourceSpecific":[{"name":"File.ReadSelected.User","type":"Application"}]}}));
    assert_eq!(v["bots"][0]["scopes"], json!(["personal"]));
    assert_eq!(v["bots"][0]["supportsFiles"], true);
    let config = fs::read_to_string(b.path("config.toml")).expect("config");
    b.write("config.toml", &config.replace("trial = true", "trial = false"));
    let mut other = args;
    other[1] = "other.zip";
    b.bad(&other, "trial").await;
    assert!(!b.path("other.zip").exists());
}

struct AppKey(rsa::PrivateKey, Vec<u8>);

impl rcgen::PublicKeyData for AppKey {
    fn der_bytes(&self) -> &[u8] { &self.1 }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm { &rcgen::PKCS_RSA_SHA256 }
}

impl rcgen::SigningKey for AppKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        use rsa::sha2::{Digest, Sha256};
        Ok(self.0.sign(rsa::Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(msg)).expect("sign certificate"))
    }
}

fn pem(label: &str, bytes: &[u8]) -> String {
    let mut body = String::new();
    email_encoding::body::base64::encode(bytes, &mut body).expect("base64");
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----")
}

const CERT: &[&str] = &["setup", "--bridge", "--api-key-file", "apikey", "--certificate-file", "cert", "--private-key-file", "key"];

impl Bench {
    fn certificate(&self, year: i32) {
        use rsa::pkcs1::{EncodeRsaPrivateKey, EncodeRsaPublicKey};
        use rsa::Generate;
        use rsa::pkcs8::EncodePrivateKey;
        use sha2::{Digest, Sha256};
        let config = fs::read_to_string(self.path("config.toml")).expect("config");
        self.write("config.toml", &config.replace("secret_ends = \"2999-12-31\"", "certificate = true"));
        let private = rsa::PrivateKey::try_generate().expect("app key");
        let der = private.to_public_key().to_pkcs1_der().expect("public");
        let key = AppKey(private, der.as_bytes().to_vec());
        let mut p = rcgen::CertificateParams::default();
        p.serial_number = Some(5u64.into());
        p.not_before = rcgen::date_time_ymd(2019, 1, 1);
        p.not_after = rcgen::date_time_ymd(year, 2, 3);
        let cert = p.self_signed(&key).expect("certificate");
        self.write("cert", &pem("CERTIFICATE", cert.der()));
        self.write("key", &pem("PRIVATE KEY", key.0.to_pkcs8_der().expect("pkcs8").as_bytes()));
        self.write("pkcs1", &pem("RSA PRIVATE KEY", key.0.to_pkcs1_der().expect("pkcs1").as_bytes()));
        self.microsoft.state().certificate = Some((key.1, ms::base64url(&Sha256::digest(cert.der()))));
    }
}

#[tokio::test]
async fn teams_certificate_checks_the_pair_and_dates_before_login() {
    let b = Bench::new().await;
    b.certificate(2020);
    let config = fs::read_to_string(b.path("config.toml")).expect("certificate config");
    b.write("config.toml", &config.replace("trial = true", "trial = false"));
    b.bad(CERT, "trial").await;
    b.write("config.toml", &format!("{config}secret_ends = \"2999-12-31\""));
    b.bad(CERT, "secret_ends").await;
    b.write("config.toml", &config);
    b.bad(CERT, "expired").await;
    b.certificate(2049);
    fs::set_permissions(b.path("key"), fs::Permissions::from_mode(0o644)).expect("public");
    b.bad(CERT, "private key").await;
    b.write("key", &pem("RSA PRIVATE KEY", ms::pairs()[0].private.as_bytes()));
    b.bad(CERT, "match").await;
    b.write("cert", "not a certificate");
    b.bad(CERT, "certificate").await;
    assert_eq!(b.microsoft.count("POST"), 0);
    b.certificate(2049);
    b.microsoft.state().certificate.as_mut().expect("registration").1.clear();
    b.bad(CERT, "Microsoft").await;
    assert_eq!(b.microsoft.count("POST"), 1);
    b.certificate(2049);
    b.good(CERT).await;
    b.certificate(2051);
    b.good(&["new-token", "--certificate-file", "cert", "--private-key-file", "pkcs1"]).await;
    assert!(b.checks().await.iter().any(|(n, r, d)| n == "certificate" && r == "ok" && d.contains("2051-02-03")));
}

#[tokio::test]
async fn teams_certificate_survives_restart_and_file_tokens_stay_separate() {
    let b = Bench::new().await;
    b.certificate(2049);
    let host = "Office-my.sharepoint.com";
    b.microsoft.state().file_host = Some(host.into());
    assert!(b.good(CERT).await.contains("Certificate"));
    b.write("key", "discarded");
    b.write("cert", "discarded");
    let checks = b.checks().await;
    assert!(checks.iter().any(|(n, r, d)| n == "certificate" && r == "ok" && d.contains("2049-02-03")));
    assert!(checks.iter().any(|(n, r, _)| n == "microsoft" && r == "ok"));
    b.microsoft.members(&[(200, ms::colleague(1))]);
    let _running = b.start();
    b.until("the code", async |b| b.calls(ms::activity(1, 1, json!({"text": code()})), &ms::token()).await == Some(200)).await;
    b.until("the redemption", async |b| !b.dao.pending(BOT).is_empty()).await;
    b.dao.pending(BOT).iter().for_each(|op| b.dao.admit(BOT, op));
    b.dao.advance(700);
    let customer = molt_bridge::bridge::customer_id(BOT, &molt_bridge::bridge::context_id(
        &[3; 32], "teams", &format!("{TENANT}/{APP}"), &format!("{TENANT}/{}", ms::person(1)),
    ));
    b.dao.limits(&customer, molt_bridge::testing::dao::Limits { open: 4, bytes: 65_536, per_min: 5, per_hour: 20 });
    for (i, (tenant, path)) in [
        (Value::Null, "200?tempauth=x"), (json!(APP), "200"), (json!(TENANT), "302?tempauth=x"), (json!(TENANT), "200?item=x"),
    ].into_iter().enumerate() {
        let mut doc = ms::document(&format!("https://{host}/file/{path}"));
        if !tenant.is_null() { doc["content"]["tenantId"] = tenant; }
        let call = ms::activity(1, 1_600_000_000_002 + i as u64, json!({"text":"test","attachments":[doc]}));
        assert_eq!(b.calls(call, &ms::token()).await, Some(200));
    }
    b.until("four events", async |b| b.dao.heard(&customer) == 4).await;
    assert_eq!(b.dao.files_of(&customer), [("parcel.txt".into(), ms::FILE.to_vec())]);
    assert_eq!(b.microsoft.count("GET /file/"), 2);
    assert_eq!(b.microsoft.count("GET /file/200?item=x Bearer for-file"), 1);
    assert_eq!(b.microsoft.count("GET /file/302?tempauth=x Bearer for-file"), 1);
    b.dao.reply(&customer, "Seen.", now() + 90_000);
    b.dao.advance(700);
    b.until("reply with chat token", async |b| !b.microsoft.state().posted.is_empty()).await;
    let said = b.good(&["status"]).await;
    assert!(said.contains("from customers") && said.contains("text replies"), "{said}");
    assert!(said.contains("certificate") && said.contains("2049-02-03"), "{said}");
    assert_eq!(b.microsoft.state().assertions.len(), 5);
    for marker in ["PRIVATE KEY", "client_assertion", "for-file", "sharepoint.com", "tempauth"] {
        assert!(!said.contains(marker) && !b.log().contains(marker));
    }
}

#[tokio::test]
async fn teams_certificate_expiry_is_local_and_never_uses_a_secret_on_misconfiguration() {
    let b = Bench::new().await;
    let original = fs::read_to_string(b.path("config.toml")).expect("secret config");
    b.certificate(2051);
    b.good(CERT).await;
    let calls = b.microsoft.count("POST");
    let offline = b.good(&["doctor", "--offline"]).await;
    assert!(offline.contains("certificate") && offline.contains("2051-02-03 00:00:00 UTC"), "{offline}");
    b.write("config.toml", &original);
    assert!(b.checks().await.iter().any(|(n, r, _)| n == "microsoft" && r == "failed"));
    b.bad(&["run"], "certificate").await;
    assert_eq!(b.microsoft.count("POST"), calls);
}
