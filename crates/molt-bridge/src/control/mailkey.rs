//! The bridge's side of its signing key. Only public keys come in and go out.

use std::time::SystemTime;

use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::commands::Request;
use super::{log, pgp, Done, Fail};
use crate::email::{self, Broken, Cert, State, Subkey};
use crate::store::mode::MailKey;
use crate::store::Store;

pub(super) fn act(store: &Store, request: &Request) -> Done<Value> {
    if !store.is_bridge() || store.bridge()?.row.provider != "email" {
        return Err(Fail::operator("This bridge runs no email bot."));
    }
    match request {
        Request::AskMailKey { cert } => ask(store, cert),
        Request::TakeMailKey { cert } => take(store, cert),
        Request::MailKey {} => {
            let key = store.mail_keys()?.0.ok_or_else(|| Fail::operator("No signing key yet: run pgp request first."))?;
            Ok(json!({"ok": true, "cert": key.cert, "address": store.bridge()?.row.account}))
        }
        _ => Err(Fail::new("no key command")),
    }
}

fn wrong(e: Broken) -> Fail {
    Fail::operator(format!("public key: {e}"))
}

/// What customers have now must not lose a key by the new one, unless the main key is another.
fn read(store: &Store, text: &str) -> Done<(Cert, bool)> {
    let cert = Cert::from_armored(text).map_err(wrong)?;
    if !cert.is_for(&store.bridge()?.row.account) {
        return Err(Fail::operator("This key is another mailbox's."));
    }
    let Some(used) = store.mail_keys()?.0 else { return Ok((cert, false)) };
    let used = Cert::from_armored(&used.cert).map_err(wrong)?;
    if used.fingerprint() != cert.fingerprint() { return Ok((cert, true)); }
    pgp::nothing_lost(&cert, &used, "The file")?;
    Ok((cert, false))
}

fn ask(store: &Store, text: &str) -> Done<Value> {
    let (cert, other) = read(store, text)?;
    if cert.ended() { return Err(wrong(Broken::Ended)); }
    let mut random = Zeroizing::new([0; 32]);
    getrandom::getrandom(&mut *random).map_err(|e| Fail::new(format!("random: {e}")))?;
    let (subkey, request) = email::request(&cert, SystemTime::now(), &random).map_err(wrong)?;
    let armored = request.armored().map_err(wrong)?;
    store.ask_mail_key(&subkey.stored().map_err(wrong)?)?;
    log::info("mail_key_asked").with("key", request.fingerprint()).write();
    Ok(json!({"ok": true, "main": cert.fingerprint(), "other_main": other, "fingerprint": request.fingerprint(), "request": armored}))
}

fn take(store: &Store, text: &str) -> Done<Value> {
    let (cert, other) = read(store, text)?;
    let (account, (used, asked)) = (store.bridge()?.row.account, store.mail_keys()?);
    let armored = cert.armored().map_err(wrong)?;
    // the end of the main key in use is taken too: from then on nothing is signed
    if let (Some(used), true, false) = (&used, cert.ended(), other) {
        store.take_mail_key(&MailKey { subkey: used.subkey.clone(), cert: armored })?;
        log::warn("mail_key_ended").write();
        return Ok(json!({"ok": true, "main": cert.fingerprint(), "done": "The main key is ended. Nothing is sent from now on."}));
    }
    let mut why = Broken::OtherKey;
    for subkey in asked.iter().chain(used.as_ref().map(|u| &u.subkey)) {
        match Subkey::from_stored(subkey).and_then(|s| email::accept(s, &cert, &account, SystemTime::now())) {
            Ok(signer) => {
                store.take_mail_key(&MailKey { subkey: subkey.clone(), cert: armored })?;
                log::info("mail_key_taken").with("key", signer.fingerprint()).write();
                return Ok(json!({"ok": true, "main": cert.fingerprint(), "fingerprint": signer.fingerprint(), "runs_out": signer.until()}));
            }
            // the word about the key that is in the file, if one is
            Err(Broken::OtherKey) => {}
            Err(e) => why = e,
        }
    }
    // so is the end of the signing key in use, with no other to follow it yet
    if let (Some(used), false) = (used, other) {
        let id = Subkey::from_stored(&used.subkey).map_err(wrong)?.fingerprint();
        if cert.subkeys(SystemTime::now()).map_err(wrong)?.iter().any(|s| s.fingerprint == id && s.state == State::Revoked) {
            store.take_mail_key(&MailKey { subkey: used.subkey, cert: armored })?;
            log::warn("mail_key_revoked").with("key", id).write();
            let done = "The signing key is revoked. Nothing is sent until there is another: run pgp request.";
            return Ok(json!({"ok": true, "main": cert.fingerprint(), "done": done}));
        }
    }
    Err(match why {
        Broken::OtherKey => Fail::operator("This public key holds no signing key of this bridge. It must come from the last pgp request."),
        why => wrong(why),
    })
}
