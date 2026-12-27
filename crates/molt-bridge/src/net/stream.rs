use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use tokio::net::TcpStream;

use super::dial::{Dialer, Host};
use super::tls::{server_name, Tls, TlsStream};
use super::Kind;

/// A mail server, encrypted from the first byte; there is no way to a plain connection.
pub struct Secure {
    host: Host,
    port: u16,
    dialer: Dialer,
    tls: Tls,
}

impl Secure {
    /// `at` is `host:port`.
    pub fn mail(at: &str, dialer: Dialer) -> Result<Secure, Kind> {
        Secure::with_tls(at, dialer, Tls::mail()?)
    }

    /// For a server of the tests, whose authority nobody else trusts.
    #[cfg(feature = "testing")]
    pub fn trusting(at: &str, dialer: Dialer, roots: rustls::RootCertStore) -> Result<Secure, Kind> {
        Secure::with_tls(at, dialer, Tls::mail_trusting(roots)?)
    }

    fn with_tls(at: &str, dialer: Dialer, tls: Tls) -> Result<Secure, Kind> {
        let (host, port) = parse(at).ok_or(Kind::Origin)?;
        server_name(&host)?;
        dialer.check(&host)?;
        Ok(Secure { host, port, dialer, tls })
    }

    pub(crate) async fn connect(&self, within: Duration) -> Result<TlsStream<TcpStream>, Kind> {
        let connect = async { self.tls.connect(&self.host, self.dialer.dial(&self.host, self.port).await?).await };
        tokio::time::timeout(within, connect).await.map_err(|_| Kind::ConnectDeadline)?
    }
}

impl fmt::Debug for Secure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secure({}:{})", self.host, self.port)
    }
}

/// `server_name` judges a name.
fn parse(at: &str) -> Option<(Host, u16)> {
    let (host, port) = at.rsplit_once(':')?;
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port.parse().ok().filter(|p| *p != 0)?;
    let host = match host.strip_prefix('[') {
        Some(v6) => Host::Ip(IpAddr::V6(v6.strip_suffix(']')?.parse().ok()?)),
        // `server_name` would take it for an address
        None if host.contains(':') => return None,
        None => host.parse().map_or_else(|_| Host::Name(host.to_ascii_lowercase()), |v4| Host::Ip(IpAddr::V4(v4))),
    };
    Some((host, port))
}
