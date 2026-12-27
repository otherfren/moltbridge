//! The address Microsoft calls. Nothing the proxy says is trusted, and every answer is a bare status.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use http::request::Parts;
use http::{header, Method, Response, StatusCode, Version};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::{Body, Bytes};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::keys::{Found, Keys};
use super::{member, read, token, Api, Fault, Member, Own, Read, Refusal};
use crate::bridge::{InboundOp, Mark};
use crate::flow::unless;
use crate::store::{self, Store};

pub const PATH: &str = "/api/messages";
const BODY_MAX: usize = 256 << 10;
const HEAD_MAX: usize = 16 << 10;
const HEAD_LINES: usize = 64;
const TOKEN_MAX: usize = 8 << 10;
const CONNECTIONS: usize = 32;
const HEAD_TIME: Duration = Duration::from_secs(5);
const BODY_TIME: Duration = Duration::from_secs(10);
const CALL_TIME: Duration = Duration::from_secs(15);
/// Genuine calls a second, and how many may come at once.
const RATE: (f64, f64) = (50.0, 100.0);
/// For one person: the others wait behind them.
const ASK_TIME: Duration = Duration::from_secs(15);
/// Between two rounds of asking about people Microsoft gave no answer on.
const AGAIN: Duration = Duration::from_secs(60);
/// Before a chat that is not theirs is asked about again.
const REFUSED: Duration = Duration::from_secs(300);
/// Questions about one person in that time: whoever holds a genuine token can name ever new chats.
const QUESTIONS: usize = 3;
const SAID: Duration = Duration::from_secs(60);

/// Loopback only, or a socket file whose rights and folder keep others out.
pub enum Listener<'a> {
    Tcp(TcpListener),
    Unix(&'a UnixListener),
}

trait Wire: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Wire for T {}

impl Listener<'_> {
    pub fn tcp(listener: TcpListener) -> std::io::Result<Self> {
        if !listener.local_addr()?.ip().is_loopback() { return Err(std::io::ErrorKind::InvalidInput.into()); }
        Ok(Listener::Tcp(listener))
    }

    async fn accept(&self) -> std::io::Result<Box<dyn Wire>> {
        Ok(match self {
            Listener::Tcp(l) => Box::new(l.accept().await?.0),
            Listener::Unix(l) => Box::new(l.accept().await?.0),
        })
    }
}

/// Calls refused in this run, by the reason the caller is not told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refused {
    pub token: u64,
    pub tenant: u64,
    pub guest: u64,
}

/// For the operator. Safe to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// At most once a minute.
    Refused(Refused),
    /// Microsoft's key list: without one no call is taken.
    Keys { fetched: bool },
    /// Microsoft did not say who somebody is.
    Unasked(Fault),
}

type Told<A, R> = Box<dyn Fn(A) -> R + Send + Sync>;

pub struct Intake {
    own: Own,
    store: Arc<Store>,
    keys: Keys,
    api: Arc<Api>,
    /// Whether the store has room.
    room: Told<(), bool>,
    report: Told<Event, ()>,
    refused: [AtomicU64; 3],
    said: Mutex<Option<Instant>>,
    bucket: Mutex<(f64, Instant)>,
    /// Somebody is to be asked about.
    came: Notify,
    fault: Mutex<Option<store::Error>>,
    failed: Notify,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Intake {
    pub fn new(
        own: Own, store: Arc<Store>, keys: Keys, api: Arc<Api>,
        room: impl Fn() -> bool + Send + Sync + 'static, report: impl Fn(Event) + Send + Sync + 'static,
    ) -> Arc<Intake> {
        Arc::new(Intake {
            own, store, keys, api, room: Box::new(move |()| room()), report: Box::new(report), refused: Default::default(),
            said: Mutex::default(), bucket: Mutex::new((RATE.1, Instant::now())), came: Notify::new(), fault: Mutex::default(),
            failed: Notify::new(),
        })
    }

    pub fn refused(&self) -> Refused {
        let [token, tenant, guest] = &self.refused;
        Refused { token: token.load(Relaxed), tenant: tenant.load(Relaxed), guest: guest.load(Relaxed) }
    }

    /// Runs until `stop`. Only the store ends it with an error.
    pub async fn run(self: &Arc<Self>, listener: &Listener<'_>, stop: &watch::Receiver<bool>) -> Result<(), store::Error> {
        let (mut over, mut a, mut b) = (stop.clone(), stop.clone(), stop.clone());
        let work = async {
            tokio::select! {
                () = self.serve(listener) => Ok(()),
                () = self.keys.run(&mut a, |fetched| (self.report)(Event::Keys { fetched })) => Ok(()),
                done = self.ask(&mut b) => done,
                () = self.failed.notified() => Err(held(&self.fault).take().unwrap_or(store::Error::Inconsistent)),
            }
        };
        unless(&mut over, work).await.unwrap_or(Ok(()))
    }

    async fn serve(self: &Arc<Self>, listener: &Listener<'_>) {
        // dropped with this future, and every connection with it
        let mut open = JoinSet::new();
        loop {
            while open.try_join_next().is_some() {}
            // the kernel keeps the others in line
            if open.len() >= CONNECTIONS { open.join_next().await; }
            let Ok(wire) = listener.accept().await else {
                // out of file handles, which others may give back
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let this = self.clone();
            open.spawn(async move {
                let service = service_fn(|request: http::Request<hyper::body::Incoming>| async {
                    let (head, body) = request.into_parts();
                    let status = timeout(CALL_TIME, this.call(&head, body)).await.unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                    let mut reply = Response::new(Empty::<Bytes>::new());
                    *reply.status_mut() = status;
                    Ok::<_, Infallible>(reply)
                });
                let mut server = http1::Builder::new();
                server.timer(TokioTimer::new()).header_read_timeout(HEAD_TIME).max_headers(HEAD_LINES).max_buf_size(HEAD_MAX)
                    .keep_alive(false).auto_date_header(false);
                let _ = timeout(HEAD_TIME + CALL_TIME, server.serve_connection(TokioIo::new(wire), service)).await;
            });
        }
    }

    async fn call<B: Body<Data = Bytes>>(&self, head: &Parts, body: B) -> StatusCode
    where
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let Some(token) = form(head) else { return self.refuse(Refusal::Token) };
        let Some(id) = token::key_id(token) else { return self.refuse(Refusal::Token) };
        let key = match self.keys.find(&id).await {
            Found::Key(key) => key,
            Found::Unknown => return self.refuse(Refusal::Token),
            Found::NoList => return StatusCode::SERVICE_UNAVAILABLE,
        };
        let Some(vouched) = token::vouched(token, &key, &self.own.app) else { return self.refuse(Refusal::Token) };
        // only from here on, or strangers could use up what genuine calls share.
        // before the DAO named its customers, a customer would look like a stranger
        if !self.within_rate() || !(self.room)(()) || !self.store.listed() { return StatusCode::SERVICE_UNAVAILABLE; }
        let Ok(Ok(body)) = timeout(BODY_TIME, Limited::new(body, BODY_MAX).collect()).await else { return self.refuse(Refusal::Token) };
        let own = self.own.clone();
        // the worst page takes long enough to hold up all others
        let what = tokio::task::spawn_blocking(move || read(&body.to_bytes(), &vouched, &own)).await;
        let step = match what.unwrap_or(Read::Refused(Refusal::Token)) {
            Read::Step(step) => step,
            Read::Nothing => return StatusCode::OK,
            Read::Refused(why) => return self.refuse(why),
        };
        // the DAO may have named another machine while the call was read
        if !self.store.listed() { return StatusCode::SERVICE_UNAVAILABLE; }
        let code = matches!(step.ops.last(), Some(InboundOp::Redeem { .. }));
        let context = step.context.expose().to_owned();
        if let Err(e) = self.store.bridge_intake(Mark::Teams, &[step]) {
            *held(&self.fault) = Some(e);
            self.failed.notify_one();
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        if code || matches!(self.store.chat_in_check(&context), Ok(true)) { self.came.notify_one(); }
        StatusCode::OK
    }

    /// The caller learns no reason.
    fn refuse(&self, why: Refusal) -> StatusCode {
        match why {
            Refusal::Token => self.count(0),
            Refusal::Tenant => self.count(1),
        }
        if why == Refusal::Tenant { StatusCode::OK } else { StatusCode::FORBIDDEN }
    }

    fn count(&self, which: usize) {
        self.refused[which].fetch_add(1, Relaxed);
        let mut said = held(&self.said);
        if said.is_none_or(|at| at.elapsed() >= SAID) {
            *said = Some(Instant::now());
            (self.report)(Event::Refused(self.refused()));
        }
    }

    fn within_rate(&self) -> bool {
        let mut b = held(&self.bucket);
        let now = Instant::now();
        *b = ((b.0 + now.duration_since(b.1).as_secs_f64() * RATE.0).min(RATE.1), now);
        let one = b.0 >= 1.0;
        if one { b.0 -= 1.0; }
        one
    }

    /// Asks Microsoft about everybody who sent a fitting code, until it says who they are or the invitation ends.
    async fn ask(&self, stop: &mut watch::Receiver<bool>) -> Result<(), store::Error> {
        let mut rests: HashMap<String, Instant> = HashMap::new();
        // when each question about a person stops counting
        let mut asked: HashMap<String, Vec<Instant>> = HashMap::new();
        let mut pause: Option<Instant> = None;
        loop {
            let begun = Instant::now();
            rests.retain(|_, until| *until > begun);
            asked.retain(|_, all| { all.retain(|until| *until > begun); !all.is_empty() });
            pause = pause.filter(|until| *until > begun);
            for u in self.store.unchecked(now())? {
                let chat = format!("{} {}", u.context.expose(), u.place.conversation.expose());
                if pause.is_some() || rests.contains_key(&chat) { continue; }
                let questions = asked.entry(u.context.expose().to_owned()).or_default();
                if questions.len() >= QUESTIONS { continue; }
                questions.push(Instant::now() + REFUSED);
                let Some(reply) = unless(stop, timeout(ASK_TIME, self.api.members(&u.place))).await else { return Ok(()) };
                let reply = reply.unwrap_or(Err(Fault::Net));
                let person = u.context.expose().rsplit_once('/').map_or("", |(_, id)| id);
                let who = match reply.map(|body| member(&body, person, &self.own)) {
                    // for a customer's chat the same as a list without them
                    Err(Fault::Status(400 | 403 | 404, _)) if u.known => Ok(Some(Member::Stranger)),
                    who => who,
                };
                let fault = match who {
                    Ok(Some(Member::Own { name, username })) => {
                        self.store.checked(&u, Some((name, username)), now())?;
                        continue;
                    }
                    Ok(Some(Member::Stranger)) => {
                        // else they moved to another chat meanwhile, which is asked about on its own
                        if self.store.checked(&u, None, now())? {
                            rests.insert(chat, Instant::now() + REFUSED);
                            self.count(2);
                        }
                        continue;
                    }
                    Ok(None) => Fault::Net,
                    Err(fault) => fault,
                };
                let told = if let Fault::Status(_, wait) = fault { wait } else { None };
                let mut rest = told.unwrap_or(AGAIN).clamp(AGAIN, 60 * AGAIN);
                if matches!(fault, Fault::Status(429, _)) {
                    let all = told.unwrap_or(AGAIN).clamp(Duration::from_secs(1), 60 * AGAIN);
                    pause = Some(Instant::now() + all);
                    // the others come first then
                    rest = all + AGAIN;
                }
                rests.insert(chat, Instant::now() + rest);
                self.store.no_answer(&u)?;
                (self.report)(Event::Unasked(fault));
            }
            // a code that came before its invitation wakes nobody when the list brings that
            let next = rests.values().chain(asked.values().flatten()).chain(&pause).min();
            let next = next.map_or(AGAIN, |until| until.saturating_duration_since(Instant::now()).min(AGAIN));
            let wait = async { tokio::select! { () = tokio::time::sleep(next) => {}, () = self.came.notified() => {} } };
            if unless(stop, wait).await.is_none() { return Ok(()); }
        }
    }
}

fn now() -> u64 {
    store::unix_now().max(0) as u64
}

/// The token of a call that looks like Microsoft's.
fn form(head: &Parts) -> Option<&str> {
    let one = |name| {
        let mut all = head.headers.get_all(name).iter();
        all.next().filter(|_| all.next().is_none())?.to_str().ok()
    };
    let json = one(header::CONTENT_TYPE)?.split(';').next()?.trim().eq_ignore_ascii_case("application/json");
    let (scheme, token) = one(header::AUTHORIZATION)?.split_once(' ')?;
    let fits = head.version == Version::HTTP_11 && head.method == Method::POST && head.uri == PATH && json
        && scheme.eq_ignore_ascii_case("bearer") && token.len() <= TOKEN_MAX;
    fits.then_some(token)
}
