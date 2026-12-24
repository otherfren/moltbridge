//! The only file that knows the crypto provider.

use std::sync::Arc;

use rustls::client::Resumption;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, NamedGroup, RootCertStore};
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

pub(super) fn server_name(host: &Host) -> Result<ServerName<'static>, Kind> {
    match host {
        Host::Ip(ip) => Ok(ServerName::IpAddress((*ip).into())),
        Host::Name(name) => ServerName::try_from(name.clone()).map_err(|_| Kind::Origin),
    }
}

impl Tls {
    pub(super) fn public() -> Result<Tls, Kind> {
        Tls::trusting(webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect())
    }

    pub(super) fn trusting(roots: RootCertStore) -> Result<Tls, Kind> {
        let mut config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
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
                _ => Kind::Handshake,
            }
        })
    }
}
