//! A certificate authority of the tests. rcgen has no crypto of its own here, so no ring enters the test graph.

use std::sync::Arc;

use p256::ecdsa::signature::Signer as _;
use p256::pkcs8::EncodePrivateKey as _;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyIdMethod, PublicKeyData, SigningKey};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, SupportedProtocolVersion};

struct TestKey(p256::ecdsa::SigningKey, Vec<u8>);

impl TestKey {
    fn new(seed: u8) -> TestKey {
        let secret = p256::ecdsa::SigningKey::from_slice(&[seed; 32]).expect("key");
        let public = secret.verifying_key().to_encoded_point(false).as_bytes().to_vec();
        TestKey(secret, public)
    }
}

impl PublicKeyData for TestKey {
    fn der_bytes(&self) -> &[u8] {
        &self.1
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl SigningKey for TestKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: p256::ecdsa::DerSignature = self.0.sign(msg);
        Ok(sig.as_bytes().to_vec())
    }
}

fn params(names: &[&str]) -> CertificateParams {
    let mut p = CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).expect("names");
    p.key_identifier_method = KeyIdMethod::PreSpecified(vec![1; 20]);
    p.serial_number = Some(7u64.into());
    p
}

/// The certificate of authority `seed`, and a server's for `name` until `year`.
pub fn certified(seed: u8, version: &'static SupportedProtocolVersion, name: &str, year: i32) -> (CertificateDer<'static>, Arc<ServerConfig>) {
    let (mut p, key) = (params(&[]), TestKey::new(seed));
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root = p.self_signed(&key).expect("root").der().clone();
    let issuer = Issuer::new(p, key);
    let (mut p, key) = (params(&[name]), TestKey::new(9));
    p.not_after = rcgen::date_time_ymd(year, 1, 1);
    let cert = p.signed_by(&key, &issuer).expect("cert").der().clone();
    let pkcs8 = key.0.to_pkcs8_der().expect("pkcs8");
    let config = ServerConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
        .with_protocol_versions(&[version])
        .expect("version")
        .with_no_client_auth()
        .with_single_cert(vec![cert], PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec()).into())
        .expect("server");
    (root, Arc::new(config))
}
