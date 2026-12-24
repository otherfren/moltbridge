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
    /// Not listed: only the status told that the request is answered.
    Told,
}

/// An entry that is not settled.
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
    /// For whom the last call was, as it began.
    asked_for: Vec<TelegramId>,
    /// For whom the stored ones are.
    whose: HashMap<String, TelegramId>,
    /// In its order.
    listed: Vec<String>,
    told: HashSet<String>,
    /// Sent in their turn, or tried.
    went: HashSet<String>,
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
    /// Its last answer was a refusal, whose pause counts.
    queue_refused: bool,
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
            asked_for: Vec::new(),
            whose: HashMap::new(),
            listed: Vec::new(),
            told: HashSet::new(),
            went: HashSet::new(),
            checked: HashSet::new(),
            queue_due: None,
            clocks: HashMap::new(),
            turn: 0,
            tried: HashMap::new(),
            ready: HashMap::new(),
            pauses: HashMap::new(),
            queue_early: None,
            queue_refused: false,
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
        self.listed.iter().any(|l| l == id) || self.checked.contains(id)
    }

    /// To be called before each reply. `waits`: the entries of the last list and what each needs
    /// now.
    pub fn update(&mut self, waits: Vec<Seen>, outgoing: &[OutboxRecord], now: Instant) {
        self.waits = waits;
        self.whose = outgoing.iter().map(|o| (o.id.clone(), o.chat_id)).collect();
        self.see(outgoing, now);
    }

    /// To be called before each decision, also one to wait. Stops the clocks of customers for
    /// whom nothing waits.
    pub fn look(&mut self, waits: Vec<Seen>, outgoing: &[OutboxRecord], now: Instant) {
        self.update(waits, outgoing, now);
        let mut waiting: HashSet<TelegramId> = HashSet::new();
        for w in self.waits.iter().filter(|w| self.holds_others(w)) {
            waiting.extend(&w.of);
        }
        let open = outgoing.iter().filter(|o| o.has_pending() && !self.stands(&o.id));
        waiting.extend(open.map(|o| o.chat_id));
        self.clocks.retain(|c, _| waiting.contains(c));
        let at_once = self.waits.iter().filter(|w| matches!(w.need, Need::Unknown | Need::Told)).flat_map(|w| w.of.clone());
        self.start(&at_once.collect::<Vec<_>>(), now);
        self.see(outgoing, now);
        let told: HashSet<String> = self.waits.iter().filter(|w| w.need == Need::Told).map(|w| w.id.clone()).collect();
        if !told.is_subset(&self.told) && !self.queue_refused {
            // the queue tells the order as well
            self.queue_early = None;
        }
        self.told = told;
    }

    fn holds_others(&self, w: &Seen) -> bool {
        w.need == Need::Told || (w.need != Need::Confirm && !self.gone.contains(&w.id))
    }

    fn over(&self, chat: TelegramId, now: Instant) -> bool {
        self.clocks.get(&chat).is_some_and(|since| now >= *since + self.pace.hold)
    }

    fn start(&mut self, of: &[TelegramId], now: Instant) {
        for c in of {
            self.clocks.entry(*c).or_insert(now);
        }
    }

    /// The unread entry listed before `id` that it has to wait for.
    fn holder(&self, id: &str, chat: TelegramId) -> Option<&Seen> {
        let at = |id: &str| self.listed.iter().position(|l| l == id);
        let place = at(id)?;
        self.waits.iter().find(|w| w.of.contains(&chat) && self.holds_others(w) && at(&w.id).is_some_and(|p| p < place))
    }

    fn all_ready(&self, outgoing: &[OutboxRecord], now: Instant) -> Vec<(Kind, String, String)> {
        let rested = |subject: &str| self.pauses.get(subject).is_none_or(|r| now >= r.until);
        let mut all = Vec::new();
        if self.queue_due.is_none_or(|t| now >= t) {
            all.push((Kind::Queue, QUEUE.to_owned(), String::new()));
        }
        for w in self.waits.iter().filter(|w| rested(&w.subject)) {
            match w.need {
                Need::Unknown => {}
                Need::Told if !w.of.iter().all(|c| self.over(*c, now)) => {}
                Need::Confirm => all.push((Kind::Confirm, w.id.clone(), w.id.clone())),
                Need::Read | Need::Told => all.push((Kind::Read, w.subject.clone(), w.id.clone())),
            }
        }
        for o in outgoing.iter().filter(|o| o.has_pending() && !self.stands(&o.id)) {
            let subject = if o.is_answer { &o.request_id } else { &o.id };
            if rested(subject) {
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
        self.asked_for.clear();
        if let Step::Do(task) = step {
            self.asked_for.extend(self.whose.get(task.id()));
            self.waits.iter().filter(|w| w.id == task.id()).for_each(|w| self.asked_for.extend(&w.of));
        }
        let before = |until: Option<Instant>| until.is_some_and(|t| now < t);
        let own = if kind == Kind::Confirm { self.no_confirm } else { self.no_poll };
        if before(self.closed) || before(own) {
            self.breaks("a call in a pause", format!("{step:?}"));
        }
        let rest = self.pauses.get(&subject).map(|r| r.from).filter(|_| kind != Kind::Queue);
        if before(rest) || (kind == Kind::Queue && before(self.queue_early)) {
            self.breaks("a call before its time", format!("{step:?}"));
        }
        let too_early = |w: &&Seen| w.need == Need::Told && w.subject == subject && !w.of.iter().all(|c| self.over(*c, now));
        if self.waits.iter().any(|w| too_early(&w)) {
            self.breaks("asked before the queue could tell the order", format!("{step:?}"));
        }
        if matches!(step, Step::Do(t) if self.waits.iter().any(|w| w.need == Need::Unknown && w.id == t.id())) {
            self.breaks("asked for what is read or has no room", format!("{step:?}"));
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

    /// `good`: what the bridge would send now.
    pub fn held(&mut self, good: &HashSet<String>, outgoing: &[OutboxRecord], now: Instant) {
        for o in outgoing.iter().filter(|o| o.has_pending() && self.stands(&o.id) && !good.contains(&o.id)) {
            let waits = self.waits.iter().any(|w| w.of.contains(&o.chat_id) && self.holds_others(w));
            if !waits || self.over(o.chat_id, now) {
                return self.breaks("held for nothing", o.id.clone());
            }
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

    /// `subjects`: of its entries that were not in the list before. `again`: whether it names
    /// another answer to the same request.
    pub fn listed(
        &mut self,
        all: Vec<String>,
        subjects: &[String],
        still: impl Fn(&str) -> bool,
        again: impl Fn(&str) -> bool,
        now: Instant,
    ) {
        self.down = (0, None);
        (self.queue_due, self.queue_early) = (Some(now + self.pace.queue), Some(now + self.pace.queue));
        self.queue_refused = false;
        self.listed = all;
        self.checked.retain(|id| !self.listed.contains(id) && !again(id));
        self.gone.retain(|id| self.listed.contains(id));
        self.pauses.retain(|subject, _| still(subject) || self.told.contains(subject));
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
            Error::NotSynced(told) | Error::Unknown { retry_after: Some(told), .. } => pause = (*told).max(first),
            _ => {}
        }
        self.down = down;
        let Step::Do(task) = step else {
            self.queue_due = Some(now + pause.max(self.pace.longest) + first);
            self.queue_early = Some(now + pause);
            self.queue_refused = true;
            return;
        };
        // the limit of confirmations is nobody's own
        if kind != Kind::Confirm || !matches!(error, Error::RateLimited(_)) {
            self.rest(key(task), pause, now);
        }
        if kind == Kind::Read {
            self.failed_for(now);
        }
    }

    fn rest(&mut self, subject: String, pause: Duration, now: Instant) {
        let r = self.pauses.entry(subject).or_insert(Rest { failures: 0, from: now, until: now });
        r.failures += 1;
        r.from = now + self.pace.backoff(r.failures).max(pause);
        r.until = r.from + self.pace.first;
    }

    fn failed_for(&mut self, now: Instant) {
        let of = std::mem::take(&mut self.asked_for);
        self.start(&of, now);
    }

    /// The door has nothing there, or a newer one that it did not list yet.
    pub fn nothing(&mut self, task: &Task, now: Instant) {
        self.down = (0, None);
        self.rest(key(task), self.pace.first, now);
        self.failed_for(now);
        self.gone.insert(task.id().to_owned());
    }

    /// The door named a newer one, so the queue is read again at once.
    pub fn replaced(&mut self, task: &Task, now: Instant) {
        self.nothing(task, now);
        if !self.queue_refused {
            (self.queue_due, self.queue_early) = (None, None);
        }
    }

    pub fn settled(&mut self, task: &Task) {
        self.down = (0, None);
        self.pauses.remove(&key(task));
        // it was read, so it is there
        self.gone.remove(task.id());
    }

    /// The door took it off the queue.
    pub fn confirmed(&mut self, id: &str) {
        self.listed.retain(|l| l != id);
    }

    /// The door named it as the one that holds, though not in the queue.
    pub fn holds(&mut self, id: &str) {
        if !self.listed.iter().any(|l| l == id) {
            self.checked.insert(id.to_owned());
        }
    }

    /// Whether it named this one so since the last list.
    pub fn is_named(&self, id: &str) -> bool {
        self.checked.contains(id)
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
        if self.over(o.chat_id, now) {
            return;
        }
        let since = self.clocks.get(&o.chat_id).map(|t| now - *t);
        if let Some(before) = earlier().find(|b| b.has_pending()) {
            let example = format!("{} before {}, clock {since:?}", o.id, before.id);
            self.breaks("sent out of order", example);
        }
        // the first part decided that, or an earlier try of it
        let had_its_turn = !self.went.insert(o.id.clone());
        if had_its_turn || o.parts.iter().any(|p| matches!(p.mark, PartMark::Sent { .. } | PartMark::Failed)) {
            return;
        }
        if let Some(before) = self.holder(&o.id, o.chat_id) {
            let example = format!("{} before {}, clock {since:?}", o.id, before.id);
            self.breaks("sent past one not read", example);
        }
        let at = |id: &str| self.listed.iter().position(|l| l == id);
        let pending = outgoing.iter().filter(|b| b.chat_id == o.chat_id && b.has_pending());
        if let Some(before) = pending.filter(|b| at(&b.id).is_some() && at(&b.id) < at(&o.id)).map(|b| b.id.clone()).next() {
            self.breaks("sent against the order of the queue", format!("{} before {before}, clock {since:?}", o.id));
        }
    }
}
