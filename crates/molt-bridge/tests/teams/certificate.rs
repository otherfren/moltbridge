//! A temporary app key registered only with the local Microsoft.

use molt_bridge::testing::microsoft::{self as ms, Microsoft};

struct AppKey(rsa::PrivateKey, Vec<u8>);

impl rcgen::PublicKeyData for AppKey {
    fn der_bytes(&self) -> &[u8] { &self.1 }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm { &rcgen::PKCS_RSA_SHA256 }
}

impl rcgen::SigningKey for AppKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        use rsa::sha2::{Digest, Sha256};
        Ok(self.0.sign(rsa::Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(msg)).expect("sign certificate"))
    }
}

pub fn pem(label: &str, bytes: &[u8]) -> String {
    let mut body = String::new();
    email_encoding::body::base64::encode(bytes, &mut body).expect("base64");
    format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----")
}

pub fn select(path: &std::path::Path) {
    let config = std::fs::read_to_string(path).expect("config");
    std::fs::write(path, config.replace("secret_ends = \"2999-12-31\"", "certificate = true")).expect("certificate config");
}

pub fn register(microsoft: &Microsoft, year: i32) -> (String, String, String) {
    use rsa::pkcs1::{EncodeRsaPrivateKey, EncodeRsaPublicKey};
    use rsa::Generate;
    use rsa::pkcs8::EncodePrivateKey;
    use sha2::{Digest, Sha256};

    let private = rsa::PrivateKey::try_generate().expect("app key");
    let der = private.to_public_key().to_pkcs1_der().expect("public");
    let key = AppKey(private, der.as_bytes().to_vec());
    let mut p = rcgen::CertificateParams::default();
    p.serial_number = Some(5u64.into());
    p.not_before = rcgen::date_time_ymd(2019, 1, 1);
    p.not_after = rcgen::date_time_ymd(year, 2, 3);
    let cert = p.self_signed(&key).expect("certificate");
    microsoft.state().certificate = Some((key.1, ms::base64url(&Sha256::digest(cert.der()))));
    (
        pem("CERTIFICATE", cert.der()),
        pem("PRIVATE KEY", key.0.to_pkcs8_der().expect("pkcs8").as_bytes()),
        pem("RSA PRIVATE KEY", key.0.to_pkcs1_der().expect("pkcs1").as_bytes()),
    )
}
