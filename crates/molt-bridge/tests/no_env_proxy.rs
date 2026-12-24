//! Its own process: the variables would leak into other tests.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use molt_bridge::net::{Client, Dialer, Limits, Outcome, Request};

#[tokio::test]
async fn proxy_variables_are_ignored() {
    let trap = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy = format!("http://{}", trap.local_addr().expect("addr"));
    for name in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        std::env::set_var(name, &proxy);
    }
    let server = TcpListener::bind("127.0.0.1:0").expect("bind");
    let origin = format!("http://{}", server.local_addr().expect("addr"));
    let served = std::thread::spawn(move || {
        let (mut s, _) = server.accept().expect("accept");
        let mut buf = [0u8; 1024];
        assert!(s.read(&mut buf).expect("read") > 0);
        s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").expect("write");
    });
    let client = Client::new(&origin, Dialer::loopback()).expect("client");
    let five = Duration::from_secs(5);
    let out = client.exchange(&Request::get("/"), Limits { connect: five, total: five, reply: 10 }).await;
    assert!(matches!(out, Outcome::Reply(ref r) if r.status == 204), "{out:?}");
    served.join().expect("server");
    trap.set_nonblocking(true).expect("nonblocking");
    assert!(trap.accept().is_err(), "a proxy variable was followed");
}
