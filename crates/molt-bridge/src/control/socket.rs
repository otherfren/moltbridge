//! One request per connection: a JSON object in one line, answered by one line.

use std::fs::{self, File};
use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::commands::Request;
use super::config::Config;
use super::lock::lock;
use super::{log, Done, Fail};
use crate::json::object_bytes;
use crate::store;

pub(super) const NOT_RUNNING: &str = "The bridge is not running.";
pub(super) const MALFORMED: &str = "malformed request";
/// Room for a public key, with a line break written as two characters.
const REQUEST_MAX: u64 = 72 * 1024;
const REPLY_MAX: u64 = 64 << 20;
const READ: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(5);
/// Above the longest check at Telegram over Tor.
const REPLY: Duration = Duration::from_secs(90);
/// It reads the whole store twice first.
const REPLY_DOCTOR: Duration = Duration::from_secs(600);
const CONNECTIONS: usize = 8;

/// Gone from the file system with it.
pub(super) struct Socket {
    listener: UnixListener,
    path: PathBuf,
    /// Device and inode.
    file: Option<(u64, u64)>,
    /// Held until the socket is gone.
    _lock: File,
}

impl Drop for Socket {
    fn drop(&mut self) {
        // whatever took its place is not ours to remove
        if self.file.is_some() && self.file == file(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn file(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

impl Socket {
    /// Replaces a socket nobody listens on, and nothing else.
    pub async fn bind(path: &Path) -> Done<Socket> {
        Socket::bind_for(path, 0o600).await
    }

    /// For others than the owner by its mode; the folder has to let them in as well.
    pub async fn bind_for(path: &Path, mode: u32) -> Done<Socket> {
        let failed = |e: io::Error| Fail::io(format!("socket {}", path.display()), e);
        let in_use = || Fail::new(format!("socket {}: in use", path.display()));
        let lock = lock("socket", path)?;
        match fs::symlink_metadata(path) {
            Ok(m) if !m.file_type().is_socket() => {
                return Err(Fail::operator(format!("socket {}: something else is there", path.display())));
            }
            // does not wait: a full queue is an error of its own
            Ok(m) => match UnixStream::connect(path).await {
                // still the one looked at: a plain file refuses a connection as well
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && file(path) == Some((m.dev(), m.ino())) => {
                    fs::remove_file(path).map_err(failed)?;
                }
                Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(failed(e)),
                _ => return Err(in_use()),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(failed(e)),
        }
        // the umask of the process keeps others out until the mode is set
        let listener = UnixListener::bind(path).map_err(failed)?;
        let socket = Socket { listener, path: path.to_owned(), file: file(path), _lock: lock };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(failed)?;
        Ok(socket)
    }

    pub fn listener(&self) -> &UnixListener {
        &self.listener
    }

    /// Listens for `owner` and root.
    pub async fn serve<F>(
        &self,
        owner: u32,
        mut stop: watch::Receiver<bool>,
        answer: impl Fn(Request) -> F + Clone + Send + Sync + 'static,
    ) -> Result<(), store::Error>
    where
        F: Future<Output = Value> + Send,
    {
        let mut open = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return Ok(()),
                Some(ended) = open.join_next() => {
                    if let Err(e) = ended {
                        std::panic::resume_unwind(e.into_panic());
                    }
                }
                accepted = self.listener.accept(), if open.len() < CONNECTIONS => match accepted {
                    Ok((stream, _)) => {
                        let answer = answer.clone();
                        open.spawn(async move { talk(stream, owner, answer).await });
                    }
                    Err(e) => {
                        log::warn("socket_failed").with("error", e.kind()).write();
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                },
            }
        }
    }
}

/// Root could become `owner` anyway.
fn may_use(peer: u32, owner: u32) -> bool {
    peer == owner || peer == 0
}

fn refusal(why: &str) -> Value {
    json!({"ok": false, "error": why})
}

async fn talk<F: Future<Output = Value>>(mut stream: UnixStream, owner: u32, answer: impl Fn(Request) -> F) {
    let peer = stream.peer_cred().map(|c| c.uid());
    let reply = if peer.is_ok_and(|uid| may_use(uid, owner)) {
        let mut more = [0u8; 1];
        match read(&mut stream).await {
            // a report nobody waits for is given up: it may hold a key
            Ok(request) if matches!(request, Request::Doctor { .. } | Request::SwitchCheck { .. }) => tokio::select! {
                reply = answer(request) => reply,
                _ = stream.read(&mut more) => return,
            },
            Ok(request) => answer(request).await,
            Err(why) => refusal(why),
        }
    } else {
        log::alert("socket_refused").with("why", "another user").write();
        refusal("another user")
    };
    // whoever does not read it has gone
    let _ = tokio::time::timeout(WRITE, stream.write_all(format!("{reply}\n").as_bytes())).await;
}

async fn read(stream: &mut UnixStream) -> Result<Request, &'static str> {
    let mut line = zeroize::Zeroizing::new(Vec::with_capacity(REQUEST_MAX as usize + 1));
    let mut input = BufReader::new(stream).take(REQUEST_MAX + 1);
    let whole = tokio::time::timeout(READ, input.read_until(b'\n', &mut line)).await.map_err(|_| "too slow")?;
    whole.map_err(|_| "unreadable")?;
    if line.len() as u64 > REQUEST_MAX {
        return Err("too large");
    }
    object_bytes(&line).ok_or(MALFORMED)
}

/// The operator's side.
pub(super) async fn call(config: &Config, request: &Request) -> Done<Value> {
    let stream = UnixStream::connect(&config.socket).await.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Fail::new(NOT_RUNNING),
        io::ErrorKind::PermissionDenied => Fail::operator("No access: use the bridge's own user."),
        kind => Fail::new(format!("socket: {kind}")),
    })?;
    // a key may follow
    let owner = fs::metadata(&config.data_dir).map(|m| m.uid());
    if owner.ok() != stream.peer_cred().ok().map(|c| c.uid()) {
        return Err(Fail::operator("The socket belongs to another user than the data directory."));
    }
    let lost = |_| Fail::new("The bridge did not reply. Look at status before you repeat it.");
    let talk = async {
        let mut stream = BufReader::new(stream);
        let mut line = zeroize::Zeroizing::new(serde_json::to_vec(request)?);
        line.push(b'\n');
        stream.write_all(&line).await?;
        let mut reply = Vec::new();
        stream.take(REPLY_MAX).read_until(b'\n', &mut reply).await?;
        Ok::<Value, io::Error>(serde_json::from_slice(&reply)?)
    };
    let report = matches!(request, Request::Doctor { .. } | Request::SwitchCheck { .. });
    let limit = if report { REPLY_DOCTOR } else { REPLY };
    let reply = tokio::time::timeout(limit, talk).await.map_err(|_| io::ErrorKind::TimedOut.into()).and_then(|r| r);
    let reply = reply.map_err(lost)?;
    if reply["ok"] == true || report && reply["checks"].is_array() {
        return Ok(reply);
    }
    let why = reply["error"].as_str().unwrap_or("refused");
    Err(if reply["operator"] == true { Fail::operator(why) } else { Fail::new(why) })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::control::FAILED;

    #[test]
    fn largest_export_fits_the_socket() {
        use crate::bridge::export::Export;
        use crate::store::{Customer, CustomerState, Private, Profile, TelegramId};

        let customers = (0..1024).map(|i| Customer {
            user_id: TelegramId(i64::MIN + i), state: CustomerState::Blocked,
            profile: Profile {
                first_name: Private::new("\0".repeat(1024)), last_name: None,
                username: Some(Private::new("\0".repeat(64))),
            },
        }).collect();
        let list = Export::build(i64::MAX, i64::MAX, [0; 32], customers).expect("largest list");
        let reply = json!({"ok": true, "list": list});
        assert!(format!("{reply}\n").len() as u64 <= REPLY_MAX);
    }

    #[test]
    fn even_a_plain_invite_sends_the_field_an_old_bridge_refuses() {
        let old = json!({"command": "invite", "seconds": 3600});
        let request: Request = serde_json::from_value(old).expect("old invite");
        assert_eq!(serde_json::to_value(request).expect("new invite")["unproven"], false);
    }

    async fn ask(owner: u32) -> (String, usize) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s");
        let socket = Socket::bind(&path).await.expect("bind");
        let (_stop, stopped) = watch::channel(false);
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let server = socket.serve(owner, stopped, move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async { json!({"ok": true}) }
        });
        let client = async {
            let mut s = UnixStream::connect(&path).await.expect("connect");
            s.write_all(b"{\"command\":\"status\"}\n").await.expect("write");
            let mut said = String::new();
            BufReader::new(s).read_line(&mut said).await.expect("read");
            said
        };
        let said = tokio::select! { said = client => said, _ = server => panic!("ended") };
        (said, asked.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_report_whose_asker_left_is_given_up() {
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().expect("once").send(());
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s");
        let socket = Socket::bind(&path).await.expect("bind");
        let (_stop, stopped) = watch::channel(false);
        let (tx, given_up) = tokio::sync::oneshot::channel();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
        let server = socket.serve(rustix::process::geteuid().as_raw(), stopped, move |_| {
            let held = Dropped(tx.lock().expect("lock").take());
            async move {
                std::future::pending::<()>().await;
                drop(held);
                json!({})
            }
        });
        let client = async {
            let mut s = UnixStream::connect(&path).await.expect("connect");
            s.write_all(b"{\"command\":\"switch_check\"}\n").await.expect("write");
            drop(s);
            tokio::time::timeout(std::time::Duration::from_secs(10), given_up).await.expect("in time").expect("given up");
        };
        tokio::select! { () = client => {}, _ = server => panic!("ended") };
    }

    #[tokio::test]
    async fn another_user_is_refused_unheard() {
        assert!(may_use(5, 5) && may_use(0, 5));
        assert!(!may_use(6, 5) && !may_use(5, 0));
        let me = rustix::process::geteuid().as_raw();
        assert_eq!(ask(me).await, ("{\"ok\":true}\n".into(), 1));
        // to root no other user can be shown here
        if me != 0 {
            assert_eq!(ask(me + 1).await, ("{\"error\":\"another user\",\"ok\":false}\n".into(), 0));
        }
    }

    #[tokio::test]
    async fn only_a_refused_connection_shows_that_nobody_listens() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s");
        // of somebody without our lock, who does not get to accept
        let busy = tokio::net::UnixSocket::new_stream().expect("socket");
        busy.bind(&path).expect("bind");
        let busy = busy.listen(1).expect("listen");
        let mut waiting = Vec::new();
        while let Ok(s) = UnixStream::connect(&path).await {
            waiting.push(s);
        }
        let there = file(&path);
        for _ in 0..2 {
            let e = Socket::bind(&path).await.err().expect("refused");
            assert!(e.code == FAILED && e.text.ends_with("in use"), "{e:?}");
            waiting.clear();
        }
        assert!(there.is_some() && file(&path) == there);
        drop(busy);
        Socket::bind(&path).await.expect("nobody listens now");
        assert_eq!(file(&path), None);
    }

    #[tokio::test]
    async fn a_socket_removes_only_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s");
        let ours = Socket::bind(&path).await.expect("bind");
        assert!(Socket::bind(&path).await.is_err(), "locked");
        fs::rename(&path, tmp.path().join("aside")).expect("rename");
        let _other = UnixListener::bind(&path).expect("bind");
        drop(ours);
        assert!(file(&path).is_some());
    }
}
