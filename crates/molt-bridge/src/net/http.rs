use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{fmt, io};

use http::{header, HeaderValue, Method, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use super::dial::{Dialer, Host};
use super::tls::{server_name, Tls, TlsStream};
use super::{Error, Kind};
use crate::store::unix_now;

/// A connection to one origin per exchange; nothing is reused or repeated.
pub struct Client {
    host: Host,
    port: u16,
    /// The `Host` header.
    authority: String,
    dialer: Dialer,
    tls: Option<Tls>,
    replied: Mutex<Option<(Instant, i64)>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Dial and TLS handshake.
    pub connect: Duration,
    /// The whole exchange, connecting included.
    pub total: Duration,
    /// Bytes of reply body.
    pub reply: usize,
}

/// Path and key are secret; neither is ever printed.
pub struct Request {
    pub(super) path: String,
    bearer: Option<String>,
    /// Content type and bytes.
    body: Option<(String, Bytes)>,
    /// The most bytes of a reply with status 200, where that is not `Limits::reply`.
    whole: Option<usize>,
}

#[must_use]
#[derive(Debug)]
pub enum Outcome {
    /// Certainly: no byte of the request was handed to the connection.
    NotSent(Error),
    /// The peer may have acted on it.
    MaybeSent(Error),
    /// Read to its end, whatever the status.
    Reply(Reply),
}

pub struct Reply {
    pub status: u16,
    /// Only the form in seconds.
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn get(path: impl Into<String>) -> Request {
        Request { path: path.into(), bearer: None, body: None, whole: None }
    }

    pub fn post(path: impl Into<String>, json: impl Into<Vec<u8>>) -> Request {
        Request::post_as(path, "application/json", json.into())
    }

    /// A body that is not JSON; its type must fit into a header.
    pub fn post_as(path: impl Into<String>, content_type: &str, body: Vec<u8>) -> Request {
        Request { path: path.into(), bearer: None, body: Some((content_type.into(), body.into())), whole: None }
    }

    pub fn bearer(mut self, key: impl Into<String>) -> Request {
        self.bearer = Some(key.into());
        self
    }

    /// A reply with status 200 is read up to `max` bytes; every other up to `Limits::reply`.
    pub fn whole(mut self, max: usize) -> Request {
        self.whole = Some(max);
        self
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.body.is_some() { "Request(POST)" } else { "Request(GET)" })
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reply({}, {} bytes)", self.status, self.body.len())
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Client({})", self.authority)
    }
}

/// Raises its flag before the first byte is offered to the stream.
pub(super) struct Marked<S> {
    pub(super) stream: S,
    pub(super) touched: Arc<AtomicBool>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Marked<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Marked<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if !buf.is_empty() {
            self.touched.store(true, Ordering::SeqCst);
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Reply head, and the most hyper buffers at once.
const HEAD_MAX: usize = 64 * 1024;

impl Client {
    /// `origin` is `https://host[:port]`, or `http://` with a loopback IP address.
    pub fn new(origin: &str, dialer: Dialer) -> Result<Client, Kind> {
        let (_, host, _) = parse_origin(origin).ok_or(Kind::Origin)?;
        Client::with_tls(origin, dialer, Tls::public(&host)?)
    }

    /// A separate connection for an untrusted download. Only the test build can reuse a local simulator.
    pub(crate) fn for_download(&self, origin: &str) -> Result<Client, Kind> {
        #[cfg(feature = "testing")]
        if self.tls.is_none() {
            return Client::new(&format!("http://{}", self.authority), Dialer::loopback());
        }
        Client::new(origin, self.dialer.public_only()?)
    }

    pub(super) fn with_tls(origin: &str, dialer: Dialer, tls: Tls) -> Result<Client, Kind> {
        let (secure, host, port) = parse_origin(origin).ok_or(Kind::Origin)?;
        dialer.check(&host)?;
        let loopback = matches!(host, Host::Ip(ip) if ip.is_loopback());
        if !secure && (dialer.is_tor() || !loopback) {
            return Err(Kind::NotLoopback);
        }
        if secure {
            server_name(&host)?;
        }
        let name = match &host {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            other => other.to_string(),
        };
        let authority = if port == default_port(secure) { name } else { format!("{name}:{port}") };
        Ok(Client { host, port, authority, dialer, tls: secure.then_some(tls), replied: Mutex::default() })
    }

    /// When the last whole reply came, whatever it said; also in Unix seconds.
    pub fn last_reply(&self) -> Option<(Instant, i64)> {
        *self.replied.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Dropping the future drops the connection with it.
    pub async fn exchange(&self, request: &Request, limits: Limits) -> Outcome {
        let touched = Arc::new(AtomicBool::new(false));
        // everything runs inside this future: once it is gone, nothing can still write
        let run = tokio::time::timeout(limits.total, self.run(request, limits, touched.clone())).await;
        let kind = match run {
            Ok(Ok(reply)) => {
                *self.replied.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), unix_now()));
                return Outcome::Reply(reply);
            }
            Ok(Err(kind)) => kind,
            Err(_) => Kind::Deadline,
        };
        let error = Error { host: self.host.to_string(), kind };
        if touched.load(Ordering::SeqCst) {
            Outcome::MaybeSent(error)
        } else {
            Outcome::NotSent(error)
        }
    }

    async fn run(&self, request: &Request, limits: Limits, touched: Arc<AtomicBool>) -> Result<Reply, Kind> {
        let max = (limits.reply, request.whole);
        let request = request.build(&self.authority)?;
        let connect = async {
            let tcp = self.dialer.dial(&self.host, self.port).await?;
            Ok(match &self.tls {
                Some(tls) => Stream::Tls(Box::new(tls.connect(&self.host, tcp).await?)),
                None => Stream::Plain(tcp),
            })
        };
        let stream = tokio::time::timeout(limits.connect, connect).await.map_err(|_| Kind::ConnectDeadline)??;
        match stream {
            Stream::Plain(stream) => converse(Marked { stream, touched }, request, max).await,
            Stream::Tls(stream) => converse(Marked { stream, touched }, request, max).await,
        }
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

fn default_port(secure: bool) -> u16 {
    if secure { 443 } else { 80 }
}

fn parse_origin(origin: &str) -> Option<(bool, Host, u16)> {
    // `Uri` drops a fragment without a word
    if origin.contains('#') {
        return None;
    }
    let uri: Uri = origin.parse().ok()?;
    let secure = match uri.scheme_str()? {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    if uri.path_and_query().is_some_and(|p| p.as_str() != "/") {
        return None;
    }
    let authority = uri.authority()?;
    let name = authority.host();
    // anything but `:port` around the host, user info included, is refused
    let port = match authority.as_str().strip_prefix(name)? {
        "" => default_port(secure),
        rest => rest.strip_prefix(':')?.parse().ok().filter(|p| *p != 0)?,
    };
    let host = match name.strip_prefix('[') {
        Some(v6) => Host::Ip(IpAddr::V6(v6.strip_suffix(']')?.parse().ok()?)),
        None if name.is_empty() => return None,
        None => name.parse().map_or_else(|_| Host::Name(name.to_ascii_lowercase()), |v4| Host::Ip(IpAddr::V4(v4))),
    };
    Some((secure, host, port))
}

impl Request {
    pub(super) fn build(&self, authority: &str) -> Result<http::Request<Full<Bytes>>, Kind> {
        if !self.path.starts_with('/') || self.path.contains('#') {
            return Err(Kind::Request);
        }
        let mut b = http::Request::builder()
            .method(if self.body.is_some() { Method::POST } else { Method::GET })
            .uri(self.path.as_str())
            .header(header::HOST, authority)
            .header(header::CONNECTION, "close");
        if let Some(key) = &self.bearer {
            let mut value = HeaderValue::try_from(format!("Bearer {key}")).map_err(|_| Kind::Request)?;
            value.set_sensitive(true);
            b = b.header(header::AUTHORIZATION, value);
        }
        if let Some((content_type, _)) = &self.body {
            b = b.header(header::CONTENT_TYPE, HeaderValue::try_from(content_type.as_str()).map_err(|_| Kind::Request)?);
        }
        b.body(Full::from(self.body.as_ref().map(|(_, bytes)| bytes.clone()).unwrap_or_default())).map_err(|_| Kind::Request)
    }
}

pub(super) async fn converse<S>(
    stream: Marked<S>, request: http::Request<Full<Bytes>>, max: (usize, Option<usize>),
) -> Result<Reply, Kind>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sender, connection) =
        http1::Builder::new().max_buf_size(HEAD_MAX).handshake(TokioIo::new(stream)).await.map_err(kind_of)?;
    let mut connection = Box::pin(connection);
    let mut reply = std::pin::pin!(async {
        read_reply(sender.send_request(request).await.map_err(kind_of)?, max).await
    });
    tokio::select! {
        biased;
        done = &mut reply => return done,
        // its error also reaches the reply, which may already be complete
        _ = &mut connection => drop(connection),
    }
    reply.await
}

/// `max`: the most bytes of a body, and of the body of a 200 where that differs.
async fn read_reply(reply: http::Response<Incoming>, max: (usize, Option<usize>)) -> Result<Reply, Kind> {
    let (head, mut incoming) = reply.into_parts();
    let file = max.1.filter(|_| head.status == http::StatusCode::OK);
    // a refusal too long to read is no word about the file's size
    let over = if max.1.is_some() && file.is_none() { Kind::Malformed } else { Kind::TooLarge };
    let max = file.unwrap_or(max.0);
    if head.status.is_informational() {
        return Err(Kind::Malformed);
    }
    let length = incoming.size_hint().exact();
    let mut codings = head.headers.get_all(header::TRANSFER_ENCODING).iter();
    let chunked = codings.next().is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"chunked")) && codings.next().is_none();
    // read until close: a cut reply would look whole
    if length.is_none() && !chunked {
        return Err(Kind::Unframed);
    }
    if length.is_some_and(|n| n > max as u64) {
        return Err(over);
    }
    let mut body = Vec::new();
    while let Some(frame) = incoming.frame().await {
        if let Ok(data) = frame.map_err(|_| Kind::Lost)?.into_data() {
            if data.len() > max - body.len() {
                return Err(over);
            }
            body.extend_from_slice(&data);
        }
    }
    let retry_after = head.headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse().ok());
    Ok(Reply { status: head.status.as_u16(), retry_after: retry_after.map(Duration::from_secs), body })
}

/// For the text only: whether anything was sent is read from the flag.
fn kind_of(e: hyper::Error) -> Kind {
    if e.is_parse() {
        Kind::Malformed
    } else {
        Kind::Lost
    }
}
