use super::*;
use crate::bridge::{ActionView, DeliveryState as S, File, Step, FILE_OUT_MAX};
use crate::store::mode::Standing;
use crate::store::Private;

/// What became of one part at the messenger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// With the messenger's id of the message.
    Accepted { reference: String },
    /// Taken and refused for good. `left`: the customer no longer takes messages of the bot.
    Refused { reason: &'static str, left: bool },
    /// Surely not sent; no try before `wait` seconds are over.
    NotSent { wait: u64 },
    Uncertain { reason: &'static str },
}

/// What came of asking the messenger for a customer's file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got {
    Bytes(Vec<u8>),
    /// It will not be had: the event goes without it, for this reason.
    Never(&'static str),
    /// No try before `wait` seconds are over.
    NotNow { wait: u64 },
}

/// The one way out to customers, and the way their files come in.
#[allow(async_fn_in_trait)]
pub trait Messenger {
    /// `answers`: the messenger's id of the customer's message this text replies to.
    async fn send(&self, context: &str, text: &str, answers: Option<&str>) -> Sent;
    /// A file under its name, without a caption.
    async fn send_file(&self, context: &str, file: &File, bytes: Vec<u8>, answers: Option<&str>) -> Sent;
    /// The bytes of a customer's file by the messenger's reference, cut off at `max`. Where it takes more
    /// than one call, none begins once `stopped` says so.
    async fn fetch(&self, reference: &str, max: u64, stopped: &dyn Fn() -> bool) -> Got;
}

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// The look before a part says whose bot it is now: under another machine nothing leaves and nothing begins.
    pub(super) fn other_machine(&mut self, v: &ActionView, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let own = self.key.public();
        if v.machine.as_ref().is_some_and(|named| named.as_deref() != Some(own.as_str())) {
            self.former = true;
            self.replaced = v.machine.iter().flatten().next().is_some();
            // at once: no round may come after this one
            if self.replaced { self.store.drop_waiting()?; }
            self.kept = None;
            self.store.unlisted("another machine is named");
            report(Event::Odd { what: "bot", why: "another machine is named" });
        }
        Ok(self.former)
    }

    /// `v` is the DAO's word of this moment: no part leaves on an older one.
    pub(super) async fn step(
        &mut self, d: &Standing, v: &ActionView, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
    ) -> Result<bool, Halt> {
        // a view without the beginning is no leave, for an end either
        if d.owes || d.stopped || d.idle || v.state != S::Begun || v.parts.is_none() {
            self.unkeep(&d.action);
            return Ok(false);
        }
        if d.complete {
            return Ok(soft(self.store.end_delivery(&d.action, Step::Done, now), "end", report)?.is_some());
        }
        let Some(part) = d.next.filter(|n| v.stop.is_none() && v.next == Some(*n)) else {
            // the look says no: a file kept for it is dropped, and fetched again when its part may leave
            self.unkeep(&d.action);
            return Ok(false);
        };
        if self.messenger_until > now || self.stopping.get() { return Ok(false); }
        let file = if d.file { soft(self.store.part_file(v, part, now), "part", report)?.flatten() } else { None };
        let answers = v.answers.last().filter(|_| part == 0).map(String::as_str);
        let asked = std::time::Instant::now();
        let sent = if let Some(file) = file {
            let kept = self.kept.take().and_then(|k| k.of(&v.action, part, &file.sha256));
            let later;
            let (v, now, bytes) = match kept {
                // this look came after the fetch
                Some(k) => (v, now, k.bytes),
                None => {
                    let bytes = match self.fetch(&v.action, &file, now, calls, report).await? {
                        Fetched::Bytes(bytes) => bytes,
                        Fetched::Never(reason) => {
                            // told for each file, so the members read why it did not arrive
                            if soft(self.store.refuse_file(v, part, reason, now), "part", report)?.is_none() { return Ok(false); }
                            report(Event::Part { action: d.action.clone(), part, result: "refused" });
                            return Ok(true);
                        }
                        Fetched::NotNow => return Ok(false),
                    };
                    // the fetch may have taken long, and no part leaves on an older word: without a look left,
                    // as after a stop, the file waits for the next one
                    if !self.check(calls) {
                        self.kept = Some(Kept { action: v.action.clone(), part, sha256: file.sha256.clone(), bytes });
                        self.starved = true;
                        return Ok(false);
                    }
                    let told = self.dao.action(&d.action).await;
                    later = match self.heard(&d.action, told, now) {
                        Ok(v) => v,
                        Err(b::Error::Refused(No::NotFound)) => return Ok(false),
                        Err(e) => return Err(Halt::Dao(e)),
                    };
                    if self.other_machine(&later, report)? { return Ok(false); }
                    // a stop during that look: it was the call under way, and no part follows it
                    if self.stopping.get() { return Ok(false); }
                    let now = now.saturating_add(asked.elapsed().as_secs());
                    if soft(self.store.delivery_results(&later, now), "action", report)?.is_none() {
                        return Ok(false);
                    }
                    (&later, now, bytes)
                }
            };
            let Some(context) = soft(self.store.send_file(v, part, now), "part", report)? else { return Ok(false) };
            let answers = v.answers.last().filter(|_| part == 0).map(String::as_str);
            self.messenger.send_file(context.expose(), &file, bytes, answers).await
        } else {
            let Some((context, text)) = soft(self.store.send_part(v, part, now), "part", report)? else { return Ok(false) };
            self.messenger.send(context.expose(), text.expose(), answers).await
        };
        // `now` is the time of the look; the answer may have been long in coming
        let at = now.saturating_add(asked.elapsed().as_secs());
        let result = match sent {
            Sent::Accepted { reference } => {
                self.store.part_result(&d.action, Step::Accepted { part, reference }, at)?;
                "accepted"
            }
            Sent::Refused { reason, left: true } => {
                self.store.part_refused_left(&d.action, part, Private::new(reason), at)?;
                "refused"
            }
            Sent::Refused { reason, left: false } => {
                self.store.part_result(&d.action, Step::Refused { part, reason: Private::new(reason) }, at)?;
                "refused"
            }
            Sent::Uncertain { reason } => {
                self.store.part_result(&d.action, Step::Uncertain { part, reason: Private::new(reason) }, at)?;
                "uncertain"
            }
            Sent::NotSent { wait } => {
                self.store.part_not_sent(&d.action, part, at)?;
                // a second more for the parts of seconds not counted
                self.messenger_until = at.saturating_add(wait).saturating_add(1);
                "not_sent"
            }
        };
        report(Event::Part { action: d.action.clone(), part, result });
        Ok(result != "not_sent")
    }

    /// A file kept for this reply is no longer waited for.
    pub(super) fn unkeep(&mut self, action: &str) {
        if self.kept.as_ref().is_some_and(|k| k.action == action) { self.kept = None; }
    }

    /// One file of a reply from the DAO, whole and checked. A call of the files' budget.
    pub(super) async fn fetch(
        &mut self, action: &str, file: &File, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
    ) -> Result<Fetched, Halt> {
        if file.size > FILE_OUT_MAX { return Ok(Fetched::Never("too large")); }
        // one file in memory: while one is kept for its look, no other is fetched
        let theirs = self.wanted && self.replied && calls.files < 2;
        if self.kept.is_some() || theirs || !self.file(calls) {
            self.starved = true;
            return Ok(Fetched::NotNow);
        }
        self.replied = true;
        let told = self.dao.file(action, &file.sha256, file.size).await;
        Ok(match self.heard(&file_key(action), told, now) {
            Ok(bytes) if file.holds(&bytes) => Fetched::Bytes(bytes),
            Ok(_) | Err(b::Error::Refused(No::TooLarge)) => Fetched::Never("not the file named"),
            Err(b::Error::Refused(No::NotFound)) => Fetched::Never("not found"),
            // the look that follows says why
            Err(b::Error::Refused(No::Stopped { .. })) => Fetched::NotNow,
            Err(e) => {
                item("file", action, e, report)?;
                Fetched::NotNow
            }
        })
    }
}

/// The one file of a reply fetched before a look was left for it.
pub(super) struct Kept {
    pub(super) action: String,
    pub(super) part: u32,
    pub(super) sha256: String,
    pub(super) bytes: Vec<u8>,
}

impl Kept {
    /// The bytes, for the reply, part and digest they were fetched for and for nothing else.
    pub(super) fn of(self, action: &str, part: u32, sha256: &str) -> Option<Self> {
        (self.action == action && self.part == part && self.sha256 == sha256).then_some(self)
    }
}

/// What came of asking the DAO for a file.
pub(super) enum Fetched {
    Bytes(Vec<u8>),
    /// It will never be had: the part is refused with this reason.
    Never(&'static str),
    NotNow,
}
