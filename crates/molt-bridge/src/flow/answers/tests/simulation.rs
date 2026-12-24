//! Random days at the door and at Telegram, lived through by the real [`Desk`], [`Post`] and
//! store. Time passes during the calls, and things happen meanwhile. `oracle` judges each
//! step, and `judge` whether all arrived and was confirmed. A failure names its seed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::desk::{Desk, Post, Reply, View};
use super::super::fetch::{entry_id, Standing, Step, Task};
use super::super::Pace;
use super::oracle::{Need, Oracle, Seen};
use super::{message, SECOND};
use crate::consulate::{Answer, DaoMessage, Entry, Error, Queue, RequestResult, RequestStatus, Status};
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{
    Bot, Customer, CustomerState, Ended, IdempotencyKey, InboxState, NewMessage, OutboxRecord, PartMark, Private, Profile,
    Store, TelegramId, NOBODY,
};
use crate::telegram;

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
    /// With a pause of its own.
    NotSynced(u64),
    Unknown(u64),
    Gone,
}

impl Ill {
    fn error(self) -> Error {
        let secs = Duration::from_secs;
        match self {
            Ill::Busy(told) => Error::Busy(secs(told)),
            Ill::Limited(told) => Error::RateLimited(secs(told)),
            Ill::Paused(told) => Error::Paused(secs(told)),
            Ill::Own => Error::BadRequest,
            Ill::NotSynced(told) => Error::NotSynced(secs(told)),
            Ill::Unknown(told) => Error::Unknown { status: 503, code: "other", retry_after: Some(secs(told)) },
            Ill::Gone => Error::NotFound,
        }
    }
}

/// Seconds since the start.
type Span = (u64, u64);
type Illness = Option<(Ill, Span)>;

/// An answer or message at the door.
#[derive(Clone, Debug)]
struct Item {
    id: String,
    request: String,
    chat: TelegramId,
    is_answer: bool,
    /// The queue does not say what it is about.
    terse: bool,
    parts: usize,
    ill: Illness,
    ill_confirm: Illness,
    placed: u64,
    /// Replaced, withdrawn, expired or confirmed.
    left: Option<u64>,
    /// Not in the queue until then, though it holds.
    hidden: u64,
    /// Past its retention, and nothing took its place.
    deleted: bool,
}

#[derive(Debug)]
struct Asked {
    chat: TelegramId,
    key: IdempotencyKey,
    status: Status,
    expired: bool,
    /// The answer that holds.
    answer: Option<String>,
    /// Its body is stored, and when its id is.
    submitting: bool,
    known: Option<u64>,
}

#[derive(Clone, Debug)]
enum Turn {
    Submit(String),
    Known(String),
    Add(Item),
    /// A new answer, in place of the old one if there is one.
    Answer(String, Illness),
    /// The first answer is decided once more, with the id it had.
    Again(String),
    Withdraw(String, Status),
    Expire(String),
    ExpireMessage(String),
    /// The submitter asks for the status.
    Look(String),
    /// The queue leaves the answer out for some seconds.
    Hide(String, u64),
    Restart,
    Leave(TelegramId),
    Return(TelegramId),
    Resolve(String, usize, bool),
    TakeReport(IdempotencyKey),
}

struct Flight {
    ends: Instant,
    chat: TelegramId,
    id: String,
    part: usize,
    result: Result<i64, telegram::Error>,
}

struct World {
    rng: Rng,
    start: Instant,
    now: Instant,
    plan: Vec<(u64, Turn)>,
    store: Arc<Store>,
    requests: HashMap<String, Asked>,
    items: Vec<Item>,
    /// Ids in the order of the queue.
    queue: Vec<String>,
    /// The last list, without what was confirmed since.
    listing: Vec<String>,
    active_from: HashMap<TelegramId, u64>,
    outages: Vec<(Span, bool)>,
    blind: Span,
    blind_ill: Ill,
    slow: u64,
    desk: Desk,
    post: Post,
    told: Standing,
    post_wakes: Option<Instant>,
    flights: Vec<Flight>,
    gate: Arc<Gate>,
    budget: u64,
    /// Parts that arrived or may have.
    out: HashSet<(String, usize)>,
    resolving: HashSet<(String, usize)>,
    reports: HashSet<String>,
    settled: HashMap<String, u64>,
    to_confirm: HashMap<String, u64>,
    confirmed: HashMap<String, u64>,
    /// So far. A call of an earlier one ends unheard.
    runs: usize,
    /// What reading a terse message told in this run.
    named: HashSet<String>,
    /// Whose text the bridge has got.
    heard: HashSet<String>,
    /// Requests the submitter saw answered while no answer was stored, and when.
    looks: HashMap<String, u64>,
    oracle: Oracle,
    /// The last trouble that is nobody's own.
    calm: u64,
}

fn illness(rng: &mut Rng, often: u64) -> Illness {
    let from = rng.below(DAY);
    let span = if rng.one_in(2) { (0, u64::MAX) } else { (from, from + rng.below(2400)) };
    let told = [1, 5, 60, 200][rng.below(4) as usize];
    let short = told.min(60);
    let all = [
        Ill::Busy(short),
        Ill::Limited(short),
        Ill::Paused(short),
        Ill::Own,
        Ill::NotSynced(told),
        Ill::Unknown(told),
        Ill::Gone,
    ];
    let ill = all[rng.below(all.len() as u64) as usize];
    rng.one_in(often).then_some((ill, span))
}

fn ill_confirm(rng: &mut Rng) -> Illness {
    illness(rng, 6).map(|(ill, span)| (if ill == Ill::Gone { Ill::Own } else { ill }, span))
}

fn within((from, to): Span, t: u64) -> bool {
    from <= t && t < to
}

fn unreachable() -> net::Error {
    net::Error { host: "127.0.0.1".into(), kind: Kind::Connect }
}

fn text(id: &str, parts: usize) -> Private {
    let long = if parts > 1 { "x".repeat(3900) } else { String::new() };
    Private::new((0..parts).map(|i| format!("{id}/{i} {long}")).collect::<Vec<_>>().join("\n\n"))
}

fn body() -> Private {
    Private::new("{}")
}

fn new_store(chats: &[TelegramId], messages: usize, rng: &mut Rng) -> (Store, Vec<(TelegramId, IdempotencyKey)>) {
    let store = Store::in_memory().expect("store");
    store.set_bot(&Bot { id: 42, token: Private::new("42:x") }).expect("bot");
    store.add_door_key(&Private::new("mrk_0123456789abcdef_first")).expect("door key");
    for chat in chats {
        let profile = Profile { first_name: Private::new("A"), last_name: None, username: None };
        store.add_customer(&Customer { user_id: *chat, profile, state: CustomerState::Active }).expect("customer");
    }
    let of = |i: usize, chat| NewMessage {
        update_id: i as i64,
        chat_id: chat,
        message_id: i as i64,
        date: 1_790_000_000,
        edit_date: None,
        reply_to: None,
        text: Some(Private::new("?")),
        omitted: None,
    };
    let all: Vec<_> = (0..messages).map(|i| of(i + 1, chats[rng.below(chats.len() as u64) as usize])).collect();
    store.commit_batch(1, &all).expect("batch");
    let keys = store.inbox().expect("inbox").into_iter().map(|m| (m.chat_id, m.key)).collect();
    (store, keys)
}

impl World {
    fn new(seed: u64) -> World {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut plan = Vec::new();
        let chats = [1, 2, 3].map(TelegramId);
        let messages = 4 + rng.below(10) as usize;
        let (store, keys) = new_store(&chats, messages, &mut rng);
        let mut requests = HashMap::new();
        for (i, (chat, key)) in keys.into_iter().enumerate() {
            let at = rng.below(DAY / 2);
            let r = format!("r{i}");
            plan.push((at, Turn::Submit(r.clone())));
            plan.push((if rng.one_in(4) { at + rng.below(1200) } else { at }, Turn::Known(r.clone())));
            let asked = Asked { chat, key, status: Status::Open, expired: false, answer: None, submitting: false, known: None };
            requests.insert(r.clone(), asked);
            if rng.one_in(2) {
                let item = Item {
                    id: format!("m{i}"),
                    request: r.clone(),
                    chat,
                    is_answer: false,
                    terse: rng.one_in(2),
                    parts: parts(&mut rng),
                    ill: illness(&mut rng, 3),
                    ill_confirm: ill_confirm(&mut rng),
                    placed: at,
                    left: None,
                    hidden: 0,
                    deleted: false,
                };
                plan.push((at, Turn::Add(item)));
                if rng.one_in(3) {
                    plan.push((at + rng.below(1800), Turn::ExpireMessage(format!("m{i}"))));
                }
            }
            for _ in 0..rng.below(4) {
                plan.push((at + rng.below(3600), Turn::Look(r.clone())));
            }
            let mut again = at + rng.below(300);
            plan.push((again, Turn::Answer(r.clone(), illness(&mut rng, 3))));
            let often = if rng.one_in(3) { rng.below(20) } else { rng.below(2) };
            for _ in 0..often {
                again += 1 + rng.below(500);
                plan.push((again, Turn::Answer(r.clone(), illness(&mut rng, 3))));
            }
            if rng.one_in(8) {
                plan.push((again + rng.below(900), Turn::Again(r.clone())));
            }
            if rng.one_in(3) {
                let status = [Status::Withdrawn, Status::Discarded, Status::Open][rng.below(3) as usize];
                let at = again + rng.below(900);
                plan.push((at, Turn::Withdraw(r.clone(), status)));
                if status == Status::Open {
                    let back = if rng.one_in(2) { Turn::Again(r.clone()) } else { Turn::Answer(r.clone(), None) };
                    plan.push((at + 1 + rng.below(900), back));
                }
            }
            if rng.one_in(8) {
                plan.push((again + rng.below(3600), Turn::Expire(r.clone())));
            }
            for _ in 0..if rng.one_in(4) { 1 + rng.below(3) } else { 0 } {
                let long = if rng.one_in(3) { rng.below(3600) } else { rng.below(600) };
                plan.push((at + rng.below(3600), Turn::Hide(r.clone(), long)));
            }
        }
        if rng.one_in(2) {
            plan.push((rng.below(DAY / 2), Turn::Restart));
        }
        let mut active_from = HashMap::new();
        for chat in chats {
            let from = if rng.one_in(3) { rng.below(DAY / 2) } else { 0 };
            if from > 0 {
                plan.extend([(0, Turn::Leave(chat)), (from, Turn::Return(chat))]);
            }
            active_from.insert(chat, from);
            // a sign of life now and then
            for _ in 0..rng.below(4) {
                plan.push((from + rng.below(DAY), Turn::Return(chat)));
            }
        }
        let span = |rng: &mut Rng, long| {
            let from = rng.below(DAY / 2);
            (from, from + rng.below(long))
        };
        let outages = (0..rng.below(3)).map(|_| (span(&mut rng, 2400), rng.one_in(2))).collect();
        let budget = [3, 10, 60][rng.below(3) as usize];
        let (start, store) = (Instant::now(), Arc::new(store));
        let mut w = World {
            start,
            now: start,
            plan: Vec::new(),
            requests,
            items: Vec::new(),
            queue: Vec::new(),
            listing: Vec::new(),
            active_from,
            outages,
            blind: match rng.below(6) {
                0 | 1 => span(&mut rng, 1200),
                2 => (rng.below(DAY / 2), u64::MAX),
                _ => (0, 0),
            },
            blind_ill: [Ill::Busy(30), Ill::Own, Ill::NotSynced(200), Ill::Unknown(90)][rng.below(4) as usize],
            slow: [0, 1, 6][rng.below(3) as usize],
            desk: Desk::new(store.clone(), Pace::default()),
            post: Post::new(store.clone(), Pace::default()),
            store,
            told: Standing::default(),
            post_wakes: None,
            flights: Vec::new(),
            gate: Arc::new(Gate::new(budget as usize).expect("gate")),
            budget,
            out: HashSet::new(),
            resolving: HashSet::new(),
            reports: HashSet::new(),
            settled: HashMap::new(),
            to_confirm: HashMap::new(),
            confirmed: HashMap::new(),
            runs: 0,
            named: HashSet::new(),
            heard: HashSet::new(),
            looks: HashMap::new(),
            oracle: Oracle::new(Pace::default(), budget),
            calm: 0,
            rng,
        };
        plan.into_iter().for_each(|(at, turn)| w.later(at, turn));
        w
    }

    fn t(&self) -> u64 {
        (self.now - self.start).as_secs()
    }

    fn at(&self, t: u64) -> Instant {
        self.start + Duration::from_secs(t)
    }

    fn later(&mut self, at: u64, turn: Turn) {
        let i = self.plan.partition_point(|(t, _)| *t <= at);
        self.plan.insert(i, (at, turn));
    }

    fn item(&self, id: &str) -> &Item {
        self.items.iter().find(|i| i.id == id).expect("item")
    }

    fn change(&mut self, id: &str, f: impl FnOnce(&mut Item)) {
        f(self.items.iter_mut().find(|i| i.id == id).expect("item"));
    }

    fn asked(&mut self, request: &str) -> &mut Asked {
        self.requests.get_mut(request).expect("request")
    }

    fn active(&self, chat: TelegramId) -> bool {
        self.store.customer(chat).expect("read").expect("customer").state == CustomerState::Active
    }

    fn set_active(&self, chat: TelegramId, active: bool) {
        let state = if active { CustomerState::Active } else { CustomerState::Left };
        self.store.set_customer_state(chat, state).expect("customer");
    }

    // --- elsewhere ---

    fn leave(&mut self, request: &str) {
        let t = self.t();
        if let Some(id) = self.asked(request).answer.take() {
            self.queue.retain(|q| *q != id);
            self.change(&id, |i| i.left = Some(t));
        }
    }

    fn place(&mut self, item: Item) {
        if item.is_answer {
            self.leave(&item.request.clone());
            let asked = self.asked(&item.request);
            (asked.answer, asked.status) = (Some(item.id.clone()), Status::Answered);
        }
        self.items.retain(|i| i.id != item.id);
        self.queue.push(item.id.clone());
        self.items.push(item);
    }

    fn is_final(&self, request: &str) -> bool {
        let r = &self.requests[request];
        r.expired || matches!(r.status, Status::Withdrawn | Status::Discarded)
    }

    fn turn(&mut self, turn: Turn) {
        let t = self.t();
        match turn {
            Turn::Submit(r) => {
                let (key, chat) = (self.requests[&r].key.clone(), self.requests[&r].chat);
                let active = self.active(chat);
                self.set_active(chat, true);
                assert!(self.store.store_body(&key, &body(), 1).expect("body"));
                self.set_active(chat, active);
                self.asked(&r).submitting = true;
            }
            Turn::Known(r) => {
                self.store.store_request_id(&self.requests[&r].key, &r, 7).expect("request id");
                self.asked(&r).known = Some(t);
            }
            Turn::Add(item) => self.place(Item { placed: t, ..item }),
            Turn::Answer(r, _) | Turn::Again(r) | Turn::Expire(r) | Turn::Withdraw(r, _) if self.is_final(&r) => {}
            Turn::Answer(request, ill) => {
                let n = self.items.iter().filter(|i| i.request == request && i.is_answer).count();
                let (terse, chat) = (false, self.requests[&request].chat);
                let (parts, ill_confirm) = (parts(&mut self.rng), ill_confirm(&mut self.rng));
                let id = format!("a{}{}", request, "'".repeat(n));
                self.place(Item { id, request, chat, is_answer: true, terse, parts, ill, ill_confirm, placed: t, left: None, hidden: 0, deleted: false });
            }
            Turn::Again(request) => {
                let first = self.items.iter().find(|i| i.request == request && i.is_answer).cloned();
                if let Some(first) = first.filter(|i| self.requests[&request].answer.as_ref() != Some(&i.id)) {
                    self.confirmed.remove(&first.id);
                    // the text went when it held no longer
                    self.heard.remove(&first.id);
                    self.place(Item { placed: t, left: None, hidden: 0, deleted: false, ..first });
                }
            }
            Turn::Withdraw(r, status) => {
                self.leave(&r);
                self.asked(&r).status = status;
            }
            Turn::Expire(r) => {
                if let Some(id) = self.requests[&r].answer.clone() {
                    self.leave(&r);
                    self.change(&id, |i| i.deleted = true);
                    self.asked(&r).expired = true;
                }
            }
            Turn::ExpireMessage(id) => {
                self.queue.retain(|q| *q != id);
                self.change(&id, |i| (i.left, i.deleted) = (i.left.or(Some(t)), true));
            }
            Turn::Look(r) => {
                let (key, status) = (self.requests[&r].key.clone(), self.requests[&r].status);
                let m = self.store.message(&key).expect("read").expect("message");
                if m.state != InboxState::Open {
                    return;
                }
                if matches!(status, Status::Withdrawn | Status::Discarded) {
                    return self.store.end_request(&key, Ended::Withdrawn).expect("ended");
                }
                self.store.looked_up(&key, status == Status::Answered).expect("looked up");
                if status == Status::Answered {
                    self.looks.insert(r, t);
                }
            }
            Turn::Hide(r, long) => {
                if let Some(id) = self.requests[&r].answer.clone() {
                    self.change(&id, |i| i.hidden = t + long);
                }
            }
            Turn::Restart => {
                self.runs += 1;
                self.flights.clear();
                self.store.settle_interrupted_sends().expect("settle");
                self.desk = Desk::new(self.store.clone(), Pace::default());
                self.post = Post::new(self.store.clone(), Pace::default());
                self.told = Standing::default();
                self.oracle.restart();
                self.named.clear();
                self.listing.clear();
                self.calm = self.calm.max(t);
                self.after_a_send();
            }
            Turn::Leave(chat) => self.set_active(chat, false),
            Turn::Return(chat) if t >= self.active_from[&chat] => {
                // even one who never seemed gone
                self.set_active(chat, false);
                self.set_active(chat, true);
            }
            Turn::Return(_) => {}
            Turn::Resolve(id, part, arrived) => {
                self.store.resolve(&id, part, arrived).expect("uncertain");
                self.after_a_send();
            }
            Turn::TakeReport(key) => {
                assert!(self.store.store_body(&key, &body(), 1).expect("body"));
                let r = format!("p{}", self.reports.len());
                self.reports.insert(r.clone());
                let asked = Asked { chat: NOBODY, key, status: Status::Open, expired: false, answer: None, submitting: true, known: None };
                self.requests.insert(r.clone(), asked);
                let at = t + self.rng.below(300);
                self.later(at, Turn::Known(r.clone()));
                if self.rng.one_in(2) {
                    let (at, terse) = (t + self.rng.below(600), self.rng.one_in(2));
                    let ill_confirm = ill_confirm(&mut self.rng);
                    let item = Item {
                        id: format!("m{r}"),
                        request: r.clone(),
                        chat: NOBODY,
                        is_answer: false,
                        terse,
                        parts: 1,
                        ill: None,
                        ill_confirm,
                        placed: at,
                        left: None,
                        hidden: 0,
                        deleted: false,
                    };
                    self.later(at, Turn::Add(item));
                }
                if self.rng.one_in(2) {
                    let at = t + self.rng.below(900);
                    self.later(at, Turn::Answer(r, None));
                }
            }
        }
    }

    /// What the operator, the submitter and the calendar make of the store.
    fn after_a_send(&mut self) {
        let t = self.t();
        for o in self.store.outbox().expect("read") {
            if let Some(part) = o.uncertain_part().filter(|p| self.resolving.insert((o.id.clone(), *p))) {
                let (at, arrived) = (t + self.rng.below(900), self.rng.one_in(2));
                self.calm = self.calm.max(at);
                self.later(at, Turn::Resolve(o.id.clone(), part, arrived));
            }
            if o.parts.iter().all(|p| matches!(p.mark, PartMark::Sent { .. } | PartMark::Failed)) {
                self.settled.entry(o.id).or_insert(t);
            }
        }
        for m in self.store.inbox().expect("read") {
            if m.report.is_some() && m.state == InboxState::New && self.reports.insert(m.key.as_str().to_owned()) {
                let at = t + self.rng.below(300);
                self.later(at, Turn::TakeReport(m.key));
            }
        }
    }

    // --- Telegram ---

    fn telegram(&mut self) -> Result<i64, telegram::Error> {
        // the second half of the day shows whether all recovers
        if self.t() > DAY / 2 || !self.rng.one_in(6) {
            return Ok(9);
        }
        Err(match self.rng.below(6) {
            0 | 1 => telegram::Error::RetryAfter(Duration::from_secs([1, 30, 300][self.rng.below(3) as usize])),
            2 => telegram::Error::NotSent(unreachable()),
            3 => telegram::Error::MaybeSent(telegram::Doubt::Server(502)),
            4 => telegram::Error::Blocked,
            _ => telegram::Error::Rejected { status: 400, description: "chat not found" },
        })
    }

    fn send(&mut self) {
        self.post_wakes = loop {
            let letter = match self.post.next(&self.told, self.now).expect("store") {
                Ok(letter) => letter,
                Err(until) => break until,
            };
            let outgoing = self.store.outgoing().expect("read");
            let at = outgoing.iter().position(|o| o.id == letter.id).expect("stored");
            self.oracle.sent(at, &outgoing, self.now);
            let part = (letter.id.clone(), letter.part);
            let item = self.item(&letter.id);
            if item.chat != letter.chat || !letter.text.expose().starts_with(&format!("{}/{}", part.0, part.1)) {
                self.oracle.breaks("another text or customer", format!("{part:?}"));
            }
            if !self.out.insert(part.clone()) {
                self.oracle.breaks("sent twice", format!("{part:?}"));
            }
            let most = if self.rng.one_in(5) { 120_000 } else { 1500 };
            let ends = self.now + Duration::from_millis(1 + self.rng.below(most));
            let result = self.telegram();
            self.flights.push(Flight { ends, chat: letter.chat, id: part.0, part: part.1, result });
        };
    }

    fn landed(&mut self, f: Flight) {
        let t = self.t();
        if f.result.is_err() {
            self.calm = self.calm.max(t + 60);
        }
        match &f.result {
            Ok(_) | Err(telegram::Error::MaybeSent(_)) => {}
            Err(e) => {
                self.out.remove(&(f.id.clone(), f.part));
                if let telegram::Error::RetryAfter(told) = e {
                    self.calm = self.calm.max(t + told.as_secs());
                }
            }
        }
        self.post.ended(f.chat, f.id, f.part, f.result, self.now, &|_| ()).expect("store");
        if !self.active(f.chat) && t >= self.active_from[&f.chat] {
            let at = t + self.rng.below(900);
            self.calm = self.calm.max(at);
            self.later(at, Turn::Return(f.chat));
        }
        self.after_a_send();
    }

    // --- time ---

    /// `wake`: only until something is stored.
    fn pass(&mut self, to: Instant, wake: bool) {
        let commits = self.store.commits();
        let before = *commits.borrow();
        let mut sent = 0;
        loop {
            // nothing else changes what can be sent
            let is_time = self.post_wakes.is_some_and(|t| t <= self.now);
            if is_time || sent != *commits.borrow() {
                self.send();
                sent = *commits.borrow();
            }
            if wake && *commits.borrow() != before {
                return;
            }
            let flight = self.flights.iter().map(|f| f.ends).min();
            let turn = self.plan.first().map(|(at, _)| self.at(*at));
            let wakes = self.post_wakes.filter(|t| *t > self.now);
            let Some(next) = [flight, turn, wakes].into_iter().flatten().min().filter(|t| *t <= to) else { break };
            self.now = self.now.max(next);
            if turn.is_some_and(|t| t <= self.now) {
                let (_, turn) = self.plan.remove(0);
                self.turn(turn);
            } else if let Some(i) = self.flights.iter().position(|f| f.ends <= self.now) {
                let flight = self.flights.swap_remove(i);
                self.landed(flight);
            }
        }
        self.now = self.now.max(to);
    }

    // --- the door ---

    fn refusal(&self, step: &Step) -> Option<Error> {
        let t = self.t();
        if let Some((_, paused)) = self.outages.iter().find(|(span, _)| within(*span, t)) {
            return Some(if *paused { Error::Paused(3600 * SECOND) } else { Error::NotSent(unreachable()) });
        }
        let Step::Do(task) = step else {
            return within(self.blind, t).then(|| self.blind_ill.error());
        };
        let ill = match task {
            Task::Confirm { id } => self.item(id).ill_confirm,
            // a result is that of the answer which holds now
            _ => {
                let id = task.request_id().map_or(Some(task.id()), |r| self.requests[r].answer.as_deref())?;
                self.item(id).ill
            }
        };
        if ill.is_none_or(|(_, span)| !within(span, t)) && self.is_deleted(task) {
            return Some(Error::NotFound);
        }
        ill.filter(|(_, span)| within(*span, t)).map(|(ill, _)| ill.error())
    }

    fn is_deleted(&self, task: &Task) -> bool {
        task.request_id().is_none() && self.item(task.id()).deleted
    }

    fn says(&mut self, step: &Step) -> Result<Reply, Error> {
        if let Some(e) = self.refusal(step) {
            return Err(e);
        }
        let t = self.t();
        let Step::Do(task) = step else {
            let listed = self.queue.iter().map(|id| self.item(id)).filter(|i| i.hidden <= t);
            let entries = listed.map(|i| match i.is_answer {
                true => Entry::Answer { request_id: i.request.clone(), answer_id: i.id.clone(), available_until: None },
                false => message(&i.id, (!i.terse).then_some(&i.request)),
            });
            let poll_after = Some(Duration::from_secs(60));
            return Ok(Reply::Queue(Queue { entries: entries.collect(), unknown: 0, poll_after }));
        };
        if let Task::Confirm { id } = task {
            self.queue.retain(|q| q != id);
            let (left, id) = (self.item(id).left.unwrap_or(t), id.clone());
            self.change(&id, |i| i.left = Some(left));
            return Ok(Reply::Confirmed);
        }
        let of = |i: &Item| text(&i.id, i.parts);
        let Some(request) = task.request_id() else {
            let i = self.item(task.id());
            let m = DaoMessage { id: i.id.clone(), about: Some(i.request.clone()), text: Some(of(i)), has_json: false };
            return Ok(Reply::Message(m));
        };
        let r = &self.requests[request];
        let answer = r.answer.as_ref().map(|id| self.item(id));
        let answer = answer.map(|i| Answer { id: i.id.clone(), text: Some(of(i)), has_json: false, replaces: vec![] });
        let id = request.to_owned();
        let request = RequestStatus { id, status: r.status, received_at: None, poll_after: None, expired: r.expired };
        Ok(Reply::Result(RequestResult { request, answer }))
    }

    /// What the entries of the last list need, by what is true at the door and stored here.
    fn needs(&self, outgoing: &[OutboxRecord]) -> Vec<Seen> {
        let submitting: Vec<TelegramId> =
            self.requests.values().filter(|r| r.submitting && r.known.is_none()).map(|r| r.chat).collect();
        let shelf: Vec<String> = self.store.shelf().expect("read").into_iter().map(|s| s.id).collect();
        let mut seen = Vec::new();
        for id in shelf.iter().filter(|id| !self.listing.contains(id)) {
            seen.push(Seen { id: id.clone(), subject: id.clone(), of: submitting.clone(), need: Need::Unknown });
        }
        for m in self.store.inbox().expect("read").iter().filter(|m| m.answered && m.chat_id != NOBODY) {
            let id = m.request_id.clone().expect("known");
            if !self.listing.iter().any(|l| self.item(l).is_answer && self.item(l).request == id) {
                seen.push(Seen { subject: id.clone(), id, of: vec![m.chat_id], need: Need::Told });
            }
        }
        for id in &self.listing {
            let i = self.item(id);
            let is_named = !i.terse || self.named.contains(id);
            let is_known = is_named && self.requests[&i.request].known.is_some();
            let open = outgoing.iter().find(|o| o.id == *id).cloned();
            let (need, of) = match open.or_else(|| self.store.answer(id).expect("read")) {
                Some(o) if !o.holds || o.parts.iter().any(|p| p.mark == PartMark::Dropped) => (Need::Read, vec![i.chat]),
                Some(o) if o.confirmed => (Need::Confirm, vec![]),
                Some(_) => continue,
                None if !is_named => (Need::Read, vec![]),
                None if !is_known => (Need::Unknown, submitting.clone()),
                None if i.chat == NOBODY => (Need::Confirm, vec![]),
                None => (Need::Read, vec![i.chat]),
            };
            let subject = if i.is_answer && need == Need::Read { i.request.clone() } else { id.clone() };
            seen.push(Seen { id: id.clone(), subject, of, need });
        }
        seen
    }

    fn call(&mut self, step: Step, view: &View) {
        let run = self.runs;
        let time = |w: &mut World| Duration::from_millis(w.rng.below(500 * w.slow + 1));
        let to = self.now + time(self);
        self.pass(to, false);
        let reply = self.says(&step);
        let to = self.now + time(self);
        self.pass(to, false);
        if self.runs != run {
            return;
        }

        if let (Ok(Reply::Message(m)), Step::Do(Task::ReadMessage { .. })) = (&reply, &step) {
            self.named.insert(m.id.clone());
        }
        let text = match &reply {
            Ok(Reply::Message(m)) => Some((m.id.clone(), false)),
            Ok(Reply::Result(r)) => r.answer.as_ref().map(|a| (a.id.clone(), true)),
            _ => None,
        };
        let outgoing = self.store.outgoing().expect("read");
        self.oracle.update(self.needs(&outgoing), &outgoing, self.now);
        let news = self.judged(&step, &reply, &outgoing);
        let gate = self.gate.clone();
        let pass = gate.enter(1, self.now).expect("free");
        self.desk.replied(&step, reply, view, &pass, self.now, &|_| ()).expect("store");
        if let Some((id, is_answer)) = text.filter(|(id, _)| self.item(id).chat != NOBODY) {
            self.kept(id, is_answer);
        }
        news(self);
        if matches!(step, Step::Do(Task::Read { .. } | Task::Check { .. } | Task::Answered { .. })) {
            self.after_a_send();
        }
    }

    /// What was read is stored by now, whatever it was asked for.
    fn kept(&mut self, id: String, is_answer: bool) {
        let is_there = match self.store.answer(&id).expect("read") {
            Some(o) => !is_answer || (o.holds && o.parts.iter().all(|p| p.mark != PartMark::Dropped)),
            None => !is_answer && self.store.shelf().expect("read").iter().any(|s| s.id == id),
        };
        if !is_there {
            self.oracle.breaks("read and not kept", id.clone());
        }
        self.heard.insert(id);
    }

    /// Tells the oracle what the reply means, once the bridge has acted on it.
    fn judged(&self, step: &Step, reply: &Result<Reply, Error>, outgoing: &[OutboxRecord]) -> Box<dyn FnOnce(&mut World)> {
        let step = step.clone();
        let task = match &step {
            Step::Do(task) => task.clone(),
            _ => Task::Unknown { id: String::new() },
        };
        let (is_check, id) = (matches!(task, Task::Check { .. }), task.id().to_owned());
        let settled = move |task: Task, holds: bool| -> Box<dyn FnOnce(&mut World)> {
            Box::new(move |w| {
                w.oracle.settled(&task);
                if holds {
                    w.oracle.holds(task.id());
                }
            })
        };
        let confirmed = move |task: Task| -> Box<dyn FnOnce(&mut World)> {
            Box::new(move |w| {
                let t = w.t();
                w.confirmed.insert(id.clone(), t);
                w.to_confirm.remove(&id);
                w.listing.retain(|l| *l != id);
                w.oracle.settled(&task);
                w.oracle.confirmed(&id);
            })
        };
        match reply {
            Err(Error::NotFound) if matches!(task, Task::Confirm { .. }) => confirmed(task),
            Err(Error::NotFound) if is_check => settled(task, true),
            Err(Error::NotFound) if task.id() != "" => Box::new(move |w| w.oracle.nothing(&task, w.now)),
            Err(e) => {
                let e = e.clone();
                Box::new(move |w| w.oracle.failed(&step, &e, w.now))
            }
            Ok(Reply::Confirmed) => confirmed(task),
            Ok(Reply::Message(_)) => settled(task, is_check),
            Ok(Reply::Queue(q)) => {
                let all: Vec<String> = q.entries.iter().map(|e| entry_id(e).to_owned()).collect();
                let subject = |id: &String| {
                    let i = self.item(id);
                    if i.is_answer { i.request.clone() } else { id.clone() }
                };
                let news: Vec<String> = all.iter().filter(|id| !self.listing.contains(id)).map(subject).collect();
                let requests: HashSet<String> =
                    all.iter().map(|id| self.item(id)).filter(|i| i.is_answer).map(|i| i.request.clone()).collect();
                let stored = self.store.outbox().expect("read");
                let again: HashSet<String> = stored
                    .iter()
                    .filter(|o| o.is_answer && requests.contains(&o.request_id))
                    .map(|o| o.id.clone())
                    .collect();
                let mut still: HashSet<String> = all.iter().flat_map(|id| [subject(id), id.clone()]).collect();
                still.extend(outgoing.iter().flat_map(|o| [o.id.clone(), o.request_id.clone()]));
                Box::new(move |w| {
                    w.listing = all.clone();
                    let listed = w.listing.clone();
                    w.named.retain(|id| listed.contains(id));
                    w.oracle.listed(all, &news, |s| still.contains(s), |id| again.contains(id), w.now);
                })
            }
            Ok(Reply::Result(r)) => {
                let stored = self.store.outbox().expect("read");
                let of_it = |o: &&OutboxRecord| o.is_answer && o.holds && task.request_id() == Some(&o.request_id);
                let named = stored.iter().filter(of_it).find(|o| self.oracle.is_named(&o.id)).cloned();
                let expired = r.request.status == Status::Answered;
                let holds = match &r.answer {
                    Some(a) => Some(a.id.clone()),
                    // only the text is deleted, of the one that held last
                    None if expired && is_check => Some(task.id().to_owned()),
                    None if expired => named.map(|o| o.id.clone()),
                    None => None,
                };
                Box::new(move |w| {
                    match (&holds, &task) {
                        (Some(id), Task::Read { id: asked, .. }) if id != asked => w.oracle.replaced(&task, w.now),
                        (None, Task::Read { .. } | Task::Answered { .. }) => w.oracle.nothing(&task, w.now),
                        _ => w.oracle.settled(&task),
                    }
                    if let Some(id) = holds {
                        w.oracle.holds(&id);
                    }
                })
            }
        }
    }

    fn run(&mut self) {
        let (mut steps, end) = (0, self.at(DAY));
        while self.now < end {
            steps += 1;
            assert!(steps < 50_000, "busy without end at {}", self.t());
            // nothing comes between a reply and this; what is taken from the shelf stays named
            self.named.extend(self.store.shelf().expect("read").into_iter().map(|s| s.id));
            let view = self.desk.view(self.now, &|_| ()).expect("store");
            self.oracle.look(self.needs(&view.outgoing), &view.outgoing, self.now);
            for o in view.outgoing.iter().filter(|o| o.to_confirm()) {
                let t = self.t();
                self.to_confirm.entry(o.id.clone()).or_insert(t);
            }
            self.told = self.desk.standing(&view, self.now);
            self.oracle.held(&self.told.good, &view.outgoing, self.now);
            self.send();
            // the submitter asks as well
            if self.rng.one_in(3) && self.gate.poll(Poll::Status, self.now).is_ok() {
                self.oracle.polled(self.now);
            }
            match self.desk.next(&view, &self.gate, self.now) {
                Step::Wait(until) => {
                    self.oracle.idle(&view.outgoing, self.now);
                    assert!(until.is_none_or(|t| t > self.now), "a wait for nothing at {}", self.t());
                    self.pass(until.unwrap_or(end).min(end), true);
                }
                step => {
                    self.oracle.step(&step, &view.outgoing, self.now);
                    self.call(step, &view);
                }
            }
        }
    }

    /// Whether all arrived in time and was confirmed.
    fn judge(&mut self) {
        let is_blind = self.blind.1 == u64::MAX;
        let blind = if is_blind { 0 } else { self.blind.1 };
        let quiet = self.outages.iter().map(|((_, to), _)| *to).chain([blind, self.calm]).max().unwrap_or(0);
        let bound = bound(self.budget);
        let healed = |ill: Illness| ill.map_or(0, |(_, (_, to))| to);
        let mut late = Vec::new();
        for i in &self.items {
            let known = self.requests[&i.request].known.unwrap_or(u64::MAX);
            let stored = self.store.answer(&i.id).expect("read");
            let stored = stored.is_some_and(|o| o.parts.iter().all(|p| p.mark != PartMark::Dropped));
            // a queue that never answers again names no entry again
            let is_named = self.listing.contains(&i.id) || stored || self.confirmed.contains_key(&i.id);
            // but the status may have told of an answer
            let look = self.looks.get(&i.request).copied().filter(|t| i.is_answer && *t >= i.placed);
            let is_named = is_named || look.is_some();
            let known = if is_blind { known.max(look.unwrap_or(0)) } else { known };
            let of_customer = i.chat != NOBODY;
            let until = |ready: u64| ready.saturating_add(bound + HOLD);
            if !is_blind || is_named {
                let active = self.active_from.get(&i.chat).copied().unwrap_or(0);
                let ready = [i.placed, i.hidden, active, known, quiet].into_iter().max().unwrap_or(0);
                let (ready, end) = if of_customer {
                    (ready.max(healed(i.ill)), self.settled.get(&i.id))
                } else {
                    (ready.max(healed(i.ill_confirm)), self.confirmed.get(&i.id))
                };
                let has_it = i.deleted && of_customer && self.heard.contains(&i.id);
                let stays = has_it || i.left.is_none_or(|left| left >= until(ready));
                if until(ready) <= DAY && stays && end.is_none_or(|end| *end > until(ready)) {
                    late.push(("late", format!("{i:?}: ready {ready}, settled {end:?}")));
                }
            }
            if let Some(from) = self.to_confirm.get(&i.id) {
                let from = (*from).max(quiet).max(healed(i.ill_confirm));
                if from.saturating_add(bound) <= DAY {
                    late.push(("unconfirmed", format!("{i:?}: to confirm since {from}")));
                }
            }
        }
        late.into_iter().for_each(|(rule, example)| self.oracle.breaks(rule, example));
    }
}

fn parts(rng: &mut Rng) -> usize {
    if rng.one_in(4) { 2 + rng.below(2) as usize } else { 1 }
}

/// Two rounds of everybody's turns, and a pause of a minute with each.
fn bound(budget: u64) -> u64 {
    match budget {
        3 => 2400,
        _ => 1800,
    }
}

type Broken = BTreeMap<&'static str, Vec<(u64, String)>>;

fn day(seed: u64) -> BTreeMap<&'static str, String> {
    let mut w = World::new(seed);
    w.run();
    w.judge();
    w.oracle.broken
}

/// A day that cannot go on is a broken rule as well.
fn days(seeds: &[u64]) -> Broken {
    let mut broken = Broken::new();
    for seed in seeds {
        match std::panic::catch_unwind(|| day(*seed)) {
            Ok(found) => found.into_iter().for_each(|(rule, example)| broken.entry(rule).or_default().push((*seed, example))),
            Err(_) => broken.entry("no panic").or_default().push((*seed, String::new())),
        }
    }
    broken
}

fn check(seeds: Vec<u64>, threads: usize) {
    let mut broken = Broken::new();
    std::thread::scope(|s| {
        let days = |c: &[u64]| days(c);
        let threads: Vec<_> = seeds.chunks(seeds.len().div_ceil(threads)).map(|c| s.spawn(move || days(c))).collect();
        for found in threads.into_iter().map(|t| t.join().expect("thread")) {
            found.into_iter().for_each(|(rule, mut days)| broken.entry(rule).or_default().append(&mut days));
        }
    });
    for (rule, days) in &broken {
        println!("{rule}: {} days, seed {}: {}", days.len(), days[0].0, days[0].1);
    }
    assert!(broken.is_empty(), "{:?}", broken.keys());
}

#[test]
fn every_rule_holds_on_every_day() {
    check((1..=60).collect(), 4);
}

/// `SEEDS=200001-232000`, better with `--release`.
#[test]
#[ignore = "takes long"]
fn every_rule_holds_on_many_more_days() {
    let range = std::env::var("SEEDS").expect("SEEDS");
    let (from, to) = range.split_once('-').expect("from-to");
    check((from.parse().expect("from")..=to.parse().expect("to")).collect(), 8);
}
