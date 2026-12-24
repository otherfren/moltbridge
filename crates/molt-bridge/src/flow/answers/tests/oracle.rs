//! What an onlooker holds against the scheduler. It knows only what was listed, asked and
//! answered, and judges each step by the rules of the plan. Nothing here asks `Fetch`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::super::fetch::{Step, Task};
use super::super::Pace;
use crate::consulate::Error;
use crate::flow::gate::PAUSED_MAX;
use crate::store::{OutboxRecord, TelegramId};

const QUEUE: &str = "the queue";
const WINDOW: Duration = Duration::from_secs(61);

/// A listed entry that is not settled.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    pub id: String,
    pub subject: String,
    /// For whom it is, or may be.
    pub of: Vec<TelegramId>,
    /// Its request is not stored yet, so it cannot be asked for.
    pub unknown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Queue,
    Read,
    Confirm,
}

#[derive(Debug)]
pub(super) struct Oracle {
    pace: Pace,
    budget: usize,
    /// The first example of each rule broken.
    pub broken: BTreeMap<&'static str, String>,
    waits: Vec<Seen>,
    /// Asked for since it was listed, and the door had nothing.
    gone: HashSet<String>,
    /// Stored answers that left the queue.
    checks: Vec<(String, String)>,
    listed: HashSet<String>,
    checked: HashSet<String>,
    queue_due: Option<Instant>,
    /// The first failure since something waits for the customer without a break.
    clocks: HashMap<TelegramId, Instant>,
    turn: u64,
    tried: HashMap<String, u64>,
    /// Ready without a break or a try since this turn.
    ready: HashMap<(Kind, String, String), u64>,
    /// Failures in a row, and when the longest pause for them is over.
    pauses: HashMap<String, (u32, Instant)>,
    /// No call, no poll, no confirmation before.
    closed: Option<Instant>,
    no_poll: Option<Instant>,
    no_confirm: Option<Instant>,
    /// No door: how long the bridge waits is up to it.
    down: (u32, Option<Instant>),
    polls: VecDeque<Instant>,
}

fn key(task: &Task) -> String {
    task.request_id().unwrap_or(task.id()).to_owned()
}

impl Oracle {
    pub fn new(pace: Pace, budget: u64) -> Oracle {
        Oracle {
            pace,
            budget: budget as usize,
            broken: BTreeMap::new(),
            waits: Vec::new(),
            gone: HashSet::new(),
            checks: Vec::new(),
            listed: HashSet::new(),
            checked: HashSet::new(),
            queue_due: None,
            clocks: HashMap::new(),
            turn: 0,
            tried: HashMap::new(),
            ready: HashMap::new(),
            pauses: HashMap::new(),
            closed: None,
            no_poll: None,
            no_confirm: None,
            down: (0, None),
            polls: VecDeque::new(),
        }
    }

    /// The bridge forgets all but what the gate knows.
    pub fn restart(&mut self) {
        let no_poll = self.no_poll.max(self.closed).max(self.down.1);
        let (broken, polls) = (std::mem::take(&mut self.broken), std::mem::take(&mut self.polls));
        *self = Oracle { broken, polls, no_poll, ..Oracle::new(self.pace, self.budget as u64) };
    }

    pub fn breaks(&mut self, rule: &'static str, example: String) {
        self.broken.entry(rule).or_insert(example);
    }

    fn stands(&self, id: &str) -> bool {
        self.listed.contains(id) || self.checked.contains(id)
    }

    /// To be called before each decision, also one to wait. Stops the clocks of customers for
    /// whom nothing waits, and sees who is ready.
    pub fn look(&mut self, outgoing: &[OutboxRecord], now: Instant) {
        let mut waiting: HashSet<TelegramId> = HashSet::new();
        for w in self.waits.iter().filter(|w| !self.gone.contains(&w.id)) {
            waiting.extend(&w.of);
        }
        let open = outgoing.iter().filter(|o| o.is_answer && o.has_pending() && !self.stands(&o.id));
        waiting.extend(open.map(|o| o.chat_id));
        self.clocks.retain(|c, _| waiting.contains(c));
        self.see(outgoing, now);
    }

    fn over(&self, chat: TelegramId, now: Instant) -> bool {
        self.clocks.get(&chat).is_some_and(|since| now >= *since + self.pace.hold)
    }

    fn start(&mut self, of: &[TelegramId], now: Instant) {
        for c in of {
            self.clocks.entry(*c).or_insert(now);
        }
    }

    /// The earlier entry that `at` has to wait for.
    fn holder(&self, at: usize, chat: TelegramId, now: Instant) -> Option<&Seen> {
        let earlier = self.waits[..at].iter().filter(|w| w.of.contains(&chat) && !self.gone.contains(&w.id));
        earlier.take(usize::from(!self.over(chat, now))).next()
    }

    fn all_ready(&self, outgoing: &[OutboxRecord], now: Instant) -> Vec<(Kind, String, String)> {
        let rested = |subject: &str| self.pauses.get(subject).is_none_or(|(_, until)| now >= *until);
        let mut all = Vec::new();
        if self.queue_due.is_none_or(|t| now >= t) {
            all.push((Kind::Queue, QUEUE.to_owned(), String::new()));
        }
        for (i, w) in self.waits.iter().enumerate().filter(|(_, w)| !w.unknown && rested(&w.subject)) {
            if w.of.iter().all(|c| self.holder(i, *c, now).is_none()) {
                all.push((Kind::Read, w.subject.clone(), w.id.clone()));
            }
        }
        for (request, id) in self.checks.iter().filter(|(request, id)| rested(request) && !self.stands(id)) {
            if outgoing.iter().any(|o| o.id == *id && o.has_pending()) {
                all.push((Kind::Read, request.clone(), id.clone()));
            }
        }
        for o in outgoing.iter().filter(|o| o.to_confirm() && rested(&o.id)) {
            all.push((Kind::Confirm, o.id.clone(), o.id.clone()));
        }
        all
    }

    fn may_poll(&self, now: Instant) -> bool {
        // the last place may be kept for the submitter
        let used = self.polls.iter().filter(|at| now < **at + WINDOW).count();
        used + 1 < self.budget && self.no_poll.is_none_or(|t| now >= t)
    }

    pub fn polled(&mut self, now: Instant) {
        self.polls.push_back(now);
        self.polls.retain(|at| now < *at + WINDOW);
    }

    fn see(&mut self, outgoing: &[OutboxRecord], now: Instant) {
        let ready = self.all_ready(outgoing, now);
        self.ready.retain(|r, _| ready.contains(r));
        for r in ready {
            self.ready.entry(r).or_insert(self.turn + 1);
        }
    }

    /// The bridge makes this call now.
    pub fn step(&mut self, step: &Step, outgoing: &[OutboxRecord], now: Instant) {
        // what was sent since then is to be confirmed
        self.see(outgoing, now);
        self.turn += 1;
        let (kind, subject) = match step {
            Step::Do(task @ Task::Confirm { .. }) => (Kind::Confirm, key(task)),
            Step::Do(task) => (Kind::Read, key(task)),
            _ => (Kind::Queue, QUEUE.to_owned()),
        };
        let before = |until: Option<Instant>| until.is_some_and(|t| now < t);
        let own = if kind == Kind::Confirm { self.no_confirm } else { self.no_poll };
        if before(self.closed) || before(own) {
            self.breaks("a call in a pause", format!("{step:?}"));
        }
        let last = self.tried.insert(subject.clone(), self.turn);
        let (polls, confirms) = (self.may_poll(now), !before(self.no_confirm));
        self.ready.retain(|(k, s, _), _| (*k, s) != (kind, &subject));
        let passed = self.ready.iter().find(|((k, s, _), since)| {
            // a confirmation takes no poll from anybody
            let could = if *k == Kind::Confirm { confirms } else { kind != Kind::Confirm || polls };
            *s != subject && could && last.is_some_and(|last| last >= **since)
        });
        if let Some(((k, s, _), since)) = passed {
            let rule = match (kind, k) {
                (Kind::Queue, Kind::Confirm) => "the queue twice, a confirmation not once",
                (Kind::Queue, _) => "the queue twice, an entry not once",
                (Kind::Confirm, _) => "a confirmation twice, another call not once",
                (Kind::Read, _) => "an entry twice, another call not once",
            };
            let example = format!("{subject} at turns {last:?} and {}, {s} is ready since {since}", self.turn);
            self.breaks(rule, example);
        }
        if kind != Kind::Confirm {
            self.polled(now);
        }
    }

    /// The bridge calls nobody although nothing prevents it.
    pub fn idle(&mut self, outgoing: &[OutboxRecord], now: Instant) {
        if self.closed.max(self.down.1).is_some_and(|t| now < t) {
            return;
        }
        let polls = self.may_poll(now);
        let confirms = self.no_confirm.is_none_or(|t| now >= t);
        let ready = self.all_ready(outgoing, now);
        if let Some(r) = ready.iter().find(|(k, ..)| if *k == Kind::Confirm { confirms } else { polls }) {
            self.breaks("idle", format!("{r:?}"));
        }
    }

    pub fn listed(&mut self, seen: Vec<Seen>, all: Vec<String>, outgoing: &[OutboxRecord], now: Instant) {
        self.down = (0, None);
        self.queue_due = Some(now + self.pace.queue);
        self.listed = all.into_iter().collect();
        self.checked.retain(|id| !self.listed.contains(id));
        self.gone.retain(|id| seen.iter().any(|s| s.id == *id));
        for s in seen.iter().filter(|s| s.unknown) {
            self.start(&s.of, now);
        }
        let open = outgoing.iter().filter(|o| o.is_answer && o.has_pending() && !self.stands(&o.id));
        let checks = open.filter(|o| !seen.iter().any(|s| s.subject == o.request_id));
        self.checks = checks.map(|o| (o.request_id.clone(), o.id.clone())).collect();
        self.waits = seen;
    }

    pub fn failed(&mut self, step: &Step, error: &Error, now: Instant) {
        let first = self.pace.first;
        let kind = match step {
            Step::Do(Task::Confirm { .. }) => Kind::Confirm,
            Step::Do(_) => Kind::Read,
            _ => Kind::Queue,
        };
        let mut pause = first;
        let mut down = (0, None);
        match error {
            Error::Busy(told) | Error::Paused(told) => {
                pause = (*told).clamp(first, PAUSED_MAX);
                self.closed = Some(now + pause);
            }
            Error::RateLimited(told) => {
                pause = (*told).max(first);
                let until = Some(now + pause);
                if kind == Kind::Confirm {
                    self.no_confirm = until;
                } else {
                    self.no_poll = self.no_poll.max(until);
                }
            }
            Error::NotSent(_) => {
                pause = self.pace.backoff(self.down.0 + 1);
                down = (self.down.0 + 1, Some(now + pause));
            }
            _ => {}
        }
        self.down = down;
        let Step::Do(task) = step else {
            self.queue_due = Some(now + pause.max(self.pace.longest) + first);
            return;
        };
        self.rest(key(task), pause, now);
        if kind == Kind::Read {
            self.failed_for(task, now);
        }
    }

    fn rest(&mut self, subject: String, pause: Duration, now: Instant) {
        let (n, until) = self.pauses.entry(subject).or_insert((0, now));
        *n += 1;
        *until = now + self.pace.backoff(*n).max(pause) + self.pace.first;
    }

    fn failed_for(&mut self, task: &Task, now: Instant) {
        let mut of: Vec<TelegramId> = Vec::new();
        self.waits.iter().filter(|w| w.id == task.id()).for_each(|w| of.extend(&w.of));
        self.start(&of, now);
    }

    /// A check that found nothing new, or a failed one, is about a stored answer.
    pub fn check_failed(&mut self, chat: TelegramId, now: Instant) {
        self.start(&[chat], now);
    }

    /// The door has nothing there, or a newer one that it did not list yet.
    pub fn nothing(&mut self, task: &Task, now: Instant) {
        self.down = (0, None);
        self.rest(key(task), self.pace.first, now);
        self.failed_for(task, now);
        self.gone.insert(task.id().to_owned());
    }

    pub fn settled(&mut self, task: &Task) {
        self.down = (0, None);
        self.pauses.remove(&key(task));
        self.waits.retain(|w| w.id != task.id());
        self.checks.retain(|(_, id)| id != task.id());
    }

    /// The door named it as the one that holds, though not in the queue.
    pub fn holds(&mut self, id: &str) {
        self.checked.insert(id.to_owned());
    }

    pub fn told_whose(&mut self, id: &str, of: &[TelegramId], unknown: bool, now: Instant) {
        self.down = (0, None);
        for w in self.waits.iter_mut().filter(|w| w.id == id) {
            (w.of, w.unknown) = (of.to_vec(), unknown);
        }
        // it was read, so it is there
        self.gone.remove(id);
        if unknown {
            self.start(of, now);
        }
    }

    pub fn stored(&mut self, id: &str, chat: TelegramId, now: Instant) {
        let Some(at) = self.waits.iter().position(|w| w.id == id) else {
            return self.breaks("read what is not listed", id.to_owned());
        };
        if let Some(before) = self.holder(at, chat, now) {
            let example = format!("{id} before {}, clock {:?}", before.id, self.clocks.get(&chat).map(|t| now - *t));
            self.breaks("read out of order", example);
        }
    }

    /// `outgoing[at]` goes to its customer.
    pub fn sent(&mut self, at: usize, outgoing: &[OutboxRecord], now: Instant) {
        let o = &outgoing[at];
        let before = outgoing[..at].iter().find(|b| b.chat_id == o.chat_id && b.has_pending());
        if let Some(before) = before.filter(|_| !self.over(o.chat_id, now)) {
            let since = self.clocks.get(&o.chat_id).map(|t| now - *t);
            let example = format!("{} before {}, clock {since:?}", o.id, before.id);
            self.breaks("sent out of order", example);
        }
    }
}
