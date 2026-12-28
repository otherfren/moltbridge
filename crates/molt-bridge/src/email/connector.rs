use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::{accept, address, build, line, Attachment, Broken, Cert, Fault, Letter, Mailer, Post, Signer, Step, Subkey, Why};
use crate::bridge::ActionView;
use crate::flow::bridge::{self as flow, Attempt, NoSend, Piece, Stopping};
use crate::store::mode::MailKey;
use crate::store::{Private, Store};

/// The operator's words and addresses, the same for every mail.
#[derive(Clone, Debug)]
pub struct Settings {
    /// As voted; the bridge stops if the DAO names another one.
    pub address: String,
    pub display_name: String,
    /// For a text that names none.
    pub subject: String,
    /// Says where to object.
    pub closing: String,
    pub reply_to: Option<String>,
    /// Where failure reports go, if not to the account.
    pub bounces: Option<String>,
}

impl Settings {
    /// The name of a setting no mail can be made with.
    pub fn wrong(&self) -> Option<&'static str> {
        let at = |a: &str| address(a).is_ok();
        [
            ("address", at(&self.address)),
            ("display_name", line(&self.display_name, 200)),
            ("subject", line(&self.subject, 200)),
            ("closing", line(&self.closing, 300) && self.closing.chars().count() >= 10),
            ("reply_to", self.reply_to.as_deref().is_none_or(at)),
            ("bounces", self.bounces.as_deref().is_none_or(at)),
        ].iter().find(|(_, good)| !good).map(|(name, _)| *name)
    }
}

const LOGIN: &str = "login refused - set the mailbox's password with new-token";
const NO_KEY: &str = "no signing key";
const RUN_OUT: &str = "the signing key ran out, was revoked or is not valid yet";
const ENDED: &str = "the main key was ended";
const OTHER_KEY: &str = "the signing key is not this mailbox's";
const CLOSING: &str = "the closing line is not one line of 10 to 300 characters";
const SETTINGS: &str = "the mail settings make no valid mail";
const BROKE: &str = "the mail server broke off 5 times, nothing was sent";

/// Seconds a recipient rests whom the server does not take now.
const LATER: u64 = 600;
/// Seconds between tries while the server cannot be used, doubled up to the second.
const PAUSE: (u64, u64) = (60, 900);

const OURSELVES: &str = "A mail to ourselves.";

fn signer(key: Option<&MailKey>, account: &str, now: SystemTime) -> Result<Signer, &'static str> {
    let key = key.ok_or(NO_KEY)?;
    let made = Subkey::from_stored(&key.subkey).and_then(|subkey| accept(subkey, &Cert::from_armored(&key.cert)?, account, now));
    made.map_err(|e| match e {
        Broken::RunOut | Broken::Clock => RUN_OUT,
        Broken::Ended => ENDED,
        _ => OTHER_KEY,
    })
}

fn written(
    s: &Settings, signer: &Signer, date: SystemTime, message_id: &str, to: &str, text: Option<&str>, files: &[Attachment],
) -> Result<Vec<u8>, Broken> {
    let mut random = [0; 32];
    getrandom::getrandom(&mut random).map_err(|_| Broken::Changed)?;
    let letter = Letter {
        from: &s.address, display_name: &s.display_name, to, reply_to: s.reply_to.as_deref(), subject: &s.subject,
        date, message_id, refers: &[], text, closing: &s.closing, files,
    };
    let bytes = build(&letter, signer, &random)?;
    Post::new(s.bounces.as_ref().unwrap_or(&s.address), to, &bytes)?;
    Ok(bytes)
}

/// Signs a mail that nobody gets. The second in which the key ends.
pub fn signs(key: Option<&MailKey>, s: &Settings, now: SystemTime) -> Result<u32, &'static str> {
    let signer = signer(key, &s.address, now)?;
    written(s, &signer, now, "<check@localhost>", &s.address, Some(OURSELVES), &[]).map_err(|_| SETTINGS)?;
    Ok(signer.until())
}

/// The way out of an email bot: every reply is one signed mail.
pub struct Connector {
    store: Arc<Store>,
    settings: Settings,
    mailer: Mailer,
    /// Tries in a row that did not get through to the server, since when, and the last fault.
    trouble: Mutex<Option<(u32, Instant, Fault)>>,
    clock: fn() -> SystemTime,
}

/// Built, signed and checked.
pub struct Mail {
    to: String,
    bytes: Vec<u8>,
    message_id: String,
    by: Instant,
}

impl Connector {
    pub fn new(store: Arc<Store>, settings: Settings, mailer: Mailer) -> Connector {
        // what cannot be read here stops the bridge at its first round
        if store.bridge().is_ok_and(|b| b.credential_refused()) { mailer.set_refused(); }
        Connector { store, settings, mailer, trouble: Mutex::new(None), clock: SystemTime::now }
    }

    pub fn address(&self) -> &str {
        &self.settings.address
    }

    /// Another password, which the server took.
    pub fn set_password(&self, new: Private) {
        self.mailer.set_password(new);
        self.reached();
    }

    /// Since when no try gets through to the server, and why.
    pub fn trouble(&self) -> Option<(Duration, Fault)> {
        self.tries().as_ref().map(|(_, since, fault)| (since.elapsed(), *fault))
    }

    fn signer(&self) -> Result<Signer, &'static str> {
        let (key, _) = self.store.mail_keys().map_err(|_| NO_KEY)?;
        signer(key.as_ref(), &self.settings.address, (self.clock)())
    }

    fn mail(&self, to: &str, message_id: &str, text: Option<&str>, files: &[Attachment]) -> Result<Vec<u8>, NoSend> {
        if self.mailer.refused() { return Err(NoSend::Wait(LOGIN)); }
        let signer = self.signer().map_err(NoSend::Wait)?;
        let made = |to, text, files| written(&self.settings, &signer, (self.clock)(), message_id, to, text, files);
        made(to, text, files).map_err(|e| match made(&self.settings.address, Some(OURSELVES), &[]) {
            // the plainest mail there is cannot be made either: not this reply's fault
            Err(Broken::Closing) => NoSend::Wait(CLOSING),
            Err(Broken::RunOut | Broken::Clock) => NoSend::Wait(RUN_OUT),
            Err(_) => NoSend::Wait(SETTINGS),
            Ok(_) => NoSend::Refuse(match e {
                Broken::Subject => "subject line",
                Broken::File => "file name",
                Broken::Empty => "neither text nor file",
                Broken::Address => "address",
                _ => "cannot be sent as it is",
            }),
        })
    }

    fn message_id(&self, action: &str, part: u32) -> Result<String, NoSend> {
        self.store.bridge().and_then(|b| b.message_id(action, part)).map_err(|_| NoSend::Wait(SETTINGS))
    }

    fn tries(&self) -> std::sync::MutexGuard<'_, Option<(u32, Instant, Fault)>> {
        self.trouble.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reached(&self) {
        *self.tries() = None;
    }

    /// The server cannot be used now, whoever the mail is for.
    fn unreached(&self, fault: Fault) -> flow::Sent {
        let mut trouble = self.tries();
        let (tries, since) = trouble.map_or((0, Instant::now()), |(tries, since, _)| (tries, since));
        *trouble = Some((tries + 1, since, fault));
        flow::Sent::NotSent { wait: (PAUSE.0 << tries.min(4)).min(PAUSE.1) }
    }
}

impl flow::Connector for Connector {
    type Ready = Mail;

    /// The mail is built with one byte in place of each file: what fails here would fail at the end.
    fn check(&self, context: &str, v: &ActionView) -> Result<(), NoSend> {
        let files: Vec<_> = v.files.iter().map(|f| Attachment { name: f.name.expose(), mime: f.mime.expose(), bytes: b"x" }).collect();
        self.mail(context, &self.message_id(&v.action, 0)?, v.text.as_ref().map(Private::expose), &files).map(|_| ())
    }

    fn ready(&self, attempt: Attempt) -> Result<Mail, NoSend> {
        let Piece::Whole { text, files } = attempt.piece else { return Err(NoSend::Refuse("not one mail")) };
        let files: Vec<_> = files.iter().map(|(f, bytes)| Attachment { name: f.name.expose(), mime: f.mime.expose(), bytes }).collect();
        let message_id = self.message_id(&attempt.action, attempt.part)?;
        let to = attempt.context.expose().to_owned();
        let bytes = self.mail(&to, &message_id, text.as_ref().map(Private::expose), &files)?;
        Ok(Mail { to, bytes, message_id, by: attempt.by })
    }

    async fn send(&self, mail: Mail, stop: &Stopping) -> flow::Sent {
        let sender = self.settings.bounces.as_ref().unwrap_or(&self.settings.address);
        let Ok(post) = Post::new(sender, &mail.to, &mail.bytes) else {
            return flow::Sent::Refused { reason: "cannot be sent as it is", left: false };
        };
        let sent = self.mailer.send(&post.by(mail.by), stop.asked()).await;
        self.judge(sent, mail.message_id)
    }

    fn last_answer(&self) -> Option<Duration> {
        self.mailer.last_answer()
    }
}

impl Connector {
    fn judge(&self, sent: super::Sent, message_id: String) -> flow::Sent {
        use super::Sent;
        let said = match sent {
            Sent::Accepted => flow::Sent::Accepted { reference: message_id },
            Sent::Uncertain(_) => flow::Sent::Uncertain { reason: "no clear answer from the mail server" },
            Sent::Refused(fault) if fault.no_such_mailbox() => flow::Sent::Refused { reason: "no such mailbox", left: true },
            Sent::Refused(fault) => flow::Sent::Refused { left: false, reason: match fault.step {
                Step::Recipient => "the mail server refused the address",
                _ => "the mail server refused the mail",
            } },
            // `check` says so from now on
            Sent::LoginRefused(_) => {
                // a store that fails says so at the part's result
                if let Some(password) = self.mailer.refused_password() { let _ = self.store.credential_refused(&password); }
                flow::Sent::NotSent { wait: 0 }
            }
            Sent::NotSent(Fault { why: Why::Stopped, .. }) => return flow::Sent::NotSent { wait: 0 },
            Sent::NotSent(Fault { step: Step::Content, .. }) => flow::Sent::Broken { reason: BROKE },
            Sent::NotSent(Fault { step: Step::Recipient | Step::Data | Step::Verdict, why: Why::Answer(_) }) => flow::Sent::Later { wait: LATER },
            Sent::NotSent(fault) => return self.unreached(fault),
        };
        self.reached();
        said
    }
}

#[cfg(test)]
mod tests;
