//! Main key, signing subkey and the public files that go between their two holders.
//! Version 4, Ed25519 in its older form, which old and new programs read.

use std::fmt;
use std::io::Read;
use std::num::NonZeroU32;
use std::time::SystemTime;

use pgp::armor::{self, BlockType, Dearmor, DearmorOptions};
use pgp::composed::{ArmorOptions, Deserializable, SignedKeyDetails, SignedPublicKey, SignedPublicSubKey, SignedSecretKey};
use pgp::crypto::hash::HashAlgorithm;
use pgp::crypto::public_key::PublicKeyAlgorithm;
use pgp::crypto::{ed25519, eddsa_legacy};
use pgp::packet::{
    KeyFlags, Packet, PacketParser, PublicKey, PublicSubkey, RevocationCode, SecretKey, SecretSubkey, Signature, SignatureConfig,
    SignatureType, Subpacket, SubpacketData, UserId,
};
use pgp::ser::Serialize;
use pgp::types::{
    ExpirationDuration, KeyDetails, KeyVersion, PacketHeaderVersion, Password, PlainSecretParams, PublicParams, SecretParams, SignedUser,
    SigningKey, Tag, Timestamp,
};
use zeroize::Zeroizing;

use super::{address, line, Broken, Signer};
use crate::store::Private;

const DAY: u32 = 24 * 60 * 60;
/// Counted from the making of the subkey.
const SUBKEY_LIFE: NonZeroU32 = NonZeroU32::new(2 * 365 * DAY).expect("not zero");
/// Far more than a key with a subkey for each year of a century.
pub const FILE_MAX: usize = 64 * 1024;

pub(super) fn seconds(at: SystemTime) -> Result<u32, Broken> {
    Timestamp::try_from(at).map(Timestamp::as_secs).map_err(|_| Broken::Clock)
}

/// Seconds since 1970, the last one outside.
#[derive(Clone, Copy)]
pub(super) struct Window {
    from: u32,
    pub(super) until: u32,
}

impl Window {
    pub(super) fn holds(self, at: u32) -> bool {
        (self.from..self.until).contains(&at)
    }
}

/// Certifies and signs no mail. Never runs out.
pub struct MainKey(SignedSecretKey);

/// The public side: main key, user id, all subkeys.
#[derive(Clone)]
pub struct Cert(SignedPublicKey);

/// A signing subkey as the public key shows it. Seconds since 1970.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub fingerprint: String,
    pub made: u32,
    pub runs_out: u32,
    pub state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Valid,
    /// Bound by a clock ahead of this one.
    Early,
    RunOut,
    /// Or the main key was ended.
    Revoked,
}

/// Subkeys in which one public key differs from an earlier one, as fingerprints.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub new: Vec<String>,
    pub missing: Vec<String>,
    /// Revoked before, and now no more.
    pub unrevoked: Vec<String>,
}

/// The bridge's half of a new subkey, with the public key it is to join.
pub struct Request {
    cert: SignedPublicKey,
    subkey: PublicSubkey,
    /// Made by the subkey over the main key.
    consent: Signature,
}

/// A subkey that waits for the main key's word.
pub struct Subkey {
    main: PublicKey,
    key: SecretSubkey,
}

macro_rules! hidden {
    ($($name:ident),*) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    )*};
}
hidden!(MainKey, Cert, Request, Subkey);

/// Makes the main key of one mailbox from 32 random bytes.
pub fn main(display_name: &str, account: &str, now: SystemTime, random: &Zeroizing<[u8; 32]>) -> Result<MainKey, Broken> {
    address(account)?;
    if !line(display_name, 200) || display_name.contains(['<', '>']) {
        return Err(Broken::Header);
    }
    let at = seconds(now)?;
    let (public, secret) = ed25519(random)?;
    let public = PublicKey::new(KeyVersion::V4, PublicKeyAlgorithm::EdDSALegacy, Timestamp::from_secs(at), None, public).map_err(bad)?;
    let key = SecretKey::new(public, secret).map_err(bad)?;

    let id = UserId::from_str(PacketHeaderVersion::New, format!("{display_name} <{account}>")).map_err(bad)?;
    let own = config(&key, SignatureType::CertPositive, at, vec![SubpacketData::KeyFlags(flags(true)), SubpacketData::IsPrimary(true)])?
        .sign_certification(&key, key.public_key(), &Password::empty(), Tag::UserId, &id)
        .map_err(bad)?;
    let details = SignedKeyDetails::new(vec![], vec![], vec![SignedUser::new(id, vec![own])], vec![]);
    Ok(MainKey(SignedSecretKey::new(key, details, vec![], vec![])))
}

impl MainKey {
    pub fn fingerprint(&self) -> String {
        self.0.fingerprint().to_string()
    }

    pub fn cert(&self) -> Cert {
        Cert(self.0.to_public_key())
    }

    /// Without a passphrase, as GnuPG reads it.
    pub fn armored(&self) -> Result<Private, Broken> {
        self.0.to_armored_string(ArmorOptions::default()).map(Private::new).map_err(bad)
    }

    pub fn from_armored(text: &Private) -> Result<Self, Broken> {
        let key = one(SignedSecretKey::from_packets(packets(text.expose(), BlockType::PrivateKey)?.into_iter().map(Ok).peekable()))?;
        key.verify_bindings().map_err(bad)?;
        // a locked one would fail at its first use
        if !as_we_make_it(&key.to_public_key()) || !matches!(key.primary_key.secret_params(), SecretParams::Plain(_)) {
            return Err(Broken::Key);
        }
        Ok(Self(key))
    }
}

impl Cert {
    pub fn fingerprint(&self) -> String {
        self.0.fingerprint().to_string()
    }

    /// Of the subkeys that sign now.
    pub fn signing(&self, now: SystemTime) -> Result<Vec<String>, Broken> {
        let at = seconds(now)?;
        let live = self.0.public_subkeys.iter().filter(|s| !self.ended() && window(s).is_some_and(|w| w.holds(at)));
        Ok(live.map(|s| s.key.fingerprint().to_string()).collect())
    }

    /// All of them, in the order of the key.
    pub fn subkeys(&self, now: SystemTime) -> Result<Vec<Shown>, Broken> {
        let at = seconds(now)?;
        let shown = |s: &SignedPublicSubKey| {
            let life = life(s).ok_or(Broken::Key)?;
            let state = match () {
                () if self.ended() || revoked(s) => State::Revoked,
                () if at >= life.until => State::RunOut,
                () if at < life.from => State::Early,
                () => State::Valid,
            };
            let made = s.key.created_at().as_secs();
            Ok(Shown { fingerprint: s.key.fingerprint().to_string(), made, runs_out: life.until, state })
        };
        self.0.public_subkeys.iter().map(shown).collect()
    }

    /// `before` is an earlier public key of the same main key.
    pub fn since(&self, before: &Cert) -> Result<Changes, Broken> {
        if self.0.fingerprint() != before.0.fingerprint() {
            return Err(Broken::OtherKey);
        }
        if before.ended() && !self.ended() {
            return Err(Broken::Ended);
        }
        let find = |cert: &Cert, s: &SignedPublicSubKey| {
            cert.0.public_subkeys.iter().find(|o| o.key.fingerprint() == s.key.fingerprint()).cloned()
        };
        let mut changes = Changes::default();
        for old in &before.0.public_subkeys {
            match find(self, old) {
                None => changes.missing.push(old.key.fingerprint().to_string()),
                Some(new) if revoked(old) && !revoked(&new) => changes.unrevoked.push(old.key.fingerprint().to_string()),
                Some(_) => {}
            }
        }
        let new = self.0.public_subkeys.iter().filter(|s| find(before, s).is_none());
        changes.new = new.map(|s| s.key.fingerprint().to_string()).collect();
        Ok(changes)
    }

    /// Whether customers of this mailbox see their correspondent in it.
    pub fn is_for(&self, account: &str) -> bool {
        let mailbox = format!(" <{account}>");
        self.0.details.users.iter().any(|u| u.id.as_str().is_some_and(|id| id.ends_with(&mailbox)))
    }

    /// Not armored, as a key directory gives it.
    pub fn bytes(&self) -> Result<Vec<u8>, Broken> {
        self.0.to_bytes().map_err(bad)
    }

    pub fn ended(&self) -> bool {
        !self.0.details.revocation_signatures.is_empty()
    }

    /// Only what `from_armored` takes again.
    pub fn armored(&self) -> Result<String, Broken> {
        let text = self.0.to_armored_string(ArmorOptions::default()).map_err(bad)?;
        if text.len() > FILE_MAX { Err(Broken::Key) } else { Ok(text) }
    }

    pub fn from_armored(text: &str) -> Result<Self, Broken> {
        cert(packets(text, BlockType::PublicKey)?).map(Self)
    }
}

/// The certificate that ends the main key. Whoever has it can do nothing else.
pub fn revocation(main: &MainKey, now: SystemTime) -> Result<Private, Broken> {
    let why = SubpacketData::RevocationReason(RevocationCode::NoReason, Default::default());
    let signature = config(&main.0.primary_key, SignatureType::KeyRevocation, seconds(now)?, vec![why])?
        .sign_key(&main.0.primary_key, &Password::empty(), main.0.primary_key.public_key())
        .map_err(bad)?;
    armored(&vec![Packet::from(signature)], BlockType::PublicKey).map(Private::new)
}

/// The public key with its end on it.
pub fn end(cert: &Cert, revocation: &Private) -> Result<Cert, Broken> {
    let mut found = packets(revocation.expose(), BlockType::PublicKey)?;
    let (Some(Packet::Signature(signature)), true) = (found.pop(), found.is_empty()) else { return Err(Broken::Key) };
    if signature.typ() != Some(SignatureType::KeyRevocation) {
        return Err(Broken::Key);
    }
    signature.verify_key(&cert.0.primary_key).map_err(|_| Broken::OtherKey)?;
    let mut ended = cert.clone();
    ended.0.details.revocation_signatures.push(signature);
    Ok(ended)
}

/// Makes a subkey for this key, and its consent to be bound to it.
pub fn request(cert: &Cert, now: SystemTime, random: &Zeroizing<[u8; 32]>) -> Result<(Subkey, Request), Broken> {
    if cert.ended() {
        return Err(Broken::Ended);
    }
    let at = seconds(now)?;
    let (public, secret) = ed25519(random)?;
    let public = PublicSubkey::new(KeyVersion::V4, PublicKeyAlgorithm::EdDSALegacy, Timestamp::from_secs(at), None, public).map_err(bad)?;
    let key = SecretSubkey::new(public, secret).map_err(bad)?;
    let main = cert.0.primary_key.clone();
    let consent = config(&key, SignatureType::KeyBinding, at, vec![])?
        .sign_primary_key_binding(&key, key.public_key(), &Password::empty(), &main)
        .map_err(bad)?;
    let request = Request { cert: cert.0.clone(), subkey: key.public_key().clone(), consent };
    Ok((Subkey { main, key }, request))
}

impl Request {
    /// Of the new subkey, to compare by eye.
    pub fn fingerprint(&self) -> String {
        self.subkey.fingerprint().to_string()
    }

    /// The public key it was made for, without the new subkey.
    pub fn cert(&self) -> Cert {
        Cert(self.cert.clone())
    }

    /// The public key, then the subkey, then its consent.
    pub fn armored(&self) -> Result<String, Broken> {
        let mut all = PacketParser::new(&self.cert.to_bytes().map_err(bad)?[..]).collect::<Result<Vec<_>, _>>().map_err(bad)?;
        all.push(self.subkey.clone().into());
        all.push(self.consent.clone().into());
        armored(&all, BlockType::PublicKey)
    }

    pub fn from_armored(text: &str) -> Result<Self, Broken> {
        let mut all = packets(text, BlockType::PublicKey)?;
        let (Some(Packet::Signature(consent)), Some(Packet::PublicSubkey(subkey))) = (all.pop(), all.pop()) else {
            return Err(Broken::Key);
        };
        let request = Self { cert: cert(all)?, subkey, consent };
        request.check()?;
        Ok(request)
    }

    fn check(&self) -> Result<(), Broken> {
        if !ours(&self.subkey) || !agreed(&self.consent, &self.subkey) {
            return Err(Broken::Key);
        }
        self.consent.verify_primary_key_binding(&self.subkey, &self.cert.primary_key).map_err(|_| Broken::OtherKey)
    }
}

/// Binds the requested subkey to the main key. The subkeys the request already shows stay.
pub fn certify(main: &MainKey, request: &Request, now: SystemTime) -> Result<Cert, Broken> {
    request.check()?;
    let key = &main.0.primary_key;
    if request.cert.fingerprint() != key.fingerprint() {
        return Err(Broken::OtherKey);
    }
    if !request.cert.details.revocation_signatures.is_empty() {
        return Err(Broken::Ended);
    }
    // a revoked one must not come back
    if request.cert.public_subkeys.iter().any(|s| s.key.fingerprint() == request.subkey.fingerprint()) {
        return Err(Broken::Key);
    }
    let (now, made) = (seconds(now)?, request.subkey.created_at().as_secs());
    if made > now.saturating_add(DAY) || made < key.created_at().as_secs() {
        return Err(Broken::Clock);
    }
    if now >= made.saturating_add(SUBKEY_LIFE.get()) {
        return Err(Broken::RunOut);
    }
    let binding = vec![
        SubpacketData::KeyFlags(flags(false)),
        SubpacketData::KeyExpirationTime(ExpirationDuration::from_secs(SUBKEY_LIFE)),
        SubpacketData::EmbeddedSignature(Box::new(request.consent.clone())),
    ];
    let signature = config(key, SignatureType::SubkeyBinding, now.max(made), binding)?
        .sign_subkey_binding(key, key.public_key(), &Password::empty(), &request.subkey)
        .map_err(bad)?;

    // of the request only the subkeys are taken, the rest is the main key's own
    let mut cert = main.cert();
    cert.0.public_subkeys = request.cert.public_subkeys.clone();
    cert.0.public_subkeys.push(SignedPublicSubKey::new(request.subkey.clone(), vec![signature]));
    cert.0.verify_bindings().map_err(bad)?;
    Ok(cert)
}

/// Takes back a subkey whose holder can no longer be trusted: its old signatures count no more either.
pub fn revoke(main: &MainKey, cert: &Cert, subkey: &str, now: SystemTime) -> Result<Cert, Broken> {
    let key = &main.0.primary_key;
    if cert.0.fingerprint() != key.fingerprint() {
        return Err(Broken::OtherKey);
    }
    let mut cert = cert.clone();
    let found = cert.0.public_subkeys.iter_mut().find(|s| s.key.fingerprint().to_string() == subkey).ok_or(Broken::Key)?;
    let why = SubpacketData::RevocationReason(RevocationCode::KeyCompromised, Default::default());
    let signature = config(key, SignatureType::SubkeyRevocation, seconds(now)?, vec![why])?
        .sign_subkey_binding(key, key.public_key(), &Password::empty(), &found.key)
        .map_err(bad)?;
    found.signatures.push(signature);
    cert.0.verify_bindings().map_err(bad)?;
    Ok(cert)
}

impl Subkey {
    /// For the sealed store: the public main key and the secret subkey.
    pub fn stored(&self) -> Result<Private, Broken> {
        armored(&vec![Packet::from(self.main.clone()), Packet::from(self.key.clone())], BlockType::PrivateKey).map(Private::new)
    }

    pub fn fingerprint(&self) -> String {
        self.key.fingerprint().to_string()
    }

    pub fn from_stored(text: &Private) -> Result<Self, Broken> {
        let mut all = packets(text.expose(), BlockType::PrivateKey)?;
        match (all.pop(), all.pop(), all.is_empty()) {
            (Some(Packet::SecretSubkey(key)), Some(Packet::PublicKey(main)), true) => Ok(Self { main, key }),
            _ => Err(Broken::Key),
        }
    }
}

/// Takes the certified key back to the subkey's holder.
pub fn accept(subkey: Subkey, cert: &Cert, account: &str, now: SystemTime) -> Result<Signer, Broken> {
    if cert.0.fingerprint() != subkey.main.fingerprint() {
        return Err(Broken::OtherKey);
    }
    if cert.ended() {
        return Err(Broken::Ended);
    }
    if !cert.is_for(account) {
        return Err(Broken::OtherKey);
    }
    let own = cert.0.public_subkeys.iter().find(|s| s.key.fingerprint() == subkey.key.fingerprint()).ok_or(Broken::OtherKey)?;
    let window = window(own).ok_or(Broken::RunOut)?;
    if !window.holds(seconds(now)?) {
        return Err(Broken::RunOut);
    }
    Ok(Signer::new(subkey.key, account.to_owned(), window))
}

/// When this subkey may sign. Its signatures must have been verified.
fn window(subkey: &SignedPublicSubKey) -> Option<Window> {
    if revoked(subkey) { None } else { life(subkey) }
}

fn revoked(subkey: &SignedPublicSubKey) -> bool {
    subkey.signatures.iter().any(|s| s.typ() == Some(SignatureType::SubkeyRevocation))
}

/// The same, revoked or not.
fn life(subkey: &SignedPublicSubKey) -> Option<Window> {
    let bound = subkey.signatures.iter().find(|s| s.typ() == Some(SignatureType::SubkeyBinding))?;
    let made = subkey.key.created_at().as_secs();
    let life = bound.key_expiration_time().and_then(ExpirationDuration::as_secs);
    Some(Window { from: bound.created()?.as_secs().max(made), until: life.map_or(u32::MAX, |l| made.saturating_add(l)) })
}

/// A signature in the making, with time and maker. SHA-512 throughout.
pub(super) fn config(by: &impl SigningKey, typ: SignatureType, at: u32, more: Vec<SubpacketData>) -> Result<SignatureConfig, Broken> {
    let mut config = SignatureConfig::v4(typ, by.algorithm(), HashAlgorithm::Sha512);
    let first = [SubpacketData::SignatureCreationTime(Timestamp::from_secs(at)), SubpacketData::IssuerFingerprint(by.fingerprint())];
    config.hashed_subpackets = first.into_iter().chain(more).map(Subpacket::regular).collect::<Result<_, _>>().map_err(bad)?;
    config.unhashed_subpackets = vec![Subpacket::regular(SubpacketData::IssuerKeyId(by.legacy_key_id())).map_err(bad)?];
    Ok(config)
}

fn ed25519(random: &Zeroizing<[u8; 32]>) -> Result<(PublicParams, SecretParams), Broken> {
    let secret = ed25519::SecretKey::try_from_bytes(**random, ed25519::Mode::EdDSALegacy).map_err(bad)?;
    let public = PublicParams::EdDSALegacy((&secret).into());
    Ok((public, SecretParams::Plain(PlainSecretParams::EdDSALegacy(eddsa_legacy::SecretKey::Ed25519(secret)))))
}

/// Either the main key's or a subkey's; none has both.
fn flags(certifies: bool) -> KeyFlags {
    let mut flags = KeyFlags::default();
    flags.set_certify(certifies);
    flags.set_sign(!certifies);
    flags
}

/// The library checks signatures, not what they say. Everything but the form made here is refused, so
/// nothing else, like a name taken back or a binding that runs out, needs a rule.
fn as_we_make_it(key: &SignedPublicKey) -> bool {
    let details = &key.details;
    let lasts = |s: &Signature| s.signature_expiration_time().is_none();
    let [user] = &details.users[..] else { return false };
    let [named] = &user.signatures[..] else { return false };
    let main = ours(&key.primary_key)
        && details.direct_signatures.is_empty()
        && details.user_attributes.is_empty()
        && named.typ() == Some(SignatureType::CertPositive)
        && (named.key_flags(), named.key_expiration_time()) == (flags(true), None)
        && lasts(named);
    let mut seen = Vec::new();
    main && key.public_subkeys.iter().all(|subkey| {
        let (bound, other): (Vec<_>, Vec<_>) = subkey.signatures.iter().partition(|s| s.typ() == Some(SignatureType::SubkeyBinding));
        let [bound] = bound[..] else { return false };
        let new = !seen.contains(&subkey.key.fingerprint());
        seen.push(subkey.key.fingerprint());
        new && ours(&subkey.key)
            && (bound.key_flags(), bound.key_expiration_time()) == (flags(false), Some(ExpirationDuration::from_secs(SUBKEY_LIFE)))
            && lasts(bound)
            && bound.embedded_signature().is_some_and(|consent| agreed(consent, &subkey.key))
            && other.iter().all(|s| s.typ() == Some(SignatureType::SubkeyRevocation))
    })
}

/// Given when the subkey was made, and for good. Who gave it is checked elsewhere.
fn agreed(consent: &Signature, subkey: &PublicSubkey) -> bool {
    consent.typ() == Some(SignatureType::KeyBinding)
        && consent.created() == Some(subkey.created_at())
        && consent.signature_expiration_time().is_none()
}

fn ours(key: &impl KeyDetails) -> bool {
    key.version() == KeyVersion::V4 && key.algorithm() == PublicKeyAlgorithm::EdDSALegacy
}

fn cert(packets: Vec<Packet>) -> Result<SignedPublicKey, Broken> {
    let given = packets.len();
    let key = one(SignedPublicKey::from_packets(packets.into_iter().map(Ok).peekable()))?;
    key.verify_bindings().map_err(bad)?;
    // a packet the library cannot place is dropped without a word, and a subkey with it
    let read = 3 + key.details.revocation_signatures.len() + key.public_subkeys.iter().map(|s| 1 + s.signatures.len()).sum::<usize>();
    if as_we_make_it(&key) && read == given { Ok(key) } else { Err(Broken::Key) }
}

fn one<T>(mut found: impl Iterator<Item = pgp::errors::Result<T>>) -> Result<T, Broken> {
    match (found.next(), found.next()) {
        (Some(Ok(key)), None) => Ok(key),
        _ => Err(Broken::Key),
    }
}

fn packets(text: &str, kind: BlockType) -> Result<Vec<Packet>, Broken> {
    // the reader takes the first block and leaves the rest unread
    let text = text.trim();
    let one = text.starts_with("-----BEGIN ") && text.ends_with("-----") && text.matches("-----BEGIN ").count() == 1;
    if text.len() > FILE_MAX || !one {
        return Err(Broken::Key);
    }
    let mut reader = Dearmor::with_options(text.as_bytes(), DearmorOptions::new().set_limit(FILE_MAX));
    reader.read_header().map_err(bad)?;
    if reader.typ != Some(kind) {
        return Err(Broken::Key);
    }
    let mut raw = Zeroizing::new(Vec::with_capacity(text.len()));
    reader.read_to_end(&mut raw).map_err(bad)?;
    PacketParser::new(&raw[..]).collect::<Result<_, _>>().map_err(bad)
}

fn armored(packets: &impl Serialize, kind: BlockType) -> Result<String, Broken> {
    let mut out = Zeroizing::new(Vec::with_capacity(FILE_MAX));
    armor::write(packets, kind, &mut *out, None, true).map_err(bad)?;
    String::from_utf8(out.to_vec()).map_err(bad)
}

/// The library's words can hold what it read.
pub(super) fn bad<E>(_: E) -> Broken {
    Broken::Key
}

#[cfg(test)]
mod tests;
