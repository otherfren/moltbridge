use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;
use crate::bridge::{DeliveryState as D, Inbound, InboundOp, Incoming, Mark};
use crate::store::mode::Access;
use crate::store::{create_key_file, Lineage, Private};
use crate::testing::dao::{Call, FakeDao};

const BOT: &str = "0123456789abcdef";
const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_first";
const CHATS: [&str; 2] = ["7314159265", "7314159266"];

/// A messenger that takes what it is told to, and everything else.
#[derive(Default)]
struct Out {
    sent: Mutex<Vec<(String, String, Option<String>)>>,
    next: Mutex<VecDeque<Sent>>,
}

impl Messenger for Out {
    async fn send(&self, context: &str, text: &str, answers: Option<&str>) -> Sent {
        let mut sent = self.sent.lock().expect("sent");
        sent.push((context.into(), text.into(), answers.map(Into::into)));
        let reference = sent.len().to_string();
        self.next.lock().expect("next").pop_front().unwrap_or(Sent::Accepted { reference })
    }
}

impl Out {
    fn count(&self) -> usize {
        self.sent.lock().expect("sent").len()
    }

    fn then(&self, sent: Sent) {
        self.next.lock().expect("next").push_back(sent);
    }
}

struct World {
    _tmp: tempfile::TempDir,
    store: Store,
    dao: FakeDao,
    out: Out,
    now: Cell<u64>,
    step: Cell<u64>,
}

type R<'a> = Rounds<'a, FakeDao, Out>;

fn code(n: usize) -> String {
    format!("{:064x}", 0xb0 + n)
}

fn customer(n: usize) -> String {
    b::customer_id(BOT, &b::context_id(&[3; 32], "telegram", "42", CHATS[n]))
}

impl World {
    async fn new() -> World {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        let mut store = Store::create(&data, &key).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let dao = FakeDao::new(RID, KEY);
        dao.bot(BOT, "42", [3; 32], KEY, &store.ensure_machine_key().expect("identity").public());
        for n in 0..CHATS.len() {
            dao.invite(BOT, &format!("{:016x}", n + 1), &Private::new(code(n)), 90_000);
        }
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        let access = Access { key: Private::new(KEY), credential: Private::new("credential") };
        store.found_bridge(RID, row, access).expect("bridge");
        World { _tmp: tmp, store, dao, out: Out::default(), now: Cell::new(0), step: Cell::new(0) }
    }

    fn rounds(&self) -> R<'_> {
        Rounds::new(&self.dao, &self.out, &self.store).expect("rounds")
    }

    fn pass(&self, secs: u64) {
        self.dao.advance(secs);
        self.now.set(self.now.get() + secs);
    }

    fn intake(&self, n: usize, op: InboundOp) {
        let id = self.step.get() + 1;
        self.step.set(id);
        let step = Inbound { id: id.to_string(), context: Private::new(CHATS[n]), at: id, contact_ms: id * 1000, ops: vec![op] };
        self.store.bridge_intake(Mark::Telegram { offset: id as i64 + 1, received_at: 0 }, &[step]).expect("intake");
    }

    fn says(&self, n: usize, text: &str) {
        let id = self.step.get() + 1;
        self.intake(n, InboundOp::Message(Incoming {
            event: format!("m:{id}"), edits: None, reply_to: None, at: id, text: Some(Private::new(text)), omitted: None,
        }));
    }

    /// Rounds until one moves nothing.
    async fn turn(&self, r: &mut R<'_>) -> Vec<Event> {
        let mut events = Vec::new();
        for _ in 0..40 {
            let mut calls = Calls { polls: 100, checks: 100 };
            let mut report = |e| events.push(e);
            r.sync(&mut calls, &mut report).await.expect("sync");
            let told = r.tell(self.now.get(), &mut calls, &mut report).await.expect("tell");
            let went = r.deliver(self.now.get(), &mut calls, &mut report).await.expect("deliver");
            if !told && !went { return events; }
        }
        panic!("rounds without end");
    }

    /// Customer `n` comes in by their invitation.
    async fn admitted(&self, r: &mut R<'_>, n: usize) {
        self.intake(n, InboundOp::Redeem { code: Private::new(code(n)), name: Private::new("Aurelia"), username: None });
        self.turn(r).await;
        let op = self.store.due(self.now.get(), "").expect("due").redemptions.remove(0).op;
        self.dao.admit(BOT, &op);
        self.pass(600);
        self.turn(r).await;
    }

    async fn reply(&self, r: &mut R<'_>, n: usize, text: &str) -> String {
        self.says(n, "Where is my parcel?");
        self.turn(r).await;
        let id = self.dao.reply(&customer(n), text, self.now.get() + 5000);
        self.pass(600);
        id
    }

    async fn state(&self, id: &str) -> D {
        self.dao.action(id).await.expect("action").state
    }

    fn calls(&self, call: Call) -> usize {
        self.dao.calls().iter().filter(|c| **c == call).count()
    }
}

#[tokio::test]
async fn a_reply_leaves_part_by_part_and_ends_done() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    let events = w.turn(&mut r).await;
    let sent = w.out.sent.lock().expect("sent").clone();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|(chat, _, _)| chat == CHATS[0]));
    assert_eq!(sent.iter().map(|(_, text, _)| text.len()).sum::<usize>(), 8193);
    // only the first part is tied to the customer's message
    assert_eq!(sent.iter().filter(|(_, _, answers)| answers.is_some()).count(), usize::from(sent[0].2.is_some()));
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Part { result: "accepted", .. })).count(), 3);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn under_seats_nothing_leaves_and_the_looks_thin_out() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.seats(1, 2);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 0);
    assert_eq!(w.store.due(w.now.get(), "").expect("due").seats, [(id.clone(), 1, 2)]);
    let mut looks = Vec::new();
    for _ in 0..40 {
        let before = w.calls(Call::Action);
        w.pass(1);
        w.turn(&mut r).await;
        looks.push(w.calls(Call::Action) - before);
    }
    // after 2, 4, 8, 16 and then every 30 seconds
    let at: Vec<_> = looks.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, _)| i + 1).collect();
    assert_eq!(at, [2, 6, 14, 30]);
    assert_eq!(w.out.count(), 0);
    w.dao.seats(2, 2);
    w.pass(30);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn one_customer_on_hold_keeps_nobody_else_waiting() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "Where is my parcel?");
    w.says(1, "And mine?");
    w.turn(&mut r).await;
    let held = w.dao.reply(&customer(0), "Later.", w.now.get() + 5000);
    let free = w.dao.reply(&customer(1), "Now.", w.now.get() + 5000);
    w.dao.hold(&customer(0), 3000);
    w.pass(600);
    w.turn(&mut r).await;
    let sent = w.out.sent.lock().expect("sent").clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0 == CHATS[1] && sent[0].1 == "Now.");
    assert_eq!(w.state(&free).await, D::Done);
    assert_eq!(w.state(&held).await, D::Waiting);
    w.dao.release(&customer(0));
    w.turn(&mut r).await;
    assert_eq!(w.state(&held).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_part_in_doubt_is_never_sent_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    let events = w.turn(&mut r).await;
    assert!(events.contains(&Event::Part { action: id.clone(), part: 0, result: "uncertain" }));
    for _ in 0..5 {
        w.pass(60);
        w.turn(&mut r).await;
    }
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Uncertain);
    assert_eq!(w.store.due(w.now.get(), "").expect("due").uncertain, [(id, 0)]);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_reply_that_cannot_move_is_looked_at_ever_more_rarely() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    w.turn(&mut r).await;
    let before = w.calls(Call::Action);
    for _ in 0..60 {
        w.pass(1);
        w.turn(&mut r).await;
    }
    // after 2, 4, 8, 16 and then every 30 seconds
    assert!((4..=6).contains(&(w.calls(Call::Action) - before)));
}

#[tokio::test]
async fn a_part_surely_not_sent_waits_and_goes_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::NotSent { wait: 5 });
    w.turn(&mut r).await;
    w.pass(4);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Begun);
    w.pass(1);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 2);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_customer_who_left_ends_the_reply() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Refused { reason: "blocked", left: true });
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::CustomerLeft);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
}

#[tokio::test]
async fn a_refused_part_does_not_keep_the_others_back() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Refused { reason: "rejected", left: false });
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 3);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_round_makes_no_call_beyond_its_allowance() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    let before = w.dao.calls().len();
    let mut calls = Calls { polls: 1, checks: 0 };
    let mut none = |_| {};
    assert!(r.sync(&mut calls, &mut none).await.expect("sync").is_some());
    assert!(!r.tell(w.now.get(), &mut calls, &mut none).await.expect("tell"));
    assert!(!r.deliver(w.now.get(), &mut calls, &mut none).await.expect("deliver"));
    assert_eq!(w.dao.calls()[before..], [Call::Bots]);
    assert_eq!(calls, Calls { polls: 0, checks: 0 });
    let mut calls = Calls { polls: 1, checks: 1 };
    assert!(r.deliver(w.now.get(), &mut calls, &mut none).await.expect("deliver"));
    assert_eq!(w.dao.calls()[before + 1..], [Call::Actions, Call::Action]);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
}

#[tokio::test]
async fn a_dao_out_of_reach_halts_the_round_and_loses_nothing() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.says(0, "Where is my parcel?");
    let mut calls = Calls { polls: 100, checks: 100 };
    for fault in [b::Error::NotSent, b::Error::MaybeSent, b::Error::Refused(No::NotSynced)] {
        w.dao.fault(fault.clone());
        let halt = r.tell(w.now.get(), &mut calls, &mut |_| {}).await.expect_err("halt");
        assert!(matches!(halt, Halt::Dao(e) if e == fault));
    }
    assert_eq!(w.store.due(w.now.get(), "").expect("due").events.len(), 1);
    assert!(w.turn(&mut r).await.is_empty());
    assert!(w.store.due(w.now.get(), "").expect("due").events.is_empty());
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_refused_batch_goes_again_one_by_one() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "one");
    w.says(1, "two");
    let mut calls = Calls { polls: 100, checks: 100 };
    let mut events = Vec::new();
    w.dao.fault(b::Error::Refused(No::BadRequest));
    assert!(!r.tell(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("tell"));
    assert_eq!(events, [Event::Stuck { what: "event", refusal: No::BadRequest }]);
    let before = w.calls(Call::Events);
    assert!(r.tell(w.now.get(), &mut calls, &mut |_| {}).await.expect("tell"));
    assert_eq!(w.calls(Call::Events) - before, 2);
    assert!(w.store.due(w.now.get(), "").expect("due").events.is_empty());
    w.says(0, "three");
    w.says(1, "four");
    let before = w.calls(Call::Events);
    assert!(r.tell(w.now.get(), &mut calls, &mut |_| {}).await.expect("tell"));
    assert_eq!(w.calls(Call::Events) - before, 1);
}

#[tokio::test]
async fn another_dao_is_not_talked_to() {
    let w = World::new().await;
    let other = FakeDao::new(&"b".repeat(64), KEY);
    other.bot(BOT, "42", [3; 32], KEY, &w.store.machine_key().expect("read").expect("identity").public());
    let mut r = Rounds::new(&other, &w.out, &w.store).expect("rounds");
    let mut calls = Calls { polls: 100, checks: 100 };
    assert!(matches!(r.sync(&mut calls, &mut |_| {}).await, Err(Halt::OtherDao)));
}

#[tokio::test]
async fn the_loop_waits_for_the_dao_carries_a_reply_out_and_ends_when_told() {
    use std::time::Duration;
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.fault(b::Error::NotSent);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let ms = Duration::from_millis;
    let pace = Pace { idle: ms(5), sync: ms(1000), first: ms(5), longest: ms(20) };
    let events = Mutex::new(Vec::new());
    let run = r.run(stopped, pace, || w.now.get(), |e| events.lock().expect("events").push(e));
    let watch = async {
        for _ in 0..500 {
            if w.out.count() == 1 && w.store.deliveries().expect("rows").is_empty() { break; }
            tokio::time::sleep(ms(10)).await;
        }
        stop.send_replace(true);
    };
    let (ended, ()) = tokio::join!(run, watch);
    ended.expect("run");
    assert_eq!(w.state(&id).await, D::Done);
    let events = events.into_inner().expect("events");
    let halted = events.iter().position(|e| matches!(e, Event::Halted { .. })).expect("halted");
    let resumed = events.iter().position(|e| *e == Event::Resumed).expect("resumed");
    assert!(halted < resumed);
    assert!(!w.dao.broken());
}
