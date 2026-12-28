//! One HTTPS or loopback HTTP exchange that reports whether it may have been sent, and the encrypted
//! connection to a mail server.

mod dial;
mod http;
mod stream;
mod tls;

#[cfg(test)]
pub(crate) mod tests;

pub use self::dial::Dialer;
pub use self::http::{Client, Limits, Outcome, Reply, Request};
pub use self::stream::Secure;

/// What failed. No variant carries text from the request, the peer or a library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Kind {
    #[error("origin refused, expected https://host[:port]")]
    Origin,
    #[error("only a loopback IP address is allowed here")]
    NotLoopback,
    #[error("onion address without Tor")]
    OnionWithoutTor,
    #[error("no randomness from the system")]
    Random,
    #[error("TLS setup failed")]
    TlsSetup,
    #[error("request refused")]
    Request,
    #[error("connection failed")]
    Connect,
    #[error("connect deadline passed")]
    ConnectDeadline,
    #[error("Tor proxy unreachable")]
    ProxyDown,
    #[error("Tor proxy refused the target")]
    ProxyRefused,
    #[error("certificate refused")]
    Certificate,
    #[error("TLS handshake failed")]
    Handshake,
    #[error("no common TLS version")]
    Version,
    #[error("deadline passed")]
    Deadline,
    #[error("connection lost before the whole reply")]
    Lost,
    #[error("reply body too large")]
    TooLarge,
    #[error("reply malformed or its head too large")]
    Malformed,
    #[error("reply without a length")]
    Unframed,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{host}: {kind}")]
pub struct Error {
    pub host: String,
    pub kind: Kind,
}
