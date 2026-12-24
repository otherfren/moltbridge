//! What to ask the door next, and what follows from its words. No I/O.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::{Call, Event, Pace};
use crate::consulate::{Entry, Error, Queue, RequestResult, Status};
use crate::flow::gate::{Gate, Poll, PAUSED_MAX};
use crate::store::{OutboxRecord, PartMark, RequestRecord, Unclaimed, NOBODY};

/// The door lists no more; what is missing from a full list may only be cut off.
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

pub(super) fn place(
    entry: &Entry,
    known: Option<&OutboxRecord>,
    request: Option<&RequestRecord>,
    noted: Option<Unclaimed>,
) -> Place {
    if let Some(o) = known {
        return match () {
            () if o.confirmed => Place::Confirm,
            () if o.parts.iter().any(|p| p.mark == PartMark::Dropped) => Place::Read,
            () => Place::Nothing,
        };
    }
    if matches!(entry, Entry::Message { about: None, .. }) {
        return Place::Unclaimed(Unclaimed::NoRequest);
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
    tasks: VecDeque<Task>,
    /// Per id: failures in a row, and no further try before then.
    pauses: HashMap<String, (u32, Instant)>,
    queue_failures: u32,
    /// Stored answers that hold although the queue does not list them.
    held: HashSet<String>,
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
            tasks: VecDeque::new(),
            pauses: HashMap::new(),
            queue_failures: 0,
            held: HashSet::new(),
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
        let listed = self.tasks.iter().find(|t| matches!(t, Task::Confirm { .. })).cloned();
        let mut sent = outgoing.iter().filter(|o| o.to_confirm()).peekable();
        match self.no_confirm.filter(|t| now < *t) {
            Some(until) if listed.is_some() || sent.peek().is_some() => later(until),
            Some(_) => {}
            None => {
                for o in sent {
                    match self.paused(&o.id, now) {
                        Some(until) => later(until),
                        None => return Step::Do(Task::Confirm { id: o.id.clone() }),
                    }
                }
                if let Some(task) = listed {
                    return Step::Do(task);
                }
            }
        }
        let task = self.tasks.iter().find(|t| !matches!(t, Task::Confirm { .. })).cloned();
        match self.due.filter(|t| task.is_none() && now < *t) {
            Some(due) => later(due),
            None => match gate.poll(Poll::Queue, now) {
                Err(until) => later(until),
                Ok(()) => return task.map_or(Step::Queue, Step::Do),
            },
        }
        Step::Wait(wait)
    }

    fn paused(&self, id: &str, now: Instant) -> Option<Instant> {
        self.pauses.get(id).map(|(_, until)| *until).filter(|until| now < *until)
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Takes a new list. `tasks`: what its entries need.
    pub fn listed(&mut self, q: &Queue, tasks: Vec<Task>, outgoing: &[OutboxRecord], now: Instant) -> Option<Event> {
        (self.down, self.queue_failures) = (0, 0);
        let on_it: HashSet<&str> = q.entries.iter().map(entry_id).collect();
        self.held.retain(|id| !on_it.contains(id.as_str()) && outgoing.iter().any(|o| o.id == *id));
        self.pauses.retain(|id, _| on_it.contains(id.as_str()) || outgoing.iter().any(|o| o.id == *id));
        let wait = q.poll_after.unwrap_or(self.pace.queue).clamp(self.pace.first, WAIT_MAX);
        let mut due = now + wait;
        let read: HashSet<String> = tasks.iter().filter_map(Task::request_id).map(str::to_owned).collect();
        let mut tasks = tasks;
        if q.entries.len() + q.unknown < LIST_MAX {
            let left = |o: &&OutboxRecord| {
                o.is_answer
                    && o.has_pending()
                    && !on_it.contains(o.id.as_str())
                    && !self.held.contains(&o.id)
                    && !read.contains(&o.request_id)
            };
            let check = |o: &OutboxRecord| Task::Check { request_id: o.request_id.clone(), id: o.id.clone() };
            tasks.extend(outgoing.iter().filter(left).map(check));
        }
        tasks.retain(|t| match self.paused(t.id(), now) {
            Some(until) => {
                due = due.min(until);
                false
            }
            None => true,
        });
        (self.tasks, self.due) = (tasks.into(), Some(due));
        let news = q.unknown > 0 && q.unknown != self.unreadable;
        self.unreadable = q.unknown;
        news.then_some(Event::Unreadable { entries: q.unknown })
    }

    /// The task went well. `holds`: need not be asked about again.
    pub fn done(&mut self, task: &Task, holds: bool) {
        self.down = 0;
        self.tasks.retain(|t| t != task);
        self.pauses.remove(task.id());
        if holds {
            self.held.insert(task.id().to_owned());
        }
    }

    /// Asks about it later, together with the queue. True the first time.
    pub fn put_off(&mut self, id: &str, at_least: Duration, now: Instant) -> (bool, Duration) {
        let failures = self.pauses.get(id).map_or(0, |(n, _)| *n) + 1;
        let pause = self.pace.backoff(failures).max(at_least);
        let until = now + pause;
        self.pauses.insert(id.to_owned(), (failures, until));
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id() != id);
        if self.tasks.len() < before {
            self.due = self.due.map(|due| due.min(until));
        }
        (failures == 1, pause)
    }

    /// `id`: what the call was about, if not the queue. `None`: said before.
    pub fn failed(
        &mut self,
        call: Call,
        id: Option<&str>,
        error: Error,
        (gate, key): (&Gate, u32),
        now: Instant,
    ) -> Option<Event> {
        if !matches!(error, Error::NotSent(_) | Error::Forbidden | Error::NotFound) {
            self.down = 0;
        }
        let told = |told: Duration, most| told.clamp(self.pace.first, most);
        let pause = match &error {
            Error::InvalidKey => return gate.refuse(key, now).then_some(Event::KeyRefused { generation: key }),
            Error::RateLimited(t) if call == Call::Confirm => {
                let pause = told(*t, WAIT_MAX);
                self.no_confirm = Some(now + pause);
                pause
            }
            Error::RateLimited(t) => {
                let pause = told(*t, WAIT_MAX);
                gate.hold(now + pause);
                pause
            }
            Error::Busy(t) => self.hold(told(*t, WAIT_MAX), gate, now),
            Error::Paused(t) => self.hold(told(*t, PAUSED_MAX), gate, now),
            // nothing is served here: that says nothing about the entry
            Error::NotSent(_) | Error::Forbidden | Error::NotFound => {
                self.down += 1;
                self.hold(self.pace.backoff(self.down), gate, now)
            }
            _ => {
                let at_least = match &error {
                    Error::NotSynced(t) | Error::Unknown { retry_after: Some(t), .. } => (*t).min(WAIT_MAX),
                    _ => Duration::ZERO,
                };
                match id {
                    Some(id) => self.put_off(id, at_least, now).1,
                    None => {
                        self.queue_failures += 1;
                        let pause = self.pace.backoff(self.queue_failures).max(at_least);
                        self.due = Some(now + pause);
                        pause
                    }
                }
            }
        };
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
            Task::Read { id, .. } | Task::ReadMessage { id } | Task::Check { id, .. } | Task::Confirm { id } => id,
        }
    }

    fn request_id(&self) -> Option<&str> {
        match self {
            Task::Read { request_id, .. } | Task::Check { request_id, .. } => Some(request_id),
            Task::ReadMessage { .. } | Task::Confirm { .. } => None,
        }
    }
}

pub(super) fn entry_id(e: &Entry) -> &str {
    match e {
        Entry::Answer { answer_id: id, .. } | Entry::Message { id, .. } => id,
    }
}
