use std::fmt;
use std::net::{IpAddr, SocketAddr};

use tokio::net::TcpStream;
use tokio_socks::tcp::Socks5Stream;

use super::Kind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Host {
    Ip(IpAddr),
    Name(String),
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Host::Ip(ip) => ip.fmt(f),
            Host::Name(name) => f.write_str(name),
        }
    }
}

/// The route is fixed here; the Tor one has no way to a direct dial.
#[derive(Clone, Debug)]
pub struct Dialer(Route);

#[derive(Clone, Debug)]
enum Route {
    Direct,
    Loopback,
    Tor { proxy: SocketAddr, lane: String },
}

impl Dialer {
    pub fn direct() -> Dialer {
        Dialer(Route::Direct)
    }

    /// Reaches loopback IP addresses only: the door, also while Tor is configured.
    pub fn loopback() -> Dialer {
        Dialer(Route::Loopback)
    }

    /// The proxy is an address, so finding it needs no DNS either.
    pub fn tor(proxy: SocketAddr) -> Result<Dialer, Kind> {
        // Tor isolates circuits by user name; a proxy that picks "no authentication" never sees it
        let mut id = [0u8; 8];
        getrandom::getrandom(&mut id).map_err(|_| Kind::Random)?;
        let lane = format!("molt-bridge-{:016x}", u64::from_be_bytes(id));
        Ok(Dialer(Route::Tor { proxy, lane }))
    }

    /// What this route refuses before any socket opens.
    pub(super) fn check(&self, host: &Host) -> Result<(), Kind> {
        match (&self.0, host) {
            (Route::Loopback, Host::Ip(ip)) if ip.is_loopback() => Ok(()),
            (Route::Loopback, _) => Err(Kind::NotLoopback),
            (Route::Direct, Host::Name(name)) if is_onion(name) => Err(Kind::OnionWithoutTor),
            _ => Ok(()),
        }
    }

    pub(super) fn is_tor(&self) -> bool {
        matches!(self.0, Route::Tor { .. })
    }

    pub(super) async fn dial(&self, host: &Host, port: u16) -> Result<TcpStream, Kind> {
        self.check(host)?;
        match (&self.0, host) {
            (Route::Tor { proxy, lane }, _) => {
                // a name is sent as a name: the exit resolves it
                let name = host.to_string();
                let dialed = Socks5Stream::connect_with_password(*proxy, (name.as_str(), port), lane, "x").await;
                dialed.map(Socks5Stream::into_inner).map_err(|e| match e {
                    tokio_socks::Error::Io(_) | tokio_socks::Error::ProxyServerUnreachable => Kind::ProxyDown,
                    _ => Kind::ProxyRefused,
                })
            }
            (_, Host::Ip(ip)) => TcpStream::connect((*ip, port)).await.map_err(|_| Kind::Connect),
            (_, Host::Name(name)) => TcpStream::connect((name.as_str(), port)).await.map_err(|_| Kind::Connect),
        }
    }
}

fn is_onion(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "onion" || name.ends_with(".onion")
}
