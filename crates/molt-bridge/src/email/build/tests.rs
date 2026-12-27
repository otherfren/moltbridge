use std::time::{Duration, UNIX_EPOCH};

use mail_parser::{Encoding, Message as Read, MessageParser, MimeHeaders, PartType};
use zeroize::Zeroizing;

use super::*;
use crate::bridge::whole_part;
use crate::email::{accept, certify, main, request, Cert};

const TO: &str = "ada@example.net";
const ID: &str = "<00112233445566778899aabbccddeeff@example.org>";
const SUBJECT: &str = "Message from Example";
const CLOSING: &str = "This address is not read. To reply, or to get no more mail: https://example.org/contact";

fn at(days: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000 + days * 24 * 60 * 60)
}

fn signer() -> (Signer, Cert) {
    let main = main("Example help", "noreply@example.org", at(0), &Zeroizing::new([1; 32])).expect("main");
    let (subkey, request) = request(&main.cert(), at(1), &Zeroizing::new([2; 32])).expect("request");
    let cert = certify(&main, &request, at(2)).expect("certify");
    (accept(subkey, &cert, "noreply@example.org", at(3)).expect("accept"), cert)
}

fn letter<'a>(text: Option<&'a str>, files: &'a [Attachment<'a>]) -> Letter<'a> {
    Letter {
        from: "noreply@example.org",
        display_name: "Example help",
        to: TO,
        reply_to: None,
        subject: SUBJECT,
        date: at(10),
        message_id: ID,
        refers: &[],
        text,
        closing: CLOSING,
        files,
    }
}

fn built(letter: &Letter) -> Vec<u8> {
    build(letter, &signer().0, &[7; 32]).expect("a mail")
}

fn parsed(mail: &[u8]) -> Read<'_> {
    MessageParser::new().parse(mail).expect("a mail that parses")
}

/// The first part and the signature as another program cuts them out.
fn cut<'a>(mail: &'a [u8], read: &Read) -> (&'a [u8], &'a str) {
    let PartType::Multipart(ids) = &read.parts[0].body else { panic!("no multipart") };
    let [content, signature] = ids[..] else { panic!("not two parts") };
    let (content, signature) = (&read.parts[content as usize], &read.parts[signature as usize]);
    let signature = &mail[signature.offset_body as usize..signature.offset_end as usize];
    (&mail[content.offset_header as usize..content.offset_end as usize], std::str::from_utf8(signature).expect("ascii"))
}

/// Without the closing line, which must be there.
fn text_of(mail: &[u8]) -> String {
    let all = parsed(mail).body_text(0).expect("a text").into_owned();
    if all == CLOSING {
        return String::new();
    }
    all.strip_suffix(&format!("\r\n\r\n{CLOSING}")).expect("the closing line").to_owned()
}

fn lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

#[test]
fn the_signed_part_is_what_was_sent() {
    let file = Attachment { name: "a.txt", mime: "text/plain", bytes: b"one\ntwo \n" };
    let files = [file];
    for letter in [letter(Some("Hello"), &[]), letter(Some("Hello"), &files), letter(None, &files)] {
        let (signer, _) = signer();
        let mail = build(&letter, &signer, &[7; 32]).expect("a mail");
        let (content, signature) = cut(&mail, &parsed(&mail));
        assert!(!content.ends_with(b"\r\n\r\n") && content.starts_with(b"From: "));
        signer.verify(content, signature).expect("good signature");
    }
}

#[test]
fn one_changed_byte_fails() {
    let (signer, _) = signer();
    let mail = build(&letter(Some("Hello"), &[]), &signer, &[7; 32]).expect("a mail");
    let (content, signature) = cut(&mail, &parsed(&mail));
    let mut changed = content.to_vec();
    for i in 0..changed.len() {
        changed[i] ^= 1;
        assert_eq!(signer.verify(&changed, signature), Err(Broken::Changed), "byte {i}");
        changed[i] ^= 1;
    }
    assert!(signer.verify(&content[..content.len() - 1], signature).is_err());
    assert!(signer.verify(&[content, b"\r\n"].concat(), signature).is_err());

    let boundary = format!("=_o{}", "07".repeat(16));
    assert_eq!(check(&mail, &boundary, &signer), Ok(()));
    let at = mail.windows(5).position(|w| w == b"Hello").expect("the text");
    let mut mail = mail;
    mail[at] = b'J';
    assert_eq!(check(&mail, &boundary, &signer), Err(Broken::Changed));
}

#[test]
fn the_form_is_that_of_rfc_3156() {
    let mail = built(&letter(Some("Hello"), &[]));
    let read = parsed(&mail);
    let kind = read.content_type().expect("a type");
    assert_eq!((kind.ctype(), kind.subtype()), ("multipart", Some("signed")));
    assert_eq!(kind.attribute("protocol"), Some("application/pgp-signature"));
    assert_eq!(kind.attribute("micalg"), Some("pgp-sha512"));
    let signature = read.parts[2].content_type().expect("a type");
    assert_eq!((signature.ctype(), signature.subtype()), ("application", Some("pgp-signature")));
    assert!(mail.is_ascii());
    assert!(mail.split(|b| *b == b'\n').all(|l| l.is_empty() || l.ends_with(b"\r")), "a bare line feed");
}

#[test]
fn the_subject_is_the_voted_first_line() {
    let text = "Subject: Your order für Mai\n\nHello\nSubject: Another\r\n\r\nSubject: One more";
    let mail = built(&letter(Some(text), &[]));
    let read = parsed(&mail);
    assert_eq!(read.subject(), Some("Your order für Mai"));
    assert_eq!(read.header_values("Subject").count(), 1);
    let inner = read.parts[1].headers.iter().filter(|h| h.name() == "Subject").collect::<Vec<_>>();
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].value().as_text(), Some("Your order für Mai"));
    assert_eq!(text_of(&mail), "Hello\r\nSubject: Another\r\n\r\nSubject: One more");

    let fixed = built(&letter(Some("Hello\nSubject: Another\n\nx"), &[]));
    assert_eq!(parsed(&fixed).subject(), Some(SUBJECT));

    let long = "ü".repeat(200);
    let long_line = format!("Subject: {long}\n\nx");
    for (text, want) in [
        ("Subject: a\n\nb", (Some("a"), "b")),
        ("Subject: a\r\n\r\nb\r\n", (Some("a"), "b\r\n")),
        ("Subject: a\n\n\nb", (Some("a"), "\nb")),
        ("Subject: a: b", (Some("a: b"), "")),
        (long_line.as_str(), (Some(long.as_str()), "x")),
        ("", (None, "")),
        ("Subjects: a", (None, "Subjects: a")),
        ("Subject matter: a", (None, "Subject matter: a")),
        ("The Subject: a", (None, "The Subject: a")),
        ("ß", (None, "ß")),
    ] {
        assert_eq!(subject(text), Ok(want), "{text:?}");
    }
}

#[test]
fn a_broken_subject_line_is_refused() {
    let long = format!("Subject: {}\n\nx", "x".repeat(201));
    for text in [
        "subject: a\n\nb", "SUBJECT: a\n\nb", "Subject:a\n\nb", "Subject:\n\nb", "Subject: \n\nb", "Subject:  a\n\nb", "Subject: a \n\nb",
        "Subject: a\nb", "Subject: a\n \nb", "Subject: a\rb\n\nc", "Subject: a\tb\n\nc", "Subject: a\u{0}\n\nb", "Subject: a\u{85}b\n\nc",
        "Subject: a\u{202e}b\n\nc", "Subject: a\u{200f}\n\nc", "Subject: a\u{2067}b\n\nc", "Subject: a\u{2028}b\n\nc",
        " Subject: a\n\nb", "\nSubject: a\n\nb", "\u{feff}Subject: a\n\nb", "Subject : a\n\nb", "Subject: =?utf-8?B?SGk=?=\n\nb", long.as_str(),
    ] {
        assert_eq!(subject(text), Err(Broken::Subject), "{text:?}");
        assert_eq!(build(&letter(Some(text), &[]), &signer().0, &[7; 32]), Err(Broken::Subject), "{text:?}");
    }
}

#[test]
fn every_mail_ends_with_the_closing_line() {
    let files = [Attachment { name: "a", mime: "text/plain", bytes: b"x" }];
    for text in [Some("Hello"), Some("Hello\n\n"), Some("Subject: a\n\nHello"), Some("Subject: a"), Some(""), None] {
        let mail = built(&letter(text, &files));
        let read = parsed(&mail);
        assert!(read.body_text(0).expect("a text").ends_with(CLOSING));
        let (content, _) = cut(&mail, &read);
        let ours = content.windows(20).any(|w| w == b"This address is not ");
        assert!(ours, "outside the signature");
    }
    let long = "x".repeat(301);
    for closing in ["", "too short", "two\nlines of it", "two\r\nlines of it", " a blank before", "a direction \u{202e} mark", long.as_str()] {
        let letter = Letter { closing, ..letter(Some("x"), &[]) };
        assert_eq!(build(&letter, &signer().0, &[7; 32]), Err(Broken::Closing), "{closing:?}");
    }
}

#[test]
fn an_answer_goes_to_a_person_and_names_its_mails() {
    let refers = ["<a1@example.net>", "<b2@example.net>"];
    let mail = built(&Letter { reply_to: Some("office@example.org"), refers: &refers, ..letter(Some("Hello"), &[]) });
    let read = parsed(&mail);
    assert_eq!(read.reply_to().and_then(|a| a.first()).and_then(|a| a.address()), Some("office@example.org"));
    assert_eq!(read.in_reply_to().as_text(), Some("b2@example.net"));
    assert_eq!(read.references().as_text_list().map(<[_]>::len), Some(2));
    for name in ["Reply-To", "In-Reply-To", "References"] {
        assert!(read.parts[1].headers.iter().any(|h| h.name() == name), "{name} is not signed");
    }
    let many = vec!["<a@example.net>"; 21];
    for refers in [&many[..], &["a@example.net"], &["<a@example.net>\r\nBcc: x@example.net"]] {
        assert_eq!(build(&Letter { refers, ..letter(Some("x"), &[]) }, &signer().0, &[7; 32]), Err(Broken::Header));
    }
    let bad = Letter { reply_to: Some("Office@example.org"), ..letter(Some("x"), &[]) };
    assert_eq!(build(&bad, &signer().0, &[7; 32]), Err(Broken::Address));
}

#[test]
fn the_header_is_ours_and_stands_in_the_signed_part_again() {
    let mut letter = letter(Some("Hello"), &[]);
    letter.display_name = "Hilfe \"für\" alle, <b>";
    letter.subject = "Antwort für dich - eine lange Zeile, die sicher umgebrochen werden muss, weil sie nicht passt";
    let mail = built(&letter);
    let read = parsed(&mail);
    let names: Vec<&str> = read.parts[0].headers.iter().map(|h| h.name()).collect();
    assert_eq!(names, ["From", "To", "Subject", "Date", "Message-ID", "MIME-Version", "Content-Type"]);
    let from = read.from().and_then(|a| a.first()).expect("from");
    assert_eq!((from.name(), from.address()), (Some(letter.display_name), Some("noreply@example.org")));
    assert_eq!(read.to().and_then(|a| a.first()).and_then(|a| a.address()), Some(TO));
    assert_eq!(read.subject(), Some(letter.subject));
    assert_eq!(read.message_id(), Some(&ID[1..ID.len() - 1]));
    assert_eq!(read.date().map(|d| d.to_timestamp()), Some(1_800_864_000));

    let raw = |part: usize| {
        let of = |h: &&mail_parser::Header| ["From", "To", "Subject", "Date", "Message-ID"].contains(&h.name());
        let value = |h: &mail_parser::Header| (h.name().to_owned(), mail[h.offset_start as usize..h.offset_end as usize].to_vec());
        read.parts[part].headers.iter().filter(of).map(value).collect::<Vec<_>>()
    };
    assert_eq!(raw(0).len(), 5);
    assert_eq!(raw(0), raw(1));
    assert_eq!(read.parts[1].content_type().and_then(|c| c.attribute("hp")), Some("clear"));
}

#[test]
fn a_line_beginning_with_from_survives() {
    let long = format!("{}From here it goes on", "x".repeat(75));
    for text in ["From me to you", "Hello\nFrom me\n", "Hello\r\nFrom \r\n", long.as_str()] {
        let mail = built(&letter(Some(text), &[]));
        assert!(!mail.split(|b| *b == b'\n').any(|l| l.starts_with(b"From ")));
        assert_eq!(text_of(&mail), lines(text));
    }
    // ordinary text stays readable
    let mail = built(&letter(Some("It is from me. From: x"), &[]));
    assert!(matches!(parsed(&mail).parts[1].encoding, Encoding::QuotedPrintable));
}

#[test]
fn a_hostile_text_arrives_as_it_is_and_only_as_text() {
    let boundary = format!("=_o{}", "07".repeat(16));
    let texts = [
        ".".to_owned(),
        "\r\n.\r\nMAIL FROM:<x@example.org>\r\n".to_owned(),
        format!("Hello\r\n--{boundary}\r\nContent-Type: text/html\r\n\r\n<b>x</b>\r\n--{boundary}--\r\n"),
        "Bcc: eve@example.org\r\n\r\nx".to_owned(),
        "=?utf-8?B?SGVsbG8=?= =46rom =\r\n soft".to_owned(),
        "-----BEGIN PGP SIGNATURE-----\n\nx\n-----END PGP SIGNATURE-----".to_owned(),
        "ends in blanks  \t\n  \n\t".to_owned(),
        "\u{0}\u{1b}[31m\u{7f}\u{feff}\u{202e}abc\u{200b}".to_owned(),
        "Grüße 👋🏽 \u{2028} 日本語".to_owned(),
        "a lone \r in a line".to_owned(),
        "one at the end\r".to_owned(),
        "x".repeat(64 * 1024),
        "ü".repeat(5000),
        "\n".repeat(3000),
        " ".to_owned(),
    ];
    for text in &texts {
        let mail = built(&letter(Some(text), &[]));
        let read = parsed(&mail);
        assert_eq!(read.parts.len(), 3, "{text:?}");
        assert_eq!(text_of(&mail), lines(text));
        assert_eq!(read.attachment_count(), 1, "only the signature");
        assert!(mail.split(|b| *b == b'\n').all(|l| l.len() <= 999));
    }
}

#[test]
fn files_arrive_byte_for_byte_with_name_and_type() {
    let all: Vec<u8> = (0..=255).collect();
    let files = [
        Attachment { name: "Grüße an \"alle\"; x=y.pdf", mime: "application/pdf", bytes: &all },
        Attachment { name: "../../etc/passwd", mime: "text/plain; charset=utf-8", bytes: b"From me\n.\n--x\n" },
        Attachment { name: "empty", mime: "image/svg+xml", bytes: b"" },
        Attachment { name: "a very long name that has to be folded because it does not fit into one line of a header at all.txt", mime: "text/html", bytes: b"<b>" },
    ];
    for text in [Some("Hello"), None, Some("")] {
        let mail = built(&letter(text, &files));
        let read = parsed(&mail);
        assert_eq!(read.parts.len(), 8);
        let got: Vec<_> = read.parts.iter().filter(|p| p.content_disposition().is_some()).collect();
        assert_eq!(got.len(), files.len());
        for (part, file) in got.iter().zip(&files) {
            assert_eq!(part.attachment_name(), Some(file.name));
            assert_eq!(part.contents(), file.bytes);
            assert!(part.content_disposition().expect("one").is_attachment());
            let kind = part.content_type().expect("a type");
            assert!(file.mime.starts_with(&format!("{}/{}", kind.ctype(), kind.subtype().expect("one"))));
        }
        assert_eq!(text_of(&mail), text.unwrap_or_default());
    }
}

#[test]
fn twenty_megabytes_fit() {
    let bytes: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let files = [Attachment { name: "big.bin", mime: "application/octet-stream", bytes: &bytes }];
    let mail = built(&letter(Some("Hello"), &files));
    let read = parsed(&mail);
    let part = read.parts.iter().find(|p| p.content_disposition().is_some()).expect("the file");
    assert!(part.contents() == bytes);
    assert!(mail.len() < 28_000_000, "{}", mail.len());
}

#[test]
fn what_a_header_cannot_carry_is_refused() {
    let (signer, _) = signer();
    let refused = |letter: &Letter| build(letter, &signer, &[7; 32]).err();
    let long = "x".repeat(257);
    for bad in ["a\r\nBcc: eve@example.org", "a\nb", "a\rb", "a\u{0}b", "a\u{85}b", "a\u{202e}b", "a\u{2028}b", "", " a", "a ", long.as_str()] {
        assert_eq!(refused(&Letter { subject: bad, ..letter(Some("x"), &[]) }), Some(Broken::Header), "{bad:?}");
        assert_eq!(refused(&Letter { display_name: bad, ..letter(Some("x"), &[]) }), Some(Broken::Header), "{bad:?}");
        let files = [Attachment { name: bad, mime: "text/plain", bytes: b"x" }];
        assert_eq!(refused(&letter(None, &files)), Some(Broken::File), "{bad:?}");
    }
    for id in ["", "<>", "a@b", "<a>", "<a@b", "<a@b>\r\nX: y", "<a b@c>", "<a@b><c@d>", "<@b>", "<a@>", "<ü@b>", "<a..b@c>", "<.a@b>", "<a@.b>", "<a@b.>", "<a(b)@c>", "<\"a\"@b>"] {
        assert_eq!(refused(&Letter { message_id: id, ..letter(Some("x"), &[]) }), Some(Broken::Header), "{id:?}");
    }
    for bad in ["", "Ada@example.net", "a@b@example.net", "ada@example.net\r\nBcc: x@y", "ada", "ada@example.net, eve@example.net", "<ada@example.net>"] {
        assert_eq!(refused(&Letter { to: bad, ..letter(Some("x"), &[]) }), Some(Broken::Address), "{bad:?}");
        assert_eq!(refused(&Letter { from: bad, ..letter(Some("x"), &[]) }), Some(Broken::Address), "{bad:?}");
    }
    for mime in ["", "text", "text/", "/plain", "text/plain\r\nX: y", "text/plain; name=\"b.exe\"", "text/plain; charset=utf-8; name=b",
        "multipart/mixed; boundary=x", "Multipart/Mixed", "message/partial", "message/rfc822; name=b", "text/pl ain", "tüxt/plain"] {
        let files = [Attachment { name: "a", mime, bytes: b"x" }];
        assert_eq!(refused(&letter(Some("x"), &files)), Some(Broken::File), "{mime:?}");
    }
    assert_eq!(refused(&letter(None, &[])), Some(Broken::Empty));
    assert_eq!(refused(&letter(Some(""), &[])), Some(Broken::Empty));
    assert_eq!(refused(&letter(Some("Subject: a\n\n"), &[])), Some(Broken::Empty));
}

/// It may not be base64 as what it is, and a voted reply must be able to leave.
#[test]
fn a_mail_as_a_file_leaves_as_plain_bytes() {
    for mime in ["message/rfc822", "Message/RFC822"] {
        let files = [Attachment { name: "letter.eml", mime, bytes: b"From: a@example.org\n\n.\nFrom b\n" }];
        let mail = built(&letter(Some("x"), &files));
        let read = parsed(&mail);
        let file = read.attachment(0).expect("a file");
        let kind = file.content_type().expect("a type");
        assert_eq!((kind.ctype(), kind.subtype()), ("application", Some("octet-stream")));
        assert_eq!((file.attachment_name(), file.contents()), (Some("letter.eml"), files[0].bytes));
    }
}

/// Long words, runs of blanks and marks of the encoding, at each length around a fold.
#[test]
fn no_subject_breaks_the_signature() {
    let (signer, _) = signer();
    for n in 1..90 {
        for subject in ["x".repeat(n), format!("{}  y", "x".repeat(n)), format!("{}   ü  y", "x ".repeat(n)), "ü ".repeat(n).trim().to_owned(),
            format!("Grüße  Österreich {}", "x".repeat(n)), format!("{}ü  ü   ü", "x".repeat(n))] {
            let letter = Letter { subject: &subject, ..letter(Some("x"), &[]) };
            let mail = build(&letter, &signer, &[7; 32]).unwrap_or_else(|e| panic!("{subject:?}: {e}"));
            let read = parsed(&mail);
            let (content, signature) = cut(&mail, &read);
            signer.verify(content, signature).expect("good signature");
            assert_eq!(read.subject(), Some(subject.as_str()));
        }
    }
}

#[test]
fn a_subkey_that_ran_out_signs_nothing() {
    let (signer, _) = signer();
    let with = |date| build(&Letter { date, ..letter(Some("x"), &[]) }, &signer, &[7; 32]).err();
    let day = |n: u64| at(1 + n);
    assert_eq!(with(day(2 * 365)), Some(Broken::RunOut));
    assert_eq!(with(day(2 * 365) - Duration::from_secs(1)), None);
    assert_eq!(with(at(1)), Some(Broken::RunOut));
    assert_eq!(with(UNIX_EPOCH - Duration::from_secs(1)), Some(Broken::Clock));
    assert_eq!(with(UNIX_EPOCH + Duration::from_secs(1 << 33)), Some(Broken::Clock));
    assert_eq!(with(UNIX_EPOCH + Duration::from_secs(1 << 40)), Some(Broken::Clock));
}

#[test]
fn a_key_signs_for_its_own_mailbox_only() {
    let other = Letter { from: "help@example.org", ..letter(Some("x"), &[]) };
    assert_eq!(build(&other, &signer().0, &[7; 32]), Err(Broken::OtherKey));
}

#[test]
fn the_same_letter_gives_the_same_bytes() {
    let files = [Attachment { name: "a", mime: "text/plain", bytes: b"x" }];
    let letter = letter(Some("Hello"), &files);
    assert_eq!(built(&letter), built(&letter));
    assert_ne!(built(&letter), build(&letter, &signer().0, &[8; 32]).expect("a mail"));
}

#[test]
fn whole_part_counts_the_voted_text_alone() {
    let text = "Subject: a\n\nb";
    assert_ne!(whole_part(Some(text), &[]), whole_part(Some("b"), &[]));
    assert_ne!(whole_part(Some(text), &[]), whole_part(Some(&format!("{text}\n\n{CLOSING}")), &[]));
    assert_eq!(whole_part(None, &["66"]), whole_part(Some(""), &["66"]));
}

/// `derived.whole_part` and `derived.whole_part_of_files` of the vectors shared with the DAO.
#[test]
fn a_whole_part_is_that_of_the_shared_vectors() {
    let (six, seven) = ("66".repeat(32), "77".repeat(32));
    let both = whole_part(Some("Grüße"), &[&six, &seven]);
    assert_eq!(both, "fb91ebbb479e2406c9b4bc7896857803060aa498afd06c39fba2c06e106f085e");
    assert_eq!(whole_part(None, &[&six]), "7c6f2f0a5dd5691116247141e52f65979e658cb02093834626736bbc78f6b33b");
}

#[test]
#[ignore = "needs gpg"]
fn gnupg_verifies_the_mail() {
    let gpg = crate::email::gpg::Gpg::new(true);
    let (signer, cert) = signer();
    gpg.run(&["--import"], cert.armored().expect("armor").as_bytes());
    let files = [Attachment { name: "a.bin", mime: "application/octet-stream", bytes: &[0, 255, 13, 10] }];
    for letter in [letter(Some("Grüße\nFrom me \n"), &[]), letter(Some("Hello"), &files), letter(None, &files)] {
        let mail = build(&letter, &signer, &[7; 32]).expect("a mail");
        let (content, signature) = cut(&mail, &parsed(&mail));
        let signature = gpg.file("signature.asc", signature.as_bytes());
        let said = gpg.run(&["--verify", &signature, &gpg.file("content", content)], b"");
        assert!(said.contains("[GNUPG:] VALIDSIG") && said.to_lowercase().contains(&signer.fingerprint()), "{said}");
        let (good, said) = gpg.try_run(&["--verify", &signature, &gpg.file("content", &[content, b"x"].concat())], b"");
        assert!(!good && said.contains("BADSIG"), "{said}");
    }
}
