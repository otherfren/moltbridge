//! Random days at the door. Time passes during the calls. `oracle` judges each step, and
//! `judge` whether all arrived and was confirmed. A failure names its seed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use super::super::fetch::{entry_id, place, Fetch, Place, Step, Task, Work};
use super::super::send::{Next, Sends};
use super::super::{Call, Pace};
use super::oracle::{Oracle, Seen};
use super::{message, out, request, SECOND, SENT};
use crate::consulate::{Entry, Error, Queue};
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{OutboxRecord, PartMark, TelegramId};

const DAY: u64 = 4 * 3600;
const HOLD: u64 = 600;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ill {
    Busy(u64),
    Limited(u64),
    Paused(u64),
    Own,
    Gone,
}

/// Seconds since the start.
type Span = (u64, u64);

#[derive(Clone, Debug)]
struct Item {
    id: String,
    request: String,
    chat: i64,
    is_answer: bool,
    /// The queue does not say what it is about.
    terse: bool,
    ill: Option<(Ill, Span)>,
    /// Seconds told, and whether it is the limit of confirmations.
    ill_confirm: Option<(u64, bool)>,
    placed: u64,
    /// Replaced, withdrawn or confirmed.
    left: Option<u64>,
    /// Not in the queue until then, though it holds.
    hidden: u64,
    /// Listed for the first time in this run.
    listed: Option<u64>,
}

#[derive(Clone, Debug)]
enum Turn {
    Add(Item),
    Replace(String, Option<(Ill, Span)>),
    Withdraw(String),
    /// The queue leaves the answer out for some seconds.
    Hide(String, u64),
    Restart,
}

struct World {
    seed: u64,
    rng: Rng,
    start: Instant,
    now: Instant,
    plan: Vec<(u64, Turn)>,
    items: Vec<Item>,
    /// Ids in the order of the queue.
    queue: Vec<String>,
    /// The answer that holds, per request.
    answers: HashMap<String, String>,
    /// When the id of a request is stored here.
    known: HashMap<String, u64>,
    active: HashMap<i64, u64>,
    outages: Vec<(Span, bool)>,
    blind: Span,
    slow: u64,
    fetch: Fetch,
    sends: Sends,
    gate: Gate,
    budget: u64,
    outgoing: Vec<OutboxRecord>,
    delivered: HashMap<String, u64>,
    confirmed: HashMap<String, u64>,
    /// What reading a terse message told in this run.
    named: HashSet<String>,
    oracle: Oracle,
    restarted: u64,
}

fn illness(rng: &mut Rng) -> Option<(Ill, Span)> {
    let from = rng.below(DAY);
    let span = if rng.one_in(2) { (0, u64::MAX) } else { (from, from + rng.below(2400)) };
    let told = [1, 5, 60][rng.below(3) as usize];
    let ill = [Ill::Busy(told), Ill::Limited(told), Ill::Paused(told), Ill::Own, Ill::Gone][rng.below(5) as usize];
    rng.one_in(3).then_some((ill, span))
}

impl World {
    fn new(seed: u64) -> World {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut plan, mut known) = (Vec::new(), HashMap::new());
        for i in 0..4 + rng.below(10) {
            let (chat, at) = (1 + rng.below(3) as i64, rng.below(DAY / 2));
            let request = format!("r{i}");
            known.insert(request.clone(), if rng.one_in(5) { at + rng.below(1200) } else { 0 });
            for (is_answer, n) in [(false, u64::from(rng.one_in(2))), (true, 1)] {
                for _ in 0..n {
                    let at = if is_answer { at + rng.below(300) } else { at };
                    let item = Item {
                        id: format!("{}{i}", if is_answer { "a" } else { "m" }),
                        request: request.clone(),
                        chat,
                        is_answer,
                        terse: !is_answer && rng.one_in(2),
                        ill: illness(&mut rng),
                        ill_confirm: rng.one_in(8).then(|| (1 + rng.below(60), rng.one_in(3))),
                        placed: at,
                        left: None,
                        hidden: 0,
                        listed: None,
                    };
                    plan.push((at, Turn::Add(item)));
                }
            }
            let mut again = at + 300;
            let often = if rng.one_in(3) { rng.below(20) } else { rng.below(2) };
            for _ in 0..often {
                again += 1 + rng.below(500);
                plan.push((again, Turn::Replace(request.clone(), illness(&mut rng))));
            }
            if rng.one_in(6) {
                plan.push((again + rng.below(900), Turn::Withdraw(request.clone())));
            }
            for _ in 0..if rng.one_in(4) { 1 + rng.below(3) } else { 0 } {
                plan.push((at + rng.below(3600), Turn::Hide(request.clone(), rng.below(600))));
            }
        }
        if rng.one_in(2) {
            plan.push((rng.below(DAY / 2), Turn::Restart));
        }
        plan.sort_by_key(|(at, _)| *at);
        let span = |rng: &mut Rng, long| {
            let from = rng.below(DAY / 2);
            (from, from + rng.below(long))
        };
        let outages = (0..rng.below(3)).map(|_| (span(&mut rng, 2400), rng.one_in(2))).collect();
        let budget = [3, 10, 60][rng.below(3) as usize];
        let start = Instant::now();
        World {
            seed,
            start,
            now: start,
            plan,
            items: Vec::new(),
            queue: Vec::new(),
            answers: HashMap::new(),
            known,
            active: (1..4).map(|c| (c, if rng.one_in(3) { rng.below(DAY / 2) } else { 0 })).collect(),
            outages,
            blind: match rng.below(6) {
                0 | 1 => span(&mut rng, 1200),
                2 => (rng.below(DAY / 2), u64::MAX),
                _ => (0, 0),
            },
            slow: [0, 1, 6][rng.below(3) as usize],
            fetch: Fetch::new(Pace::default()),
            sends: Sends::new(Pace::default()),
            gate: Gate::new(budget as usize).expect("gate"),
            budget,
            outgoing: Vec::new(),
            delivered: HashMap::new(),
            confirmed: HashMap::new(),
            named: HashSet::new(),
            oracle: Oracle::new(Pace::default(), budget),
            restarted: 0,
            rng,
        }
    }

    fn t(&self) -> u64 {
        (self.now - self.start).as_secs()
    }

    fn item(&self, id: &str) -> &Item {
        self.items.iter().find(|i| i.id == id).expect("item")
    }

    fn leave(&mut self, id: &str) {
        let t = self.t();
        self.queue.retain(|q| q != id);
        self.items.iter_mut().filter(|i| i.id == id).for_each(|i| i.left = Some(t));
    }

    /// What happens elsewhere meanwhile.
    fn elsewhere(&mut self) {
        while self.plan.first().is_some_and(|(at, _)| *at <= self.t()) {
            match self.plan.remove(0).1 {
                Turn::Add(item) => {
                    if item.is_answer {
                        self.answers.insert(item.request.clone(), item.id.clone());
                    }
                    self.queue.push(item.id.clone());
                    self.items.push(Item { placed: self.t(), ..item });
                }
                Turn::Replace(request, ill) => {
                    let Some(old) = self.answers.get(&request).cloned() else { continue };
                    self.leave(&old);
                    let item = Item { id: format!("{old}'"), placed: self.t(), ill, left: None, hidden: 0, listed: None, ..self.item(&old).clone() };
                    self.answers.insert(request, item.id.clone());
                    self.queue.push(item.id.clone());
                    self.items.push(item);
                }
                Turn::Withdraw(request) => {
                    if let Some(old) = self.answers.remove(&request) {
                        self.leave(&old);
                    }
                }
                Turn::Hide(request, long) => {
                    let (until, id) = (self.t() + long, self.answers.get(&request).cloned());
                    self.items.iter_mut().filter(|i| Some(&i.id) == id.as_ref()).for_each(|i| i.hidden = until);
                }
                Turn::Restart => {
                    self.fetch = Fetch::new(Pace::default());
                    self.sends = Sends::new(Pace::default());
                    self.restarted = self.t();
                    self.oracle.restart();
                    self.named.clear();
                    self.items.iter_mut().for_each(|i| i.listed = None);
                }
            }
        }
    }

    fn submitting(&self) -> Vec<TelegramId> {
        let waits = |i: &&Item| self.known[&i.request] > self.t();
        self.items.iter().filter(waits).map(|i| TelegramId(i.chat)).collect()
    }

    fn store(&mut self, id: &str) {
        let item = self.item(id).clone();
        self.oracle.stored(id, TelegramId(item.chat), self.now);
        if item.is_answer {
            self.outgoing.retain(|o| !o.is_answer || o.request_id != item.request);
        }
        if !self.delivered.contains_key(id) {
            let o = out(item.chat, id, &[PartMark::Pending]);
            self.outgoing.push(OutboxRecord { request_id: item.request, is_answer: item.is_answer, ..o });
        }
    }

    fn send(&mut self) {
        let standing = self.fetch.standing(&self.outgoing, self.now);
        let active = self.active.iter().filter(|(_, from)| **from <= self.t()).map(|(c, _)| TelegramId(*c)).collect();
        while let Next::Go { id, chat, .. } = self.sends.next(&self.outgoing, &standing, &active, self.now) {
            let at = self.outgoing.iter().position(|o| o.id == id).expect("stored");
            self.oracle.sent(at, &self.outgoing, self.now);
            self.sends.begun(chat, self.now);
            self.sends.ended(chat, &Ok(9), self.now);
            self.outgoing[at].parts[0].mark = SENT;
            self.delivered.insert(id, self.t());
        }
    }

    fn sort(&mut self) -> (Queue, Vec<Work>, Vec<Seen>) {
        let (mut entries, mut tasks, submitting) = (Vec::new(), Vec::new(), self.submitting());
        let (mut seen, t) = (Vec::new(), self.t());
        for i in self.items.iter_mut().filter(|i| self.queue.contains(&i.id) && i.hidden <= t) {
            i.listed.get_or_insert(t);
        }
        for id in &self.queue {
            let i = self.item(id);
            if i.hidden > t {
                continue;
            }
            let is_named = !i.terse || self.named.contains(id);
            let mut see = |of: &[TelegramId], unknown: bool| {
                let subject = if i.is_answer && !unknown { &i.request } else { id };
                seen.push(Seen { id: id.clone(), subject: subject.clone(), of: of.to_vec(), unknown });
            };
            let entry = if i.is_answer {
                Entry::Answer { request_id: i.request.clone(), answer_id: id.clone(), available_until: None }
            } else {
                message(id, (!i.terse).then_some(&i.request))
            };
            let about = if i.terse { self.fetch.about(id) } else { Some(i.request.as_str()) };
            let of = about.filter(|_| self.known[&i.request] <= self.t()).map(|_| TelegramId(i.chat));
            let id = id.clone();
            let read = if i.is_answer {
                Task::Read { request_id: i.request.clone(), id: id.clone() }
            } else {
                Task::ReadMessage { id: id.clone() }
            };
            let o = self.outgoing.iter().find(|o| o.id == id);
            match place(&entry, o, about, of.map(request).as_ref(), None) {
                Place::Read if self.delivered.contains_key(&id) => {}
                Place::Read => {
                    see(&[TelegramId(i.chat)][..usize::from(is_named)], false);
                    tasks.push(Work { task: read, of: of.into_iter().collect() });
                }
                Place::Nothing => {}
                Place::Unclaimed(_) => {
                    see(&submitting, true);
                    tasks.push(Work { task: Task::Unknown { id }, of: submitting.clone() });
                }
                other => panic!("seed {}: {other:?}", self.seed),
            }
            entries.push(entry);
        }
        let poll_after = Some(Duration::from_secs(60));
        (Queue { entries, unknown: 0, poll_after }, tasks, seen)
    }

    fn refusal(&self, step: &Step) -> Option<Error> {
        let t = self.t();
        let within = |(from, to): Span| from <= t && t < to;
        if let Some((_, paused)) = self.outages.iter().find(|(span, _)| within(*span)) {
            let closed = Error::NotSent(net::Error { host: "127.0.0.1".into(), kind: Kind::Connect });
            return Some(if *paused { Error::Paused(3600 * SECOND) } else { closed });
        }
        let Step::Do(task) = step else {
            return within(self.blind).then_some(Error::Busy(30 * SECOND));
        };
        let secs = Duration::from_secs;
        if let Task::Confirm { id } = task {
            let refuse = |(told, limit)| if limit { Error::RateLimited(secs(told)) } else { Error::Busy(secs(told)) };
            return self.item(id).ill_confirm.map(refuse);
        }
        // a result is that of the answer which holds now
        let id = task.request_id().map_or(Some(task.id()), |r| self.answers.get(r).map(String::as_str))?;
        match self.item(id).ill.filter(|(_, span)| within(*span))?.0 {
            Ill::Busy(told) => Some(Error::Busy(secs(told))),
            Ill::Limited(told) => Some(Error::RateLimited(secs(told))),
            Ill::Paused(told) => Some(Error::Paused(secs(told))),
            Ill::Own => Some(Error::BadRequest),
            Ill::Gone => None,
        }
    }

    fn is_gone(&self, id: &str) -> bool {
        let t = self.t();
        self.item(id).ill.is_some_and(|(ill, (from, to))| ill == Ill::Gone && from <= t && t < to)
    }

    fn call(&mut self, step: Step) {
        let refusal = self.refusal(&step);
        let listed = (step == Step::Queue && refusal.is_none()).then(|| self.sort());
        let (holds, gone) = match &step {
            Step::Do(task) => {
                let holds = task.request_id().map_or(Some(task.id().to_owned()), |r| self.answers.get(r).cloned());
                let gone = holds.as_deref().is_none_or(|id| self.is_gone(id));
                (holds, gone)
            }
            _ => (None, false),
        };
        self.now += Duration::from_millis(self.rng.below(1000 * self.slow + 1));
        if let Some(e) = refusal {
            let pass = self.gate.enter(1, self.now).expect("free");
            let (call, task) = match &step {
                Step::Do(task @ Task::Confirm { .. }) => (Call::Confirm, Some(task)),
                Step::Do(task) => (Call::Read, Some(task)),
                _ => (Call::Queue, None),
            };
            self.oracle.failed(&step, &e, self.now);
            if let Some(Task::Check { id, .. }) = task {
                self.oracle.check_failed(TelegramId(self.item(id).chat), self.now);
            }
            self.fetch.failed(call, task, e, &pass, self.now);
            return;
        }
        if let Some((q, tasks, seen)) = listed {
            let all = q.entries.iter().map(|e| entry_id(e).to_owned()).collect();
            self.oracle.listed(seen, all, &self.outgoing, self.now);
            self.fetch.listed(&q, tasks, &self.outgoing, self.now);
            return;
        }
        let Step::Do(task) = step else { return };
        let id = task.id().to_owned();
        match &task {
            Task::Unknown { .. } => panic!("nothing to ask"),
            Task::Confirm { .. } => {
                self.outgoing.retain(|o| o.id != id);
                self.leave(&id);
                self.confirmed.insert(id, self.t());
                self.oracle.settled(&task);
                self.fetch.done(&task);
            }
            Task::Read { request_id, .. } | Task::Check { request_id, .. } => {
                let check = matches!(task, Task::Check { .. });
                match holds {
                    None if check => {
                        self.outgoing.retain(|o| o.id != id);
                        self.oracle.settled(&task);
                        self.fetch.done(&task);
                    }
                    Some(now) if check && (gone || now == id) => {
                        self.oracle.settled(&task);
                        self.oracle.holds(&id);
                        self.fetch.done(&task);
                        self.fetch.checked(&id);
                    }
                    Some(now) if !gone && now == id => {
                        self.store(&id);
                        self.oracle.settled(&task);
                        self.fetch.done(&task);
                        self.fetch.read(&id);
                    }
                    Some(_) if !gone => {
                        let sent = |o: &OutboxRecord| !o.has_pending();
                        self.outgoing.retain(|o| !o.is_answer || o.request_id != *request_id || sent(o));
                        self.oracle.nothing(&task, self.now);
                        if check {
                            self.oracle.check_failed(TelegramId(self.item(&id).chat), self.now);
                        }
                        self.fetch.replaced(&task, self.now);
                    }
                    _ => {
                        self.oracle.nothing(&task, self.now);
                        self.fetch.gone(&task, self.now);
                    }
                }
            }
            Task::ReadMessage { .. } if gone => {
                self.oracle.nothing(&task, self.now);
                self.fetch.gone(&task, self.now);
            }
            Task::ReadMessage { .. } => {
                self.named.insert(id.clone());
                let (about, chat) = (self.item(&id).request.clone(), TelegramId(self.item(&id).chat));
                if self.known[&about] > self.t() {
                    let of = self.submitting();
                    self.oracle.told_whose(&id, &of, true, self.now);
                    self.fetch.learned(&id, about, of, self.now);
                } else if self.fetch.must_wait(&id, chat, self.now) {
                    self.oracle.told_whose(&id, &[chat], false, self.now);
                    self.fetch.identified(&id, about, chat);
                } else {
                    self.oracle.told_whose(&id, &[chat], false, self.now);
                    self.store(&id);
                    self.oracle.settled(&task);
                    self.fetch.done(&task);
                    self.fetch.read(&id);
                }
            }
        }
    }

    fn run(&mut self) {
        let mut steps = 0;
        while self.t() < DAY {
            steps += 1;
            assert!(steps < 100_000, "seed {}: busy without end at {}", self.seed, self.t());
            self.elsewhere();
            if self.fetch.waits_for_a_request() {
                self.fetch.submitting(&self.submitting());
            }
            self.oracle.look(&self.outgoing, self.now);
            self.send();
            // the submitter asks as well
            if self.rng.one_in(3) && self.gate.poll(Poll::Status, self.now).is_ok() {
                self.oracle.polled(self.now);
            }
            match self.fetch.next(&self.outgoing, &self.gate, self.now) {
                Step::Wait(until) => {
                    self.oracle.idle(&self.outgoing, self.now);
                    let mut wake: HashSet<u64> = self.known.values().chain(self.active.values()).copied().collect();
                    wake.extend(self.plan.iter().filter(|(_, t)| matches!(t, Turn::Restart)).map(|(at, _)| *at));
                    let next = wake.into_iter().filter(|at| *at > self.t()).min().unwrap_or(DAY);
                    let chat = self.outgoing.iter().any(OutboxRecord::has_pending).then_some(self.now + SECOND);
                    let until = until.into_iter().chain(chat).min().unwrap_or(self.start + Duration::from_secs(DAY));
                    assert!(until > self.now, "seed {}: a wait for nothing", self.seed);
                    self.now = until.min(self.start + Duration::from_secs(next));
                }
                step => {
                    self.oracle.step(&step, &self.outgoing, self.now);
                    self.call(step);
                }
            }
        }
    }

    /// Whether all arrived in time and was confirmed.
    fn judge(&mut self) {
        let is_blind = self.blind.1 == u64::MAX;
        let blind = if is_blind { 0 } else { self.blind.1 };
        let quiet = self.outages.iter().map(|((_, to), _)| *to).chain([blind, self.restarted]).max().unwrap_or(0);
        let bound = bound(self.budget);
        let mut late = Vec::new();
        for i in &self.items {
            let known = self.known[&i.request];
            // a queue that never answers again names no entry again
            if is_blind && (i.listed.is_none() || known > 0 || i.hidden > 0) {
                continue;
            }
            let healed = i.ill.map_or(0, |(_, (_, to))| to);
            let ready = [i.placed, i.hidden, self.active[&i.chat], known, quiet, healed].into_iter().max().unwrap_or(0);
            let end = self.delivered.get(&i.id).copied();
            let until = |from: u64| from.saturating_add(bound + HOLD);
            if until(ready) <= DAY && i.left.is_none_or(|left| left >= until(ready)) && end.is_none_or(|end| end > until(ready)) {
                late.push(("late", format!("{i:?}: ready {ready}, delivered {end:?}")));
            }
            let Some(from) = end.map(|end| end.max(quiet)).filter(|_| i.ill_confirm.is_none()) else { continue };
            let confirmed = self.confirmed.get(&i.id).copied();
            if from + bound <= DAY && i.left.is_none_or(|left| left >= from + bound) && confirmed.is_none_or(|t| t > from + bound) {
                late.push(("unconfirmed", format!("{i:?}: delivered {end:?}, confirmed {confirmed:?}")));
            }
        }
        late.into_iter().for_each(|(rule, example)| self.oracle.breaks(rule, example));
    }
}

/// Two rounds of everybody's turns, and a pause of a minute with each.
fn bound(budget: u64) -> u64 {
    match budget {
        3 => 2400,
        _ => 1800,
    }
}

#[test]
fn every_rule_holds_on_every_day() {
    let mut broken: BTreeMap<&str, Vec<(u64, String)>> = BTreeMap::new();
    // the others once found a mistake that the first days do not show
    for seed in (1..=200).chain([102_273, 102_831]) {
        let mut w = World::new(seed);
        w.run();
        w.judge();
        for (rule, example) in w.oracle.broken {
            broken.entry(rule).or_default().push((seed, example));
        }
    }
    for (rule, days) in &broken {
        println!("{rule}: {} days, seed {}: {}", days.len(), days[0].0, days[0].1);
    }
    assert!(broken.is_empty(), "{:?}", broken.keys());
}
