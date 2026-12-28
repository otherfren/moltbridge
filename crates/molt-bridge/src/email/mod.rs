//! Mail that only goes out: a signed message as bytes, the keys behind the signature, and the way to the
//! server. But for `smtp` and `connector` there is no clock and no network here, and but for `backup` and
//! `connector` no randomness: the caller hands them in.

mod backup;
mod build;
mod connector;
mod key;
mod sign;
mod smtp;
mod wkd;

#[cfg(test)]
mod gpg;

#[cfg(feature = "testing")]
pub(crate) use backup::Os;
pub use backup::{lock, unlock};
pub use build::{build, subject, Attachment, Letter};
pub use connector::{signs, Connector, Settings};
pub use key::{
    accept, certify, end, main, request, revocation, revoke, Cert, Changes, MainKey, Request, Shown, State, Subkey, FILE_MAX,
};
pub use sign::Signer;
pub use wkd::directory;
pub use smtp::{Answer, Fault, Limits, Mailer, Post, Sent, Step, Why};

/// Names what is wrong, never the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Broken {
    #[error("not a mail address in lower case")]
    Address,
    #[error("a mail header that cannot be sent as it is")]
    Header,
    #[error("a file name or type that cannot be sent as it is")]
    File,
    #[error("neither text nor file")]
    Empty,
    #[error("a subject line that is not `Subject: `, 1 to 200 characters and an empty line")]
    Subject,
    #[error("the closing line is not one line of 10 to 300 characters")]
    Closing,
    #[error("the finished mail does not hold what was signed")]
    Changed,
    #[error("not a key of this kind")]
    Key,
    #[error("the key belongs to another mailbox or another main key")]
    OtherKey,
    #[error("the main key was ended")]
    Ended,
    #[error("the signing key ran out, was revoked or is not valid yet")]
    RunOut,
    #[error("the clock is outside what a key can hold")]
    Clock,
    #[error("wrong passphrase, or not such a backup")]
    Backup,
}

/// As people read it, such as 27 Dec 2026.
pub fn day(at: std::time::SystemTime) -> String {
    let mut headers = lettre::message::header::Headers::new();
    headers.set(lettre::message::header::Date::from(at));
    // `Sun, 27 Dec 2026 10:00:00 +0000`
    headers.get_raw("Date").and_then(|d| d.get(5..16)).unwrap_or_default().to_owned()
}

/// As the node takes it: printable ASCII, lower case, one `@`, at most 254 bytes.
fn address(s: &str) -> Result<lettre::Address, Broken> {
    let plain = s.len() <= 254 && s.bytes().all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase());
    if !plain || s.bytes().filter(|b| *b == b'@').count() != 1 {
        return Err(Broken::Address);
    }
    s.parse().map_err(|_| Broken::Address)
}

/// One line that shows what it says: nothing in it breaks the line, turns the direction, or is taken
/// for an encoded word, which lettre passes on as it is.
fn line(s: &str, most: usize) -> bool {
    let turns = |c| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    (1..=most).contains(&s.chars().count()) && s.trim() == s && !s.contains("=?") && !s.chars().any(|c| c.is_control() || turns(c))
}

#[test]
fn a_day_is_shown_as_people_write_it() {
    let at = |s| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s);
    assert_eq!((day(at(1_800_000_000)), day(at(u32::MAX.into()))), ("15 Jan 2027".into(), "07 Feb 2106".into()));
}
