//! One mail to one address over one connection, and what is certain about it afterwards.

use std::error::Error as _;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};
use std::{fmt, io};

use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, AsyncTokioStream};
use lettre::transport::smtp::commands::{Auth, Data, Mail, Quit, Rcpt};
use lettre::transport::smtp::extension::ClientId;
use lettre::transport::smtp::response::Response;
use lettre::transport::smtp::Error;
use lettre::Address;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::{address, Broken};
use crate::net::{Kind, Secure};
use crate::store::Private;

pub struct Mailer {
    server: Secure,
    user: Private,
    password: Mutex<Login>,
    limits: Limits,
    /// The send under way, if there is one.
    under_way: Mutex<Weak<Mark>>,
}

struct Login {
    password: Private,
    /// Counts the passwords: the word about an earlier one says nothing about this one.
    number: u64,
    /// The server refused it: nothing is tried with it again, or the account gets locked.
    refused: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Dial and TLS handshake.
    pub connect: Duration,
    /// Each answer before the content, however it trickles in.
    pub answer: Duration,
    /// The content: this long, and a second more for each 16 KB.
    pub content: Duration,
    /// The answer after the final dot. Less than ten minutes sends mails twice (RFC 5321, 4.5.3.2.6).
    pub verdict: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        Limits { connect: minutes(1), answer: minutes(2), content: minutes(3), verdict: minutes(10) }
    }
}

/// A finished mail and the addresses on its envelope.
pub struct Post<'a> {
    sender: Address,
    to: Address,
    mail: &'a [u8],
    by: Option<Instant>,
}

impl<'a> Post<'a> {
    /// `sender` is where failure reports go.
    pub fn new(sender: &str, to: &str, mail: &'a [u8]) -> Result<Post<'a>, Broken> {
        // `build` makes no other, and anything else would not arrive as it was signed
        let mut last = 0;
        let lines = mail.iter().all(|b| (std::mem::replace(&mut last, *b) == b'\r') == (*b == b'\n'));
        if !mail.is_ascii() || !lines || !mail.ends_with(b"\r\n") {
            return Err(Broken::Changed);
        }
        Ok(Post { sender: address(sender)?, to: address(to)?, mail, by: None })
    }

    /// Not handed over after this: whether it may still go was asked too long ago.
    pub fn by(self, by: Instant) -> Post<'a> {
        Post { by: Some(by), ..self }
    }
}

#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The server took the mail; not that it arrived.
    Accepted,
    /// Certainly not sent, and never will be as it is.
    Refused(Fault),
    /// Certainly not sent. Trying again may lock the account.
    LoginRefused(Fault),
    /// Certainly not sent; later it may work.
    NotSent(Fault),
    /// The server may have taken it. Only a person can tell; never sent again by itself.
    Uncertain(Fault),
}

/// Nothing the server wrote is in here but its numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{step}: {why}")]
pub struct Fault {
    pub step: Step,
    pub why: Why,
}

impl Fault {
    /// For good: another password is needed.
    pub fn login_refused(&self) -> bool {
        self.step == Step::Login && matches!(self.why, Why::Answer(a) if a.code / 100 == 5)
    }

    /// The server says that this mailbox does not exist.
    pub fn no_such_mailbox(&self) -> bool {
        self.step == Step::Recipient && matches!(self.why, Why::Answer(Answer { detail: Some((5, 1, 1)), .. }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Step {
    #[error("connect")]
    Connect,
    #[error("greeting")]
    Greeting,
    #[error("login")]
    Login,
    #[error("sender")]
    Sender,
    #[error("recipient")]
    Recipient,
    /// The word before the content: nothing of it has left.
    #[error("data")]
    Data,
    #[error("content")]
    Content,
    #[error("after the content")]
    Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Why {
    #[error("{0}")]
    Net(Kind),
    #[error("the server answered {0}")]
    Answer(Answer),
    #[error("the server offers no login with a password")]
    NoLogin,
    #[error("connection lost, or an answer that cannot be read or was not asked for")]
    Lost,
    #[error("deadline passed")]
    Deadline,
    #[error("stopped")]
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub code: u16,
    /// As in `5.1.1`, if the server says it (RFC 2034).
    pub detail: Option<(u16, u16, u16)>,
}

impl fmt::Display for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)?;
        self.detail.map_or(Ok(()), |(a, b, c)| write!(f, " {a}.{b}.{c}"))
    }
}

impl fmt::Debug for Mailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mailer({:?})", self.server)
    }
}

impl fmt::Debug for Post<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Post({} bytes)", self.mail.len())
    }
}

impl Mailer {
    pub fn new(server: Secure, user: Private, password: Private) -> Mailer {
        Mailer { server, user, password: Mutex::new(Login { password, number: 1, refused: false }), limits: Limits::default(), under_way: Default::default() }
    }

    pub fn limits(self, limits: Limits) -> Mailer {
        Mailer { limits, ..self }
    }

    /// A mail under way goes on with the old one.
    pub fn set_password(&self, new: Private) {
        let mut login = self.kept();
        *login = Login { password: new, number: login.number + 1, refused: false };
    }

    /// The password in use, if the server refused it.
    pub fn refused_password(&self) -> Option<Private> {
        let login = self.kept();
        login.refused.then(|| login.password.clone())
    }

    /// The password was refused before this mailer was made.
    pub fn set_refused(&self) {
        self.kept().refused = true;
    }

    /// Whether the server refused the password in use.
    pub fn refused(&self) -> bool {
        self.kept().refused
    }

    fn refuse(&self, number: u64) {
        let mut login = self.kept();
        login.refused |= login.number == number;
    }

    fn kept(&self) -> MutexGuard<'_, Login> {
        self.password.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the server takes this login. No mail is begun.
    pub async fn login(&self) -> Result<(), Fault> {
        let mark = Arc::new(Mark::default());
        let run = async {
            let wire = self.server.connect(self.limits.connect).await.map_err(Why::Net)?;
            let mut c = self.greet(wire, &mark).await?;
            self.log_in(&mut c, &mark).await?;
            let _ = within(self.limits.answer, c.command(Quit)).await;
            Ok(())
        };
        run.await.map_err(|why| Fault { step: mark.step(), why })
    }

    /// Whether the server lets this login send from `sender`, and takes reports for it. No mail is begun:
    /// the server drops an envelope that no content follows (RFC 5321, 4.1.1.10).
    pub async fn check(&self, sender: &str) -> Result<(), Fault> {
        let mark = Arc::new(Mark::default());
        let run = async {
            // the settings were judged when they were read
            let sender = address(sender).map_err(|_| Why::Lost)?;
            let wire = self.server.connect(self.limits.connect).await.map_err(Why::Net)?;
            let mut c = self.greet(wire, &mark).await?;
            self.log_in(&mut c, &mark).await?;
            self.envelope(&mut c, &sender, &sender, &mark).await?;
            let _ = within(self.limits.answer, c.command(Quit)).await;
            Ok(())
        };
        run.await.map_err(|why| Fault { step: mark.step(), why })
    }

    /// `stop` ends it as long as nothing can have been sent. After that only dropping the future does,
    /// and then the mail is uncertain.
    pub async fn send(&self, post: &Post<'_>, stop: impl Future<Output = ()>) -> Sent {
        self.over(self.server.connect(self.limits.connect), post, stop).await
    }

    /// How long the send under way has waited for the server's last answer, which may take ten minutes.
    pub fn last_answer(&self) -> Option<Duration> {
        let mark = self.under_way.lock().unwrap_or_else(PoisonError::into_inner).upgrade()?;
        mark.verdict.get().map(Instant::elapsed)
    }

    async fn over<S: Wire>(&self, wire: impl Future<Output = Result<S, Kind>>, post: &Post<'_>, stop: impl Future<Output = ()>) -> Sent {
        let mark = Arc::new(Mark::default());
        *self.under_way.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&mark);
        let mut run = std::pin::pin!(async { self.converse(wire.await.map_err(Why::Net)?, post, &mark).await });
        // from `DATA` on the server has the say
        let late = async {
            let Some(by) = post.by else { return std::future::pending().await };
            tokio::time::sleep_until(by.into()).await;
            if mark.handed_over() { std::future::pending().await }
        };
        let ended = tokio::select! {
            biased;
            () = late => Err(Why::Deadline),
            () = stop => if mark.step() == Step::Verdict { run.await } else { Err(Why::Stopped) },
            ended = &mut run => ended,
        };
        match ended {
            Ok(()) => Sent::Accepted,
            Err(why) => judge(Fault { step: mark.step(), why }),
        }
    }

    async fn greet<S: Wire>(&self, wire: S, mark: &Arc<Mark>) -> Result<AsyncSmtpConnection, Why> {
        mark.at(Step::Greeting);
        let lines = Lines { wire, ahead: Vec::new(), last: 0, flushing: false, mark: mark.clone() };
        // the real name of this machine is nobody's business
        let hello = ClientId::Ipv4(Ipv4Addr::LOCALHOST);
        within(self.limits.answer, AsyncSmtpConnection::connect_with_transport(Box::new(lines), &hello)).await
    }

    async fn converse<S: Wire>(&self, wire: S, post: &Post<'_>, mark: &Arc<Mark>) -> Result<(), Why> {
        let mut c = self.greet(wire, mark).await?;
        let ended = self.hand_over(&mut c, post, mark).await;
        if matches!(ended, Ok(()) | Err(Why::Answer(Answer { code: 400.., .. }))) {
            // the result is known: written if there is room, and not waited for, or a stop would hide it
            let mut quit = std::pin::pin!(c.command(Quit));
            let _ = std::future::poll_fn(|cx| Poll::Ready(quit.as_mut().poll(cx))).await;
        }
        ended
    }

    async fn log_in(&self, c: &mut AsyncSmtpConnection, mark: &Mark) -> Result<(), Why> {
        // both at once: another password may come while this one is on its way
        let (password, number) = { let login = self.kept(); (login.password.clone(), login.number) };
        let ended = self.log_in_with(c, mark, &password).await;
        if matches!(ended, Err(Why::Answer(a)) if a.code / 100 == 5) { self.refuse(number); }
        ended
    }

    async fn log_in_with(&self, c: &mut AsyncSmtpConnection, mark: &Mark, password: &Private) -> Result<(), Why> {
        let answer = self.limits.answer;
        mark.at(Step::Login);
        let how = c.server_info().get_auth_mechanism(LOGINS).ok_or(Why::NoLogin)?;
        let login = || Credentials::new(self.user.expose().to_owned(), password.expose().to_owned());
        // step by step: lettre's `auth` says goodbye before it hands out a refusal, and may wait there for good
        let mut said = within(answer, c.command(Auth::new(how, login(), None).map_err(|e| why(&e))?)).await?;
        for _user_then_password in 0..2 {
            if said.has_code(334) {
                said = within(answer, c.command(Auth::new_from_response(how, login(), &said).map_err(|e| why(&e))?)).await?;
            }
        }
        expect(said, &[235])
    }

    async fn envelope(&self, c: &mut AsyncSmtpConnection, sender: &Address, to: &Address, mark: &Mark) -> Result<(), Why> {
        let answer = self.limits.answer;
        mark.at(Step::Sender);
        expect(within(answer, c.command(Mail::new(Some(sender.clone()), Vec::new()))).await?, &[250])?;
        mark.at(Step::Recipient);
        expect(within(answer, c.command(Rcpt::new(to.clone(), Vec::new()))).await?, &[250, 251])
    }

    async fn hand_over(&self, c: &mut AsyncSmtpConnection, post: &Post<'_>, mark: &Mark) -> Result<(), Why> {
        let answer = self.limits.answer;
        self.log_in(c, mark).await?;
        self.envelope(c, &post.sender, &post.to, mark).await?;
        // the clock may have passed it while this task did not run
        if post.by.is_some_and(|by| Instant::now() >= by) { return Err(Why::Deadline); }
        mark.at(Step::Data);
        expect(within(answer, c.command(Data)).await?, &[354])?;
        mark.at(Step::Content);

        // lettre writes the final dot as soon as there is no piece left
        let end = std::iter::from_fn(|| {
            mark.ended.store(true, Ordering::SeqCst);
            None
        });
        let mut send = std::pin::pin!(c.message_iter(post.mail.chunks(PIECE).chain(end)));
        let content = self.limits.content + Duration::from_secs((post.mail.len() / PIECE) as u64);
        let verdict = tokio::select! {
            biased;
            done = &mut send => done.map_err(|e| why(&e))?,
            () = mark.dot.notified() => within(self.limits.verdict, send).await?,
            () = sleep(content) => return Err(Why::Deadline),
        };
        expect(verdict, &[250])
    }
}

const LOGINS: &[Mechanism] = &[Mechanism::Plain, Mechanism::Login];
const PIECE: usize = 16 * 1024;

fn judge(fault: Fault) -> Sent {
    let class = match fault.why {
        Why::Answer(answer) => answer.code / 100,
        _ => 0,
    };
    match (fault.step, class) {
        (Step::Verdict, 4) => Sent::NotSent(fault),
        (Step::Login, 5) => Sent::LoginRefused(fault),
        // the sender is the same for every mail: what is wrong with it is not the reply's fault
        (Step::Recipient | Step::Data | Step::Content | Step::Verdict, 5) => Sent::Refused(fault),
        (Step::Verdict, _) => Sent::Uncertain(fault),
        _ => Sent::NotSent(fault),
    }
}

async fn within<T>(limit: Duration, call: impl Future<Output = Result<T, Error>>) -> Result<T, Why> {
    timeout(limit, call).await.map_err(|_| Why::Deadline)?.map_err(|e| why(&e))
}

/// A good answer to something else is no answer.
fn expect(answer: Response, codes: &[u16]) -> Result<(), Why> {
    let code = answer.code().into();
    if codes.contains(&code) { Ok(()) } else { Err(Why::Answer(Answer { code, detail: None })) }
}

fn why(e: &Error) -> Why {
    let Some(code) = e.status().map(u16::from) else { return Why::Lost };
    // the source is what the server wrote: only the three numbers leave this function
    let detail = e.source().and_then(|text| detail(&text.to_string())).filter(|d| d.0 == code / 100);
    Why::Answer(Answer { code, detail })
}

fn detail(text: &str) -> Option<(u16, u16, u16)> {
    let number = |p: &str| if p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()) { p.parse().ok() } else { None };
    let mut parts = text.split_whitespace().next()?.split('.').map(number);
    let detail = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(detail)
}

/// How far it came. `Verdict` begins before the first byte of the final dot is offered to the wire.
struct Mark {
    step: Mutex<Step>,
    /// Since when it waits for the last answer.
    verdict: OnceLock<Instant>,
    ended: AtomicBool,
    dot: Notify,
}

impl Default for Mark {
    fn default() -> Mark {
        Mark { step: Mutex::new(Step::Connect), verdict: OnceLock::new(), ended: AtomicBool::new(false), dot: Notify::new() }
    }
}

impl Mark {
    fn at(&self, step: Step) {
        if step == Step::Verdict { self.verdict.get_or_init(Instant::now); }
        *self.step.lock().unwrap_or_else(PoisonError::into_inner) = step;
    }

    fn handed_over(&self) -> bool {
        matches!(self.step(), Step::Data | Step::Content | Step::Verdict)
    }

    fn step(&self) -> Step {
        *self.step.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

trait Wire: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static {}
impl<S: AsyncRead + AsyncWrite + Send + Sync + Unpin + 'static> Wire for S {}

/// Hands lettre one line at a time and writes nothing while an unread one waits: an answer that came
/// before its question would be taken for the answer to the next one, at worst for the last `250`.
/// One that is still under way when the last byte leaves cannot be told from a true one.
struct Lines<S> {
    wire: S,
    ahead: Vec<u8>,
    last: u8,
    flushing: bool,
    mark: Arc<Mark>,
}

impl<S: Wire> Lines<S> {
    /// Ready with nothing in `ahead` is the end of the connection.
    fn fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.ahead.is_empty() {
            let mut space = [0u8; 4096];
            let mut buf = ReadBuf::new(&mut space);
            ready!(Pin::new(&mut self.wire).poll_read(cx, &mut buf))?;
            self.ahead.extend_from_slice(buf.filled());
        }
        Poll::Ready(Ok(()))
    }

    fn unasked(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.fill(cx) {
            Poll::Pending => Ok(()),
            Poll::Ready(read) => Err(read.err().unwrap_or_else(|| io::ErrorKind::InvalidData.into())),
        }
    }
}

impl<S: Wire> AsyncRead for Lines<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        ready!(self.fill(cx))?;
        let line = self.ahead.iter().position(|b| *b == b'\n').map_or(self.ahead.len(), |at| at + 1);
        let n = line.min(buf.remaining());
        // lettre reads on over a lone line feed and takes the first code for all of it
        for at in 0..n {
            let byte = self.ahead[at];
            if (std::mem::replace(&mut self.last, byte) == b'\r') != (byte == b'\n') {
                return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
            }
        }
        buf.put_slice(&self.ahead[..n]);
        self.ahead.drain(..n);
        Poll::Ready(Ok(()))
    }
}

impl<S: Wire> AsyncWrite for Lines<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.unasked(cx)?;
        if self.mark.ended.load(Ordering::SeqCst) && self.mark.step() == Step::Content {
            self.mark.at(Step::Verdict);
            self.mark.dot.notify_one();
        }
        Pin::new(&mut self.wire).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // what is not out yet cannot have been answered
        if self.flushing {
            self.unasked(cx)?;
        }
        let done = Pin::new(&mut self.wire).poll_flush(cx);
        self.flushing = done.is_pending();
        if self.flushing {
            self.unasked(cx)?;
        }
        done
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_shutdown(cx)
    }
}

impl<S> fmt::Debug for Lines<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lines")
    }
}

impl<S: Wire> AsyncTokioStream for Lines<S> {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests;
