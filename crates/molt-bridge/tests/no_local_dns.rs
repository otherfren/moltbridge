//! Its own process: it replaces libc's resolver, which std and tokio call.
#![cfg(unix)]

use std::ffi::{c_int, c_void};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use molt_bridge::email::{Mailer, Post, Sent, Why};
use molt_bridge::net::{Client, Dialer, Kind, Limits, Outcome, Request, Secure};
use molt_bridge::store::Private;

static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

#[no_mangle]
pub extern "C" fn getaddrinfo(_: *const c_void, _: *const c_void, _: *const c_void, _: *mut c_void) -> c_int {
    LOOKUPS.fetch_add(1, Ordering::SeqCst);
    -4 // EAI_FAIL
}

async fn failure(dialer: Dialer) -> Kind {
    let client = Client::new("https://telegram.invalid", dialer).expect("client");
    let ten = Duration::from_secs(10);
    match client.exchange(&Request::get("/"), Limits { connect: ten, total: ten, reply: 10 }).await {
        Outcome::NotSent(e) => e.kind,
        other => panic!("{other:?}"),
    }
}

async fn mail_failure(dialer: Dialer) -> Kind {
    let server = Secure::mail("mail.invalid:465", dialer).expect("server");
    let post = Post::new("noreply@example.org", "ada@example.net", b"x\r\n").expect("post");
    match Mailer::new(server, Private::new("a"), Private::new("b")).send(&post, std::future::pending()).await {
        Sent::NotSent(f) => match f.why {
            Why::Net(kind) => kind,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_tor_route_never_calls_the_resolver() {
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = proxy.local_addr().expect("addr");
    let asked = std::thread::spawn(move || {
        let (mut s, _) = proxy.accept().expect("accept");
        let mut buf = [0u8; 512];
        assert!(s.read(&mut buf).expect("greeting") > 0);
        s.write_all(&[5, 0]).expect("method");
        let n = s.read(&mut buf).expect("command");
        s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).expect("refusal");
        buf[..n].to_vec()
    });
    assert_eq!(failure(Dialer::tor(addr).expect("tor")).await, Kind::ProxyRefused);
    let asked = asked.join().expect("proxy");
    assert!(asked.windows(16).any(|w| w == b"telegram.invalid"), "{asked:?}");
    // the listener is gone: the proxy is down now
    assert_eq!(failure(Dialer::tor(addr).expect("tor")).await, Kind::ProxyDown);
    assert_eq!(mail_failure(Dialer::tor(addr).expect("tor")).await, Kind::ProxyDown);
    assert_eq!(LOOKUPS.load(Ordering::SeqCst), 0);

    // the counter does see a lookup
    assert_eq!(failure(Dialer::direct()).await, Kind::Connect);
    let http = LOOKUPS.load(Ordering::SeqCst);
    assert!(http > 0);
    assert_eq!(mail_failure(Dialer::direct()).await, Kind::Connect);
    assert!(LOOKUPS.load(Ordering::SeqCst) > http);
}
