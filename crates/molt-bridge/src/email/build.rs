use std::time::SystemTime;

use email_encoding::headers::rfc2047;
use email_encoding::headers::writer::EmailWriter;
use lettre::message::header::{
    ContentTransferEncoding, ContentType, Date, From, Header, HeaderName, HeaderValue, InReplyTo, MessageId, References, ReplyTo, To,
};
use lettre::message::{
    Attachment as Part, Body, Mailbox, Mailboxes, Message, MessageBuilder, MultiPart, MultiPartBuilder, SinglePart, SinglePartBuilder,
};
use sha2::{Digest, Sha256};

use super::key::seconds;
use super::{address, line, Broken, Signer};
use crate::bridge::{fields, put};
use crate::store::hex;

pub struct Letter<'a> {
    /// The account the mail leaves from.
    pub from: &'a str,
    pub display_name: &'a str,
    pub to: &'a str,
    /// Where an answer goes that a person reads.
    pub reply_to: Option<&'a str>,
    /// For a text that names none.
    pub subject: &'a str,
    pub date: SystemTime,
    /// With its angle brackets.
    pub message_id: &'a str,
    /// The mails this one answers, the newest last, with their angle brackets.
    pub refers: &'a [&'a str],
    /// As voted, its subject line included.
    pub text: Option<&'a str>,
    /// Says where to object. The operator's words, not the DAO's: no part of `whole_part`.
    pub closing: &'a str,
    pub files: &'a [Attachment<'a>],
}

pub struct Attachment<'a> {
    pub name: &'a str,
    pub mime: &'a str,
    pub bytes: &'a [u8],
}

/// The digest of a reply that leaves as one message; `files` are their SHA-256 in hex.
pub fn whole_part(text: Option<&str>, files: &[&str]) -> String {
    let mut out = fields(&["molt-bridge-whole-part-v1", text.unwrap_or_default()]);
    put(&mut out, (files.len() as u32).to_le_bytes());
    for file in files {
        put(&mut out, file);
    }
    hex(&Sha256::digest(&out))
}

/// The subject a voted text names in its first line, and the text without it. What looks like such a
/// line and is none is refused: a typing mistake must not go out.
pub fn subject(text: &str) -> Result<(Option<&str>, &str), Broken> {
    let start = text.trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{feff}'));
    let meant = start.get(..7).is_some_and(|w| w.eq_ignore_ascii_case("subject")) && start[7..].trim_start().starts_with(':');
    if !meant {
        return Ok((None, text));
    }
    let cut = |s| match str::split_once(s, '\n') {
        Some((first, rest)) => (first.strip_suffix('\r').unwrap_or(first), rest),
        None => (s, ""),
    };
    let (first, rest) = cut(text);
    let (second, rest) = cut(rest);
    let named = first.strip_prefix("Subject: ").filter(|s| line(s, 200) && second.is_empty()).ok_or(Broken::Subject)?;
    Ok((Some(named), rest))
}

/// The mail as it goes on the wire, signed, and checked against these very bytes. It is held in memory
/// several times over: the caller bounds text and files.
pub fn build(letter: &Letter, signer: &Signer, random: &[u8; 32]) -> Result<Vec<u8>, Broken> {
    let (named, text) = subject(letter.text.unwrap_or_default())?;
    if text.is_empty() && letter.files.is_empty() {
        return Err(Broken::Empty);
    }
    if !line(letter.closing, 300) || letter.closing.chars().count() < 10 {
        return Err(Broken::Closing);
    }
    let text = if text.is_empty() { letter.closing.to_owned() } else { format!("{text}\r\n\r\n{}", letter.closing) };
    let head = Head::of(letter, named.unwrap_or(letter.subject))?;
    if letter.from != signer.account() {
        return Err(Broken::OtherKey);
    }
    // `_` and `=` side by side occur in no quoted-printable and no base64 body
    let inner = format!("=_i{}", hex(&random[..16]));
    let outer = format!("=_o{}", hex(&random[16..]));

    let signed = signed_part(&text, letter.files, &head, &inner)?;
    let mut content = signed.formatted();
    // the line break before a boundary belongs to the boundary (RFC 3156, section 5)
    if !content.ends_with(b"\r\n") {
        return Err(Broken::Changed);
    }
    content.truncate(content.len() - 2);
    if !unharmed_on_the_way(&content) {
        return Err(Broken::Header);
    }
    let signature = signer.sign(&content, letter.date)?;
    drop(content);

    let signature = SinglePart::builder()
        .header(ContentType::parse("application/pgp-signature; name=\"signature.asc\"").map_err(|_| Broken::Changed)?)
        .body(Body::new_with_encoding(signature, ContentTransferEncoding::SevenBit).map_err(|_| Broken::Changed)?);
    let whole = MultiPart::signed("application/pgp-signature".into(), "pgp-sha512".into()).boundary(outer.as_str());
    let whole = match signed {
        Signed::Text(part) => whole.singlepart(part),
        Signed::Files(part) => whole.multipart(part),
    };
    let message = head
        .on(Message::builder())
        .multipart(whole.singlepart(signature))
        .map_err(|_| Broken::Header)?;
    let bytes = message.formatted();
    check(&bytes, &outer, signer)?;
    Ok(bytes)
}

/// lettre's own encodes word by word, and blanks between two encoded words are lost.
#[derive(Clone)]
struct Subject(String);

impl Header for Subject {
    fn name() -> HeaderName {
        HeaderName::new_from_ascii_str("Subject")
    }

    fn parse(s: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Subject(s.to_owned()))
    }

    fn display(&self) -> HeaderValue {
        let plain = HeaderValue::new(Self::name(), self.0.clone());
        if self.0.is_ascii() && !self.0.contains("  ") {
            return plain;
        }
        let mut encoded = String::new();
        let written = rfc2047::encode(&self.0, &mut EmailWriter::new(&mut encoded, "Subject: ".len(), 0, false));
        // writing to a string does not fail
        if written.is_err() { plain } else { HeaderValue::dangerous_new_pre_encoded(Self::name(), self.0.clone(), encoded) }
    }
}

struct Head {
    from: From,
    to: To,
    reply_to: Option<ReplyTo>,
    subject: Subject,
    date: Date,
    id: MessageId,
    refers: Option<(InReplyTo, References)>,
}

impl Head {
    fn of(letter: &Letter, subject: &str) -> Result<Head, Broken> {
        let one = |name: Option<&str>, at| Ok(Mailboxes::from(Mailbox::new(name.map(str::to_owned), address(at)?)));
        let ids_fit = message_id(letter.message_id) && letter.refers.len() <= 20 && letter.refers.iter().all(|id| message_id(id));
        if !ids_fit || !line(letter.display_name, 200) || !line(subject, 200) {
            return Err(Broken::Header);
        }
        // lettre panics at a date before 1970 or after 9999
        seconds(letter.date)?;
        Ok(Head {
            from: From::from(one(Some(letter.display_name), letter.from)?),
            to: To::from(one(None, letter.to)?),
            reply_to: letter.reply_to.map(|at| one(None, at).map(ReplyTo::from)).transpose()?,
            subject: Subject(subject.to_owned()),
            date: Date::new(letter.date),
            id: MessageId::from(letter.message_id.to_owned()),
            refers: letter.refers.last().map(|last| (InReplyTo::from((*last).to_owned()), References::from(letter.refers.join(" ")))),
        })
    }

    fn on<T: Headed>(&self, to: T) -> T {
        let mut to = to.with(self.from.clone()).with(self.to.clone());
        if let Some(reply_to) = &self.reply_to {
            to = to.with(reply_to.clone());
        }
        to = to.with(self.subject.clone()).with(self.date).with(self.id.clone());
        match &self.refers {
            Some((newest, all)) => to.with(newest.clone()).with(all.clone()),
            None => to,
        }
    }
}

/// What lettre can set a header on.
trait Headed {
    fn with<H: Header>(self, header: H) -> Self;
}

macro_rules! headed {
    ($($name:ty),*) => {$(
        impl Headed for $name {
            fn with<H: Header>(self, header: H) -> Self {
                self.header(header)
            }
        }
    )*};
}
headed!(MessageBuilder, MultiPartBuilder, SinglePartBuilder);

fn message_id(id: &str) -> bool {
    let Some(id) = id.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else { return false };
    let atom = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b));
    let halves = id.split_once('@').is_some_and(|(a, b)| a.split('.').chain(b.split('.')).all(atom));
    halves && id.len() <= 248 && !id.contains("=?")
}

enum Signed {
    Text(SinglePart),
    Files(MultiPart),
}

impl Signed {
    fn formatted(&self) -> Vec<u8> {
        match self {
            Signed::Text(part) => part.formatted(),
            Signed::Files(part) => part.formatted(),
        }
    }
}

/// With copies of the header, marked as RFC 9788 wants them, so that they are signed too.
fn signed_part(text: &str, files: &[Attachment], head: &Head, boundary: &str) -> Result<Signed, Broken> {
    let kind = |s: &str| ContentType::parse(s).map_err(|_| Broken::Changed);
    let text = encoded(text)?;
    if files.is_empty() {
        let part = head.on(SinglePart::builder()).header(kind("text/plain; charset=utf-8; hp=\"clear\"")?);
        return Ok(Signed::Text(part.body(text)));
    }
    let mixed = kind(&format!("multipart/mixed; boundary=\"{boundary}\"; hp=\"clear\""))?;
    let mut mixed = head
        .on(MultiPart::builder())
        .header(mixed)
        .singlepart(SinglePart::builder().header(ContentType::TEXT_PLAIN).body(text));
    for file in files {
        if !line(file.name, 256) {
            return Err(Broken::File);
        }
        let body = Body::new_with_encoding(file.bytes.to_vec(), ContentTransferEncoding::Base64).map_err(|_| Broken::File)?;
        mixed = mixed.singlepart(Part::new(file.name.to_owned()).body(body, file_type(file.mime)?));
    }
    Ok(Signed::Files(mixed))
}

/// Seven bits always, and no line that a server on the way would change to `>From`.
fn encoded(text: &str) -> Result<Body, Broken> {
    let body = |how| Body::new_with_encoding(text.to_owned(), how).map_err(|_| Broken::Changed);
    let printable = body(ContentTransferEncoding::QuotedPrintable)?;
    if printable.as_ref().split(|b| *b == b'\n').any(|l| l.starts_with(b"From ")) {
        return body(ContentTransferEncoding::Base64);
    }
    Ok(printable)
}

/// The voted type. `multipart` and `message` may not be base64 (RFC 2045, section 6.4), and of the
/// parameters only the charset cannot contradict the voted name. A whole mail leaves as plain bytes.
fn file_type(mime: &str) -> Result<ContentType, Broken> {
    let token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b));
    let (kind, rest) = mime.split_once(';').unwrap_or((mime, ""));
    let (top, sub) = kind.trim().split_once('/').ok_or(Broken::File)?;
    let rest = rest.trim();
    let charset = rest.is_empty()
        || rest.split_once('=').is_some_and(|(k, v)| k.eq_ignore_ascii_case("charset") && token(v.trim_matches('"')));
    let letter = kind.trim().eq_ignore_ascii_case("message/rfc822");
    let composed = !letter && ["multipart", "message"].iter().any(|t| top.eq_ignore_ascii_case(t));
    if mime.len() > 256 || !token(top) || !token(sub) || !charset || composed {
        return Err(Broken::File);
    }
    ContentType::parse(if letter { "application/octet-stream" } else { mime }).map_err(|_| Broken::File)
}

/// RFC 3156, section 5, and the longest line of RFC 5322: else the signature breaks on the way.
fn unharmed_on_the_way(content: &[u8]) -> bool {
    content.is_ascii() && content.split(|b| *b == b'\n').all(|l| {
        let l = l.strip_suffix(b"\r").unwrap_or(l);
        l.len() <= 998 && !l.contains(&b'\r') && !l.ends_with(b" ") && !l.ends_with(b"\t") && !l.starts_with(b"From ")
    })
}

fn check(mail: &[u8], boundary: &str, signer: &Signer) -> Result<(), Broken> {
    let mail = std::str::from_utf8(mail).map_err(|_| Broken::Changed)?;
    let mark = format!("\r\n--{boundary}");
    let pieces: Vec<&str> = mail.split(mark.as_str()).collect();
    let [_, content, signature, "--\r\n"] = pieces[..] else { return Err(Broken::Changed) };
    let content = content.strip_prefix("\r\n").ok_or(Broken::Changed)?;
    let (_, signature) = signature.split_once("\r\n\r\n").ok_or(Broken::Changed)?;
    signer.verify(content.as_bytes(), signature)
}

#[cfg(test)]
mod tests;
