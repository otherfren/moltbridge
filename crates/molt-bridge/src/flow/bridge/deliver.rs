use std::time::Instant;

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
    /// Surely not sent, and nothing else leaves either before `wait` seconds are over.
    NotSent { wait: u64 },
    /// Surely not sent for a reason of this recipient: only this reply waits, an hour at most.
    Later { wait: u64 },
    /// Broke off with the whole reply on its way, and surely not sent. Each try carries all of it, so they are
    /// counted, and the last one refuses it with `reason`.
    Broken { reason: &'static str },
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

/// From the last look at the DAO to the word that hands the reply over: a stop or a block voted since is not known here.
pub const LEAVE: std::time::Duration = std::time::Duration::from_secs(120);

/// Seconds before another try when nothing says how long.
const AGAIN: u64 = 60;

/// What goes out as one message.
pub enum Piece {
    Text(Private),
    /// Under its name, without a caption.
    File { file: File, bytes: Vec<u8> },
    /// The whole reply, where the messenger takes it as one.
    Whole { text: Option<Private>, files: Vec<(File, Vec<u8>)> },
}

/// One part that is to leave.
pub struct Attempt {
    pub action: String,
    pub part: u32,
    /// The customer at the messenger.
    pub context: Private,
    /// The messenger's id of the customer's message this answers.
    pub answers: Option<String>,
    pub piece: Piece,
    /// A messenger that talks for long before it sends begins nothing after this.
    pub by: Instant,
}

/// Why something does not go, known without asking the messenger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoSend {
    /// The reply's fault: the part is refused, and the members read why.
    Refuse(&'static str),
    /// The bridge's fault: nothing begins or leaves until the operator has put it right.
    Wait(&'static str),
    /// Not known yet for this recipient: only this reply waits.
    Soon,
}

/// Whether the bridge is to stop. A copy says the same.
#[derive(Clone)]
pub struct Stop(tokio::sync::watch::Sender<bool>);

impl Default for Stop {
    fn default() -> Stop {
        Stop(tokio::sync::watch::channel(false).0)
    }
}

impl Stop {
    pub fn get(&self) -> bool {
        *self.0.borrow()
    }

    pub fn set(&self, stop: bool) {
        self.0.send_replace(stop);
    }

    /// Ends when the bridge is to stop.
    pub async fn asked(&self) {
        // this sender lives as long as the wait
        let _ = self.0.subscribe().wait_for(|stop| *stop).await;
    }
}

/// A messenger: the one way out to customers, and the way their files come in.
#[allow(async_fn_in_trait)]
pub trait Connector {
    /// What `send` takes.
    type Ready;
    /// Whether the reply could go to `context`, by its text and the names and sizes of its files. Asked before it
    /// begins and again before it leaves. No network.
    fn check(&self, _context: &str, _reply: &ActionView) -> Result<(), NoSend> { Ok(()) }
    /// Why no file ever goes to this messenger. None is fetched then, and its part is refused.
    fn no_files(&self) -> Option<&'static str> { None }
    /// All that can fail without the network. A whole reply is not marked as leaving before this is done.
    fn ready(&self, attempt: Attempt) -> Result<Self::Ready, NoSend>;
    /// The only call that sends. After `stop` it ends as soon as it is certain that nothing went.
    async fn send(&self, ready: Self::Ready, stop: &Stop) -> Sent;
    /// How long the send under way has waited for the messenger's last word, before which nobody can say whether it went.
    fn last_answer(&self) -> Option<std::time::Duration> { None }
    /// The bytes of a customer's file by the messenger's reference, cut off at `max`. Where it takes more
    /// than one call, none begins once `stopped` says so.
    async fn fetch(&self, _reference: &str, _max: u64, _stopped: &dyn Fn() -> bool) -> Got { Got::Never("not read") }
}

impl<D: Dao, M: Connector> Rounds<'_, D, M> {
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
        &mut self, d: &Standing, v: &ActionView, mut looked: Instant, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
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
        let answers = v.answers.last().filter(|_| part == 0).cloned();
        let attempt = |context, piece, looked: Instant| Attempt { action: d.action.clone(), part, context, answers, piece, by: looked + LEAVE };
        let (asked, began) = (Instant::now(), now);
        let file = if d.file && !self.whole { soft(self.store.part_file(v, part, now), "part", report)?.flatten() } else { None };
        let files = match file {
            Some(_) if self.messenger.no_files().is_some() => {
                let reason = self.messenger.no_files().unwrap_or_default();
                return self.refuse(v, part, reason, now, report);
            }
            Some(file) => vec![file],
            None if self.whole => {
                if soft(self.store.whole_ready(v, part, now), "part", report)?.is_none() { return Ok(false); }
                // by the sizes named, before anything is fetched
                if too_large(v) { return self.refuse(v, part, "too large", now, report); }
                match self.may(v, report)? {
                    Ok(()) => {}
                    Err(NoSend::Refuse(reason)) => return self.refuse(v, part, reason, now, report),
                    Err(NoSend::Wait(_) | NoSend::Soon) => {
                        self.unkeep(&d.action);
                        return Ok(false);
                    }
                }
                v.files.clone()
            }
            None => {
                let Some((context, text)) = soft(self.store.send_part(v, part, now), "part", report)? else { return Ok(false) };
                let sent = self.leave(attempt(context, Piece::Text(text), looked)).await;
                return self.went(d, part, sent, now.saturating_add(asked.elapsed().as_secs()), report);
            }
        };
        // what is kept for another reply stays, or two that collect would drop each other's files for ever
        let kept = self.kept.take_if(|k| k.action == v.action).and_then(|k| k.of(&v.action, part, files.iter().map(|f| f.sha256.as_str())));
        let mut had = kept.unwrap_or_default();
        let enough = had.len() == files.len();
        while let Some(file) = files.get(had.len()) {
            match self.fetch(&v.action, file, now, calls, report).await? {
                Fetched::Bytes(bytes) => had.push((file.sha256.clone(), bytes)),
                // told, so the members read why it did not arrive
                Fetched::Never(reason) => return self.refuse(v, part, reason, now, report),
                Fetched::NoCall => {
                    // what came stays for the round that has the next call
                    if !had.is_empty() { self.kept = Some(Kept { action: v.action.clone(), part, files: had }); }
                    return Ok(false);
                }
                Fetched::NotNow => return Ok(false),
            }
        }
        let later;
        // a look before the last fetch is no leave: the fetch may have taken long, and no part leaves on an older word
        let (v, now) = if enough { (v, now) } else {
            // without a look left, as after a stop, the files wait for the next one
            if !self.check(calls) {
                self.kept = Some(Kept { action: v.action.clone(), part, files: had });
                self.starved = true;
                return Ok(false);
            }
            looked = Instant::now();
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
            (&later, now)
        };
        // the files' digests are the DAO's of this look: a part whose files changed is refused by the store
        let mut files: Vec<_> = files.into_iter().zip(had.into_iter().map(|(_, bytes)| bytes)).collect();
        let sent = if self.whole {
            let Some(context) = soft(self.store.whole_ready(v, part, now), "part", report)? else { return Ok(false) };
            // all that can fail here is done before the part is marked: a kill meanwhile leaves no doubt
            let ready = match self.messenger.ready(attempt(context, Piece::Whole { text: v.text.clone(), files }, looked)) {
                Ok(ready) => ready,
                Err(NoSend::Refuse(reason)) => return self.refuse(v, part, reason, now, report),
                Err(no) => {
                    self.told_why(Some(no), report);
                    return Ok(false);
                }
            };
            if soft(self.store.send_file(v, part, now), "part", report)?.is_none() { return Ok(false); }
            self.messenger.send(ready, &self.stopping).await
        } else {
            let Some((file, bytes)) = files.pop() else { return Ok(false) };
            let Some(context) = soft(self.store.send_file(v, part, now), "part", report)? else { return Ok(false) };
            self.leave(attempt(context, Piece::File { file, bytes }, looked)).await
        };
        // the answer may have been long in coming
        self.went(d, part, sent, began.saturating_add(asked.elapsed().as_secs()), report)
    }

    /// What the messenger says of the reply before anything is fetched or begun. A fault of the bridge is told once.
    pub(super) fn may(&self, v: &ActionView, report: &mut impl FnMut(Event)) -> Result<Result<(), NoSend>, Halt> {
        // without a context the store refuses it anyway
        let Some(context) = self.store.context_of(&v.customer)? else { return Ok(Ok(())) };
        let said = self.messenger.check(context.expose(), v);
        self.told_why(said.err(), report);
        Ok(said)
    }

    fn told_why(&self, no: Option<NoSend>, report: &mut impl FnMut(Event)) {
        let why = if let Some(NoSend::Wait(why)) = no { Some(why) } else { None };
        if self.store.waits(why) { report(Event::Waits { why }); }
    }

    /// The part does not go, and the members read why.
    fn refuse(&mut self, v: &ActionView, part: u32, reason: &str, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        if soft(self.store.refuse_file(v, part, reason, now), "part", report)?.is_none() { return Ok(false); }
        report(Event::Part { action: v.action.clone(), part, result: "refused" });
        Ok(true)
    }

    /// A text or a file: marked as leaving, and nothing that could fail is left to do.
    async fn leave(&self, attempt: Attempt) -> Sent {
        match self.messenger.ready(attempt) {
            Ok(ready) => self.messenger.send(ready, &self.stopping).await,
            Err(NoSend::Refuse(reason)) => Sent::Refused { reason, left: false },
            Err(NoSend::Wait(_)) => Sent::NotSent { wait: AGAIN },
            Err(NoSend::Soon) => Sent::Later { wait: AGAIN },
        }
    }

    /// What became of the part is on disk before anything else is done.
    fn went(&mut self, d: &Standing, part: u32, sent: Sent, at: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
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
            Sent::Later { wait } => {
                self.store.part_later(&d.action, part, at.saturating_add(wait.min(b::WAIT_MAX)), at)?;
                "not_sent"
            }
            Sent::Broken { reason } => if self.store.part_broken(&d.action, part, reason, at)? { "refused" } else { "not_sent" },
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
            return Ok(Fetched::NoCall);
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

/// The files of a reply's next part that were fetched before a look, or the call for the next file, was left.
/// One, or for a whole reply its first ones.
pub(super) struct Kept {
    pub(super) action: String,
    pub(super) part: u32,
    /// Digest and bytes.
    pub(super) files: Vec<(String, Vec<u8>)>,
}

impl Kept {
    /// The files, for the reply and part they were fetched for, if they are the first ones of `named` in their order.
    pub(super) fn of<'f>(self, action: &str, part: u32, mut named: impl Iterator<Item = &'f str>) -> Option<Vec<(String, Vec<u8>)>> {
        let theirs = self.action == action && self.part == part && self.files.iter().all(|(sha256, _)| named.next() == Some(sha256));
        theirs.then_some(self.files)
    }
}

/// What came of asking the DAO for a file.
pub(super) enum Fetched {
    Bytes(Vec<u8>),
    /// It will never be had: the part is refused with this reason.
    Never(&'static str),
    /// No call or no turn for it in this round.
    NoCall,
    /// The DAO did not give it now.
    NotNow,
}

/// A reply that goes whole counts whole, by the sizes the DAO names.
pub(super) fn too_large(v: &ActionView) -> bool {
    let text = v.text.as_ref().map_or(0, |t| t.expose().len() as u64);
    v.files.iter().fold(text, |sum, f| sum.saturating_add(f.size)) > FILE_OUT_MAX
}
