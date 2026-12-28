//! The only file that knows the crypto provider.

use std::sync::Arc;

use rustls::client::Resumption;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls::version::{TLS12, TLS13};
use rustls::{ClientConfig, NamedGroup, PeerIncompatible, RootCertStore, SupportedProtocolVersion};
use tokio::net::TcpStream;
pub(super) use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use super::dial::Host;
use super::Kind;

#[derive(Clone)]
pub(super) struct Tls(TlsConnector);

pub(super) fn provider() -> Arc<CryptoProvider> {
    let mut p = rustls_rustcrypto::provider();
    // with more groups on offer strict servers abort the handshake
    p.kx_groups.retain(|g| g.name() == NamedGroup::X25519);
    Arc::new(p)
}

/// X25519, then P-256: some mail servers know only the second.
pub(super) fn mail_provider() -> Arc<CryptoProvider> {
    let mut p = rustls_rustcrypto::provider();
    p.kx_groups.retain(|g| matches!(g.name(), NamedGroup::X25519 | NamedGroup::secp256r1));
    p.kx_groups.sort_by_key(|g| g.name() != NamedGroup::X25519);
    Arc::new(p)
}

/// Hosts of Microsoft: the first speaks TLS 1.2 alone, and none of them X25519 alone.
const MICROSOFT: [&str; 3] = ["smba.trafficmanager.net", "login.botframework.com", "login.microsoftonline.com"];

/// P-256, then X25519; the library's suites for TLS 1.2 are ECDHE with an AEAD only.
pub(super) fn microsoft_provider() -> Arc<CryptoProvider> {
    let mut p = CryptoProvider::clone(&mail_provider());
    p.kx_groups.reverse();
    Arc::new(p)
}

type Versions = &'static [&'static SupportedProtocolVersion];

static NEW: [&SupportedProtocolVersion; 1] = [&TLS13];
static BOTH: [&SupportedProtocolVersion; 2] = [&TLS13, &TLS12];

/// The one place where a host gets another profile than TLS 1.3 with X25519.
pub(super) fn profile(host: &Host) -> (Arc<CryptoProvider>, Versions) {
    match host {
        Host::Name(name) if MICROSOFT.contains(&name.as_str()) => (microsoft_provider(), &BOTH),
        _ => (provider(), &NEW),
    }
}

pub(super) fn server_name(host: &Host) -> Result<ServerName<'static>, Kind> {
    match host {
        Host::Ip(ip) => Ok(ServerName::IpAddress((*ip).into())),
        Host::Name(name) => ServerName::try_from(name.clone()).map_err(|_| Kind::Origin),
    }
}

fn authorities() -> RootCertStore {
    webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect()
}

impl Tls {
    pub(super) fn public(host: &Host) -> Result<Tls, Kind> {
        let (provider, versions) = profile(host);
        Tls::with(provider, versions, authorities())
    }

    #[cfg(test)]
    pub(super) fn trusting(roots: RootCertStore) -> Result<Tls, Kind> {
        Tls::with(provider(), &NEW, roots)
    }

    pub(super) fn mail() -> Result<Tls, Kind> {
        Tls::mail_trusting(authorities())
    }

    pub(super) fn mail_trusting(roots: RootCertStore) -> Result<Tls, Kind> {
        Tls::with(mail_provider(), &NEW, roots)
    }

    #[cfg(test)]
    pub(super) fn of_trusting(host: &str, roots: RootCertStore) -> Result<Tls, Kind> {
        let (provider, versions) = profile(&Host::Name(host.into()));
        Tls::with(provider, versions, roots)
    }

    fn with(provider: Arc<CryptoProvider>, versions: Versions, roots: RootCertStore) -> Result<Tls, Kind> {
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .map_err(|_| Kind::TlsSetup)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // a ticket would link one Tor circuit to the next
        config.resumption = Resumption::disabled();
        Ok(Tls(TlsConnector::from(Arc::new(config))))
    }

    pub(super) async fn connect(&self, host: &Host, stream: TcpStream) -> Result<TlsStream<TcpStream>, Kind> {
        self.0.connect(server_name(host)?, stream).await.map_err(|e| {
            let cause = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>());
            match cause {
                Some(rustls::Error::InvalidCertificate(_)) => Kind::Certificate,
                // the server says so itself, or picks an older one
                Some(
                    rustls::Error::AlertReceived(rustls::AlertDescription::ProtocolVersion)
                    | rustls::Error::PeerIncompatible(
                        PeerIncompatible::ServerDoesNotSupportTls12Or13 | PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig,
                    ),
                ) => Kind::Version,
                _ => Kind::Handshake,
            }
        })
    }
}
