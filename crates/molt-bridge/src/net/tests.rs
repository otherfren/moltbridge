use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use p256::ecdsa::signature::Signer;
use p256::pkcs8::EncodePrivateKey;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyIdMethod, PublicKeyData, SigningKey};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use super::http::{converse, Marked};
use super::tls::{mail_provider, provider, Tls};
use super::{Client, Dialer, Error, Kind, Limits, Outcome, Reply, Request, Secure};
use crate::store::{Private, TelegramId};
use crate::telegram::Api;
use crate::testing::telegram::{self, FakeTelegram, Person};

const TOKEN: &str = "123456:TOKEN-in-the-path";
const KEY: &str = "KEY-in-the-header";
const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";

fn limits() -> Limits {
    Limits { connect: Duration::from_secs(10), total: Duration::from_secs(20), reply: 1000 }
}

fn request() -> Request {
    Request::post(format!("/bot{TOKEN}/sendMessage"), "{\"a\":1}").bearer(KEY)
}

async fn listen() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    (l, addr)
}

/// Bound but not listening: refuses, and no other test gets the port meanwhile.
fn closed_port() -> (TcpSocket, SocketAddr) {
    let s = TcpSocket::new_v4().expect("socket");
    s.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind");
    let addr = s.local_addr().expect("addr");
    (s, addr)
}

/// Accepts one connection and hands it to `script`.
async fn serve<F, T>(script: impl FnOnce(TcpStream) -> F + Send + 'static) -> (SocketAddr, JoinHandle<T>)
where
    F: Future<Output = T> + Send,
    T: Send + 'static,
{
    let (l, addr) = listen().await;
    let accept = async move { tokio::time::timeout(Duration::from_secs(5), l.accept()).await.expect("nobody connected") };
    (addr, tokio::spawn(async move { script(accept.await.expect("accept").0).await }))
}

/// One whole request, head and body.
async fn read_request(s: &mut (impl AsyncRead + Unpin)) -> String {
    let mut all = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&all).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let head = head.to_ascii_lowercase();
            let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |v| v.parse().expect("length"));
            if body.len() >= len {
                return text;
            }
        }
        assert!(s.read_buf(&mut all).await.expect("read") > 0, "request cut: {text}");
    }
}

fn door(addr: SocketAddr) -> Client {
    Client::new(&format!("http://{addr}"), Dialer::loopback()).expect("client")
}

/// The outcome when the server reads the request, answers `reply` and closes.
async fn answered(reply: impl Into<Vec<u8>>) -> Outcome {
    answered_to(request(), reply).await
}

async fn answered_to(request: Request, reply: impl Into<Vec<u8>>) -> Outcome {
    let reply = reply.into();
    let (addr, server) = serve(|mut s| async move {
        read_request(&mut s).await;
        // the client may hang up on a reply it refuses
        let _ = s.write_all(&reply).await;
    })
    .await;
    let out = door(addr).exchange(&request, limits()).await;
    server.await.expect("server");
    out
}

#[track_caller]
fn not_sent(out: Outcome) -> Kind {
    match out {
        Outcome::NotSent(e) => e.kind,
        other => panic!("expected NotSent, got {other:?}"),
    }
}

#[track_caller]
fn maybe_sent(out: Outcome) -> Kind {
    match out {
        Outcome::MaybeSent(e) => e.kind,
        other => panic!("expected MaybeSent, got {other:?}"),
    }
}

#[track_caller]
fn replied(out: Outcome) -> Reply {
    match out {
        Outcome::Reply(r) => r,
        other => panic!("expected Reply, got {other:?}"),
    }
}

// --- outcome by stage, plain loopback ---

#[tokio::test]
async fn nobody_listening_is_not_sent() {
    let (_held, addr) = closed_port();
    // spawned: the future has to be `Send`
    let out = tokio::spawn(async move { door(addr).exchange(&request(), limits()).await }).await.expect("task");
    assert_eq!(not_sent(out), Kind::Connect);
}

#[tokio::test]
async fn closed_after_accept_is_not_sent_only_if_no_byte_arrived() {
    for _ in 0..50 {
        let (addr, server) = serve(|mut s| async move {
            s.shutdown().await.expect("shutdown");
            let mut seen = Vec::new();
            let _ = s.read_to_end(&mut seen).await;
            seen.len()
        })
        .await;
        let out = door(addr).exchange(&request(), limits()).await;
        let seen = server.await.expect("server");
        match out {
            Outcome::NotSent(e) => assert_eq!((e.kind, seen), (Kind::Lost, 0)),
            Outcome::MaybeSent(e) => assert_eq!(e.kind, Kind::Lost),
            Outcome::Reply(r) => panic!("{r:?}"),
        }
    }
}

#[tokio::test]
async fn closed_mid_request_is_maybe_sent() {
    let (addr, server) = serve(|mut s| async move { s.read_exact(&mut [0u8; 10]).await.expect("read") }).await;
    let big = Request::post("/", vec![b' '; 8 << 20]);
    let out = door(addr).exchange(&big, limits()).await;
    server.await.expect("server");
    assert_eq!(maybe_sent(out), Kind::Lost);
}

/// The peer stops reading halfway: only what it answered in full counts.
#[tokio::test]
async fn an_answer_to_half_a_request() {
    let cases = [
        ("HTTP/1.1 413 Too Large\r\nContent-Length: 2\r\n\r\n{}", true),
        ("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}", false),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n", false),
    ];
    for (answer, whole) in cases {
        let (addr, server) = serve(move |mut s| async move {
            s.read_exact(&mut [0u8; 10]).await.expect("read");
            s.write_all(answer.as_bytes()).await.expect("answer");
            // long enough for the client to read it before the reset
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let out = door(addr).exchange(&Request::post("/", vec![b' '; 8 << 20]), limits()).await;
        server.await.expect("server");
        if whole {
            assert_eq!(replied(out).status, 413);
        } else {
            assert_eq!(maybe_sent(out), Kind::Lost);
        }
    }
}

#[tokio::test]
async fn closed_after_the_request_is_maybe_sent() {
    assert_eq!(maybe_sent(answered("").await), Kind::Lost);
}

#[tokio::test]
async fn closed_mid_headers_is_maybe_sent() {
    assert_eq!(maybe_sent(answered("HTTP/1.1 200 OK\r\nContent-Le").await), Kind::Lost);
}

#[tokio::test]
async fn closed_mid_body_is_maybe_sent() {
    let out = answered("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{\"ok\"").await;
    assert_eq!(maybe_sent(out), Kind::Lost);
}

#[tokio::test]
async fn silence_and_a_slow_trickle_end_at_the_deadline() {
    for head in ["", "HTTP/1.1 200 OK\r\nX: ", "HTTP/1.1 200 OK\r\nContent-Length: 900\r\n\r\n"] {
        let (addr, server) = serve(move |mut s| async move {
            read_request(&mut s).await;
            s.write_all(head.as_bytes()).await.expect("head");
            while head.is_empty() || s.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let start = Instant::now();
        let total = Duration::from_millis(400);
        let out = door(addr).exchange(&request(), Limits { total, ..limits() }).await;
        assert_eq!(maybe_sent(out), Kind::Deadline);
        assert!(start.elapsed() >= total && start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        server.abort();
    }
}

#[tokio::test]
async fn an_oversized_reply_is_maybe_sent() {
    let long = "x".repeat(1001);
    let sized = answered(format!("HTTP/1.1 200 OK\r\nContent-Length: 1001\r\n\r\n{long}")).await;
    assert_eq!(maybe_sent(sized), Kind::TooLarge);
    let chunked = answered(format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3e9\r\n{long}\r\n0\r\n\r\n")).await;
    assert_eq!(maybe_sent(chunked), Kind::TooLarge);
    let head = answered(format!("HTTP/1.1 200 OK\r\nX: {}\r\nContent-Length: 0\r\n\r\n", "x".repeat(1 << 20))).await;
    assert_eq!(maybe_sent(head), Kind::Malformed);
}

#[tokio::test]
async fn a_file_is_cut_off_at_its_own_size_and_a_refusal_is_read_whole() {
    let reply = |status: &str, n: usize| format!("HTTP/1.1 {status}\r\nContent-Length: {n}\r\n\r\n{}", "x".repeat(n));
    let chunked = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{}\r\n0\r\n\r\n", "x".repeat(11));
    assert_eq!(maybe_sent(answered_to(request().whole(10), reply("200 OK", 11)).await), Kind::TooLarge);
    assert_eq!(maybe_sent(answered_to(request().whole(10), chunked).await), Kind::TooLarge);
    for (request, status, n) in [(request().whole(10), "200 OK", 10), (request().whole(10), "404 Not Found", 1000), (request().whole(2000), "200 OK", 2000)] {
        match answered_to(request, reply(status, n)).await {
            Outcome::Reply(reply) => assert_eq!(reply.body.len(), n),
            out => panic!("{out:?}"),
        }
    }
    // a refusal too long to read says nothing of the file's size
    assert_eq!(maybe_sent(answered_to(request().whole(2000), reply("404 Not Found", 1001)).await), Kind::Malformed);
    assert_eq!(maybe_sent(answered_to(request(), reply("404 Not Found", 1001)).await), Kind::TooLarge);
}

#[tokio::test]
async fn a_reply_of_exactly_the_cap_is_read() {
    let r = replied(answered(format!("HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{}", "x".repeat(1000))).await);
    assert_eq!((r.status, r.body.len()), (200, 1000));
}

#[tokio::test]
async fn a_chunked_reply_counts_only_with_its_last_chunk() {
    const HEAD: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let r = replied(answered(format!("{HEAD}3\r\n{{\"a\r\n4\r\n\":1}}\r\n0\r\n\r\n")).await);
    assert_eq!(r.body, b"{\"a\":1}");
    for cut in ["", "3\r\n{\"a\r\n", "3\r\n{\"a\r\n4\r\n\":", "3\r\n{\"a\r\n0\r\n"] {
        assert_eq!(maybe_sent(answered(format!("{HEAD}{cut}")).await), Kind::Lost, "{cut:?}");
    }
}

#[tokio::test]
async fn a_lying_content_length() {
    let long = answered("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}").await;
    assert_eq!(maybe_sent(long), Kind::Lost);
    let short = replied(answered("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}HTTP/1.1 500 X\r\n\r\n").await);
    assert_eq!((short.status, short.body.as_slice()), (200, b"{}".as_slice()));
    let two = answered("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 1\r\n\r\n{}").await;
    assert_eq!(maybe_sent(two), Kind::Malformed);
}

#[tokio::test]
async fn a_reply_whose_end_cannot_be_told_is_maybe_sent() {
    assert_eq!(maybe_sent(answered("HTTP/1.1 200 OK\r\n\r\n{}").await), Kind::Unframed);
    assert_eq!(maybe_sent(answered("HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n{}").await), Kind::Unframed);
    assert_eq!(maybe_sent(answered("not http at all\r\n\r\n").await), Kind::Malformed);
}

/// hyper frames by the last coding, so any other combination may run until close.
#[tokio::test]
async fn only_one_plain_chunked_field_tells_the_end() {
    for fields in [
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: gzip\r\n",
        "Transfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
        "Transfer-Encoding: chunked, gzip\r\n",
        "Transfer-Encoding: gzip, chunked\r\n",
    ] {
        for body in ["{\"ok\"", "2\r\n{}\r\n0\r\n\r\n"] {
            let out = answered(format!("HTTP/1.1 200 OK\r\n{fields}\r\n{body}")).await;
            assert_eq!(maybe_sent(out), Kind::Unframed, "{fields:?} {body:?}");
        }
    }
}

#[tokio::test]
async fn interim_replies_are_not_the_reply() {
    let r = replied(answered([b"HTTP/1.1 100 Continue\r\n\r\n".as_slice(), OK].concat()).await);
    assert_eq!(r.status, 200);
    let switched = answered("HTTP/1.1 101 Switching Protocols\r\nUpgrade: x\r\nConnection: upgrade\r\n\r\n").await;
    assert_eq!(maybe_sent(switched), Kind::Malformed);
}

#[tokio::test]
async fn status_and_retry_after_are_reported() {
    let cases = [
        ("429 Too Many Requests", "Retry-After: 37\r\n", 429, Some(37)),
        ("503 Service Unavailable", "Retry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\n", 503, None),
        ("500 Internal Server Error", "", 500, None),
    ];
    for (line, header, status, secs) in cases {
        let r = replied(answered(format!("HTTP/1.1 {line}\r\n{header}Content-Length: 2\r\n\r\n{{}}")).await);
        assert_eq!((r.status, r.retry_after), (status, secs.map(Duration::from_secs)));
    }
    let r = replied(answered("HTTP/1.1 204 No Content\r\n\r\n").await);
    assert_eq!((r.status, r.body.len()), (204, 0));
}

#[tokio::test]
async fn a_redirect_is_returned_not_followed() {
    let (trap, elsewhere) = listen().await;
    let head = format!("HTTP/1.1 302 Found\r\nLocation: http://{elsewhere}/\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(replied(answered(head).await).status, 302);
    untouched(trap).await;
}

#[tokio::test]
async fn the_request_on_the_wire() {
    let both = |r: Request| async move {
        let (addr, server) = serve(|mut s| async move {
            let seen = read_request(&mut s).await;
            s.write_all(OK).await.expect("write");
            seen
        })
        .await;
        replied(door(addr).exchange(&r, limits()).await);
        (server.await.expect("server"), addr)
    };
    let (seen, addr) = both(request()).await;
    let (head, body) = seen.split_once("\r\n\r\n").expect("head");
    let mut lines: Vec<&str> = head.lines().collect();
    assert_eq!(lines.remove(0), format!("POST /bot{TOKEN}/sendMessage HTTP/1.1"));
    lines.sort_unstable();
    let host = format!("host: {addr}");
    let auth = format!("authorization: Bearer {KEY}");
    assert_eq!(lines, [&auth, "connection: close", "content-length: 7", "content-type: application/json", &host]);
    assert_eq!(body, "{\"a\":1}");

    let (seen, addr) = both(Request::get("/v1/requests?state=open")).await;
    assert_eq!(seen, format!("GET /v1/requests?state=open HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\n\r\n"));
}

#[tokio::test]
async fn a_request_that_cannot_be_written_is_not_sent() {
    let (trap, addr) = listen().await;
    for bad in [
        Request::get("no-slash"),
        Request::get(""),
        Request::get("/a b"),
        Request::get("/a\r\nX: y"),
        Request::get("/a#b"),
        Request::get("/").bearer("a\r\nb"),
    ] {
        let path = bad.path.clone();
        assert_eq!(not_sent(door(addr).exchange(&bad, limits()).await), Kind::Request, "{path:?}");
    }
    untouched(trap).await;
}

/// Reads nothing until written to, then `reply`; writes give `write`.
struct Scripted {
    reads: Option<io::Result<Vec<u8>>>,
    write: Option<io::ErrorKind>,
    offered: Arc<AtomicBool>,
}

impl AsyncRead for Scripted {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.reads.take() {
            Some(Ok(bytes)) => buf.put_slice(&bytes),
            Some(Err(e)) => return Poll::Ready(Err(e)),
            None => return Poll::Pending,
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Scripted {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        self.offered.store(true, Ordering::SeqCst);
        match self.write {
            Some(kind) => Poll::Ready(Err(kind.into())),
            None => Poll::Pending,
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The error, whether the flag was raised, and whether the stream was offered a byte.
async fn scripted(reads: Option<io::Result<Vec<u8>>>, write: Option<io::ErrorKind>) -> (Option<Kind>, bool, bool) {
    let (touched, offered) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let stream = Marked { stream: Scripted { reads, write, offered: offered.clone() }, touched: touched.clone() };
    let talk = converse(stream, request().build("host").expect("request"), (1000, None));
    let kind = match tokio::time::timeout(Duration::from_millis(100), talk).await {
        Ok(r) => Some(r.expect_err("no reply was scripted")),
        Err(_) => None,
    };
    (kind, touched.load(Ordering::SeqCst), offered.load(Ordering::SeqCst))
}

#[tokio::test]
async fn the_flag_follows_the_stream_not_the_error() {
    let reset = || io::Error::from(io::ErrorKind::ConnectionReset);
    // gone before the request: nothing was offered
    assert_eq!(scripted(Some(Ok(Vec::new())), None).await, (Some(Kind::Lost), false, false));
    assert_eq!(scripted(Some(Err(reset())), None).await, (Some(Kind::Lost), false, false));
    // the first write fails or never returns: in doubt
    assert_eq!(scripted(None, Some(io::ErrorKind::BrokenPipe)).await, (Some(Kind::Lost), true, true));
    assert_eq!(scripted(None, None).await, (None, true, true));
}

// --- origins and routes ---

#[test]
fn only_https_or_loopback_http_origins_are_accepted() {
    let new = |o: &str| Client::new(o, Dialer::direct()).map(|c| format!("{c:?}"));
    for good in [
        "https://api.telegram.org",
        "https://api.telegram.org/",
        "https://API.telegram.org:8443",
        "https://1.2.3.4",
        "http://127.0.0.1:80",
        "http://127.8.8.8",
        "http://[::1]:7000",
    ] {
        assert!(new(good).is_ok(), "{good}");
    }
    assert_eq!(new("https://API.telegram.org:8443").as_deref(), Ok("Client(api.telegram.org:8443)"));
    for plain in [
        "http://localhost:80",
        "http://api.telegram.org",
        "http://10.0.0.1",
        "http://0.0.0.0",
        "http://127.1",
        "http://127.0.0.1.example.org",
        "http://[::ffff:127.0.0.1]",
    ] {
        assert_eq!(new(plain), Err(Kind::NotLoopback), "{plain}");
    }
    for bad in [
        "",
        "api.telegram.org",
        "ftp://127.0.0.1",
        "https://",
        "https://a@b",
        "https://127.0.0.1@evil.example",
        "https://a:99999",
        "https://a:",
        "https://a:0",
        "https://a/path",
        "https://a?q",
        "https://a#f",
        "https://a\\b",
        "https://-a-",
        "https://[::1",
    ] {
        assert_eq!(new(bad), Err(Kind::Origin), "{bad}");
    }
}

#[test]
fn each_route_refuses_what_it_must_not_reach() {
    let tor = || Dialer::tor(SocketAddr::from((Ipv4Addr::LOCALHOST, 9050))).expect("tor");
    for onion in ["https://abc.onion", "https://ABC.ONION", "https://abc.onion.", "https://onion"] {
        assert_eq!(Client::new(onion, Dialer::direct()).err(), Some(Kind::OnionWithoutTor), "{onion}");
    }
    assert!(Client::new("https://abc.onion", tor()).is_ok());
    // plain http never goes through Tor, and Tor never goes direct
    assert_eq!(Client::new("http://127.0.0.1:80", tor()).err(), Some(Kind::NotLoopback));
    for far in ["https://api.telegram.org", "https://localhost", "https://1.2.3.4"] {
        assert_eq!(Client::new(far, Dialer::loopback()).err(), Some(Kind::NotLoopback), "{far}");
    }
}

// --- Tor ---

#[derive(Debug, PartialEq, Eq)]
struct Asked {
    user: String,
    kind: u8,
    target: Vec<u8>,
    port: u16,
}

/// The server's side of SOCKS5 until it has answered `code`.
async fn greet(s: &mut TcpStream, code: u8) -> Asked {
    let n = s.read_u16().await.expect("greeting").to_be_bytes();
    assert_eq!(n[0], 5);
    s.read_exact(&mut vec![0u8; n[1].into()]).await.expect("methods");
    s.write_all(&[5, 2]).await.expect("method");
    assert_eq!(s.read_u8().await.expect("auth"), 1);
    let user = short(s).await;
    short(s).await;
    s.write_all(&[1, 0]).await.expect("auth reply");
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await.expect("command");
    assert_eq!(head[..3], [5, 1, 0]);
    let target = match head[3] {
        3 => short(s).await,
        1 => fixed(s, 4).await,
        _ => fixed(s, 16).await,
    };
    let port = s.read_u16().await.expect("port");
    s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await.expect("answer");
    Asked { user: String::from_utf8(user).expect("user"), kind: head[3], target, port }
}

/// A SOCKS5 server for one connection: records, answers `code`, then relays to `to`.
async fn socks(code: u8, to: SocketAddr) -> (SocketAddr, JoinHandle<Asked>) {
    serve(move |mut s| async move {
        let asked = greet(&mut s, code).await;
        if code == 0 {
            let mut up = TcpStream::connect(to).await.expect("upstream");
            let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
        }
        asked
    })
    .await
}

async fn fixed(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    s.read_exact(&mut v).await.expect("field");
    v
}

async fn short(s: &mut TcpStream) -> Vec<u8> {
    let n = s.read_u8().await.expect("length");
    fixed(s, n.into()).await
}

/// Nobody connected, now or shortly after.
async fn untouched(trap: TcpListener) {
    let got = tokio::time::timeout(Duration::from_millis(100), trap.accept()).await;
    assert!(got.is_err(), "unexpected connection");
}

/// `.invalid` never resolves, so the reply proves the name went through the proxy.
#[tokio::test]
async fn tor_gets_the_host_name_and_carries_the_exchange() {
    let (cert, tls) = Authority::new().issue(&["telegram.invalid"], 2100);
    let mut users = Vec::new();
    for _ in 0..2 {
        let (server, served) = tls_server(cert.clone(), Some(OK)).await;
        let (proxy, asked) = socks(0, server).await;
        let client = Client::with_tls("https://telegram.invalid", Dialer::tor(proxy).expect("tor"), tls.clone());
        let r = replied(client.expect("client").exchange(&request(), limits()).await);
        assert_eq!(r.body, b"{}");
        assert!(served.await.expect("server").expect("handshake").contains("host: telegram.invalid\r\n"));
        let asked = asked.await.expect("socks");
        assert_eq!((asked.kind, asked.target.as_slice(), asked.port), (3, b"telegram.invalid".as_slice(), 443));
        users.push(asked.user);
    }
    assert_ne!(users[0], users[1], "two bridges must offer different credentials");
    assert!(users.iter().all(|u| !u.is_empty()));
}

/// The API's host never resolves here: whatever arrives at the fake came through the proxy.
#[tokio::test]
async fn every_telegram_method_goes_over_tor() {
    let fake = FakeTelegram::start().await;
    let to = fake.origin().strip_prefix("http://").expect("http").to_owned();
    let (cert, tls) = Authority::new().issue(&["telegram.invalid"], 2100);
    let (listener, proxy) = listen().await;
    let targets = Arc::new(Mutex::new(Vec::new()));
    let seen = targets.clone();
    let server = tokio::spawn(async move {
        loop {
            let mut s = listener.accept().await.expect("accept").0;
            let asked = greet(&mut s, 0).await;
            seen.lock().expect("targets").push((asked.target, asked.port));
            let mut s = TlsAcceptor::from(cert.clone()).accept(s).await.expect("handshake");
            let mut up = TcpStream::connect(&to).await.expect("fake");
            tokio::spawn(async move { tokio::io::copy_bidirectional(&mut s, &mut up).await });
        }
    });
    let client = Client::with_tls("https://telegram.invalid", Dialer::tor(proxy).expect("tor"), tls).expect("client");
    let api = Api::new(client, Private::new(telegram::TOKEN)).expect("api");
    assert_eq!(api.get_me().await.expect("getMe").id.0, telegram::BOT_ID);
    fake.message(&Person::new(5, "A"), "hello");
    api.get_updates(None, 10, Duration::ZERO).await.expect("getUpdates");
    api.send_message(TelegramId(5), "back").await.expect("sendMessage");
    assert_eq!((fake.polls().len(), fake.sent().len()), (1, 1));
    let targets = targets.lock().expect("targets");
    assert!(!targets.is_empty() && targets.iter().all(|t| *t == (b"telegram.invalid".to_vec(), 443)));
    server.abort();
}

/// The target listens on this machine and its name resolves here: a fallback would reach it.
#[tokio::test]
async fn a_failing_tor_route_never_falls_back() {
    let (trap, target) = listen().await;
    let (_held, closed) = closed_port();
    let (refusing, _) = socks(5, target).await;
    let (hanging_up, _) = serve(|s| async move { drop(s) }).await;
    let (silent, _) = serve(|s| async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(s);
    })
    .await;
    let cases = [
        (closed, "localhost", 10_000, Kind::ProxyDown),
        (closed, "127.0.0.1", 10_000, Kind::ProxyDown),
        (refusing, "localhost", 10_000, Kind::ProxyRefused),
        (hanging_up, "localhost", 10_000, Kind::ProxyDown),
        (silent, "localhost", 300, Kind::ConnectDeadline),
    ];
    for (proxy, host, ms, kind) in cases {
        let origin = format!("https://{host}:{}", target.port());
        let client = Client::new(&origin, Dialer::tor(proxy).expect("tor")).expect("client");
        let connect = Duration::from_millis(ms);
        assert_eq!(not_sent(client.exchange(&request(), Limits { connect, ..limits() }).await), kind);
    }
    untouched(trap).await;
}

// --- TLS ---

/// rcgen has no crypto of its own here, so no ring enters the test graph.
struct TestKey {
    secret: p256::ecdsa::SigningKey,
    public: Vec<u8>,
}

impl TestKey {
    fn new() -> TestKey {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).expect("random");
        let secret = p256::ecdsa::SigningKey::from_slice(&seed).expect("key");
        let public = secret.verifying_key().to_encoded_point(false).as_bytes().to_vec();
        TestKey { secret, public }
    }
}

impl PublicKeyData for TestKey {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl SigningKey for TestKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: p256::ecdsa::DerSignature = self.secret.sign(msg);
        Ok(sig.as_bytes().to_vec())
    }
}

fn params(names: &[&str]) -> CertificateParams {
    let mut p = CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).expect("names");
    p.key_identifier_method = KeyIdMethod::PreSpecified(vec![1; 20]);
    p.serial_number = Some(7u64.into());
    p
}

pub(crate) struct Authority {
    root: CertificateDer<'static>,
    issuer: Issuer<'static, TestKey>,
}

impl Authority {
    pub(crate) fn new() -> Authority {
        let (mut p, key) = (params(&[]), TestKey::new());
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = p.self_signed(&key).expect("root").der().clone();
        Authority { root, issuer: Issuer::new(p, key) }
    }

    /// A server certificate valid until `year`, and a client side that trusts this root.
    fn issue(&self, names: &[&str], year: i32) -> (Arc<ServerConfig>, Tls) {
        (self.server(names, year), Tls::trusting(self.roots()).expect("tls"))
    }

    pub(crate) fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(self.root.clone()).expect("root");
        roots
    }

    pub(crate) fn server(&self, names: &[&str], year: i32) -> Arc<ServerConfig> {
        self.server_with(provider(), names, year)
    }

    fn server_with(&self, provider: Arc<CryptoProvider>, names: &[&str], year: i32) -> Arc<ServerConfig> {
        self.server_as(provider, &rustls::version::TLS13, names, year)
    }

    fn server_as(
        &self, provider: Arc<CryptoProvider>, version: &'static rustls::SupportedProtocolVersion, names: &[&str], year: i32,
    ) -> Arc<ServerConfig> {
        let (mut p, key) = (params(names), TestKey::new());
        p.not_after = rcgen::date_time_ymd(year, 1, 1);
        let cert = p.signed_by(&key, &self.issuer).expect("cert").der().clone();
        let pkcs8 = key.secret.to_pkcs8_der().expect("pkcs8");
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .expect("version")
            .with_no_client_auth()
            .with_single_cert(vec![cert], PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec()).into())
            .expect("server config");
        Arc::new(config)
    }
}

/// Returns the request it read, or the handshake error. Without a reply it closes after reading.
async fn tls_server(config: Arc<ServerConfig>, reply: Option<&'static [u8]>) -> (SocketAddr, JoinHandle<io::Result<String>>) {
    serve(move |s| async move {
        let mut s = TlsAcceptor::from(config).accept(s).await?;
        let mut first = [0u8; 1];
        s.read_exact(&mut first).await?;
        let seen = format!("{}{}", char::from(first[0]), read_request(&mut s).await);
        if let Some(reply) = reply {
            s.write_all(reply).await?;
            s.shutdown().await?;
        }
        Ok(seen)
    })
    .await
}

#[tokio::test]
async fn a_trusted_certificate_is_accepted_without_a_process_provider() {
    let (cert, tls) = Authority::new().issue(&["localhost", "127.0.0.1"], 2100);
    for host in ["localhost", "127.0.0.1"] {
        let (addr, served) = tls_server(cert.clone(), Some(OK)).await;
        let client = Client::with_tls(&format!("https://{host}:{}", addr.port()), Dialer::direct(), tls.clone());
        assert_eq!(replied(client.expect("client").exchange(&request(), limits()).await).status, 200);
        assert!(served.await.expect("server").expect("handshake").contains(TOKEN));
    }
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}

#[test]
fn only_x25519_is_offered() {
    let groups: Vec<_> = provider().kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(groups, [rustls::NamedGroup::X25519]);
}

#[tokio::test]
async fn a_certificate_that_does_not_fit_is_refused_before_the_request() {
    let ours = Authority::new();
    let (good, trusting) = ours.issue(&["127.0.0.1"], 2100);
    let (other_name, _) = ours.issue(&["example.org"], 2100);
    let (expired, _) = ours.issue(&["127.0.0.1"], 2020);
    let public = Tls::public(&super::dial::Host::Name("example.org".into())).expect("tls");
    for (what, cert, tls) in [("unknown root", good, public), ("name", other_name, trusting.clone()), ("expired", expired, trusting)] {
        let (addr, served) = tls_server(cert, Some(OK)).await;
        let client = Client::with_tls(&format!("https://{addr}"), Dialer::direct(), tls).expect("client");
        assert_eq!(not_sent(client.exchange(&request(), limits()).await), Kind::Certificate, "{what}");
        assert!(served.await.expect("server").is_err(), "{what}: the server read a request");
    }
}

#[tokio::test]
async fn a_failed_handshake_is_not_sent() {
    let hang_up = serve(|mut s| async move {
        s.read_exact(&mut [0u8; 20]).await.expect("hello");
    })
    .await
    .0;
    let not_tls = serve(|mut s| async move {
        s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.expect("write");
        let _ = s.read_to_end(&mut Vec::new()).await;
    })
    .await
    .0;
    for addr in [hang_up, not_tls] {
        let client = Client::new(&format!("https://{addr}"), Dialer::direct()).expect("client");
        assert_eq!(not_sent(client.exchange(&request(), limits()).await), Kind::Handshake);
    }
}

#[tokio::test]
async fn a_silent_handshake_ends_at_either_deadline() {
    let ms = Duration::from_millis;
    for (connect, total, kind) in [(ms(200), ms(9000), Kind::ConnectDeadline), (ms(9000), ms(200), Kind::Deadline)] {
        let (_l, addr) = listen().await; // the kernel accepts, nobody answers
        let client = Client::new(&format!("https://{addr}"), Dialer::direct()).expect("client");
        let start = Instant::now();
        assert_eq!(not_sent(client.exchange(&request(), Limits { connect, total, reply: 1000 }).await), kind);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

#[tokio::test]
async fn closed_after_a_request_over_tls_is_maybe_sent() {
    let (cert, tls) = Authority::new().issue(&["127.0.0.1"], 2100);
    for reply in [None, Some(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}".as_slice())] {
        let (addr, served) = tls_server(cert.clone(), reply).await;
        let client = Client::with_tls(&format!("https://{addr}"), Dialer::direct(), tls.clone()).expect("client");
        assert_eq!(maybe_sent(client.exchange(&request(), limits()).await), Kind::Lost);
        served.await.expect("server").expect("request read");
    }
}

// --- mail ---

#[test]
fn the_mail_profile_offers_x25519_then_p256() {
    let groups: Vec<_> = mail_provider().kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(groups, [rustls::NamedGroup::X25519, rustls::NamedGroup::secp256r1]);
}

#[tokio::test]
async fn mail_reaches_a_server_with_either_group_and_http_does_not() {
    let ours = Authority::new();
    for group in [rustls::NamedGroup::X25519, rustls::NamedGroup::secp256r1] {
        let mut only = CryptoProvider::clone(&mail_provider());
        only.kx_groups.retain(|g| g.name() == group);
        let cert = ours.server_with(Arc::new(only), &["127.0.0.1"], 2100);

        let (addr, served) = tls_server(cert.clone(), None).await;
        let mail = Secure::trusting(&addr.to_string(), Dialer::direct(), ours.roots()).expect("mail");
        let mut s = mail.connect(limits().connect).await.expect("handshake");
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").await.expect("write");
        s.flush().await.expect("flush");
        served.await.expect("server").expect("read");

        let (addr, _served) = tls_server(cert, Some(OK)).await;
        let tls = Tls::trusting(ours.roots()).expect("tls");
        let out = Client::with_tls(&format!("https://{addr}"), Dialer::direct(), tls).expect("client").exchange(&request(), limits()).await;
        if group == rustls::NamedGroup::X25519 {
            assert_eq!(replied(out).status, 200);
        } else {
            assert_eq!(not_sent(out), Kind::Handshake);
        }
    }
}

#[test]
fn a_mail_server_is_a_host_and_a_port() {
    let at = |at: &str| Secure::mail(at, Dialer::direct()).map(|s| format!("{s:?}"));
    for (given, read) in [
        ("mail.example.org:465", "mail.example.org:465"),
        ("Mail.Example.ORG:993", "mail.example.org:993"),
        ("192.0.2.1:465", "192.0.2.1:465"),
        ("[2001:db8::1]:465", "2001:db8::1:465"),
    ] {
        assert_eq!(at(given), Ok(format!("Secure({read})")));
    }
    for bad in ["", "mail.example.org", ":465", "mail.example.org:", "mail.example.org:0", "mail.example.org:65536", "mail.example.org:+465",
        "smtp://mail.example.org:465", "user@mail.example.org:465", "mail.example.org:465/", "mail example.org:465", "mail.example.org :465",
        "2001:db8::1:465", "[mail.example.org]:465", "[192.0.2.1]:465", "a\\b.example.org:465", "mail.example.org\r\n:465"] {
        assert_eq!(at(bad), Err(Kind::Origin), "{bad:?}");
    }
    for onion in ["example.onion:465", "example.ONION:465", "example.onion.:465"] {
        assert_eq!(at(onion), Err(Kind::OnionWithoutTor), "{onion}");
    }
}

#[tokio::test]
async fn mail_goes_through_tor_by_name_or_not_at_all() {
    let ours = Authority::new();
    let (addr, served) = tls_server(ours.server(&["mail.invalid"], 2100), None).await;
    let (proxy, asked) = socks(0, addr).await;
    let mail = Secure::trusting("mail.invalid:465", Dialer::tor(proxy).expect("tor"), ours.roots()).expect("mail");
    let mut s = mail.connect(limits().connect).await.expect("handshake");
    s.write_all(b"GET / HTTP/1.1\r\n\r\n").await.expect("write");
    s.flush().await.expect("flush");
    served.await.expect("server").expect("read");
    drop(s);
    let asked = asked.await.expect("proxy");
    assert_eq!((asked.kind, asked.target.as_slice(), asked.port), (3, b"mail.invalid".as_slice(), 465));

    let (trap, direct) = listen().await;
    let (_held, down) = closed_port();
    let (refusing, _asked) = socks(5, direct).await;
    for (proxy, kind) in [(down, Kind::ProxyDown), (refusing, Kind::ProxyRefused)] {
        let mail = Secure::trusting(&direct.to_string(), Dialer::tor(proxy).expect("tor"), ours.roots()).expect("mail");
        assert_eq!(mail.connect(limits().connect).await.err(), Some(kind));
    }
    untouched(trap).await;
}

// --- secrets ---

#[tokio::test]
async fn token_key_and_customer_text_are_in_no_printed_form() {
    let mut printed = vec![format!("{:?}", request())];
    let mut add = |out: Outcome| {
        printed.push(format!("{out:?}"));
        if let Outcome::NotSent(e) | Outcome::MaybeSent(e) = out {
            printed.push(e.to_string());
            assert!(e.to_string().starts_with("127.0.0.1: "), "{e}");
        }
    };
    let echo = format!("/bot{TOKEN}/ {KEY} {{\"a\":1}}");
    add(answered("").await);
    add(answered(echo.clone()).await);
    add(answered(format!("HTTP/1.1 302 {echo}\r\nLocation: {echo}\r\nContent-Length: x\r\n\r\n")).await);
    add(answered(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{echo}", echo.len())).await);
    let (_held, closed) = closed_port();
    add(door(closed).exchange(&request(), limits()).await);
    add(door(closed).exchange(&Request::get(format!("bot{TOKEN}")).bearer(KEY), limits()).await);
    let with_token = Client::new(&format!("https://api.telegram.org/bot{TOKEN}"), Dialer::direct()).expect_err("path");
    printed.push(format!("{with_token} {with_token:?}"));
    assert_eq!(printed.len(), 13);
    for text in printed {
        for secret in [TOKEN, KEY, "TOKEN", "\"a\"", "sendMessage"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    // the built request still prints its path: only its headers are safe to format
    let built = request().build("h").expect("request");
    let headers = format!("{:?}", built.headers());
    assert!(headers.contains("authorization") && !headers.contains(KEY), "{headers}");
    let e = Error { host: "h".into(), kind: Kind::Lost };
    assert_eq!(e.to_string(), "h: connection lost before the whole reply");
}

#[tokio::test]
async fn only_three_hosts_of_microsoft_get_tls_1_2_and_p_256() {
    use rustls::{NamedGroup::{secp256r1, X25519}, ProtocolVersion::{TLSv1_2, TLSv1_3}};
    let ours = Authority::new();
    let old = ours.server_as(super::tls::microsoft_provider(), &rustls::version::TLS12, &["127.0.0.1"], 2100);
    let mut reached = Vec::new();
    for host in [
        "smba.trafficmanager.net", "login.botframework.com", "login.microsoftonline.com",
        "api.telegram.org", "evil.smba.trafficmanager.net", "smba.trafficmanager.net.evil.example", "trafficmanager.net",
    ] {
        let (provider, versions) = super::tls::profile(&super::dial::Host::Name(host.into()));
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        let versions: Vec<_> = versions.iter().map(|v| v.version).collect();
        let (addr, _served) = tls_server(old.clone(), Some(OK)).await;
        let client = Client::with_tls(&format!("https://{addr}"), Dialer::direct(), Tls::of_trusting(host, ours.roots()).expect("tls"));
        let out = client.expect("client").exchange(&request(), limits()).await;
        if groups == [secp256r1, X25519] && versions == [TLSv1_3, TLSv1_2] {
            assert_eq!(replied(out).status, 200, "{host}");
            reached.push(host);
        } else {
            assert!(groups == [X25519] && versions == [TLSv1_3], "{host}");
            assert_eq!(not_sent(out), Kind::Handshake, "{host}");
        }
    }
    assert_eq!(reached, ["smba.trafficmanager.net", "login.botframework.com", "login.microsoftonline.com"]);
    let suites = super::tls::microsoft_provider().cipher_suites.clone();
    let old: Vec<_> = suites.iter().filter(|s| s.version().version == TLSv1_2).map(|s| format!("{:?}", s.suite())).collect();
    assert!(old.len() == 6 && old.iter().all(|s| {
        s.starts_with("TLS_ECDHE_") && ["AES_128_GCM", "AES_256_GCM", "CHACHA20_POLY1305"].iter().any(|a| s.contains(a))
    }), "{old:?}");
}
