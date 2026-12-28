//! The app proves possession of the registered key to the tenant's token endpoint.

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::pkcs1::{DecodeRsaPrivateKey, EncodeRsaPrivateKey};
use rsa::pkcs8::der::asn1::{AnyRef, BitStringRef, GeneralizedTime, SequenceRef, UintRef, UtcTime};
use rsa::pkcs8::der::{self, Decode, Reader, Tag, TagMode, TagNumber};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::traits::PublicKeyParts;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use serde_json::json;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::store::{hex, unix_now, Private};

pub(crate) struct Certificate {
    key: EncodingKey,
    thumb: String,
    starts: i64,
    pub ends: i64,
}

fn time(r: &mut der::SliceReader<'_>) -> der::Result<i64> {
    let duration = match Tag::peek(r)? {
        Tag::UtcTime => r.decode::<UtcTime>()?.to_unix_duration(),
        _ => r.decode::<GeneralizedTime>()?.to_unix_duration(),
    };
    Ok(duration.as_secs() as i64)
}

/// Only the validity and SubjectPublicKeyInfo of the operator's certificate. Entra checks its registration.
fn fields(bytes: &[u8]) -> der::Result<(i64, i64, &[u8])> {
    AnyRef::from_der(bytes)?.sequence(|r| {
        let data = r.sequence(|r| {
            r.context_specific::<u8>(TagNumber(0), TagMode::Explicit)?;
            r.decode::<UintRef>()?;
            r.decode::<&SequenceRef>()?; // signature algorithm
            r.decode::<&SequenceRef>()?; // issuer
            let (start, end) = r.sequence(|r| Ok::<_, der::Error>((time(r)?, time(r)?)))?;
            r.decode::<&SequenceRef>()?; // subject
            let public = r.tlv_bytes()?;
            while !r.is_finished() { r.decode::<AnyRef>()?; }
            Ok::<_, der::Error>((start, end, public))
        })?;
        r.decode::<&SequenceRef>()?;
        r.decode::<BitStringRef>()?;
        Ok(data)
    })
}

impl Certificate {
    pub fn read(stored: &Private) -> Result<Self, &'static str> {
        const CERT: &str = "Use an X.509 certificate in PEM with an RSA key of at least 2048 bits.";
        const KEY: &str = "Use an unencrypted RSA private key in PEM (PKCS#8 or PKCS#1).";
        let (cert, key) = stored.expose().split_once('\0').ok_or("Set the certificate with new-token first.")?;
        let der = CertificateDer::from_pem_slice(cert.as_bytes()).map_err(|_| CERT)?;
        let (starts, ends, spki) = fields(&der).map_err(|_| CERT)?;
        let public = rsa::PublicKey::from_public_key_der(spki).map_err(|_| CERT)?;
        if public.n().bit_width() < 2048 { return Err(CERT); }
        let pem = Zeroizing::new(PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(|_| KEY)?);
        let private = match &*pem {
            PrivateKeyDer::Pkcs8(_) => rsa::PrivateKey::from_pkcs8_der(pem.secret_der()).map_err(|_| KEY)?,
            PrivateKeyDer::Pkcs1(_) => rsa::PrivateKey::from_pkcs1_der(pem.secret_der()).map_err(|_| KEY)?,
            _ => return Err(KEY),
        };
        if public != private.to_public_key() { return Err("Certificate and private key do not match."); }
        let key = EncodingKey::from_rsa_der(private.to_pkcs1_der().map_err(|_| KEY)?.as_bytes());
        // A SHA-256 digest fits on one base64 line. JOSE uses the URL alphabet without padding.
        let mut digest = String::new();
        email_encoding::body::base64::encode(&Sha256::digest(&der), &mut digest).map_err(|_| CERT)?;
        let thumb = digest.trim_end_matches('=').replace('+', "-").replace('/', "_");
        Ok(Self { key, thumb, starts, ends })
    }

    pub fn valid(&self, now: i64) -> Result<(), &'static str> {
        if now < self.starts { return Err("Certificate is not valid yet."); }
        if now >= self.ends { return Err("Certificate expired - replace it with new-token."); }
        Ok(())
    }

    pub(super) fn assertion(&self, app: &str, path: &str) -> Option<String> {
        let now = unix_now();
        self.valid(now).ok()?;
        let mut id = [0; 16];
        getrandom::getrandom(&mut id).ok()?;
        let head = Header { x5t_s256: Some(self.thumb.clone()), ..Header::new(Algorithm::PS256) };
        let claims = json!({
            "aud": format!("{}{path}", super::LOGIN_AT), "iss": app, "sub": app,
            "jti": hex(&id), "iat": now, "nbf": now, "exp": (now + 300).min(self.ends),
        });
        encode(&head, &claims, &self.key).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::bridge::{Connector as _, Got};
    use crate::net::{Client, Dialer};
    use crate::store::{create_key_file, Store};
    use crate::teams::{Api, Connector, Credential, Own};
    use crate::testing::microsoft::{self as ms, APP, TENANT};
    use rsa::pkcs1::EncodeRsaPublicKey;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_stop_during_the_grant_prevents_the_get() {
        let tmp = tempfile::tempdir().expect("folder");
        let key = tmp.path().join("store.key");
        create_key_file(&key).expect("key");
        let store = Store::create(&tmp.path().join("data"), &key).expect("store");
        let ms = ms::Microsoft::start().await;
        let pair = &ms::pairs()[1];
        let public = rsa::PublicKey::from_public_key_der(&pair.public_der).expect("public key");
        let thumb = ms::base64url(&[4; 32]);
        ms.state().certificate = Some((public.to_pkcs1_der().expect("public DER").as_bytes().to_vec(), thumb.clone()));
        ms.state().file_host = Some("one.sharepoint.com".into());
        let cert = Certificate { key: pair.private.clone(), thumb, starts: 0, ends: unix_now() + 600 };
        let client = || Client::new(&ms.origin(), Dialer::direct()).expect("client");
        let own = Own::of(&format!("{TENANT}/{APP}")).expect("app");
        let api = Api::with_credential(own, Credential::Certificate(cert), client(), client());
        let connector = Connector::new(Arc::new(store), Arc::new(api));
        let reference = "home://one.sharepoint.com/file/200?tempauth=x";
        let result = connector.fetch(reference, 100, &|| ms.count("POST") > 0).await;
        assert_eq!(result, Got::NotNow { wait: 0 });
        assert_eq!(ms.state().assertions.len(), 1);
        assert_eq!(ms.count("GET"), 0);
        // A denied grant for another host must not fall back to the temporary link or reuse the first token.
        let other = reference.replace("one.", "two.");
        assert_eq!(connector.fetch(&other, 100, &|| false).await, Got::Never("refused"));
        assert_eq!(ms.count("POST"), 2);
        assert_eq!(ms.count("GET"), 0);
    }
}
