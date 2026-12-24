//! Random days at the door, against the invariants named in `fetch`. Time passes during
//! the calls. A failure names its seed.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::super::fetch::{place, Fetch, Place, Step, Task, Work};
use super::super::send::{Next, Sends};
use super::super::{Call, Pace};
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
    ill_confirm: Option<u64>,
    placed: u64,
    /// Replaced, withdrawn or confirmed.
    left: Option<u64>,
    read: bool,
}

#[derive(Clone, Debug)]
enum Turn {
    Add(Item),
    Replace(String, Option<(Ill, Span)>),
    Withdraw(String),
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
    seen: Vec<String>,
    delivered: HashMap<String, u64>,
    first_trouble: HashMap<i64, u64>,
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
                        ill_confirm: rng.one_in(8).then(|| 1 + rng.below(60)),
                        placed: at,
                        left: None,
                        read: false,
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
            blind: if rng.one_in(3) { span(&mut rng, 1200) } else { (0, 0) },
            slow: [0, 1, 6][rng.below(3) as usize],
            fetch: Fetch::new(Pace::default()),
            sends: Sends::new(Pace::default()),
            gate: Gate::new(budget as usize).expect("gate"),
            budget,
            outgoing: Vec::new(),
            seen: Vec::new(),
            delivered: HashMap::new(),
            first_trouble: HashMap::new(),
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
                    let item = Item { id: format!("{old}'"), placed: self.t(), ill, left: None, ..self.item(&old).clone() };
                    self.answers.insert(request, item.id.clone());
                    self.queue.push(item.id.clone());
                    self.items.push(item);
                }
                Turn::Withdraw(request) => {
                    if let Some(old) = self.answers.remove(&request) {
                        self.leave(&old);
                    }
                }
                Turn::Restart => {
                    self.fetch = Fetch::new(Pace::default());
                    self.sends = Sends::new(Pace::default());
                    (self.restarted, self.seen) = (self.t(), Vec::new());
                    self.first_trouble.clear();
                    // what reading a terse one told is forgotten too
                    self.items.iter_mut().for_each(|i| i.read = false);
                }
            }
        }
    }

    fn submitting(&self) -> Vec<TelegramId> {
        let waits = |i: &&Item| self.known[&i.request] > self.t();
        self.items.iter().filter(waits).map(|i| TelegramId(i.chat)).collect()
    }

    /// Who has waited for long enough may be passed.
    fn may_pass(&self, chat: i64) -> bool {
        self.first_trouble.get(&chat).is_some_and(|since| self.t() >= since + HOLD)
    }

    fn store(&mut self, id: &str) {
        let item = self.item(id).clone();
        let place = self.seen.iter().position(|s| s == id).expect("only what was listed is read");
        for before in &self.seen[..place] {
            let b = self.item(before);
            let waits = b.chat == item.chat && b.left.is_none() && !self.outgoing.iter().any(|o| o.id == b.id);
            let ill = b.ill.is_some_and(|(ill, _)| ill == Ill::Gone);
            let named = !b.terse || b.read;
            if waits && !ill && named && !self.delivered.contains_key(before) {
                assert!(self.may_pass(item.chat), "seed {}: {id} read before {before} at {}", self.seed, self.t());
            }
        }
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
            for before in self.outgoing[..at].iter().filter(|o| o.chat_id == chat && o.has_pending()) {
                assert!(self.may_pass(chat.0), "seed {}: {id} sent before {} at {}", self.seed, before.id, self.t());
            }
            self.sends.begun(chat, self.now);
            self.sends.ended(chat, &Ok(9), self.now);
            self.outgoing[at].parts[0].mark = SENT;
            self.delivered.insert(id, self.t());
        }
    }

    fn sort(&mut self) -> (Queue, Vec<Work>) {
        let (mut entries, mut tasks, submitting) = (Vec::new(), Vec::new(), self.submitting());
        for id in &self.queue {
            let i = self.item(id);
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
                Place::Read => tasks.push(Work { task: read, of: of.into_iter().collect() }),
                Place::Nothing => {}
                Place::Unclaimed(_) => {
                    for c in &submitting {
                        self.first_trouble.entry(c.0).or_insert((self.now - self.start).as_secs());
                    }
                    tasks.push(Work { task: Task::Unknown { id }, of: submitting.clone() });
                }
                other => panic!("seed {}: {other:?}", self.seed),
            }
            entries.push(entry);
        }
        let poll_after = Some(Duration::from_secs(60));
        self.seen = self.queue.clone();
        (Queue { entries, unknown: 0, poll_after }, tasks)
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
            return self.item(id).ill_confirm.map(|told| Error::Busy(secs(told)));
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
        if let (Some(_), Step::Do(task)) = (&refusal, &step) {
            let chat = self.item(task.id()).chat;
            let t = self.t();
            self.first_trouble.entry(chat).or_insert(t);
        }
        if let Some(e) = refusal {
            let pass = self.gate.enter(1, self.now).expect("free");
            let (call, task) = match &step {
                Step::Do(task @ Task::Confirm { .. }) => (Call::Confirm, Some(task)),
                Step::Do(task) => (Call::Read, Some(task)),
                _ => (Call::Queue, None),
            };
            self.fetch.failed(call, task, e, &pass, self.now);
            return;
        }
        if let Some((q, tasks)) = listed {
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
                self.fetch.done(&task);
            }
            Task::Read { request_id, .. } | Task::Check { request_id, .. } => {
                let check = matches!(task, Task::Check { .. });
                let t = self.t();
                match holds {
                    None if check => {
                        self.outgoing.retain(|o| o.id != id);
                        self.fetch.done(&task);
                    }
                    Some(now) if check && (gone || now == id) => {
                        self.fetch.done(&task);
                        self.fetch.checked(&id);
                    }
                    Some(now) if !gone && now == id => {
                        self.store(&id);
                        self.fetch.done(&task);
                        self.fetch.read(&id);
                    }
                    Some(_) if !gone => {
                        let sent = |o: &OutboxRecord| !o.has_pending();
                        self.outgoing.retain(|o| !o.is_answer || o.request_id != *request_id || sent(o));
                        self.first_trouble.entry(self.item(&id).chat).or_insert(t);
                        self.fetch.replaced(&task, self.now);
                    }
                    _ => {
                        let chat = self.item(&id).chat;
                        self.first_trouble.entry(chat).or_insert(t);
                        self.fetch.gone(&task, self.now);
                    }
                }
            }
            Task::ReadMessage { .. } if gone => drop(self.fetch.gone(&task, self.now)),
            Task::ReadMessage { .. } => {
                self.items.iter_mut().filter(|i| i.id == id).for_each(|i| i.read = true);
                let (about, chat) = (self.item(&id).request.clone(), TelegramId(self.item(&id).chat));
                if self.known[&about] > self.t() {
                    let of = self.submitting();
                    let t = self.t();
                    for c in &of {
                        self.first_trouble.entry(c.0).or_insert(t);
                    }
                    self.fetch.learned(&id, about, of, self.now);
                } else if self.fetch.must_wait(&id, chat, self.now) {
                    self.fetch.identified(&id, about, chat);
                } else {
                    self.store(&id);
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
            self.send();
            // the submitter asks as well
            if self.rng.one_in(3) {
                let _ = self.gate.poll(Poll::Status, self.now);
            }
            match self.fetch.next(&self.outgoing, &self.gate, self.now) {
                Step::Wait(until) => {
                    let mut wake: HashSet<u64> = self.known.values().chain(self.active.values()).copied().collect();
                    wake.extend(self.plan.iter().filter(|(_, t)| matches!(t, Turn::Restart)).map(|(at, _)| *at));
                    let next = wake.into_iter().filter(|at| *at > self.t()).min().unwrap_or(DAY);
                    let chat = self.outgoing.iter().any(OutboxRecord::has_pending).then_some(self.now + SECOND);
                    let until = until.into_iter().chain(chat).min().unwrap_or(self.start + Duration::from_secs(DAY));
                    assert!(until > self.now, "seed {}: a wait for nothing", self.seed);
                    self.now = until.min(self.start + Duration::from_secs(next));
                }
                step => self.call(step),
            }
        }
    }

    /// The longest waits in seconds: of customers without any trouble, and of the others.
    fn judge(&self) -> [u64; 2] {
        let mut longest = [0, 0];
        let quiet = self.outages.iter().map(|((_, to), _)| *to).chain([self.blind.1, self.restarted]).max();
        for i in self.items.iter().filter(|i| i.ill.is_none()) {
            let siblings = || self.items.iter().filter(|s| s.chat == i.chat);
            let trouble = siblings().any(|s| s.ill.is_some() || s.left.is_some_and(|_| !self.delivered.contains_key(&s.id)))
                || siblings().any(|s| self.known[&s.request] > 0);
            let known = self.known[&i.request];
            let from = [i.placed, self.active[&i.chat], known, quiet.unwrap_or(0)].into_iter().max().unwrap_or(0);
            let bound = bound(self.budget) + if trouble { HOLD } else { 0 };
            let end = self.delivered.get(&i.id).copied();
            if end.is_none() && i.left.is_some_and(|left| left < from + bound) || from + bound > DAY {
                continue;
            }
            let wait = end.unwrap_or(DAY).saturating_sub(from);
            assert!(wait <= bound, "seed {}: {i:?} waited {wait} from {from}, budget {}", self.seed, self.budget);
            longest[usize::from(trouble)] = longest[usize::from(trouble)].max(wait);
        }
        longest
    }
}

/// Two rounds of everybody's turns, and a pause of a minute with each.
fn bound(budget: u64) -> u64 {
    match budget {
        3 => 2400,
        _ => 1800,
    }
}

const FOUND: [u64; 12] = [1511, 1996, 2364, 2514, 2743, 3551, 3663, 3756, 3934, 4884, 5115, 14077];

#[test]
fn everyone_has_a_turn_whatever_happens_to_the_others() {
    let mut failed = Vec::new();
    // the others once found what the first days do not show
    for seed in (1..=200).chain(FOUND) {
        let mut w = World::new(seed);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            w.run();
            w.judge()
        }));
        if ran.is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "{} days failed: {:?}", failed.len(), &failed[..failed.len().min(20)]);
}
