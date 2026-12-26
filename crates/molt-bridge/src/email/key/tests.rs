use std::time::{Duration, UNIX_EPOCH};

use pgp::packet::SignatureType;

use super::*;

const YEAR: u64 = 365 * 24 * 60 * 60;
const ACCOUNT: &str = "noreply@example.org";

fn at(years: f64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 + (years * YEAR as f64) as u64)
}

fn seed(n: u8) -> Zeroizing<[u8; 32]> {
    Zeroizing::new([n; 32])
}

fn main_key(n: u8) -> MainKey {
    main("Example help", ACCOUNT, at(0.0), &seed(n)).expect("a main key")
}

fn first(main: &MainKey) -> (Subkey, Cert) {
    let (subkey, request) = request(&main.cert(), at(0.1), &seed(20)).expect("request");
    (subkey, certify(main, &request, at(0.2)).expect("certify"))
}

/// Through its file, as it comes to the other side.
fn sent(request: &Request) -> Request {
    Request::from_armored(&request.armored().expect("armor")).expect("the request's file")
}

fn cert_sent(cert: &Cert) -> Cert {
    Cert::from_armored(&cert.armored().expect("armor")).expect("the public file")
}

#[test]
fn a_subkey_is_added_to_an_existing_main_key() {
    let main = MainKey::from_armored(&main_key(1).armored().expect("armor")).expect("out of the vault");
    let public = cert_sent(&main.cert());
    let (old, asked) = request(&public, at(0.1), &seed(2)).expect("request");
    let asked = sent(&asked);
    assert_eq!(asked.fingerprint(), old.key.fingerprint().to_string());
    let one = cert_sent(&certify(&main, &asked, at(0.2)).expect("certify"));
    assert_eq!(one.signing(at(0.3)).expect("time"), [asked.fingerprint()]);

    let (new, next) = request(&one, at(1.9), &seed(3)).expect("request");
    let next = sent(&next);
    let two = cert_sent(&certify(&main, &next, at(1.95)).expect("certify"));
    two.0.verify_bindings().expect("all bindings");
    assert_eq!(two.fingerprint(), main.fingerprint());
    assert_eq!(two.0.public_subkeys.len(), 2);
    assert_eq!(two.0.public_subkeys[0], one.0.public_subkeys[0]);
    assert_eq!(two.signing(at(2.0)).expect("time"), [asked.fingerprint(), next.fingerprint()]);
    assert_eq!(two.signing(at(2.5)).expect("time"), [next.fingerprint()]);
    accept(old, &two, ACCOUNT, at(2.0)).expect("the old one still signs");
    accept(new, &two, ACCOUNT, at(2.0)).expect("the new one signs");
}

#[test]
fn the_main_key_only_certifies_and_never_runs_out() {
    let main = main_key(1);
    let own = &main.0.details.users[0].signatures[0];
    assert!(own.key_flags().certify() && !own.key_flags().sign() && !own.key_flags().encrypt_comms());
    assert_eq!(own.key_expiration_time(), None);
    assert_eq!(main.0.details.users[0].id.as_str(), Some("Example help <noreply@example.org>"));
    assert_eq!(main.fingerprint().len(), 40);
    let (_, cert) = first(&main);
    let bound = &cert.0.public_subkeys[0].signatures[0];
    assert!(bound.key_flags().sign() && !bound.key_flags().certify());
    assert_eq!(bound.key_expiration_time().and_then(ExpirationDuration::as_secs), Some(2 * YEAR as u32));
}

#[test]
fn a_request_signed_by_another_key_is_refused() {
    let (main, other) = (main_key(1), main_key(9));
    let (_, good) = request(&main.cert(), at(0.1), &seed(2)).expect("request");
    let (_, foreign) = request(&other.cert(), at(0.1), &seed(3)).expect("request");
    assert_eq!(certify(&main, &foreign, at(0.2)).err(), Some(Broken::OtherKey));

    // a consent of another subkey, and one given to another main key
    for (subkey, consent) in [(&good.subkey, &foreign.consent), (&foreign.subkey, &foreign.consent), (&foreign.subkey, &good.consent)] {
        let mixed = Request { cert: good.cert.clone(), subkey: subkey.clone(), consent: consent.clone() };
        assert_eq!(certify(&main, &mixed, at(0.2)).err(), Some(Broken::OtherKey));
        assert_eq!(Request::from_armored(&mixed.armored().expect("armor")).err(), Some(Broken::OtherKey));
    }
}

#[test]
fn a_public_key_is_no_request_and_a_request_no_secret() {
    let main = main_key(1);
    let (_, cert) = first(&main);
    for text in [main.cert().armored().expect("armor"), cert.armored().expect("armor")] {
        assert!(Request::from_armored(&text).is_err());
        assert!(MainKey::from_armored(&Private::new(text)).is_err());
    }
}

#[test]
fn a_revoked_subkey_signs_no_more_and_does_not_come_back() {
    let main = main_key(1);
    let (subkey, cert) = first(&main);
    let print = subkey.key.fingerprint().to_string();
    let revoked = cert_sent(&revoke(&main, &cert, &print, at(0.5)).expect("revoke"));
    assert_eq!(revoked.signing(at(0.6)).expect("time"), Vec::<String>::new());
    let copy = Subkey::from_stored(&subkey.stored().expect("store")).expect("from the store");
    assert_eq!(accept(copy, &revoked, ACCOUNT, at(0.6)).err(), Some(Broken::RunOut));

    let consent = first_consent(&cert);
    let again = Request { cert: revoked.0.clone(), subkey: subkey.key.public_key().clone(), consent };
    assert_eq!(certify(&main, &again, at(0.7)).err(), Some(Broken::Key));

    // beside a new one it stays revoked
    let (_, next) = request(&revoked, at(0.7), &seed(4)).expect("request");
    let both = certify(&main, &sent(&next), at(0.8)).expect("certify");
    assert_eq!(both.signing(at(0.9)).expect("time"), [next.fingerprint()]);
    assert_eq!(both.0.public_subkeys[0].signatures.len(), 2);
    assert_eq!(revoke(&main, &cert, &main.fingerprint(), at(0.5)).err(), Some(Broken::Key));
    assert_eq!(revoke(&main_key(9), &cert, &print, at(0.5)).err(), Some(Broken::OtherKey));
}

fn first_consent(cert: &Cert) -> Signature {
    cert.0.public_subkeys[0].signatures[0].embedded_signature().expect("the consent").clone()
}

#[test]
fn the_revocation_ends_the_whole_key_and_no_other() {
    let main = main_key(1);
    let (subkey, cert) = first(&main);
    let revocation = revocation(&main, at(0.0)).expect("revocation");
    assert!(revocation.expose().starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
    let ended = cert_sent(&end(&cert, &revocation).expect("end"));
    assert!(ended.ended() && !cert.ended());
    assert_eq!(ended.signing(at(0.3)).expect("time"), Vec::<String>::new());
    assert_eq!(accept(subkey, &ended, ACCOUNT, at(0.3)).err(), Some(Broken::Ended));
    assert_eq!(request(&ended, at(0.3), &seed(4)).err(), Some(Broken::Ended));
    assert_eq!(end(&main_key(9).cert(), &revocation).err(), Some(Broken::OtherKey));

    let (_, asked) = request(&cert, at(0.3), &seed(4)).expect("request");
    let asked = Request { cert: ended.0.clone(), ..asked };
    assert_eq!(certify(&main, &asked, at(0.3)).err(), Some(Broken::Ended));
    // another signature in its place
    let other = armored(&vec![Packet::from(first_consent(&cert))], BlockType::PublicKey).expect("armor");
    assert_eq!(end(&cert, &Private::new(other)).err(), Some(Broken::Key));
}

#[test]
fn accept_wants_our_mailbox_our_key_and_our_time() {
    let main = main_key(1);
    let (subkey, cert) = first(&main);
    let copy = || Subkey::from_stored(&subkey.stored().expect("store")).expect("from the store");
    assert_eq!(accept(copy(), &cert, "help@example.org", at(0.3)).err(), Some(Broken::OtherKey));
    assert_eq!(accept(copy(), &cert, "reply@example.org", at(0.3)).err(), Some(Broken::OtherKey));
    assert_eq!(accept(copy(), &main.cert(), ACCOUNT, at(0.3)).err(), Some(Broken::OtherKey));
    assert_eq!(accept(copy(), &main_key(9).cert(), ACCOUNT, at(0.3)).err(), Some(Broken::OtherKey));
    assert_eq!(accept(copy(), &cert, ACCOUNT, at(0.15)).err(), Some(Broken::RunOut));
    assert_eq!(accept(copy(), &cert, ACCOUNT, at(2.2)).err(), Some(Broken::RunOut));
    let signer = accept(copy(), &cert, ACCOUNT, at(0.3)).expect("accept");
    assert_eq!(signer.fingerprint(), subkey.key.fingerprint().to_string());
    assert_eq!(u64::from(signer.until()), at(2.1).duration_since(UNIX_EPOCH).expect("time").as_secs());
}

#[test]
fn a_changed_public_file_is_refused() {
    let (_, cert) = first(&main_key(1));
    let mut raw = cert.0.to_bytes().expect("bytes");
    // each byte in turn: either refused or, where no signature covers it, still the same keys
    for i in 0..raw.len() {
        raw[i] ^= 1;
        let packets = PacketParser::new(&raw[..]).collect::<Result<Vec<_>, _>>();
        if let Some(read) = packets.ok().and_then(|p| super::cert(p).ok()) {
            assert_eq!(read.fingerprint(), cert.0.fingerprint());
            let known = |c: &SignedPublicKey| c.public_subkeys.iter().all(|s| s.key == cert.0.public_subkeys[0].key);
            assert!(known(&read), "byte {i}");
        }
        raw[i] ^= 1;
    }
}

#[test]
fn garbage_and_huge_files_are_refused() {
    let huge = "A".repeat(FILE_MAX + 1);
    let empty = armored(&Vec::<Packet>::new(), BlockType::PublicKey).expect("armor");
    for text in ["", "-----BEGIN PGP PUBLIC KEY BLOCK-----", huge.as_str(), empty.as_str()] {
        assert!(Cert::from_armored(text).is_err());
        assert!(Request::from_armored(text).is_err());
        assert!(MainKey::from_armored(&Private::new(text)).is_err());
        assert!(Subkey::from_stored(&Private::new(text)).is_err());
    }
}

#[test]
fn names_that_would_break_the_user_id_are_refused() {
    for name in ["", " x", "a\nb", "a <b@example.org>", "a\u{0}"] {
        assert_eq!(main(name, ACCOUNT, at(0.0), &seed(1)).err(), Some(Broken::Header));
    }
    for account in ["", "a", "A@example.org", "a@b@example.org", "a b@example.org", "ü@example.org", "@example.org", "a@"] {
        assert_eq!(main("x", account, at(0.0), &seed(1)).err(), Some(Broken::Address), "{account}");
    }
}

#[test]
fn no_secret_in_debug() {
    let main = main_key(0x5a);
    let (subkey, cert) = first(&main);
    let signer = accept(Subkey::from_stored(&subkey.stored().expect("store")).expect("read"), &cert, ACCOUNT, at(0.3)).expect("accept");
    let (_, asked) = request(&cert, at(0.3), &seed(4)).expect("request");
    let ours = [format!("{main:?}"), format!("{subkey:?}"), format!("{signer:?}"), format!("{cert:?}"), format!("{asked:?}")];
    assert_eq!(ours, ["MainKey(..)", "Subkey(..)", "Signer(..)", "Cert(..)", "Request(..)"]);
    // what the library itself writes to a debug log while it signs
    let theirs = format!("{:#?}{:?}", main.0, subkey.key);
    for hidden in ["5a5a5a", "5A5A5A", "90, 90", "90,\n", "141414", "20, 20", "20,\n"] {
        assert!(!theirs.contains(hidden), "{hidden}");
    }
    assert!(theirs.contains("EdDSALegacy"));
}

#[test]
fn every_signature_is_sha512_with_time_and_maker() {
    let main = main_key(1);
    let (_, cert) = first(&main);
    let bound = &cert.0.public_subkeys[0].signatures[0];
    for s in [&cert.0.details.users[0].signatures[0], bound, bound.embedded_signature().expect("the consent")] {
        assert_eq!(s.hash_alg(), Some(HashAlgorithm::Sha512));
        assert!(s.created().is_some() && s.issuer_fingerprint().len() == 1);
    }
    assert_eq!(bound.typ(), Some(SignatureType::SubkeyBinding));
}

/// With GnuPG, in a folder of its own.
#[test]
#[ignore = "needs gpg"]
fn gnupg_reads_main_key_subkey_and_revocation() {
    let gpg = crate::email::gpg::Gpg::new();
    let main = main_key(1);
    let (_, cert) = first(&main);
    gpg.run(&["--import"], main.armored().expect("armor").expose().as_bytes());
    gpg.run(&["--import"], cert.armored().expect("armor").as_bytes());
    let secret = gpg.run(&["--with-colons", "--list-secret-keys"], b"");
    assert!(secret.contains(&main.fingerprint().to_uppercase()), "{secret}");
    let listed = gpg.run(&["--with-colons", "--check-signatures"], b"");
    // both keys good, the main one certifies, the other one signs
    let field = |line: &str, n: usize| line.split(':').nth(n).unwrap_or_default().to_owned();
    let row = |listed: &str, kind: &str| listed.lines().find(|l| l.starts_with(kind)).expect("a row").to_owned();
    assert!(field(&row(&listed, "pub:"), 11).starts_with('c'), "{listed}");
    assert_eq!(field(&row(&listed, "sub:"), 11), "s", "{listed}");
    assert_eq!(listed.lines().filter(|l| l.starts_with("sig:!")).count(), 2, "{listed}");
    let revocation = revocation(&main, at(0.0)).expect("revocation");
    gpg.run(&["--import"], revocation.expose().as_bytes());
    let listed = gpg.run(&["--with-colons", "--list-keys"], b"");
    assert_eq!(field(&row(&listed, "pub:"), 1), "r", "{listed}");
}
