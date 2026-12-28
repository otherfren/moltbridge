//! A mail server on loopback that goes wrong where it is told to.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{fmt, io};

use rustls::ServerConfig;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

pub const USER: &str = "noreply@example.org";
pub const PASSWORD: &str = "correct horse 7 battery";
/// `\0user\0password` in base64.
pub const PLAIN: &str = "AG5vcmVwbHlAZXhhbXBsZS5vcmcAY29ycmVjdCBob3JzZSA3IGJhdHRlcnk=";
pub const USER_64: &str = "bm9yZXBseUBleGFtcGxlLm9yZw==";
pub const PASSWORD_64: &str = "Y29ycmVjdCBob3JzZSA3IGJhdHRlcnk=";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum When {
    Greeting,
    Hello,
    Login,
    Sender,
    Recipient,
    Data,
    /// The final dot was read.
    End,
    Quit,
}

#[derive(Clone, Debug)]
pub enum Do {
    /// Written as it is, then it goes on as if all was well.
    Say(Vec<u8>),
    /// Hangs up without an answer.
    Cut,
    /// Never answers, never hangs up.
    Silence,
    /// One line that never ends, a byte at a time.
    Drip,
    /// Lines without end, as fast as they are read.
    Flood,
}

impl Do {
    pub fn say(line: &str) -> Do {
        Do::Say(format!("{line}\r\n").into())
    }
}

/// What it does other than a good server.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub at: HashMap<When, Do>,
    /// Hangs up after this many bytes of the content.
    pub content: Option<usize>,
    /// Said while the content still comes.
    pub early: Option<Vec<u8>>,
    /// Instead of `PLAIN LOGIN`.
    pub logins: Option<&'static str>,
}

impl Plan {
    pub fn at(when: When, what: Do) -> Plan {
        Plan { at: HashMap::from([(when, what)]), ..Plan::default() }
    }
}

/// A mail whose final dot was read, whatever was answered.
#[derive(Clone, PartialEq, Eq)]
pub struct Mail {
    pub sender: String,
    pub to: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for Mail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mail({} bytes)", self.bytes.len())
    }
}

#[derive(Clone, Default)]
pub struct Seen {
    pub commands: Vec<String>,
    pub mails: Vec<Mail>,
}

/// One server over any number of connections.
#[derive(Clone, Default)]
pub struct Host {
    plan: Arc<Mutex<Plan>>,
    seen: Arc<Mutex<Seen>>,
    silent: Arc<tokio::sync::Notify>,
}

impl Host {
    pub fn new(plan: Plan) -> Host {
        Host { plan: Arc::new(Mutex::new(plan)), seen: Arc::default(), silent: Arc::default() }
    }

    /// From the next answer on.
    pub fn plan(&self, plan: Plan) {
        *self.plan.lock().unwrap_or_else(PoisonError::into_inner) = plan;
    }

    fn planned(&self) -> Plan {
        self.plan.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Ends once it says nothing where the plan has it so.
    pub async fn silent(&self) {
        self.silent.notified().await;
    }

    /// A copy: two guards in one statement would wait for each other.
    pub fn seen(&self) -> Seen {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Behind TLS from the first byte.
    pub async fn listen(self, tls: Arc<ServerConfig>) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let at = listener.local_addr().expect("addr");
        let served = tokio::spawn(async move {
            // a silent one holds up no other, and all end with this task
            let mut all = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let (host, tls) = (self.clone(), tls.clone());
                all.spawn(async move {
                    if let Ok(stream) = TlsAcceptor::from(tls).accept(stream).await {
                        let _ = host.serve(stream).await;
                    }
                });
            }
        });
        (at, served)
    }

    /// Until one side hangs up.
    pub async fn serve(&self, stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<()> {
        let mut s = BufReader::new(stream);
        let hello = format!("250-mail.example.org\r\n250-SIZE 50000000\r\n250 AUTH {}\r\n", self.planned().logins.unwrap_or("PLAIN LOGIN"));
        self.answer(&mut s, When::Greeting, "220 mail.example.org ESMTP\r\n").await?;
        let (mut sender, mut to) = (String::new(), String::new());
        while let Some(command) = self.line(&mut s).await? {
            let verb = command.split(' ').next().unwrap_or_default().to_ascii_uppercase();
            match verb.as_str() {
                "EHLO" => self.answer(&mut s, When::Hello, &hello).await?,
                "AUTH" => {
                    let good = match command.strip_prefix("AUTH PLAIN ") {
                        Some(login) => login == PLAIN,
                        None => {
                            s.write_all(b"334 VXNlcm5hbWU6\r\n").await?;
                            let user = self.line(&mut s).await?;
                            s.write_all(b"334 UGFzc3dvcmQ6\r\n").await?;
                            user.as_deref() == Some(USER_64) && self.line(&mut s).await?.as_deref() == Some(PASSWORD_64)
                        }
                    };
                    let answer = if good { "235 2.7.0 welcome\r\n" } else { "535 5.7.8 no\r\n" };
                    self.answer(&mut s, When::Login, answer).await?;
                }
                "MAIL" => {
                    sender = command;
                    self.answer(&mut s, When::Sender, "250 2.1.0 ok\r\n").await?;
                }
                "RCPT" => {
                    to = command;
                    self.answer(&mut s, When::Recipient, "250 2.1.5 ok\r\n").await?;
                }
                "DATA" => {
                    self.answer(&mut s, When::Data, "354 go on\r\n").await?;
                    if let Some(early) = &self.planned().early {
                        s.fill_buf().await?;
                        s.write_all(early).await?;
                    }
                    if let Some(most) = self.planned().content {
                        let mut some = vec![0; most];
                        s.read_exact(&mut some).await?;
                        return Ok(());
                    }
                    let bytes = content(&mut s).await?;
                    self.lock().mails.push(Mail { sender: sender.clone(), to: to.clone(), bytes });
                    self.answer(&mut s, When::End, "250 2.0.0 queued as 1\r\n").await?;
                }
                "QUIT" => {
                    self.answer(&mut s, When::Quit, "221 2.0.0 bye\r\n").await?;
                    return Ok(());
                }
                _ => s.write_all(b"500 5.5.1 what?\r\n").await?,
            }
        }
        Ok(())
    }

    async fn line(&self, s: &mut (impl AsyncBufReadExt + Unpin)) -> io::Result<Option<String>> {
        let mut line = String::new();
        if s.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        let line = line.trim_end().to_owned();
        self.lock().commands.push(line.clone());
        Ok(Some(line))
    }

    async fn answer(&self, s: &mut (impl AsyncWrite + Unpin), when: When, good: &str) -> io::Result<()> {
        match self.planned().at.get(&when) {
            None => s.write_all(good.as_bytes()).await?,
            Some(Do::Say(other)) => s.write_all(other).await?,
            Some(Do::Cut) => return Err(io::ErrorKind::ConnectionAborted.into()),
            Some(Do::Silence) => {
                self.silent.notify_one();
                std::future::pending().await
            }
            Some(Do::Drip) => loop {
                s.write_all(b"2").await?;
                s.flush().await?;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            },
            Some(Do::Flood) => loop {
                s.write_all(b"250-more\r\n").await?;
            },
        }
        s.flush().await
    }
}

/// Up to the final dot, doubled dots undone.
async fn content(s: &mut (impl AsyncBufReadExt + Unpin)) -> io::Result<Vec<u8>> {
    let mut all = Vec::new();
    loop {
        let mut line = Vec::new();
        s.read_until(b'\n', &mut line).await?;
        if !line.ends_with(b"\n") {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line == b".\r\n" {
            return Ok(all);
        }
        all.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
    }
}
