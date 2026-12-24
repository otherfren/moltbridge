//! What to ask the door next, and what follows from its words. No I/O.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::{Call, Event, Pace};
use crate::consulate::{Entry, Error, Queue, RequestResult, Status};
use crate::flow::gate::{Gate, Pass, Poll, PAUSED_MAX};
use crate::store::{Note, OutboxRecord, PartMark, RequestRecord, TelegramId, Unclaimed, NOBODY};

/// The door lists no more, so a full list may be cut off.
pub(super) const LIST_MAX: usize = 256;
const WAIT_MAX: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Task {
    Read { request_id: String, id: String },
    ReadMessage { id: String },
    /// A stored answer that is not sent has left the queue: does it still hold?
    Check { request_id: String, id: String },
    /// Answers a report of ours, or was sent before and is listed again.
    Confirm { id: String },
    /// Nothing to ask: its request id may be on its way to the store.
    Unknown { id: String },
}

/// What an entry of the queue needs, and whom it may be for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Work {
    pub task: Task,
    pub of: Vec<TelegramId>,
}

/// What the sending has to know of the door's words in this run. By answer id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Standing {
    /// The door confirmed that they hold.
    pub good: HashSet<String>,
    /// It could not be asked for so long that later ones go ahead.
    pub passed: HashSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Queue,
    Do(Task),
    Wait(Option<Instant>),
}

/// What the store knows about an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Read,
    Confirm,
    Report,
    Nothing,
    Unclaimed(Unclaimed),
}

/// `about`: the request it names, or was found to name.
pub(super) fn place(
    entry: &Entry,
    known: Option<&OutboxRecord>,
    about: Option<&str>,
    request: Option<&RequestRecord>,
    noted: Option<&Note>,
) -> Place {
    if let Some(o) = known {
        return match () {
            // it is listed, so it holds again
            () if !o.holds || o.parts.iter().any(|p| p.mark == PartMark::Dropped) => Place::Read,
            () if o.confirmed => Place::Confirm,
            () => Place::Nothing,
        };
    }
    let noted = noted.map(|n| n.why);
    if matches!(entry, Entry::Message { .. }) && about.is_none() {
        return match noted {
            Some(Unclaimed::NoRequest) => Place::Unclaimed(Unclaimed::NoRequest),
            _ => Place::Read,
        };
    }
    match request {
        None => Place::Unclaimed(Unclaimed::UnknownRequest),
        Some(r) if r.chat_id == NOBODY => Place::Report,
        Some(_) if noted == Some(Unclaimed::NoText) => Place::Nothing,
        Some(_) => Place::Read,
    }
}

/// What the door says of a stored answer that left the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Holds {
    Yes,
    /// Another one took its place, see the result.
    Replaced,
    /// `open`: the members decide once more.
    No { open: bool },
}

pub(super) fn holds(id: &str, r: &RequestResult) -> Holds {
    match (&r.answer, r.request.status) {
        (Some(a), _) if a.id != id => Holds::Replaced,
        (_, Status::Answered) => Holds::Yes,
        (_, Status::Discarded | Status::Withdrawn) => Holds::No { open: false },
        (_, Status::Open | Status::CancelRequested | Status::Other) => Holds::No { open: true },
    }
}

#[derive(Clone, Copy, Debug)]
struct Trouble {
    /// In a row.
    failures: u32,
    /// From here on it holds its customer for `Pace::hold`. `None` while the door serves
    /// nobody else either.
    since: Option<Instant>,
    /// The last failure, and what the door had served by then.
    last: (Instant, u64),
    /// No further try before.
    until: Instant,
    /// The door no longer has it, so nobody waits for it.
    gone: bool,
}

impl Trouble {
    fn new(now: Instant, served: u64) -> Trouble {
        Trouble { failures: 0, since: None, last: (now, served), until: now, gone: false }
    }
}

/// All of it may be forgotten: after a restart the queue is read again.
#[derive(Debug)]
pub(super) struct Fetch {
    pace: Pace,
    /// Next look at the queue.
    due: Option<Instant>,
    /// No call before this.
    until: Option<Instant>,
    /// No confirmation before this.
    no_confirm: Option<Instant>,
    /// Calls in a row that found no door.
    down: u32,
    /// In the order of the queue.
    tasks: Vec<Work>,
    /// By [`Task::subject`].
    trouble: HashMap<String, Trouble>,
    /// Calls that went well.
    served: u64,
    /// The request a message is about, where only reading it told.
    about: HashMap<String, String>,
    queue_failures: u32,
    /// The queue was read in this run.
    seen: bool,
    /// The last call was a look at it: a due task goes first now.
    looked: bool,
    /// Customers whose request ids unknown entries may be waiting for.
    awaited: HashSet<TelegramId>,
    /// Since the last look the door named these, or gave them.
    listed: HashSet<String>,
    /// Stored answers that hold although the queue does not list them.
    checked: HashSet<String>,
    unreadable: usize,
}

impl Fetch {
    pub fn new(pace: Pace) -> Fetch {
        Fetch {
            pace,
            due: None,
            until: None,
            no_confirm: None,
            down: 0,
            tasks: Vec::new(),
            trouble: HashMap::new(),
            served: 0,
            about: HashMap::new(),
            queue_failures: 0,
            seen: false,
            looked: false,
            awaited: HashSet::new(),
            listed: HashSet::new(),
            checked: HashSet::new(),
            unreadable: 0,
        }
    }

    /// Counts the poll if it names one.
    pub fn next(&mut self, outgoing: &[OutboxRecord], gate: &Gate, now: Instant) -> Step {
        if let Some(until) = self.until.filter(|t| now < *t) {
            return Step::Wait(Some(until));
        }
        let mut wait: Option<Instant> = None;
        let mut later = |t: Instant| wait = Some(wait.map_or(t, |w| w.min(t)));
        // confirmations are no polls
        let sent = outgoing.iter().filter(|o| o.to_confirm()).map(|o| Task::Confirm { id: o.id.clone() });
        let listed = self.tasks.iter().map(|w| &w.task).filter(|t| matches!(t, Task::Confirm { .. })).cloned();
        for task in sent.chain(listed) {
            match self.no_confirm.filter(|t| now < *t).max(self.paused(task.subject(), now)) {
                Some(until) => later(until),
                None => return Step::Do(task),
            }
        }
        let task = self.task(now, &mut later);
        let step = match self.due.filter(|t| now < *t) {
            None if !self.looked || task.is_none() => Some(Step::Queue),
            due => {
                due.into_iter().for_each(&mut later);
                task.map(Step::Do)
            }
        };
        if let Some(step) = step {
            match gate.poll(Poll::Queue, now) {
                Err(until) => later(until),
                Ok(()) => {
                    self.looked = false;
                    return step;
                }
            }
        }
        Step::Wait(wait)
    }

    /// The first one that need not wait, be it for an earlier one of the same customer.
    fn task(&self, now: Instant, later: &mut impl FnMut(Instant)) -> Option<Task> {
        let mut held: HashSet<TelegramId> = HashSet::new();
        for Work { task, of } in &self.tasks {
            let reads = matches!(task, Task::Read { .. } | Task::ReadMessage { .. });
            if matches!(task, Task::Check { .. }) || (reads && !of.iter().any(|c| held.contains(c))) {
                match self.paused(task.subject(), now) {
                    Some(until) => later(until),
                    None => return Some(task.clone()),
                }
            }
            let trouble = self.trouble.get(task.subject());
            let waited_for = !trouble.is_some_and(|t| t.gone) && !self.is_overdue(task.subject(), now);
            if waited_for && (reads || matches!(task, Task::Unknown { .. })) {
                held.extend(of);
                trouble.and_then(|t| t.since).into_iter().for_each(|since| later(since + self.pace.hold));
            }
        }
        None
    }

    fn paused(&self, id: &str, now: Instant) -> Option<Instant> {
        self.trouble.get(id).map(|t| t.until).filter(|until| now < *until)
    }

    fn is_overdue(&self, id: &str, now: Instant) -> bool {
        self.trouble.get(id).and_then(|t| t.since).is_some_and(|since| now >= since + self.pace.hold)
    }

    pub fn standing(&self, outgoing: &[OutboxRecord], now: Instant) -> Standing {
        let mut s = Standing::default();
        for o in outgoing.iter().filter(|o| o.has_pending()) {
            // the door has no word for a withdrawn message, only for being there at all
            let good = if o.is_answer { self.holds(&o.id) } else { self.seen };
            if good {
                s.good.insert(o.id.clone());
            } else if self.is_overdue(&o.request_id, now) {
                s.passed.insert(o.id.clone());
            }
        }
        s
    }

    fn holds(&self, id: &str) -> bool {
        self.listed.contains(id) || self.checked.contains(id)
    }

    /// `submitting`: customers with a request whose id is not stored yet. Once one of them
    /// has none, the queue is read again: an unknown entry may be known now.
    pub fn submitting(&mut self, submitting: &[TelegramId]) {
        let before = self.awaited.len();
        self.awaited.retain(|c| submitting.contains(c));
        if self.awaited.len() < before {
            (self.due, self.looked) = (None, false);
        }
    }

    pub fn waits_for_a_request(&self) -> bool {
        !self.awaited.is_empty()
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Takes a new list. `tasks`: what its entries need.
    pub fn listed(&mut self, q: &Queue, tasks: Vec<Work>, outgoing: &[OutboxRecord], now: Instant) -> Option<Event> {
        (self.queue_failures, self.seen, self.looked) = (0, true, true);
        self.served();
        self.listed = q.entries.iter().map(|e| entry_id(e).to_owned()).collect();
        let is_out = |id: &str| outgoing.iter().any(|o| o.id == id);
        self.checked.retain(|id| !self.listed.contains(id) && is_out(id));
        let concerns = |s: &str| {
            let listed = |e: &Entry| entry_id(e) == s || matches!(e, Entry::Answer { request_id, .. } if request_id == s);
            q.entries.iter().any(listed) || outgoing.iter().any(|o| o.id == s || o.request_id == s)
        };
        self.trouble.retain(|s, _| concerns(s));
        self.about.retain(|id, _| self.listed.contains(id));
        self.due = Some(now + q.poll_after.unwrap_or(self.pace.queue).clamp(self.pace.first, WAIT_MAX));
        // an entry that was not there before is tried at once, whatever its request went through
        for t in tasks.iter().filter(|w| !self.tasks.contains(w)).map(|w| w.task.subject()) {
            if let Some(t) = self.trouble.get_mut(t) {
                (t.until, t.gone) = (now, false);
            }
        }
        self.tasks = tasks;
        for o in outgoing.iter().filter(|o| o.is_answer && o.has_pending()) {
            // reading the one that took its place tells as much
            if !self.holds(&o.id) && !self.tasks.iter().any(|w| w.task.request_id() == Some(&o.request_id)) {
                let task = Task::Check { request_id: o.request_id.clone(), id: o.id.clone() };
                self.tasks.push(Work { task, of: vec![o.chat_id] });
            }
        }
        self.awaited.clear();
        for w in self.tasks.iter().filter(|w| matches!(w.task, Task::Unknown { .. })) {
            self.awaited.extend(&w.of);
            let t = self.trouble.entry(w.task.id().to_owned()).or_insert(Trouble::new(now, self.served));
            t.since.get_or_insert(now);
        }
        let news = q.unknown > 0 && q.unknown != self.unreadable;
        self.unreadable = q.unknown;
        news.then_some(Event::Unreadable { entries: q.unknown })
    }

    fn served(&mut self) {
        self.down = 0;
        self.served += 1;
    }

    /// The task went well.
    pub fn done(&mut self, task: &Task) {
        self.served();
        self.tasks.retain(|w| w.task != *task);
        self.trouble.remove(task.subject());
    }

    /// The result names a newer answer than the queue did. Its place is where the queue
    /// lists it: behind all that is listed now.
    pub fn replaced(&mut self, task: &Task, now: Instant) {
        self.gone(task, now);
        (self.due, self.looked) = (None, false);
    }

    /// Reading the message told what it is about, but no such request is stored yet. It
    /// holds `of`, whose request ids may be on their way.
    pub fn learned(&mut self, id: &str, about: String, of: Vec<TelegramId>, now: Instant) {
        self.served();
        self.about.insert(id.to_owned(), about);
        self.awaited.extend(&of);
        let t = self.trouble.entry(id.to_owned()).or_insert(Trouble::new(now, self.served));
        t.since.get_or_insert(now);
        let read = Task::ReadMessage { id: id.to_owned() };
        if let Some(w) = self.tasks.iter_mut().find(|w| w.task == read) {
            *w = Work { task: Task::Unknown { id: id.to_owned() }, of };
        }
    }

    pub fn about(&self, id: &str) -> Option<&str> {
        self.about.get(id).map(String::as_str)
    }

    /// The door gave this answer as the one that holds.
    pub fn read(&mut self, id: &str) {
        self.listed.insert(id.to_owned());
    }

    /// It holds and need not be asked about again.
    pub fn checked(&mut self, id: &str) {
        self.checked.insert(id.to_owned());
    }

    /// What was read turned out to need no more than this.
    pub fn confirm(&mut self, id: &str) {
        self.tasks.push(Work { task: Task::Confirm { id: id.to_owned() }, of: Vec::new() });
    }

    /// The door no longer has it; asked again later. True the first time.
    pub fn gone(&mut self, task: &Task, now: Instant) -> bool {
        self.served();
        self.put_off(task, self.pace.first, false, now);
        self.trouble.get_mut(task.subject()).is_some_and(|t| {
            t.since = None;
            !std::mem::replace(&mut t.gone, true)
        })
    }

    /// Tries it again after the pause, which this returns. `wide`: the door may refuse all
    /// calls like this one. Time in which it served no other does not count for the hold.
    fn put_off(&mut self, task: &Task, at_least: Duration, wide: bool, now: Instant) -> Duration {
        let t = self.trouble.entry(task.subject().to_owned()).or_insert(Trouble::new(now, self.served));
        let (last, served) = std::mem::replace(&mut t.last, (now, self.served));
        if !wide {
            t.since.get_or_insert(now);
        } else if served == self.served {
            t.since = t.since.map(|since| since + (now - last));
        } else {
            t.since.get_or_insert(last);
        }
        t.failures += 1;
        let pause = self.pace.backoff(t.failures).max(at_least);
        t.until = now + pause;
        pause
    }

    /// `task`: what the call was about, if not the queue. `None`: said before.
    pub fn failed(
        &mut self,
        call: Call,
        task: Option<&Task>,
        error: Error,
        pass: &Pass,
        now: Instant,
    ) -> Option<Event> {
        if !matches!(error, Error::NotSent(_) | Error::Forbidden | Error::NotFound) {
            self.down = 0;
        }
        let told = |told: Duration, most| told.clamp(self.pace.first, most);
        let pause = match &error {
            Error::InvalidKey => return pass.refused(now).then_some(Event::KeyRefused { generation: pass.generation }),
            Error::RateLimited(t) if call == Call::Confirm => {
                let pause = told(*t, WAIT_MAX);
                self.no_confirm = Some(now + pause);
                return Some(Event::DoorFailed { call, error, pause });
            }
            Error::RateLimited(t) => {
                let pause = told(*t, WAIT_MAX);
                pass.gate.hold(now + pause);
                pause
            }
            Error::Busy(t) => self.hold(told(*t, WAIT_MAX), pass.gate, now),
            Error::Paused(t) => self.hold(told(*t, PAUSED_MAX), pass.gate, now),
            // nothing is served here
            Error::NotSent(_) | Error::Forbidden | Error::NotFound => {
                self.down += 1;
                self.hold(self.pace.backoff(self.down), pass.gate, now)
            }
            _ => {
                let at_least = match &error {
                    Error::NotSynced(t) | Error::Unknown { retry_after: Some(t), .. } => (*t).min(WAIT_MAX),
                    _ => Duration::ZERO,
                };
                let pause = match task {
                    Some(task) => self.put_off(task, at_least, false, now),
                    None => {
                        self.queue_failures += 1;
                        let pause = self.pace.backoff(self.queue_failures).max(at_least);
                        self.due = Some(now + pause);
                        pause
                    }
                };
                return Some(Event::DoorFailed { call, error, pause });
            }
        };
        // others go first then: it may be the only one refused
        if let Some(task) = task {
            self.put_off(task, pause + self.pace.first, true, now);
        }
        Some(Event::DoorFailed { call, error, pause })
    }

    fn hold(&mut self, pause: Duration, gate: &Gate, now: Instant) -> Duration {
        self.until = Some(now + pause);
        gate.hold(now + pause);
        pause
    }
}

impl Task {
    pub fn id(&self) -> &str {
        match self {
            Task::Read { id, .. }
            | Task::ReadMessage { id }
            | Task::Check { id, .. }
            | Task::Confirm { id }
            | Task::Unknown { id } => id,
        }
    }

    /// What a failure is about: the request, whichever answer the queue names next.
    fn subject(&self) -> &str {
        self.request_id().unwrap_or(self.id())
    }

    fn request_id(&self) -> Option<&str> {
        match self {
            Task::Read { request_id, .. } | Task::Check { request_id, .. } => Some(request_id),
            Task::ReadMessage { .. } | Task::Confirm { .. } | Task::Unknown { .. } => None,
        }
    }
}

pub(super) fn entry_id(e: &Entry) -> &str {
    match e {
        Entry::Answer { answer_id: id, .. } | Entry::Message { id, .. } => id,
    }
}
