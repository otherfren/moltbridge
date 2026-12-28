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
    Public,
    Loopback,
    Tor { proxy: SocketAddr, lane: String },
}

impl Dialer {
    pub fn direct() -> Dialer {
        Dialer(Route::Direct)
    }

    /// A Tor exit resolves the name itself, so we cannot check its choice of address.
    pub(super) fn public_only(&self) -> Result<Dialer, Kind> {
        match self.0 {
            Route::Direct => Ok(Dialer(Route::Public)),
            _ => Err(Kind::Origin),
        }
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
            (Route::Public, Host::Ip(ip)) if !public(*ip) => Err(Kind::Origin),
            (Route::Direct | Route::Public, Host::Name(name)) if is_onion(name) => Err(Kind::OnionWithoutTor),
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
            (Route::Public, Host::Name(name)) => {
                // Absolute name, one lookup. Connect by address so DNS cannot change it between check and dial.
                let addresses = tokio::net::lookup_host((format!("{name}."), port)).await.map_err(|_| Kind::Connect)?;
                let checked: Vec<_> = addresses.filter(|a| public(a.ip())).collect();
                if checked.is_empty() { return Err(Kind::Origin); }
                TcpStream::connect(checked.as_slice()).await.map_err(|_| Kind::Connect)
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

// Limit the trial to public IPv4. In particular no mapped addresses or transition tunnels.
fn public(ip: IpAddr) -> bool {
    let IpAddr::V4(v4) = ip else { return false };
    !v4.is_private() && !v4.is_loopback() && !v4.is_link_local() && !v4.is_documentation()
        && !matches!(v4.octets(), [0 | 224..=255, ..] | [100, 64..=127, ..] | [192, 0, 0, _]
            | [192, 88, 99, _] | [198, 18 | 19, ..])
}

#[cfg(test)]
mod tests {
    #[test]
    fn teams_file_only_public_destinations_are_dialled() {
        for ip in [
            "0.1.2.3", "10.1.1.1", "100.64.1.1", "127.1.2.3", "169.254.169.254", "172.31.0.1", "192.0.0.1",
            "192.0.2.1", "192.168.1.1", "192.88.99.1", "198.18.0.1", "198.51.100.1", "203.0.113.1",
            "224.1.1.1", "240.0.0.1", "255.255.255.255", "::", "::1", "::ffff:127.0.0.1", "fd00::1",
            "fe80::1", "ff02::1", "2001:db8::1", "64:ff9b::a00:1", "2002:7f00:1::1",
        ] {
            assert!(!super::public(ip.parse().expect("address")), "{ip}");
        }
        assert!(super::public("20.1.2.3".parse().expect("public address")));
    }
}
