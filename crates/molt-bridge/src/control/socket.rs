//! One request per connection: a JSON object in one line, answered by one line.

use std::fs;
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
use super::{log, Done, Fail};
use crate::json::object_bytes;
use crate::store;

const REQUEST_MAX: u64 = 8 * 1024;
const REPLY_MAX: u64 = 64 << 20;
const READ: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(5);
/// Above the longest check at Telegram over Tor.
const REPLY: Duration = Duration::from_secs(90);
const CONNECTIONS: usize = 8;

/// Gone from the file system with it.
pub(super) struct Socket {
    listener: UnixListener,
    path: PathBuf,
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Socket {
    /// Replaces a socket nobody listens on, and nothing else.
    pub fn bind(path: &Path) -> Done<Socket> {
        let failed = |e: io::Error| Fail::new(format!("socket {}: {e}", path.display()));
        match fs::symlink_metadata(path) {
            Ok(m) if !m.file_type().is_socket() => {
                return Err(Fail::new(format!("socket {}: something else is there", path.display())));
            }
            Ok(_) if std::os::unix::net::UnixStream::connect(path).is_ok() => {
                return Err(Fail::new(format!("socket {}: in use", path.display())));
            }
            Ok(_) => fs::remove_file(path).map_err(failed)?,
            Err(_) => {}
        }
        // the umask of the process keeps others out until the mode is set
        let listener = UnixListener::bind(path).map_err(failed)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(failed)?;
        Ok(Socket { listener, path: path.to_owned() })
    }

    /// Listens for `owner` and root, who could become `owner` anyway.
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

fn refusal(why: &str) -> Value {
    json!({"ok": false, "error": why})
}

async fn talk<F: Future<Output = Value>>(mut stream: UnixStream, owner: u32, answer: impl Fn(Request) -> F) {
    let peer = stream.peer_cred().map(|c| c.uid());
    let reply = if peer.is_ok_and(|uid| uid == owner || uid == 0) {
        match read(&mut stream).await {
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
    object_bytes(&line).ok_or("malformed request")
}

/// The operator's side.
pub(super) async fn call(config: &Config, request: &Request) -> Done<Value> {
    let stream = UnixStream::connect(&config.socket).await.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Fail::new("The bridge is not running."),
        io::ErrorKind::PermissionDenied => Fail::new("No access: use the bridge's own user."),
        kind => Fail::new(format!("socket: {kind}")),
    })?;
    // a key may follow
    let owner = fs::metadata(&config.data_dir).map(|m| m.uid());
    if owner.ok() != stream.peer_cred().ok().map(|c| c.uid()) {
        return Err(Fail::new("The socket belongs to another user than the data directory."));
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
    let reply = tokio::time::timeout(REPLY, talk).await.map_err(|_| io::ErrorKind::TimedOut.into()).and_then(|r| r);
    let reply = reply.map_err(lost)?;
    if reply["ok"] == true {
        return Ok(reply);
    }
    Err(Fail::new(reply["error"].as_str().unwrap_or("refused")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    async fn ask(owner: u32) -> (String, usize) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s");
        let socket = Socket::bind(&path).expect("bind");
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
    async fn another_user_is_refused_unheard() {
        let me = rustix::process::geteuid().as_raw();
        assert_eq!(ask(me).await, ("{\"ok\":true}\n".into(), 1));
        if me != 0 {
            assert_eq!(ask(me + 1).await, ("{\"error\":\"another user\",\"ok\":false}\n".into(), 0));
        }
    }
}
