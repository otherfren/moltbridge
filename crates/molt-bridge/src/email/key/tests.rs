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
            let keys = |c: &SignedPublicKey| c.public_subkeys.iter().map(|s| s.key.fingerprint()).collect::<Vec<_>>();
            assert_eq!(keys(&read), keys(&cert.0), "byte {i}");
        }
        raw[i] ^= 1;
    }
}

/// What only the maker of the key could sign, and never does.
#[test]
fn a_key_of_another_form_is_refused() {
    let main = main_key(1);
    let (_, good) = first(&main);
    let key = &main.0.primary_key;
    let time = |years| seconds(at(years)).expect("time");
    let checked = |c: &SignedPublicKey| {
        let packets = PacketParser::new(&c.to_bytes().expect("bytes")[..]).collect::<Result<_, _>>().expect("packets");
        super::cert(packets).err()
    };
    let life = |secs| SubpacketData::KeyExpirationTime(ExpirationDuration::from_secs(NonZeroU32::new(secs).expect("not zero")));
    let flags = |certify, sign| {
        let mut flags = KeyFlags::default();
        flags.set_certify(certify);
        flags.set_sign(sign);
        SubpacketData::KeyFlags(flags)
    };
    let user = &good.0.details.users[0];
    let named = |typ, more| {
        let config = config(key, typ, time(0.1), more).expect("config");
        config.sign_certification(key, key.public_key(), &Password::empty(), Tag::UserId, &user.id).expect("sign")
    };
    let with_name = |signatures| {
        let mut other = good.0.clone();
        other.details.users[0].signatures = signatures;
        other
    };
    let subkey = &good.0.public_subkeys[0];
    let bound = |more: Vec<SubpacketData>| {
        let consent = SubpacketData::EmbeddedSignature(Box::new(first_consent(&good)));
        let all = [flags(false, true), consent].into_iter().chain(more).collect();
        let config = config(key, SignatureType::SubkeyBinding, time(0.2), all).expect("config");
        let mut other = good.0.clone();
        other.public_subkeys[0].signatures =
            vec![config.sign_subkey_binding(key, key.public_key(), &Password::empty(), &subkey.key).expect("sign")];
        other
    };
    let two_years = SUBKEY_LIFE.get();
    for as_we_make_it in [good.0.clone(), with_name(vec![named(SignatureType::CertPositive, vec![flags(true, false)])]), bound(vec![life(two_years)])] {
        assert_eq!(checked(&as_we_make_it), None);
    }

    let mut two_names = good.0.clone();
    two_names.details.users.push(user.clone());
    let mut twice = good.0.clone();
    twice.public_subkeys.push(subkey.clone());
    let short = SubpacketData::SignatureExpirationTime(ExpirationDuration::from_secs(NonZeroU32::new(DAY).expect("not zero")));
    for (what, other) in [
        ("name taken back", with_name(vec![user.signatures[0].clone(), named(SignatureType::CertRevocation, vec![])])),
        ("main key runs out", with_name(vec![named(SignatureType::CertPositive, vec![flags(true, false), life(DAY)])])),
        ("name of another kind", with_name(vec![named(SignatureType::CertGeneric, vec![flags(true, false)])])),
        ("name runs out", with_name(vec![named(SignatureType::CertPositive, vec![flags(true, false), short.clone()])])),
        ("main key signs", with_name(vec![named(SignatureType::CertPositive, vec![flags(true, true)])])),
        ("two names", two_names),
        ("subkey for ever", bound(vec![])),
        ("subkey for longer", bound(vec![life(two_years + 1)])),
        ("binding runs out", bound(vec![life(two_years), short])),
        ("subkey twice", twice),
    ] {
        assert_eq!(checked(&other), Some(Broken::Key), "{what}");
    }
}

/// Each binding is good by itself: with two of them it is the reader's choice which one counts.
#[test]
fn a_subkey_bound_twice_is_no_key() {
    let (_, good) = first(&main_key(1));
    let mut twice = good.0.clone();
    let bound = twice.public_subkeys[0].signatures[0].clone();
    twice.public_subkeys[0].signatures.push(bound);
    let checked = |c: &SignedPublicKey| {
        let packets = PacketParser::new(&c.to_bytes().expect("bytes")[..]).collect::<Result<_, _>>().expect("packets");
        super::cert(packets).err()
    };
    assert_eq!((checked(&good.0), checked(&twice)), (None, Some(Broken::Key)));
}

#[test]
fn a_request_out_of_its_time_is_refused() {
    let main = main_key(1);
    let (_, asked) = request(&main.cert(), at(0.1), &seed(4)).expect("request");
    assert_eq!(certify(&main, &asked, at(2.1)).err(), Some(Broken::RunOut));
    assert!(certify(&main, &asked, at(2.0)).is_ok());
    let (_, early) = request(&main.cert(), at(0.0) - Duration::from_secs(1), &seed(4)).expect("request");
    assert_eq!(certify(&main, &early, at(0.1)).err(), Some(Broken::Clock));
}

#[test]
fn a_consent_that_runs_out_is_none() {
    let main = main_key(1);
    let (subkey, good) = request(&main.cert(), at(0.1), &seed(4)).expect("request");
    let consent = |years, more| {
        let config = config(&subkey.key, SignatureType::KeyBinding, seconds(at(years)).expect("time"), more).expect("config");
        let signed = config.sign_primary_key_binding(&subkey.key, subkey.key.public_key(), &Password::empty(), main.0.primary_key.public_key());
        Request { cert: good.cert.clone(), subkey: good.subkey.clone(), consent: signed.expect("sign") }
    };
    let short = SubpacketData::SignatureExpirationTime(ExpirationDuration::from_secs(NonZeroU32::new(DAY).expect("not zero")));
    assert!(certify(&main, &consent(0.1, vec![]), at(0.2)).is_ok());
    for other in [consent(0.1, vec![short]), consent(0.15, vec![])] {
        assert_eq!(Request::from_armored(&other.armored().expect("armor")).err(), Some(Broken::Key));
        assert_eq!(certify(&main, &other, at(0.2)).err(), Some(Broken::Key));
        // and not in a finished key either
        let key = &main.0.primary_key;
        let binding = vec![
            SubpacketData::KeyFlags(super::flags(false)),
            SubpacketData::KeyExpirationTime(ExpirationDuration::from_secs(SUBKEY_LIFE)),
            SubpacketData::EmbeddedSignature(Box::new(other.consent.clone())),
        ];
        let config = config(key, SignatureType::SubkeyBinding, seconds(at(0.2)).expect("time"), binding).expect("config");
        let bound = config.sign_subkey_binding(key, key.public_key(), &Password::empty(), &other.subkey).expect("sign");
        let mut cert = main.cert();
        cert.0.public_subkeys.push(SignedPublicSubKey::new(other.subkey.clone(), vec![bound]));
        assert_eq!(Cert::from_armored(&cert.armored().expect("armor")).err(), Some(Broken::Key));
    }
}

/// The library reads the first block and says nothing about the rest: here, that the key was ended.
#[test]
fn a_file_is_one_block_and_nothing_else() {
    let main = main_key(1);
    let (_, cert) = first(&main);
    let (_, asked) = request(&cert, at(0.3), &seed(4)).expect("request");
    let ended = end(&cert, &revocation(&main, at(0.0)).expect("revocation")).expect("end").armored().expect("armor");
    let (public, secret, asked) = (cert.armored().expect("armor"), main.armored().expect("armor"), asked.armored().expect("armor"));
    let read = |around: &dyn Fn(&str) -> String| {
        [
            Cert::from_armored(&around(&public)).err(),
            Request::from_armored(&around(&asked)).err(),
            MainKey::from_armored(&Private::new(around(secret.expose()))).err(),
        ]
    };
    assert_eq!(read(&|text| format!("\r\n{text}\n \n")), [None; 3]);
    assert_eq!(read(&|text| format!("{text}{ended}")), [Some(Broken::Key); 3]);
    assert_eq!(read(&|text| format!("{text}more")), [Some(Broken::Key); 3]);
    assert_eq!(read(&|text| format!("Hello\n{text}")), [Some(Broken::Key); 3]);
    let comment = |n| move |text: &str| text.replacen("-----\n", &format!("-----\nComment: {}\n", "x".repeat(n)), 1);
    assert_eq!(read(&comment(10)), [None; 3]);
    assert_eq!(read(&comment(FILE_MAX)), [Some(Broken::Key); 3]);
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
    let (first, second) = (cert.0.fingerprint(), cert.0.public_subkeys[0].key.fingerprint());
    let consent = bound.embedded_signature().expect("the consent");
    for (s, maker, years) in [(&cert.0.details.users[0].signatures[0], &first, 0.0), (bound, &first, 0.2), (consent, &second, 0.1)] {
        assert_eq!(s.hash_alg(), Some(HashAlgorithm::Sha512));
        assert_eq!(s.issuer_fingerprint(), [maker]);
        assert_eq!(s.created().map(|t| t.as_secs()), Some(seconds(at(years)).expect("time")));
    }
    assert_eq!(bound.typ(), Some(SignatureType::SubkeyBinding));
}

/// With GnuPG, in a folder of its own.
#[test]
#[ignore = "needs gpg"]
fn gnupg_reads_main_key_subkey_and_revocation() {
    let gpg = crate::email::gpg::Gpg::new(true);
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

#[test]
fn every_subkey_is_shown_with_its_state() {
    let main = main_key(1);
    let (_, one) = first(&main);
    let (_, asked) = request(&one, at(1.0), &seed(3)).expect("request");
    let two = certify(&main, &asked, at(1.1)).expect("certify");
    let fp = one.signing(at(0.3)).expect("time").remove(0);
    let states = |cert: &Cert, now| cert_sent(cert).subkeys(at(now)).expect("time").iter().map(|s| s.state).collect::<Vec<_>>();
    assert_eq!(states(&two, 1.05), [State::Valid, State::Early]);
    assert_eq!(states(&two, 1.5), [State::Valid, State::Valid]);
    assert_eq!(states(&two, 2.5), [State::RunOut, State::Valid]);
    let shown = two.subkeys(at(1.5)).expect("time");
    assert_eq!((&shown[0].fingerprint, &shown[1].fingerprint), (&fp, &asked.fingerprint()));
    assert_eq!(shown[1].made, seconds(at(1.0)).expect("time"));
    assert_eq!(shown[1].runs_out - shown[1].made, 2 * YEAR as u32);

    let gone = revoke(&main, &two, &fp, at(1.2)).expect("revoke");
    assert_eq!(states(&gone, 1.5), [State::Revoked, State::Valid]);
    let first = &gone.subkeys(at(1.5)).expect("time")[0];
    assert_eq!((first.made, first.runs_out), (shown[0].made, shown[0].runs_out), "a revoked one still shows its time");
    let ended = end(&two, &revocation(&main, at(1.3)).expect("end")).expect("ended");
    assert_eq!(states(&ended, 1.5), [State::Revoked, State::Revoked]);
}

#[test]
fn what_an_old_request_forgets_is_named() {
    let main = main_key(1);
    let (_, one) = first(&main);
    let fp = one.signing(at(0.3)).expect("time").remove(0);
    let gone = revoke(&main, &one, &fp, at(0.4)).expect("revoke");
    let named = |new: &[&String], missing: &[&String], unrevoked: &[&String]| {
        let own = |list: &[&String]| list.iter().map(|s| (*s).clone()).collect();
        Changes { new: own(new), missing: own(missing), unrevoked: own(unrevoked) }
    };
    assert_eq!(one.since(&one), Ok(Changes::default()));
    assert_eq!(gone.since(&one), Ok(Changes::default()));
    assert_eq!(one.since(&main.cert()), Ok(named(&[&fp], &[], &[])));
    assert_eq!(main.cert().since(&one), Ok(named(&[], &[&fp], &[])));
    assert_eq!(one.since(&gone), Ok(named(&[], &[], &[&fp])));
    assert_eq!(one.since(&main_key(2).cert()), Err(Broken::OtherKey));
    let ended = end(&one, &revocation(&main, at(0.5)).expect("end")).expect("ended");
    assert_eq!(one.since(&ended), Err(Broken::Ended));
    assert_eq!(ended.since(&one), Ok(Changes::default()));
}

#[test]
fn a_public_key_that_could_not_be_read_again_is_not_written() {
    let main = main_key(1);
    let mut cert = main.cert();
    let mut n = 0u32;
    let last = loop {
        n += 1;
        assert!(n < 1000, "no end");
        let seed = Zeroizing::new(<sha2::Sha256 as sha2::Digest>::digest(n.to_le_bytes()).into());
        let (_, asked) = request(&cert, at(0.1), &seed).expect("request");
        cert = certify(&main, &asked, at(0.2)).expect("certify");
        match cert.armored() {
            Ok(text) => drop(Cert::from_armored(&text).expect("reads its own file")),
            Err(e) => break e,
        }
    };
    assert_eq!(last, Broken::Key);
    assert!(n > 50, "{n}");
}

/// Numbers with zeros in front are written shorter: 1 of 256 keys, and 1 of 128 signatures.
#[test]
fn every_key_comes_back_out_of_its_file() {
    let mut seeds: Vec<[u8; 32]> = (0..600u32).map(|n| <sha2::Sha256 as sha2::Digest>::digest(n.to_le_bytes()).into()).collect();
    for zeros in 1..4 {
        let mut seed = [7; 32];
        seed[..zeros].fill(0);
        seeds.push(seed);
        seed.reverse();
        seeds.push(seed);
    }
    for seed in seeds {
        let seed = Zeroizing::new(seed);
        let main = main("Example help", ACCOUNT, at(0.0), &seed).expect("a main key");
        let again = MainKey::from_armored(&main.armored().expect("armor")).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
        let end_of = revocation(&again, at(0.1)).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
        end(&cert_sent(&main.cert()), &end_of).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
        let (subkey, asked) = request(&main.cert(), at(0.1), &seed).expect("request");
        let subkey = Subkey::from_stored(&subkey.stored().expect("stored")).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
        let cert = certify(&again, &sent(&asked), at(0.2)).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
        accept(subkey, &cert_sent(&cert), ACCOUNT, at(0.3)).unwrap_or_else(|e| panic!("{seed:?}: {e}"));
    }
}
