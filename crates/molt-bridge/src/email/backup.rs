//! Main key and revocation in one file under a passphrase, for a DAO without a Vault. An OpenPGP message,
//! so `gpg --decrypt` opens it without this program.

use std::convert::Infallible;
use std::io::Read;

use hyper::body::Bytes;
use pgp::composed::{ArmorOptions, Message, MessageBuilder};
use pgp::crypto::hash::HashAlgorithm;
use pgp::crypto::sym::SymmetricKeyAlgorithm;
use pgp::types::{Password, StringToKey};
use rand_core::{TryCryptoRng, TryRng};
use zeroize::Zeroizing;

use super::key::{bad, end, FILE_MAX};
use super::{Broken, MainKey};
use crate::store::Private;

/// GnuPG puts a colon there too: who imports the whole text must not end the key by accident.
const END: &str = "\n\nThis ends the key for good. To use it, take the colon away.\n:";

/// Opened again before it is given out.
pub fn lock(main: &MainKey, revocation: &Private, passphrase: &Private) -> Result<String, Broken> {
    let mut text = Zeroizing::new(Vec::with_capacity(2 * FILE_MAX));
    for part in [main.armored()?.expose().trim_end(), END, revocation.expose()] {
        text.extend_from_slice(part.as_bytes());
    }
    let mut message = MessageBuilder::from_bytes("", Bytes::from_owner(text)).seipd_v1(&mut Os, SymmetricKeyAlgorithm::AES256);
    // the most rounds the form allows; GnuPG 2.4 does not read Argon2
    let rounds = StringToKey::new_iterated(&mut Os, HashAlgorithm::Sha256, u8::MAX);
    message.encrypt_with_password(rounds, &passphrase.expose().into()).map_err(bad)?;
    let locked = message.to_armored_string(&mut Os, ArmorOptions::default()).map_err(bad)?;
    let (again, _) = unlock(&locked, passphrase)?;
    if again.expose() != main.armored()?.expose() { Err(Broken::Backup) } else { Ok(locked) }
}

/// Main key and revocation, both armored.
pub fn unlock(text: &str, passphrase: &Private) -> Result<(Private, Private), Broken> {
    let wrong = |_| Broken::Backup;
    if text.len() > 4 * FILE_MAX {
        return Err(Broken::Backup);
    }
    let (message, _) = Message::from_string(text).map_err(wrong)?;
    let password: Password = passphrase.expose().into();
    let mut message = message.decrypt_with_password(&password).map_err(wrong)?;
    let mut clear = Zeroizing::new(Vec::with_capacity(2 * FILE_MAX));
    // the check of the whole comes with its end
    message.read_to_end(&mut clear).map_err(|_| Broken::Backup)?;
    let clear = std::str::from_utf8(&clear).map_err(|_| Broken::Backup)?;
    let (main, revocation) = clear.split_once(END).ok_or(Broken::Backup)?;
    let (main, revocation) = (Private::new(format!("{main}\n")), Private::new(revocation));
    end(&MainKey::from_armored(&main)?.cert(), &revocation)?;
    Ok((main, revocation))
}

pub(crate) struct Os;

impl TryRng for Os {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut bytes = [0; 4];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut bytes = [0; 8];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u64::from_ne_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, to: &mut [u8]) -> Result<(), Infallible> {
        // the traits leave no other way out, and a key without randomness is worse
        getrandom::getrandom(to).expect("the system gives random bytes");
        Ok(())
    }
}

impl TryCryptoRng for Os {}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::email::{main, revocation};

    #[test]
    fn a_backup_opens_whole_or_not_at_all() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let key = main("Example help", "noreply@example.org", now, &Zeroizing::new([1; 32])).expect("main key");
        let end = revocation(&key, now).expect("end");
        let phrase = Private::new("six words that nobody else knows");
        let locked = lock(&key, &end, &phrase).expect("locks");
        let (main, again) = unlock(&locked, &phrase).expect("opens");
        assert_eq!((main.expose(), again.expose()), (key.armored().expect("armor").expose(), end.expose()));
        assert_ne!(lock(&key, &end, &phrase).expect("locks"), locked);
        assert_eq!(unlock(&locked, &Private::new("six words that nobody else know")).err(), Some(Broken::Backup));

        // one letter changed at any of some places
        let body = locked.find("\n\n").expect("header") + 2;
        for at in (body..locked.len() - 40).step_by(97).filter(|at| locked.as_bytes()[*at] != b'\n') {
            let mut other = locked.clone().into_bytes();
            other[at] = if other[at] == b'A' { b'B' } else { b'A' };
            assert!(unlock(std::str::from_utf8(&other).expect("ascii"), &phrase).is_err(), "{at}");
        }
        assert!(unlock(&locked[..locked.len() / 2], &phrase).is_err());

        let other = super::super::main("Other", "noreply@example.org", now, &Zeroizing::new([2; 32])).expect("main key");
        assert!(lock(&other, &end, &phrase).is_err(), "the end of another key");
    }
}
