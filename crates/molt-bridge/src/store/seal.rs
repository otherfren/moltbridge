use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::records::NewMessage;
use super::{Error, Result};
use crate::file;

const NONCE_LEN: usize = 24;
const DOMAIN: &str = "moltbridge-store-v1";

/// A secret or a customer's text: `Debug` hides it, dropping wipes it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Private(Zeroizing<String>);

impl Private {
    pub fn new(s: impl Into<String>) -> Self {
        Self(Zeroizing::new(s.into()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Private {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Private(..)")
    }
}

/// A Telegram user or chat id. `Debug` hides it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TelegramId(pub i64);

impl fmt::Debug for TelegramId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TelegramId(..)")
    }
}

/// `tg1:` and an HMAC; tells nothing about the message, so it may be logged.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Table {
    Meta,
    Customers,
    Inbox,
    Requests,
    Outbox,
    Versions,
    Invites,
    /// Texts read before the request they are about is known.
    Shelf,
    Unfinished,
    Refs,
    Totals,
    Waiting,
    Bridge,
    People,
    Events,
    Pending,
    Deliveries,
}

impl Table {
    pub(super) const BRIDGE: [Table; 5] = [
        Table::Bridge, Table::People, Table::Events, Table::Pending, Table::Deliveries,
    ];

    pub(super) fn records(bridge: bool) -> impl Iterator<Item = Table> + Clone {
        Self::ALL.into_iter().chain(Self::BRIDGE.into_iter().filter(move |_| bridge))
    }

    pub(super) const INDEX: [Table; 4] = [Table::Unfinished, Table::Refs, Table::Totals, Table::Waiting];
    pub(super) const ALL: [Table; 8] = [
        Table::Meta,
        Table::Customers,
        Table::Inbox,
        Table::Requests,
        Table::Outbox,
        Table::Versions,
        Table::Invites,
        Table::Shelf,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Table::Meta => "meta",
            Table::Customers => "customers",
            Table::Inbox => "inbox",
            Table::Requests => "requests",
            Table::Outbox => "outbox",
            Table::Versions => "versions",
            Table::Invites => "invites",
            Table::Shelf => "shelf",
            Table::Unfinished => "unfinished",
            Table::Refs => "refs",
            Table::Totals => "totals",
            Table::Waiting => "waiting",
            Table::Bridge => "bridge",
            Table::People => "people",
            Table::Events => "events",
            Table::Pending => "pending",
            Table::Deliveries => "deliveries",
        }
    }
}

type Key = Zeroizing<[u8; 32]>;

struct TableKeys {
    seal: Key,
    index: Key,
}

pub(super) struct Sealer {
    tables: [TableKeys; Table::ALL.len() + Table::INDEX.len() + Table::BRIDGE.len()],
    idempotency: Key,
    fingerprint: Key,
}

impl Sealer {
    pub(super) fn new(key: &[u8; 32]) -> Self {
        let hk = Hkdf::<Sha256>::new(None, key);
        let derive = |label: &str| {
            let mut out = Zeroizing::new([0u8; 32]);
            hk.expand(format!("{DOMAIN}/{label}").as_bytes(), &mut *out)
                .expect("32 bytes is a valid HKDF length");
            out
        };
        let mut tables = Table::ALL.into_iter().chain(Table::INDEX).chain(Table::BRIDGE);
        Self {
            tables: std::array::from_fn(|_| {
                let t = tables.next().expect("table");
                TableKeys {
                    seal: derive(&format!("seal/{}", t.name())),
                    index: derive(&format!("index/{}", t.name())),
                }
            }),
            idempotency: derive("idempotency"),
            fingerprint: derive("fingerprint"),
        }
    }

    pub(super) fn record_key(&self, t: Table, id: &[u8]) -> [u8; 32] {
        hmac(&self.tables[t as usize].index, &[id])
    }

    /// `nonce || ciphertext`, bound to its table and record key.
    pub(super) fn seal(&self, t: Table, record_key: &[u8], plain: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::getrandom(&mut nonce).map_err(|_| Error::Random)?;
        let ct = self
            .cipher(t)
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: &aad(t, record_key) })
            .map_err(|_| Error::Malformed(t.name()))?;
        Ok([nonce.as_slice(), &ct].concat())
    }

    pub(super) fn open(&self, t: Table, record_key: &[u8], blob: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        #[cfg(test)]
        READS.with(|n| n.set(n.get() + 1));
        let (nonce, ct) = blob.split_at_checked(NONCE_LEN).ok_or(Error::Unseal(t.name()))?;
        self.cipher(t)
            .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: &aad(t, record_key) })
            .map(Zeroizing::new)
            .map_err(|_| Error::Unseal(t.name()))
    }

    /// Part of the protocol with the door: a change here duplicates open requests.
    pub(super) fn idempotency_key(&self, bot: i64, m: &NewMessage) -> IdempotencyKey {
        let digest = m.text.as_ref().map(|t| Sha256::digest(t.expose()));
        let update = m.edit_date.map(|_| m.update_id.to_le_bytes());
        let mac = hmac(
            &self.idempotency,
            &[
                &bot.to_le_bytes(),
                &m.chat_id.0.to_le_bytes(),
                &m.message_id.to_le_bytes(),
                &m.edit_date.unwrap_or(0).to_le_bytes(),
                digest.as_ref().map_or(&[], |d| d.as_slice()),
                update.as_ref().map_or(&[], |u| u.as_slice()),
            ],
        );
        IdempotencyKey(format!("tg1:{}", hex(&mac)))
    }

    /// One per answer. Its fields never have the lengths of a message's.
    pub(super) fn report_key(&self, bot: i64, answer_id: &str) -> IdempotencyKey {
        let mac = hmac(&self.idempotency, &[b"delivery report", &bot.to_le_bytes(), answer_id.as_bytes()]);
        IdempotencyKey(format!("tg1:{}", hex(&mac)))
    }

    pub(super) fn expiry_key(&self, bot: i64, request_id: &str) -> IdempotencyKey {
        let mac = hmac(&self.idempotency, &[b"expiry report", &bot.to_le_bytes(), request_id.as_bytes()]);
        IdempotencyKey(format!("tg1:{}", hex(&mac)))
    }

    /// Bound to the message, so equal texts of two messages do not look equal.
    pub(super) fn fingerprint(&self, chat: TelegramId, message: i64, text: Option<&str>) -> [u8; 32] {
        let digest = text.map(Sha256::digest);
        let digest = digest.as_ref().map_or(&[][..], |d| d.as_slice());
        hmac(&self.fingerprint, &[&chat.0.to_le_bytes(), &message.to_le_bytes(), digest])
    }

    fn cipher(&self, t: Table) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&*self.tables[t as usize].seal).into())
    }
}

fn aad(t: Table, record_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in [t.name().as_bytes(), record_key] {
        out.extend_from_slice(&(field.len() as u32).to_le_bytes());
        out.extend_from_slice(field);
    }
    out
}

fn hmac(key: &Key, fields: &[&[u8]]) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(&**key).expect("HMAC takes a key of any length");
    for field in fields {
        mac.update(&(field.len() as u32).to_le_bytes());
        mac.update(field);
    }
    mac.finalize().into_bytes().into()
}

/// A new single-use code, fit for a Telegram `/start` link.
pub(super) fn invite_code() -> Result<Private> {
    let mut bytes = Zeroizing::new([0u8; 16]);
    getrandom::getrandom(&mut *bytes).map_err(|_| Error::Random)?;
    Ok(Private::new(hex(&*bytes)))
}

pub(super) fn invite_id(key: &[u8]) -> Result<String> {
    Ok(hex(key.get(..8).ok_or(Error::Malformed(Table::Invites.name()))?))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes a new random key file, mode 0600. Never replaces one.
pub fn create_key_file(path: &Path) -> Result<()> {
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *key).map_err(|_| Error::Random)?;
    Ok(file::put(path, &*key, false)?)
}

/// Ours and 0600 at most. A systemd `credential` may also be root's, not writable, and
/// readable for us by an access list, whose mask shows as the group's bits. Elsewhere that
/// says nothing about who else is on the list.
pub(super) fn check_owner(credential: bool, mode: u32, uid: u32, gid: u32, me: u32) -> std::result::Result<(), &'static str> {
    if credential && (uid, gid) == (0, 0) && mode & 0o337 == 0 {
        return Ok(());
    }
    if mode & 0o177 != 0 {
        return Err("permissions wider than 0600");
    }
    if uid != me {
        return Err("owned by another user");
    }
    Ok(())
}

/// `path` lies right in the directory systemd made for this service.
pub(super) fn is_credential(path: &Path, dir: Option<OsString>) -> bool {
    let real = |p: &Path| fs::canonicalize(p).ok();
    let dir = dir.map(PathBuf::from).filter(|d| d.is_absolute()).and_then(|d| real(&d));
    dir.is_some() && real(path).as_deref().and_then(Path::parent) == dir.as_deref()
}

/// Nobody else may read this open file.
pub(crate) fn check_private(path: &Path, meta: &Metadata) -> std::result::Result<(), &'static str> {
    let credential = is_credential(path, std::env::var_os("CREDENTIALS_DIRECTORY"));
    check_owner(credential, meta.mode(), meta.uid(), meta.gid(), rustix::process::geteuid().as_raw())
}

pub(super) fn load_key_file(path: &Path, data_dir: &Path, me: u32) -> Result<Key> {
    let path = fs::canonicalize(path)?;
    if data_dir.try_exists()? && path.starts_with(fs::canonicalize(data_dir)?) {
        return Err(Error::KeyFile("inside the data directory"));
    }
    // checked before the open, which would block on a pipe
    if !fs::metadata(&path)?.is_file() {
        return Err(Error::KeyFile("not a regular file"));
    }
    let file = File::open(&path)?;
    let meta = file.metadata()?;
    let credential = is_credential(&path, std::env::var_os("CREDENTIALS_DIRECTORY"));
    check_owner(credential, meta.mode(), meta.uid(), meta.gid(), me).map_err(Error::KeyFile)?;
    if meta.nlink() != 1 {
        return Err(Error::KeyFile("more than one hard link"));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(64));
    file.take(33).read_to_end(&mut bytes)?;
    let key = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| Error::KeyFile("not 32 bytes"))?;
    Ok(Zeroizing::new(key))
}

#[cfg(test)]
thread_local! {
    pub(super) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
