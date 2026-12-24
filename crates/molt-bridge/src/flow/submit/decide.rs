//! What to do next, and what follows from the door's words. No I/O.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::consulate::{Accepted, Error, RequestStatus, Status};
use crate::flow::fair::{self, Item, Limits, Next, Place, Turns};
use crate::flow::gate::{Gate, Poll};
use crate::store::{Ended, IdempotencyKey, InboxRecord, InboxState, TelegramId};

/// Longer waits than the door ever asks for are cut to this.
const WAIT_MAX: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// First pause after a failure; doubles up to `longest`.
    pub first: Duration,
    pub longest: Duration,
    /// After `limit_open`, unless a request ends before.
    pub full: Duration,
    /// Between two looks at a request when the door names no time.
    pub status: Duration,
    /// The same once it is answered: the queue brings the answer.
    pub answered: Duration,
}

impl Default for Pace {
    fn default() -> Pace {
        Pace {
            first: Duration::from_secs(1),
            longest: Duration::from_secs(60),
            full: Duration::from_secs(60),
            status: Duration::from_secs(60),
            answered: Duration::from_secs(600),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Submit,
    Status,
}

/// For the operator. Safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The door has it. `created` is false when an earlier try had already arrived.
    Taken { key: IdempotencyKey, request_id: String, created: bool },
    /// The answer is there; the queue brings it.
    Answered { key: IdempotencyKey },
    /// There will be no answer, and the customer is not told.
    Ended { key: IdempotencyKey, why: Ended },
    /// Nothing is lost; tried again after `pause`.
    Failed { call: Call, error: Error, pause: Duration },
    /// Alert: every call to the door stops until a newer key is stored or `Gate::resume`.
    KeyRefused { generation: u32 },
    /// The key it was first sent with is dead; it goes on with this one.
    Rekeyed { key: IdempotencyKey, generation: u32 },
    /// The door does not know a request it took. Its body is sent once more.
    Missing { key: IdempotencyKey },
}

/// What the loop has to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Act {
    None,
    Accept { request_id: String, received_at: i64, then: Option<Ended> },
    End(Ended),
    Rekey,
    Reopen,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Now {
    /// Unix seconds, as the door counts.
    pub wall: i64,
    pub mono: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Submit(usize),
    Ask(usize),
    /// `None`: until something is stored.
    Wait(Option<Instant>),
}

#[derive(Clone, Copy, Debug)]
struct Pause {
    failures: u32,
    until: Instant,
}

#[derive(Clone, Copy, Debug)]
struct Look {
    due: Instant,
    failures: u32,
    answered: bool,
}

/// All of it may be forgotten: after a restart everything is asked and sent again.
#[derive(Debug)]
pub(super) struct Submits {
    limits: Limits,
    pace: Pace,
    turns: Turns,
    /// No submit before this.
    until: Option<Instant>,
    /// `limit_open`: no submit before this, or before fewer than this many are open.
    full: Option<(Instant, usize)>,
    /// Calls in a row that found no door.
    down: u32,
    pauses: HashMap<IdempotencyKey, Pause>,
    looks: HashMap<IdempotencyKey, Look>,
    /// Requests the door did not know, until it does.
    missing: HashSet<IdempotencyKey>,
}

impl Submits {
    pub fn new(limits: Limits, pace: Pace) -> Submits {
        Submits {
            limits,
            pace,
            turns: Turns::default(),
            until: None,
            full: None,
            down: 0,
            pauses: HashMap::new(),
            looks: HashMap::new(),
            missing: HashSet::new(),
        }
    }

    fn answered(&self, m: &InboxRecord) -> bool {
        self.looks.get(&m.key).is_some_and(|l| l.answered)
    }

    fn open(&self, inbox: &[InboxRecord]) -> usize {
        inbox.iter().filter(|m| m.state == InboxState::Open && !self.answered(m)).count()
    }

    /// `inbox` in arrival order; new messages of customers outside `active` are held.
    pub fn next(&mut self, inbox: &[InboxRecord], active: &HashSet<TelegramId>, gate: &Gate, now: Now) -> Step {
        self.forget(inbox);
        let mut wake: Option<Instant> = None;
        let mut at = |t: Instant| wake = Some(wake.map_or(t, |w| w.min(t)));

        let held = self.held(inbox, now.mono);
        match held {
            Some(until) => at(until),
            None => {
                let items: Vec<Item> = inbox.iter().map(|m| self.item(m, active, now.mono)).collect();
                match fair::next(&items, &self.turns, &self.limits, now.wall) {
                    Next::Go(i) => return Step::Submit(i),
                    // short, because the wall clock can be set
                    Next::Wait(Some(wait)) => at(now.mono + wait.min(Duration::from_secs(60))),
                    Next::Wait(None) => {}
                }
                self.pauses.values().map(|p| p.until).filter(|t| *t > now.mono).for_each(&mut at);
            }
        }

        let due = |m: &InboxRecord| self.looks.get(&m.key).map(|l| l.due);
        let open = inbox.iter().enumerate().filter(|(_, m)| m.state == InboxState::Open);
        // never looked at comes first, then the one waiting longest
        if let Some((i, m)) = open.min_by_key(|(_, m)| due(m)) {
            match due(m).filter(|t| *t > now.mono) {
                Some(later) => at(later),
                None => match gate.poll(Poll::Status, now.mono) {
                    Ok(()) => return Step::Ask(i),
                    Err(until) => at(until),
                },
            }
        }
        Step::Wait(wake)
    }

    fn held(&mut self, inbox: &[InboxRecord], now: Instant) -> Option<Instant> {
        self.until = self.until.filter(|t| now < *t);
        let open = self.open(inbox);
        self.full = self.full.filter(|(t, then)| now < *t && open >= *then);
        self.until.max(self.full.map(|(t, _)| t))
    }

    fn item(&self, m: &InboxRecord, active: &HashSet<TelegramId>, now: Instant) -> Item {
        let place = match m.state {
            InboxState::New => Place::New { held: !active.contains(&m.chat_id) },
            InboxState::Submitting => {
                Place::Submitting { ready: self.pauses.get(&m.key).is_none_or(|p| p.until <= now) }
            }
            InboxState::Open if !self.answered(m) => Place::Open,
            InboxState::Open | InboxState::Closed => Place::Done,
        };
        Item { customer: m.chat_id, place, received_at: m.received_at }
    }

    fn forget(&mut self, inbox: &[InboxRecord]) {
        let keys = |state| -> HashSet<&IdempotencyKey> {
            inbox.iter().filter(|m| m.state == state).map(|m| &m.key).collect()
        };
        let (sending, open) = (keys(InboxState::Submitting), keys(InboxState::Open));
        self.pauses.retain(|k, _| sending.contains(k));
        self.looks.retain(|k, _| open.contains(k));
        self.missing.retain(|k| sending.contains(k) || open.contains(k));
    }

    /// `m` as it was sent with the key of `sent_with`, while `current` is the newest one.
    pub fn submitted(
        &mut self,
        (m, sent_with): (&InboxRecord, u32),
        result: Result<Accepted, Error>,
        (gate, current): (&Gate, u32),
        inbox: &[InboxRecord],
        now: Now,
    ) -> (Act, Event) {
        self.turns.served(m.chat_id);
        let key = m.key.clone();
        let error = match result {
            Ok(Accepted { request, created }) => {
                self.down = 0;
                // one that was missing is looked at right away
                let wait = if self.missing.contains(&key) { Duration::ZERO } else { self.wait(&request) };
                self.looks.insert(key.clone(), Look { due: now.mono + wait, failures: 0, answered: false });
                let received_at = request.received_at.unwrap_or(now.wall).min(now.wall);
                let act = Act::Accept { request_id: request.id.clone(), received_at, then: ended(&request) };
                return (act, Event::Taken { key, request_id: request.id, created });
            }
            Err(e) => e,
        };
        let end = |why| (Act::End(why), Event::Ended { key: key.clone(), why });
        let pause = match &error {
            Error::TooLarge => return end(Ended::TooLarge),
            Error::BadRequest => return end(Ended::BadRequest),
            Error::Conflict => return end(Ended::Conflict),
            Error::InvalidKey if sent_with != current => {
                return (Act::Rekey, Event::Rekeyed { key, generation: current });
            }
            Error::InvalidKey => {
                gate.refuse(current);
                return (Act::None, Event::KeyRefused { generation: current });
            }
            Error::LimitOpen => {
                self.full = Some((now.mono + self.pace.full, self.open(inbox)));
                self.pace.full
            }
            Error::RateLimited(told) | Error::Paused(told) => {
                let pause = self.at_least_first(*told);
                self.until = Some(now.mono + pause);
                pause
            }
            // nothing is served here: that says nothing about the message
            Error::NotSent(_) | Error::Forbidden | Error::NotFound => self.no_door(gate, now),
            Error::NotSynced(_) | Error::Busy(_) | Error::Unknown { .. } | Error::MaybeSent(_) => {
                let failures = self.pauses.get(&key).map_or(0, |p| p.failures) + 1;
                let pause = self.told_or_backoff(&error, failures);
                self.pauses.insert(key, Pause { failures, until: now.mono + pause });
                pause
            }
        };
        self.found_door(&error);
        (Act::None, Event::Failed { call: Call::Submit, error, pause })
    }

    pub fn asked(
        &mut self,
        m: &InboxRecord,
        result: Result<RequestStatus, Error>,
        (gate, current): (&Gate, u32),
        now: Now,
    ) -> (Act, Option<Event>) {
        let key = m.key.clone();
        let look = self.looks.get(&key).copied().unwrap_or(Look { due: now.mono, failures: 0, answered: false });
        let error = match result {
            Ok(request) => {
                self.down = 0;
                self.missing.remove(&key);
                if let Some(why) = ended(&request) {
                    return (Act::End(why), Some(Event::Ended { key, why }));
                }
                let answered = request.status == Status::Answered;
                let wait = if answered { self.pace.answered } else { self.wait(&request) };
                self.looks.insert(key.clone(), Look { due: now.mono + wait, failures: 0, answered });
                return (Act::None, (answered && !look.answered).then_some(Event::Answered { key }));
            }
            Err(e) => e,
        };
        let pause = match &error {
            Error::NotFound if self.missing.contains(&key) => {
                return (Act::End(Ended::Lost), Some(Event::Ended { key, why: Ended::Lost }));
            }
            Error::NotFound => {
                self.missing.insert(key.clone());
                return (Act::Reopen, Some(Event::Missing { key }));
            }
            Error::InvalidKey => {
                gate.refuse(current);
                return (Act::None, Some(Event::KeyRefused { generation: current }));
            }
            Error::RateLimited(told) | Error::Busy(told) | Error::Paused(told) => {
                let pause = self.at_least_first(*told);
                gate.hold(now.mono + pause);
                // said of a status, the Consulate is off, and submits are refused as well
                if matches!(error, Error::Paused(_)) {
                    self.until = self.until.max(Some(now.mono + pause));
                }
                pause
            }
            Error::NotSent(_) | Error::Forbidden => self.no_door(gate, now),
            _ => {
                let failures = look.failures + 1;
                let pause = self.told_or_backoff(&error, failures);
                self.looks.insert(key, Look { due: now.mono + pause, failures, ..look });
                pause
            }
        };
        self.found_door(&error);
        (Act::None, Some(Event::Failed { call: Call::Status, error, pause }))
    }

    fn no_door(&mut self, gate: &Gate, now: Now) -> Duration {
        self.down += 1;
        let pause = self.backoff(self.down);
        self.until = self.until.max(Some(now.mono + pause));
        gate.hold(now.mono + pause);
        pause
    }

    fn found_door(&mut self, error: &Error) {
        if !matches!(error, Error::NotSent(_) | Error::Forbidden | Error::NotFound) {
            self.down = 0;
        }
    }

    fn wait(&self, r: &RequestStatus) -> Duration {
        self.at_least_first(r.poll_after.unwrap_or(self.pace.status))
    }

    fn at_least_first(&self, told: Duration) -> Duration {
        told.clamp(self.pace.first, WAIT_MAX)
    }

    fn told_or_backoff(&self, error: &Error, failures: u32) -> Duration {
        let told = match error {
            Error::NotSynced(told) | Error::Busy(told) => Some(*told),
            Error::Unknown { retry_after, .. } => *retry_after,
            _ => None,
        };
        self.backoff(failures).max(told.unwrap_or_default().min(WAIT_MAX))
    }

    fn backoff(&self, failures: u32) -> Duration {
        self.pace.first.saturating_mul(1 << (failures - 1).min(16)).min(self.pace.longest)
    }
}

/// Whether no answer can come any more.
fn ended(r: &RequestStatus) -> Option<Ended> {
    match r.status {
        Status::Discarded => Some(Ended::Discarded),
        Status::Withdrawn => Some(Ended::Withdrawn),
        Status::Answered if r.expired => Some(Ended::Expired),
        _ => None,
    }
}
