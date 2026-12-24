//! What an onlooker holds against the scheduler. It knows what the door listed and answered,
//! what is true there, and the store, and judges each step by the rules of the plan. Nothing
//! here asks `Fetch`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::super::fetch::{Step, Task};
use super::super::Pace;
use crate::consulate::Error;
use crate::flow::gate::PAUSED_MAX;
use crate::store::{OutboxRecord, PartMark, TelegramId};

const QUEUE: &str = "the queue";
const WINDOW: Duration = Duration::from_secs(61);

/// What an entry of the last list needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Need {
    Read,
    Confirm,
    /// Its request is not stored yet, so it cannot be asked for.
    Unknown,
}

/// A listed entry that is not settled.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    pub id: String,
    pub subject: String,
    /// For whom it is, or may be.
    pub of: Vec<TelegramId>,
    pub need: Need,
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
    /// For whom the stored ones are.
    whose: HashMap<String, TelegramId>,
    listed: HashSet<String>,
    checked: HashSet<String>,
    queue_due: Option<Instant>,
    /// The first failure since something waits for the customer without a break.
    clocks: HashMap<TelegramId, Instant>,
    turn: u64,
    tried: HashMap<String, u64>,
    /// Ready without a break or a try since this turn.
    ready: HashMap<(Kind, String, String), u64>,
    pauses: HashMap<String, Rest>,
    /// The queue has a time of its own as well.
    queue_early: Option<Instant>,
    /// No call, no poll, no confirmation before.
    closed: Option<Instant>,
    no_poll: Option<Instant>,
    no_confirm: Option<Instant>,
    /// No door: how long the bridge waits is up to it.
    down: (u32, Option<Instant>),
    polls: VecDeque<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Rest {
    /// In a row.
    failures: u32,
    /// No try before.
    from: Instant,
    /// Then it is ready for certain.
    until: Instant,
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
            whose: HashMap::new(),
            listed: HashSet::new(),
            checked: HashSet::new(),
            queue_due: None,
            clocks: HashMap::new(),
            turn: 0,
            tried: HashMap::new(),
            ready: HashMap::new(),
            pauses: HashMap::new(),
            queue_early: None,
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

    /// To be called before each decision, also one to wait. `waits`: the entries of the last
    /// list and what each needs now. Stops the clocks of customers for whom nothing waits.
    pub fn look(&mut self, waits: Vec<Seen>, outgoing: &[OutboxRecord], now: Instant) {
        self.waits = waits;
        self.whose = outgoing.iter().map(|o| (o.id.clone(), o.chat_id)).collect();
        let mut waiting: HashSet<TelegramId> = HashSet::new();
        for w in self.waits.iter().filter(|w| self.holds_others(w)) {
            waiting.extend(&w.of);
        }
        let open = outgoing.iter().filter(|o| o.has_pending() && !self.stands(&o.id));
        waiting.extend(open.map(|o| o.chat_id));
        self.clocks.retain(|c, _| waiting.contains(c));
        let unknown = self.waits.iter().filter(|w| w.need == Need::Unknown).flat_map(|w| w.of.clone());
        self.start(&unknown.collect::<Vec<_>>(), now);
        self.see(outgoing, now);
    }

    fn holds_others(&self, w: &Seen) -> bool {
        w.need != Need::Confirm && !self.gone.contains(&w.id)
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
        let earlier = self.waits[..at].iter().filter(|w| w.of.contains(&chat) && self.holds_others(w));
        earlier.take(usize::from(!self.over(chat, now))).next()
    }

    fn all_ready(&self, outgoing: &[OutboxRecord], now: Instant) -> Vec<(Kind, String, String)> {
        let rested = |subject: &str| self.pauses.get(subject).is_none_or(|r| now >= r.until);
        let mut all = Vec::new();
        if self.queue_due.is_none_or(|t| now >= t) {
            all.push((Kind::Queue, QUEUE.to_owned(), String::new()));
        }
        for (i, w) in self.waits.iter().enumerate().filter(|(_, w)| rested(&w.subject)) {
            match w.need {
                Need::Unknown => {}
                Need::Confirm => all.push((Kind::Confirm, w.id.clone(), w.id.clone())),
                Need::Read if w.of.iter().all(|c| self.holder(i, *c, now).is_none()) => {
                    all.push((Kind::Read, w.subject.clone(), w.id.clone()));
                }
                Need::Read => {}
            }
        }
        for o in outgoing.iter().filter(|o| o.has_pending() && !self.stands(&o.id)) {
            let subject = if o.is_answer { &o.request_id } else { &o.id };
            // reading the one that took its place tells as much
            if rested(subject) && !self.waits.iter().any(|w| w.need == Need::Read && w.subject == *subject) {
                all.push((Kind::Read, subject.clone(), o.id.clone()));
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
        let rest = self.pauses.get(&subject).map(|r| r.from).filter(|_| kind != Kind::Queue);
        if before(rest) || (kind == Kind::Queue && before(self.queue_early)) {
            self.breaks("a call before its time", format!("{step:?}"));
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

    /// `subjects`: of its entries that were not in the list before.
    pub fn listed(&mut self, all: Vec<String>, subjects: &[String], still: impl Fn(&str) -> bool, now: Instant) {
        self.down = (0, None);
        (self.queue_due, self.queue_early) = (Some(now + self.pace.queue), Some(now + self.pace.queue));
        self.listed = all.into_iter().collect();
        self.checked.retain(|id| !self.listed.contains(id));
        self.gone.retain(|id| self.listed.contains(id));
        self.pauses.retain(|subject, _| still(subject));
        // a new one may be tried at once
        for s in subjects {
            if let Some(r) = self.pauses.get_mut(s) {
                r.from = now;
            }
        }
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
            self.queue_early = Some(now + pause);
            return;
        };
        // the limit of confirmations is nobody's own
        if kind != Kind::Confirm || !matches!(error, Error::RateLimited(_)) {
            self.rest(key(task), pause, now);
        }
        if kind == Kind::Read {
            self.failed_for(task, now);
        }
    }

    fn rest(&mut self, subject: String, pause: Duration, now: Instant) {
        let r = self.pauses.entry(subject).or_insert(Rest { failures: 0, from: now, until: now });
        r.failures += 1;
        r.from = now + self.pace.backoff(r.failures).max(pause);
        r.until = r.from + self.pace.first;
    }

    fn failed_for(&mut self, task: &Task, now: Instant) {
        let mut of: Vec<TelegramId> = self.whose.get(task.id()).copied().into_iter().collect();
        self.waits.iter().filter(|w| w.id == task.id()).for_each(|w| of.extend(&w.of));
        self.start(&of, now);
    }

    /// The door has nothing there, or a newer one that it did not list yet.
    pub fn nothing(&mut self, task: &Task, now: Instant) {
        self.down = (0, None);
        self.rest(key(task), self.pace.first, now);
        self.failed_for(task, now);
        self.gone.insert(task.id().to_owned());
    }

    /// The door named a newer one, so the queue is read again at once.
    pub fn replaced(&mut self, task: &Task, now: Instant) {
        self.nothing(task, now);
        (self.queue_due, self.queue_early) = (None, None);
    }

    pub fn settled(&mut self, task: &Task) {
        self.down = (0, None);
        self.pauses.remove(&key(task));
        // it was read, so it is there
        self.gone.remove(task.id());
    }

    /// The door took it off the queue.
    pub fn confirmed(&mut self, id: &str) {
        self.listed.remove(id);
    }

    /// The door named it as the one that holds, though not in the queue.
    pub fn holds(&mut self, id: &str) {
        self.checked.insert(id.to_owned());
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

    /// A part of `outgoing[at]` went to its customer.
    pub fn sent(&mut self, at: usize, outgoing: &[OutboxRecord], now: Instant) {
        let o = &outgoing[at];
        if !self.stands(&o.id) {
            self.breaks("sent without the door's word", o.id.clone());
        }
        let earlier = || outgoing[..at].iter().filter(|b| b.chat_id == o.chat_id);
        let is_open = |m: &PartMark| matches!(m, PartMark::Sending | PartMark::Uncertain);
        if let Some(before) = earlier().find(|b| b.parts.iter().any(|p| is_open(&p.mark))) {
            self.breaks("sent past one on its way or uncertain", format!("{} before {}", o.id, before.id));
        }
        if let Some(before) = earlier().find(|b| b.has_pending()).filter(|_| !self.over(o.chat_id, now)) {
            let since = self.clocks.get(&o.chat_id).map(|t| now - *t);
            let example = format!("{} before {}, clock {since:?}", o.id, before.id);
            self.breaks("sent out of order", example);
        }
    }
}
