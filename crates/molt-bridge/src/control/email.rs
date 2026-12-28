//! What an email bot is asked before anything is sent, by `setup` and by `doctor`.

use std::future::Future;
use std::time::{Duration, SystemTime};

use super::config::{Config, Email};
use super::{Done, Fail};
use crate::email::{self, Fault, Limits, Mailer, Step, Why};
use crate::net::Kind;
use crate::store::Private;

pub(super) const UNTRIED: &str = "never tried with a real mail server";
pub(super) const NEW_KEY: &str = "make a new one: pgp request";
pub(super) const OTHER_ADDRESS: &str = "The DAO voted another address for this bot than email.address.";
/// For `status` and `doctor`.
pub(super) const ONE_WAY: &str = "send only - nobody reads answers or failure reports here";

/// The section, if this version may run it.
pub(super) fn section(config: &Config) -> Done<&Email> {
    let e = config.email.as_ref().ok_or_else(|| Fail::operator("config: the section [email] is missing"))?;
    if !e.trial {
        return Err(Fail::operator(format!("This version cannot run a bot for email: {UNTRIED}. For a trial: trial = true under [email].")));
    }
    Ok(e)
}

/// The login, and the envelope of a mail to ourselves, which is never written.
pub(super) async fn sender_checked(config: &Config, password: &Private) -> Done<()> {
    let e = section(config)?;
    let mailer = asker(config, password)?;
    answer(mailer.check(e.settings.bounces.as_ref().unwrap_or(&e.settings.address))).await
}

/// For somebody who waits at the terminal.
pub(super) fn asker(config: &Config, password: &Private) -> Done<Mailer> {
    let step = Duration::from_secs(20);
    let mailer = config.mailer(password.clone()).map_err(|e| Fail::operator(format!("config: {e}")))?;
    Ok(mailer.limits(Limits { connect: step, answer: step, ..Limits::default() }))
}

pub(super) async fn answer(asked: impl Future<Output = Result<(), Fault>>) -> Done<()> {
    // shorter than the control socket waits
    let whole = tokio::time::timeout(Duration::from_secs(60), asked).await;
    whole.map_err(|_| Fail::new("mail server: deadline passed"))?.map_err(wrong)
}

/// How a signing key that ends at `until` stands.
pub(super) fn key_end(until: SystemTime, now: SystemTime) -> Done<String> {
    let ends = format!("ends on {}", email::day(until));
    if until < now + Duration::from_secs(30 * 86_400) { return Err(Fail::operator(format!("{ends} - {NEW_KEY}"))); }
    Ok(format!("signs, {ends}"))
}

fn wrong(fault: Fault) -> Fail {
    let refused = matches!(fault.why, Why::Answer(a) if a.code / 100 == 5);
    let text = match (fault.step, fault.why) {
        _ if fault.login_refused() => "The mail server does not take this password.".into(),
        _ if fault.no_such_mailbox() => "The mail server knows no mailbox for the failure reports: email.bounces, else email.address.".into(),
        (Step::Sender | Step::Recipient, _) if refused => format!("The mail server does not let this login send from the address: {fault}"),
        (_, Why::Net(Kind::Certificate)) => {
            "The mail server's certificate is refused: it needs the name in email.smtp, a public authority and a date in the future.".into()
        }
        (_, Why::Net(Kind::Version)) => "The mail server does not speak TLS 1.3, which is needed.".into(),
        (_, Why::Net(Kind::Handshake)) => {
            "No TLS at the mail server: email.smtp needs the port that is encrypted from the start, mostly 465.".into()
        }
        (_, Why::NoLogin) => "The mail server offers no login with a password.".into(),
        _ if refused => format!("mail server: {fault}"),
        _ => return Fail::new(format!("mail server: {fault}")),
    };
    Fail::operator(text)
}

/// What `setup` says at its end.
pub(super) fn next(e: &Email) -> String {
    format!(
        "No mail was sent. Without a signing key none leaves: make it with pgp request.\n\n\
         Write only to people who asked for it. Unwanted mail is forbidden in many places, and it makes\n\
         mail servers refuse everything from your domain.\n\
         This address cannot be answered. Name a way to object that a person reads, and take people out\n\
         on the same day. Every mail ends with your line:\n  {}",
        e.settings.closing
    )
}

#[test]
fn a_signing_key_is_missed_a_month_before_its_end() {
    let (end, day) = (SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000), Duration::from_secs(86_400));
    assert_eq!(key_end(end, end - 31 * day).ok().as_deref(), Some("signs, ends on 15 Jan 2027"));
    for now in [end - 29 * day, end + day] {
        assert_eq!(key_end(end, now).err().map(|e| e.text).as_deref(), Some("ends on 15 Jan 2027 - make a new one: pgp request"));
    }
}
