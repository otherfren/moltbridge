//! The real binary as its operator uses it, and what can go wrong on the way to the door.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::lab::until;

pub struct Bridge {
    tmp: tempfile::TempDir,
    child: Option<Child>,
    /// Everything it printed so far, but for `customers`.
    printed: Mutex<Vec<u8>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.kill();
        if std::thread::panicking() {
            eprintln!("{}", self.log());
        }
    }
}

impl Bridge {
    pub fn new(door: u16, telegram: &str) -> Bridge {
        let b = Bridge { tmp: tempfile::tempdir().expect("tempdir"), child: None, printed: Mutex::default() };
        // a build meanwhile must not swap it
        fs::copy(env!("CARGO_BIN_EXE_molt-bridge"), b.path("molt-bridge")).expect("copy");
        b.configure(door, telegram);
        b
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    pub fn configure(&self, door: u16, telegram: &str) {
        let text = format!(
            "door = \"http://127.0.0.1:{door}\"\ntelegram = \"{telegram}\"\ntor = \"off\"\n\
             data_dir = \"{}\"\nkey_file = \"{}\"\n[limits]\nopen = 100\nper_minute = 60\nper_hour = 1000\npolls_per_minute = 240\n",
            self.path("data").display(), self.path("keys/store.key").display(),
        );
        fs::write(self.path("config.toml"), text).expect("config");
    }

    /// A Teams bot that listens on `port`.
    pub fn configure_teams(&self, door: u16, port: u16, microsoft: &str) {
        use molt_bridge::testing::microsoft::{APP, TENANT};
        let text = format!(
            "door = \"http://127.0.0.1:{door}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n\
             [teams]\ntenant = \"{TENANT}\"\napp = \"{APP}\"\nlisten = \"127.0.0.1:{port}\"\n\
             public = \"http://127.0.0.1:{port}/api/messages\"\nsecret_ends = \"2999-12-31\"\ntrial = true\nmicrosoft = \"{microsoft}\"\n",
            self.path("data").display(), self.path("keys/store.key").display(),
        );
        fs::write(self.path("config.toml"), text).expect("config");
    }

    /// An email bot at the mail server `at`, whose authority is in `root.der`.
    pub fn configure_email(&self, door: u16, at: &str, closing: &str) {
        let text = format!(
            "door = \"http://127.0.0.1:{door}\"\ntor = \"off\"\ndata_dir = \"{}\"\nkey_file = \"{}\"\n\
             [email]\naddress = \"{}\"\ndisplay_name = \"Example\"\nsubject = \"Message from Example\"\n\
             closing = \"{closing}\"\nsmtp = \"{at}\"\ntrial = true\nauthority = \"{}\"\n",
            self.path("data").display(), self.path("keys/store.key").display(), molt_bridge::testing::mail::USER,
            self.path("root.der").display(),
        );
        fs::write(self.path("config.toml"), text).expect("config");
    }

    /// A new file for a secret.
    pub fn keep(&self, name: &str, secret: &str) {
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(self.path(name));
        file.and_then(|mut f| writeln!(f, "{secret}")).expect("secret");
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(self.path("molt-bridge"));
        c.arg("--config").arg(self.path("config.toml")).args(args).current_dir(self.tmp.path()).stdin(Stdio::null());
        c
    }

    /// What it prints; the bridge has to agree.
    pub async fn say(&self, args: &[&str]) -> String {
        let (done, text) = self.ask(args).await;
        assert!(done, "{args:?}: {text}");
        text
    }

    /// Why it does not agree.
    pub async fn refused(&self, args: &[&str]) -> String {
        let (done, text) = self.ask(args).await;
        assert!(!done, "{args:?}: {text}");
        text
    }

    pub async fn ask(&self, args: &[&str]) -> (bool, String) {
        let mut c = self.command(args);
        let out = tokio::task::spawn_blocking(move || c.output().expect("runs")).await.expect("join");
        let text = [String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)].concat();
        if args[0] != "customers" {
            self.printed.lock().expect("printed").extend(text.as_bytes());
        }
        (out.status.success(), text)
    }

    /// With a secret from a file.
    pub async fn say_secret(&self, args: &[&str], files: &[(&str, &str)]) -> String {
        let mut all: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        for (i, (option, secret)) in files.iter().enumerate() {
            let path = self.path(&format!("secret{i}"));
            let _ = fs::remove_file(&path);
            let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
            file.and_then(|mut f| writeln!(f, "{secret}")).expect("secret");
            all.extend([(*option).to_owned(), path.display().to_string()]);
        }
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        self.say(&all).await
    }

    /// Sets the bridge mode up, once the DAO has it all.
    pub async fn setup(&self, credential: &str, key: &str) {
        self.keep("credential", credential);
        self.keep("apikey", key);
        until("setup", 240, async || match self.ask(&["setup", "--bridge", "--token-file", "credential", "--api-key-file", "apikey"]).await {
            (true, said) => Ok(Some(said)),
            (false, said) => Err(said),
        }).await;
    }

    pub async fn status(&self) -> Value {
        serde_json::from_str(&self.say(&["status", "--json"]).await).expect("json")
    }

    pub async fn until_status(&self, what: &str, within: u64, done: impl Fn(&Value) -> bool) -> Value {
        until(what, within, async || {
            let s = self.status().await;
            if done(&s) { Ok(Some(s)) } else { Err(s.to_string()) }
        })
        .await
    }

    pub async fn start(&mut self) {
        self.start_as(&["run"]).await;
    }

    pub async fn start_as(&mut self, args: &[&str]) {
        let log = fs::OpenOptions::new().append(true).create(true).open(self.path("log")).expect("log");
        let before = self.log().matches("event=ready").count();
        self.child = Some(self.command(args).stdout(Stdio::null()).stderr(log).spawn().expect("spawn"));
        until("bridge ready", 20, async || Ok((self.log().matches("event=ready").count() > before).then_some(()))).await;
    }

    /// SIGKILL.
    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub async fn stop(&mut self) {
        let mut c = self.child.take().expect("runs");
        rustix::process::kill_process(rustix::process::Pid::from_child(&c), rustix::process::Signal::TERM).expect("signal");
        let status = until("bridge ends", 30, async || c.try_wait().map_err(|e| e.to_string())).await;
        assert!(status.success(), "{}", self.log());
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.path("log")).unwrap_or_default()
    }

    /// All it ever wrote for anybody to read.
    pub fn public(&self) -> String {
        self.log() + &String::from_utf8_lossy(&self.printed.lock().expect("printed"))
    }
}

/// Between bridge and door. It can keep the door's reply to itself.
pub struct Between {
    pub port: u16,
    /// Calls whose path ends like this get no reply; with a slash at its end, all below it.
    mute: Arc<Mutex<Option<&'static str>>>,
    muted: watch::Receiver<usize>,
}

impl Between {
    pub async fn new(door: u16) -> Between {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (seen, muted) = watch::channel(0);
        let mute: Arc<Mutex<Option<&'static str>>> = Arc::default();
        let rule = mute.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (rule, seen) = (rule.clone(), seen.clone());
                tokio::spawn(async move {
                    // a broken call is the bridge's to notice
                    let _ = pass(stream, port, door, &rule, &seen).await;
                });
            }
        });
        Between { port, mute, muted }
    }

    /// From now on the replies to these calls do not reach the bridge, others do.
    pub fn keep(&mut self, path: Option<&'static str>) {
        self.muted.borrow_and_update();
        *self.mute.lock().expect("mute") = path;
    }

    /// Until the door replied to such a call.
    pub async fn kept(&mut self) {
        let heard = tokio::time::timeout(std::time::Duration::from_secs(200), self.muted.changed()).await;
        heard.expect("such a call").expect("open");
    }
}

async fn pass(
    mut bridge: TcpStream,
    here: u16,
    door: u16,
    rule: &Mutex<Option<&'static str>>,
    seen: &watch::Sender<usize>,
) -> std::io::Result<()> {
    let mut call = Vec::new();
    let head = loop {
        if bridge.read_buf(&mut call).await? == 0 {
            return Ok(());
        }
        if let Some(at) = call.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let text = String::from_utf8_lossy(&call[..head]).into_owned();
    let length = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|n| n.trim().parse().ok()));
    while call.len() < head + length.unwrap_or(0) {
        if bridge.read_buf(&mut call).await? == 0 {
            return Ok(());
        }
    }
    let path = text.split(' ').nth(1).unwrap_or_default().to_owned();
    let mut to = TcpStream::connect(("127.0.0.1", door)).await?;
    // the door answers only under its own port
    to.write_all(text.replace(&format!("127.0.0.1:{here}"), &format!("127.0.0.1:{door}")).as_bytes()).await?;
    to.write_all(&call[head..]).await?;
    let mut said = Vec::new();
    to.read_to_end(&mut said).await?;
    let kept = rule.lock().expect("mute").is_some_and(|part| path.ends_with(part) || part.ends_with('/') && path.contains(part));
    if kept {
        seen.send_modify(|n| *n += 1);
        // until the bridge hangs up
        let _ = bridge.read_u8().await;
        return Ok(());
    }
    bridge.write_all(&said).await
}
