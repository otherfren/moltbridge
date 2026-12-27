//! Version 1 of the machine signatures and identifiers shared with the DAO.

mod dao;
pub(crate) mod export;
mod http;
mod ids;
mod inbound;
mod records;

use std::fmt;

use ed25519_dalek::{Signer, SigningKey};
use zeroize::Zeroizing;

use crate::store::hex;
pub use dao::*;
pub use http::{Api, PROTOCOL};
pub(crate) use http::is_hex;
pub use ids::{code_hash, context_commitment, context_id, customer_id, event_id, whole_part};
pub use inbound::{Carried, Inbound, InboundOp, Incoming, Mark, ReplyTo};
pub use records::{Contact, Event, File, Redemption, Report, Step, Target, KINDS, OTHER_KINDS, WHYS};

pub struct MachineKey(SigningKey);

impl fmt::Debug for MachineKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MachineKey(..)")
    }
}

impl MachineKey {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(seed))
    }

    pub fn public(&self) -> String {
        hex(self.0.verifying_key().as_bytes())
    }

    #[cfg(feature = "testing")]
    pub fn test_seed(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }
}

pub trait Signed {
    /// By the rules `provider` has for its ids.
    fn signed_as(&self, provider: &str, rid: &str) -> Result<Zeroizing<Vec<u8>>, &'static str>;

    fn signed_bytes(&self, rid: &str) -> Result<Zeroizing<Vec<u8>>, &'static str> {
        self.signed_as("telegram", rid)
    }

    fn sign(&self, rid: &str, key: &MachineKey) -> Result<String, &'static str> {
        self.sign_as("telegram", rid, key)
    }

    fn sign_as(&self, provider: &str, rid: &str, key: &MachineKey) -> Result<String, &'static str> {
        let bytes = self.signed_as(provider, rid)?;
        let signature = key.0.try_sign(&bytes).map_err(|_| "signing failed")?;
        Ok(hex(&signature.to_bytes()))
    }
}

pub(crate) fn put(out: &mut Vec<u8>, value: impl AsRef<[u8]>) {
    let bytes = value.as_ref();
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

pub(crate) fn fields(values: &[&str]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::new());
    for value in values {
        put(&mut out, value);
    }
    out
}

pub(crate) fn decode<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N || !s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
