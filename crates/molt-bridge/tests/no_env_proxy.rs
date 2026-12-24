//! Its own process: the variables would leak into other tests.

use std::net::TcpListener;
use std::time::Duration;

use molt_bridge::net::{Client, Dialer, Limits, Outcome, Request};

/// Proxy-aware clients often skip the proxy for loopback, so the origin is a
/// documentation address (RFC 5737). Nothing has to answer there.
#[tokio::test]
async fn proxy_variables_are_ignored() {
    let trap = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy = format!("http://{}", trap.local_addr().expect("addr"));
    for name in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        std::env::set_var(name, &proxy);
    }
    for name in ["no_proxy", "NO_PROXY"] {
        std::env::remove_var(name);
    }
    let client = Client::new("https://192.0.2.1", Dialer::direct()).expect("client");
    let limits = Limits { connect: Duration::from_millis(500), total: Duration::from_secs(5), reply: 10 };
    let out = client.exchange(&Request::get("/"), limits).await;
    assert!(matches!(out, Outcome::NotSent(_)), "{out:?}");
    trap.set_nonblocking(true).expect("nonblocking");
    assert!(trap.accept().is_err(), "a proxy variable was followed");
}
