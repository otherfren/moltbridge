//! What to do next, and what follows from the door's words. No I/O.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::consulate::{Accepted, Error, RequestStatus, Status};
use crate::flow::fair::{self, Item, Limits, Next, Place, Turns};
use crate::flow::gate::{Gate, Pass, Poll, PAUSED_MAX};
use crate::store::{Ended, IdempotencyKey, Unfinished, InboxState, TelegramId};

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
    /// Alert: every call to the door stops until a newer key is stored, `Gate::resume`, or
    /// the next try some minutes later.
    KeyRefused { generation: u32 },
    /// The key it was first sent with is dead; it goes on with this one.
    Rekeyed { key: IdempotencyKey, generation: u32 },
    /// The door does not know a request it took. Its body is sent once more.
    Missing { key: IdempotencyKey },
    /// Alert: maybe taken, and the key it was sent with is dead or the repeat was refused as
    /// malformed. The operator decides.
    Undecided { key: IdempotencyKey },
}

/// What the loop has to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Act {
    None,
    Accept { request_id: String, received_at: i64, answered: bool, then: Option<Ended> },
    End(Ended),
    /// Refused for certain, and never taken before.
    NotTaken,
    Undecided,
    Rekey,
    Reopen,
    /// The door knows it, or its being answered changed.
    Known { answered: bool },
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
    /// The last call was a submit: a due poll goes first now.
    asks_turn: bool,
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
            asks_turn: false,
        }
    }

    fn answered(&self, m: &Unfinished) -> bool {
        self.looks.get(&m.key).is_some_and(|l| l.answered)
    }

    fn open(&self, inbox: &[Unfinished]) -> usize {
        inbox.iter().filter(|m| m.state == InboxState::Open && !self.answered(m)).count()
    }

    /// `inbox` in arrival order; new messages of customers outside `active` are held.
    /// Submits and due polls take turns; a request that was missing is looked at first, until that
    /// fails.
    pub fn next(
        &mut self, inbox: &[Unfinished], recent: &[(TelegramId, i64)],
        active: &HashSet<TelegramId>, gate: &Gate, now: Now,
    ) -> Step {
        self.forget(inbox);
        let mut wake: Option<Instant> = None;
        let mut at = |t: Instant| wake = Some(wake.map_or(t, |w| w.min(t)));

        let mut submit = None;
        match self.held(inbox, now.mono) {
            Some(until) => at(until),
            None => {
                let mut items: Vec<Item> = inbox.iter().map(|m| self.item(m, active, now.mono)).collect();
                items.extend(recent.iter().map(|&(customer, at)| Item {
                    customer, place: Place::Done, received_at: Some(at),
                }));
                match fair::next(&items, &self.turns, &self.limits, now.wall) {
                    Next::Go(i) => submit = Some(i),
                    // short, because the wall clock can be set
                    Next::Wait(Some(wait)) => at(now.mono + wait.min(Duration::from_secs(60))),
                    Next::Wait(None) => {}
                }
                self.pauses.values().map(|p| p.until).filter(|t| *t > now.mono).for_each(&mut at);
            }
        }

        let due = |m: &Unfinished| self.looks.get(&m.key).map(|l| l.due);
        let open = || inbox.iter().enumerate().filter(|(_, m)| m.state == InboxState::Open);
        open().filter_map(|(_, m)| due(m)).filter(|t| *t > now.mono).for_each(&mut at);
        // one that cannot be read must not use up the polls of all others
        let first = |m: &Unfinished| m.missing && self.looks.get(&m.key).is_none_or(|l| l.failures == 0);
        // never looked at comes before the one waiting longest
        let ask = open().filter(|(_, m)| due(m).is_none_or(|t| t <= now.mono)).min_by_key(|(_, m)| (!first(m), due(m)));
        if let Some((i, _)) = ask.filter(|(_, m)| first(m) || self.asks_turn || submit.is_none()) {
            match gate.poll(Poll::Status, now.mono) {
                Ok(()) => return Step::Ask(i),
                Err(until) => at(until),
            }
        }
        submit.map_or(Step::Wait(wake), Step::Submit)
    }

    fn held(&mut self, inbox: &[Unfinished], now: Instant) -> Option<Instant> {
        self.until = self.until.filter(|t| now < *t);
        let open = self.open(inbox);
        self.full = self.full.filter(|(t, then)| now < *t && open >= *then);
        self.until.max(self.full.map(|(t, _)| t))
    }

    fn item(&self, m: &Unfinished, active: &HashSet<TelegramId>, now: Instant) -> Item {
        let new = Place::New { held: m.report.is_none() && !active.contains(&m.chat_id) };
        let place = match m.state {
            // no report builds on an earlier one
            InboxState::Undecided if m.report.is_some() => Place::Done,
            InboxState::Undecided => Place::New { held: true },
            InboxState::New => new,
            InboxState::Submitting if !maybe_taken(m) => new,
            InboxState::Submitting => {
                Place::Submitting { ready: self.pauses.get(&m.key).is_none_or(|p| p.until <= now) }
            }
            InboxState::Open if !self.answered(m) => Place::Open,
            InboxState::Open | InboxState::Closed => Place::Done,
        };
        Item { customer: m.chat_id, place, received_at: m.received_at }
    }

    fn forget(&mut self, inbox: &[Unfinished]) {
        let keys = |state| -> HashSet<&IdempotencyKey> {
            inbox.iter().filter(|m| m.state == state).map(|m| &m.key).collect()
        };
        let (sending, open) = (keys(InboxState::Submitting), keys(InboxState::Open));
        self.pauses.retain(|k, _| sending.contains(k));
        self.looks.retain(|k, _| open.contains(k));
    }

    /// `m` as it was before it went out with the key of `sent_with`; the pass is for the
    /// newest one.
    pub fn submitted(
        &mut self,
        (m, sent_with): (&Unfinished, u32),
        result: Result<Accepted, Error>,
        pass: &Pass,
        inbox: &[Unfinished],
        now: Now,
    ) -> (Act, Event) {
        let current = pass.generation;
        self.turns.served(m.chat_id);
        self.asks_turn = true;
        let key = m.key.clone();
        let before = maybe_taken(m);
        let error = match result {
            Ok(Accepted { request, created }) => {
                self.down = 0;
                pass.accepted(sent_with);
                // one that was missing is looked at right away
                let wait = if m.missing { Duration::ZERO } else { self.wait(&request) };
                self.looks.insert(key.clone(), Look { due: now.mono + wait, failures: 0, answered: false });
                let received_at = request.received_at.unwrap_or(now.wall).min(now.wall);
                let (answered, then) = (request.status == Status::Answered, ended(&request));
                let act = Act::Accept { request_id: request.id.clone(), received_at, answered, then };
                return (act, Event::Taken { key, request_id: request.id, created });
            }
            Err(e) => e,
        };
        let end = |why| (Act::End(why), Event::Ended { key: key.clone(), why });
        let pause = match &error {
            Error::TooLarge => return end(Ended::TooLarge),
            Error::BadRequest if !before => return end(Ended::BadRequest),
            // the door says so of an incomplete body as well
            Error::BadRequest if m.request_id.is_none() => return (Act::Undecided, Event::Undecided { key }),
            Error::Conflict => return end(Ended::Conflict),
            // with another secret the door would not recognise what it once took
            Error::InvalidKey if sent_with != current && m.request_id.is_some() => return end(Ended::Lost),
            Error::InvalidKey if sent_with != current && before => return (Act::Undecided, Event::Undecided { key }),
            Error::InvalidKey if sent_with != current => {
                return (Act::Rekey, Event::Rekeyed { key, generation: current });
            }
            Error::InvalidKey => {
                pass.refused(now.mono);
                return (if before { Act::None } else { Act::NotTaken }, Event::KeyRefused { generation: current });
            }
            Error::LimitOpen => {
                self.full = Some((now.mono + self.pace.full, self.open(inbox)));
                self.pace.full
            }
            Error::RateLimited(told) | Error::Paused(told) => {
                let pause = self.told(&error, *told);
                self.until = Some(now.mono + pause);
                pause
            }
            // nothing is served here: that says nothing about the message
            Error::NotSent(_) | Error::Forbidden | Error::NotFound => self.no_door(pass.gate, now),
            Error::BadRequest
            | Error::NotSynced(_)
            | Error::Busy(_)
            | Error::Unknown { .. }
            | Error::MaybeSent(_) => {
                let failures = self.pauses.get(&key).map_or(0, |p| p.failures) + 1;
                let pause = self.told_or_backoff(&error, failures);
                self.pauses.insert(key, Pause { failures, until: now.mono + pause });
                pause
            }
        };
        self.found_door(&error);
        let certain = !matches!(
            error,
            Error::NotSynced(_) | Error::Busy(_) | Error::Unknown { .. } | Error::MaybeSent(_)
        );
        (if certain && !before { Act::NotTaken } else { Act::None }, Event::Failed { call: Call::Submit, error, pause })
    }

    pub fn asked(
        &mut self,
        m: &Unfinished,
        result: Result<RequestStatus, Error>,
        pass: &Pass,
        now: Now,
    ) -> (Act, Option<Event>) {
        self.asks_turn = false;
        let key = m.key.clone();
        let look = self.looks.get(&key).copied().unwrap_or(Look { due: now.mono, failures: 0, answered: false });
        let error = match result {
            Ok(request) => {
                self.down = 0;
                pass.accepted(pass.generation);
                let (answered, over) = (request.status == Status::Answered, ended(&request));
                let wait = if answered || over.is_some() { self.pace.answered } else { self.wait(&request) };
                self.looks.insert(key.clone(), Look { due: now.mono + wait, failures: 0, answered });
                if let Some(why) = over {
                    return (Act::End(why), Some(Event::Ended { key, why }));
                }
                let act = if m.missing || m.answered != answered { Act::Known { answered } } else { Act::None };
                return (act, (answered && !look.answered).then_some(Event::Answered { key }));
            }
            Err(e) => e,
        };
        let pause = match &error {
            Error::NotFound if m.missing => {
                return (Act::End(Ended::Lost), Some(Event::Ended { key, why: Ended::Lost }));
            }
            Error::NotFound => return (Act::Reopen, Some(Event::Missing { key })),
            Error::InvalidKey => {
                pass.refused(now.mono);
                return (Act::None, Some(Event::KeyRefused { generation: pass.generation }));
            }
            Error::RateLimited(told) | Error::Busy(told) | Error::Paused(told) => {
                let pause = self.told(&error, *told);
                let until = now.mono + pause;
                if matches!(error, Error::RateLimited(_)) { pass.gate.limited(until) } else { pass.gate.hold(until) }
                // said of a status, the Consulate is off, and submits are refused as well
                if matches!(error, Error::Paused(_)) {
                    self.until = self.until.max(Some(now.mono + pause));
                }
                self.looks.insert(key, Look { due: now.mono, failures: look.failures.max(1), ..look });
                pause
            }
            Error::NotSent(_) | Error::Forbidden => self.no_door(pass.gate, now),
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

    /// What the door told, within bounds.
    fn told(&self, error: &Error, told: Duration) -> Duration {
        let most = if matches!(error, Error::Paused(_)) { PAUSED_MAX } else { WAIT_MAX };
        self.at_least_first(told.min(most))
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

/// Whether an earlier try may have reached the door.
fn maybe_taken(m: &Unfinished) -> bool {
    m.request_id.is_some() || m.maybe_taken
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
