use std::fmt;
use std::time::SystemTime;

use pgp::composed::{ArmorOptions, Deserializable, DetachedSignature};
use pgp::packet::{SecretSubkey, SignatureType};
use pgp::types::{KeyDetails, Password};

use super::key::{config, seconds, Window};
use super::Broken;

/// The signing subkey, with the time in which the main key lets it sign. It hears of no later revocation:
/// make it anew with `accept` from the stored public key, not once for good.
pub struct Signer {
    key: SecretSubkey,
    account: String,
    window: Window,
}

impl fmt::Debug for Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Signer(..)")
    }
}

impl Signer {
    pub(super) fn new(key: SecretSubkey, account: String, window: Window) -> Self {
        Self { key, account, window }
    }

    /// The mailbox the key stands for.
    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn fingerprint(&self) -> String {
        self.key.fingerprint().to_string()
    }

    /// The first second, since 1970, in which it no longer signs.
    pub fn until(&self) -> u32 {
        self.window.until
    }

    /// A detached armored signature over these bytes.
    pub(super) fn sign(&self, content: &[u8], now: SystemTime) -> Result<String, Broken> {
        let at = seconds(now)?;
        if !self.window.holds(at) {
            return Err(Broken::RunOut);
        }
        let signature = config(&self.key, SignatureType::Binary, at, vec![])?.sign(&self.key, &Password::empty(), content);
        let signature = DetachedSignature::new(signature.map_err(|_| Broken::Key)?);
        signature.to_armored_string(ArmorOptions::default()).map_err(|_| Broken::Key)
    }

    /// For a signature of our own only: nothing from outside is read here.
    pub(super) fn verify(&self, content: &[u8], armored: &str) -> Result<(), Broken> {
        let (signature, _) = DetachedSignature::from_string(armored).map_err(|_| Broken::Changed)?;
        signature.verify(self.key.public_key(), content).map_err(|_| Broken::Changed)
    }
}
