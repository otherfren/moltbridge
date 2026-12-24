//! From the door's queue to a fake Telegram, and what a crash at any commit leaves.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use molt_bridge::flow::answers::{self, Answers, Event};
use molt_bridge::flow::fair::Limits;
use molt_bridge::flow::gate::Gate;
use molt_bridge::flow::submit::{self, Submitter};
use molt_bridge::net::{Client, Dialer};
use molt_bridge::store::{
    create_key_file, Bot, Customer, CustomerState, Ended, InboxState, NewAnswer, NewMessage, OutboxRecord, PartMark, Private,
    Profile, Store, TelegramId, Unclaimed, SHELF_MAX,
};
use molt_bridge::testing::door::{self, key, FakeDoor, Point, Route};
use molt_bridge::testing::telegram::{self, FakeTelegram};
use molt_bridge::{consulate, telegram as tg};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const ANNA: i64 = 7_314_159_265;
const BEN: i64 = 5;
const DAY: Duration = Duration::from_secs(86_400);
const PACE: answers::Pace = answers::Pace {
    first: Duration::from_millis(5),
    longest: Duration::from_millis(20),
    queue: Duration::from_millis(5),
    hold: Duration::from_secs(600),
    chat: Duration::from_millis(5),
    grace: Duration::from_millis(100),
    clean: Duration::from_millis(5),
};
const SUBMIT_PACE: submit::Pace = submit::Pace {
    first: Duration::from_millis(5),
    longest: Duration::from_millis(40),
    full: Duration::from_millis(50),
    status: Duration::from_millis(20),
    answered: Duration::from_millis(50),
};
const MANY: usize = 100_000;

struct Bridge {
    tmp: tempfile::TempDir,
    door: FakeDoor,
    telegram: FakeTelegram,
    /// Where Telegram is looked for, if not at the fake.
    elsewhere: Option<String>,
    store: Option<Arc<Store>>,
    updates: i64,
    ahead: i64,
    hold: Duration,
}

struct Running {
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<Result<(), molt_bridge::store::Error>>>,
    events: Arc<Mutex<Vec<Event>>>,
}

fn paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("data"), dir.join("bridge.key"))
}

fn client(origin: &str) -> Client {
    Client::new(origin, if origin.contains("127.0.0.1") { Dialer::loopback() } else { Dialer::direct() }).expect("client")
}

fn start(store: &Arc<Store>, door: &str, telegram: &str, ahead: i64, hold: Duration) -> Running {
    let gate = Arc::new(Gate::new(MANY).expect("gate"));
    let door = Arc::new(consulate::Api::new(client(door)));
    let telegram = tg::Api::new(client(telegram), Private::new(telegram::TOKEN)).expect("token");
    let limits = Limits { per_minute: MANY, per_hour: MANY, ..Limits::default() };
    let submitter = Submitter::new(door.clone(), store.clone(), gate.clone(), limits, SUBMIT_PACE);
    let answers = Answers::new(door, Arc::new(telegram), store.clone(), gate, answers::Pace { hold, ..PACE }).with_clock(move || now() + ahead);
    let (stop, stopped) = watch::channel(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let tasks = vec![
        tokio::spawn({
            let stopped = stopped.clone();
            async move { submitter.run(stopped, |_| ()).await }
        }),
        tokio::spawn(async move { answers.run(stopped, move |e| sink.lock().expect("events").push(e)).await }),
    ];
    Running { stop, tasks, events }
}

fn now() -> i64 {
    std::time::UNIX_EPOCH.elapsed().expect("clock").as_secs() as i64
}

impl Running {
    fn events(&self) -> Vec<Event> {
        self.events.lock().expect("events").clone()
    }

    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            let ended = self.tasks.iter().any(JoinHandle::is_finished);
            assert!(start.elapsed() < Duration::from_secs(10) && !ended, "never: {what}: {:?}", self.events());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn event(&self, done: impl Fn(&Event) -> bool) {
        self.until("event", || self.events().iter().any(&done)).await;
    }

    async fn stop(self) -> Vec<Event> {
        self.stop.send(true).expect("running");
        for task in self.tasks {
            let ended = tokio::time::timeout(Duration::from_secs(5), task).await.expect("did not stop");
            ended.expect("task").expect("store");
        }
        let events = self.events.lock().expect("events").clone();
        events
    }
}

fn create(dir: &Path) -> Store {
    let (data, key_file) = paths(dir);
    create_key_file(&key_file).expect("key file");
    let store = Store::create(&data, &key_file).expect("create");
    store.set_bot(&Bot { id: telegram::BOT_ID, token: Private::new(telegram::TOKEN) }).expect("bot");
    store.add_door_key(&Private::new(key(0))).expect("key");
    for (id, name) in [(ANNA, "Aurelia"), (BEN, "Ben")] {
        let profile = Profile { first_name: Private::new(name), last_name: None, username: None };
        store.add_customer(&Customer { user_id: TelegramId(id), profile, state: CustomerState::Active }).expect("customer");
    }
    store
}

impl Bridge {
    async fn new() -> Bridge {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Some(Arc::new(create(tmp.path())));
        let (door, telegram) = (FakeDoor::start().await, FakeTelegram::start().await);
        door.set_poll_after(0);
        door.set_limits(door::Limits { per_minute: MANY, per_hour: MANY, polls_per_minute: MANY, ..Default::default() });
        telegram.meet(ANNA);
        telegram.meet(BEN);
        Bridge { tmp, door, telegram, elsewhere: None, store, updates: 0, ahead: 0, hold: PACE.hold }
    }

    fn s(&self) -> &Arc<Store> {
        self.store.as_ref().expect("open")
    }

    fn start(&self) -> Running {
        let telegram = self.elsewhere.clone().unwrap_or_else(|| self.telegram.origin());
        start(self.s(), &self.door.origin(), &telegram, self.ahead, self.hold)
    }

    /// Ends the process and opens the store again.
    fn restart(&mut self) {
        let store = Arc::try_unwrap(self.store.take().expect("open")).expect("still in use");
        drop(store);
        self.reopen();
    }

    fn reopen(&mut self) {
        let (data, key_file) = paths(self.tmp.path());
        self.store = Some(Arc::new(Store::open(&data, &key_file).expect("open")));
    }

    fn say(&mut self, who: i64, text: &str) {
        self.updates += 1;
        let m = NewMessage {
            update_id: self.updates,
            chat_id: TelegramId(who),
            message_id: self.updates,
            date: 1_790_000_000,
            edit_date: None,
            reply_to: None,
            text: Some(Private::new(text)),
            omitted: None,
        };
        assert_eq!(self.s().commit_batch(self.updates + 1, &[m]).expect("batch").added, 1);
    }

    /// The customer's message at the door, as its request id.
    async fn ask(&mut self, running: &Running, who: i64) -> String {
        let before = self.door.requests().len();
        self.say(who, "Where is my parcel?");
        running.until("taken", || self.door.requests().len() > before).await;
        let id = self.door.requests()[before].id.clone();
        running.until("request id stored", || self.s().request(&id).expect("read").is_some()).await;
        id
    }

    fn texts(&self, who: i64) -> Vec<String> {
        self.telegram.sent().into_iter().filter(|s| s.chat_id == who).map(|s| s.text).collect()
    }

    fn stored(&self, id: &str) -> OutboxRecord {
        self.s().answer(id).expect("read").expect("answer")
    }

    fn marks(&self, id: &str) -> Vec<PartMark> {
        self.stored(id).parts.iter().map(|p| p.mark).collect()
    }

    fn calls(&self, end: &str) -> usize {
        self.door.calls().iter().filter(|c| c.path.ends_with(end)).count()
    }

    /// Some more looks at the queue: whatever they lead to has begun.
    async fn quiet(&self, running: &Running) {
        let before = self.calls("/v1/queue");
        running.until("more polls", || self.calls("/v1/queue") >= before + 4).await;
    }

    fn state(&self, who: i64) -> CustomerState {
        self.s().customer(TelegramId(who)).expect("read").expect("customer").state
    }

    fn set_state(&self, who: i64, state: CustomerState) {
        self.s().set_customer_state(TelegramId(who), state).expect("state");
    }

    fn reports(&self) -> Vec<Value> {
        let json = self.door.requests().into_iter().filter_map(|r| r.json);
        json.filter(|j| j["kind"] == "delivery").collect()
    }
}

fn is_sent(marks: &[PartMark]) -> bool {
    marks.iter().all(|m| matches!(m, PartMark::Sent { .. }))
}

fn three_parts() -> (String, Vec<String>) {
    let parts: Vec<String> = ["a", "b", "c"].iter().map(|c| c.repeat(4000)).collect();
    (parts.join("\n\n"), parts)
}

// --- the usual way ---

#[tokio::test]
async fn an_answer_arrives_is_confirmed_and_leaves_no_text() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    let id = b.door.answer(&request);
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    b.quiet(&r).await;
    let want = [
        Event::Stored { id: id.clone(), request_id: request, parts: 1 },
        Event::Sent { id: id.clone(), part: 0 },
        Event::Confirmed { id: id.clone() },
    ];
    assert_eq!(r.stop().await, want);
    assert_eq!(b.texts(ANNA), ["Five."]);
    let m = &b.s().inbox().expect("inbox")[0];
    assert_eq!((m.state, m.text.is_none(), m.body.is_none()), (InboxState::Closed, true, true));
    assert!(b.stored(&id).parts[0].text.is_none());
    assert_eq!(b.s().outgoing().expect("outgoing"), []);
}

#[tokio::test]
async fn a_dao_message_follows_its_request_which_stays_open() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.door.message(Some(&request));
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    assert_eq!(b.s().inbox().expect("inbox")[0].state, InboxState::Open);
    b.door.answer(&request);
    r.until("both", || b.texts(ANNA).len() == 2).await;
    assert_eq!(b.texts(ANNA), ["We are closed tomorrow.", "Five."]);
    r.stop().await;
}

#[tokio::test]
async fn a_long_answer_comes_in_parts_and_is_confirmed_after_the_last() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    let (text, parts) = three_parts();
    b.telegram.stall(ANNA, true);
    let id = b.door.answer_with(&request, Some(&text), None);
    r.until("on its way", || b.s().answer(&id).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
    b.quiet(&r).await;
    assert_eq!(b.calls("/confirm"), 0);
    b.telegram.stall(ANNA, false);
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    assert_eq!(b.texts(ANNA), parts);
    r.stop().await;
}

#[tokio::test]
async fn a_slow_customer_holds_up_nobody() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (anna, ben) = (b.ask(&r, ANNA).await, b.ask(&r, BEN).await);
    b.telegram.stall(ANNA, true);
    let first = b.door.answer_with(&anna, Some("one"), None);
    r.until("on its way", || b.s().answer(&first).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
    b.door.message_with(Some(&anna), Some("two"), None);
    b.door.answer(&ben);
    r.until("Ben", || b.texts(BEN) == ["Five."]).await;
    assert!(b.texts(ANNA).is_empty());
    b.telegram.stall(ANNA, false);
    r.until("Anna", || b.texts(ANNA) == ["one", "two"]).await;
    r.stop().await;
}

// --- outcomes of a send ---

#[tokio::test]
async fn an_uncertain_middle_part_is_never_repeated_and_holds_the_last() {
    for arrived in [true, false] {
        let mut b = Bridge::new().await;
        let (text, parts) = three_parts();
        let r = b.start();
        let request = b.ask(&r, ANNA).await;
        b.telegram.stall(ANNA, true);
        let id = b.door.answer_with(&request, Some(&text), None);
        r.until("on its way", || b.s().answer(&id).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
        // the first call passes, the second is cut off after it took effect
        b.telegram.fault("sendMessage", telegram::Fault::Pass);
        b.telegram.fault("sendMessage", telegram::Fault::After(telegram::Break::Cut));
        b.telegram.stall(ANNA, false);
        r.event(|e| matches!(e, Event::Uncertain { part: 1, .. })).await;
        r.until("reported", || b.reports().len() == 1).await;
        b.quiet(&r).await;
        r.stop().await;
        b.restart();
        let r = b.start();
        r.event(|e| matches!(e, Event::Uncertain { part: 1, .. })).await;
        b.quiet(&r).await;
        assert_eq!(b.texts(ANNA), parts[..2]);
        assert_eq!(b.s().resolve_part(&id, arrived).expect("resolve"), 1);
        r.until("the last", || b.texts(ANNA).len() == 3).await;
        r.until("settled", || b.stored(&id).is_settled()).await;
        b.quiet(&r).await;
        r.stop().await;
        assert_eq!(b.texts(ANNA), parts);
        assert_eq!(b.door.confirmed(), std::slice::from_ref(&id), "all arrived, or the members know of it");
        let want = json!({"v": 1, "source": "telegram", "kind": "delivery", "outcome": "uncertain", "request": request, "answer": id});
        assert_eq!(b.reports(), [want], "one per answer");
    }
}

#[tokio::test]
async fn too_many_messages_and_no_connection_are_repeated() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.fault("sendMessage", telegram::Fault::retry_after(1));
    let asked = Instant::now();
    b.door.answer(&request);
    r.until("sent", || !b.texts(ANNA).is_empty()).await;
    assert!(asked.elapsed() >= Duration::from_secs(1));
    let events = r.stop().await;
    let error = tg::Error::RetryAfter(Duration::from_secs(1));
    assert!(events.contains(&Event::NotSent { error, pause: Duration::from_secs(1) }));

    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr");
    b.elsewhere = Some(format!("http://{closed}"));
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    let id = b.door.answer(&request);
    r.event(|e| matches!(e, Event::NotSent { error: tg::Error::NotSent(_), .. })).await;
    r.stop().await;
    assert_eq!(b.marks(&id), [PartMark::Pending]);
    b.elsewhere = None;
    b.restart();
    let r = b.start();
    r.until("sent", || b.texts(ANNA).len() == 2).await;
    r.stop().await;
    assert_eq!(b.reports(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_refused_answer_fails_whole_and_is_reported_without_a_word_of_it() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.fault("sendMessage", telegram::Fault::error(400, "Bad Request: chat not found"));
    let id = b.door.answer_with(&request, Some(&three_parts().0), None);
    r.event(|e| matches!(e, Event::Failed { .. })).await;
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    assert_eq!((b.marks(&id), b.reports().len()), (vec![PartMark::Failed; 3], 1), "confirmed once it was reported");
    assert_eq!((b.texts(ANNA).len(), b.state(ANNA)), (0, CustomerState::Active));
    let report = b.door.requests()[1].clone();
    assert_eq!((report.text, &report.json.expect("json")["outcome"]), (None, &json!("failed")));

    // the members answer the report: nobody gets it, and it is no news to them
    b.door.answer(&report.id);
    r.event(|e| matches!(e, Event::ReportAnswered { .. })).await;
    r.until("confirmed", || b.calls("/confirm") == 2).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!((b.telegram.sent().len(), b.door.requests().len(), b.calls("/confirm")), (0, 2, 2));
}

#[tokio::test]
async fn a_customer_who_blocked_the_bot_gets_nothing_until_they_return() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (one, two) = (b.ask(&r, ANNA).await, b.ask(&r, ANNA).await);
    let anna = telegram::Person::new(ANNA, "Aurelia");
    b.telegram.block(&anna);
    let first = b.door.answer(&one);
    r.event(|e| matches!(e, Event::Failed { error: tg::Error::Blocked, .. })).await;
    assert_eq!(b.state(ANNA), CustomerState::Left);
    b.telegram.unblock(&anna);
    let second = b.door.answer_with(&two, Some("Six."), None);
    r.until("stored", || b.s().answer(&second).expect("read").is_some()).await;
    r.until("reported", || b.reports().len() == 1).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty());
    b.set_state(ANNA, CustomerState::Active);
    r.until("sent", || b.texts(ANNA) == ["Six."]).await;
    assert_eq!(b.marks(&first), [PartMark::Failed]);
    r.stop().await;
}

// --- answers that change ---

#[tokio::test]
async fn only_the_newest_answer_goes_out_and_one_already_sent_is_followed() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.set_state(ANNA, CustomerState::Left);
    let first = b.door.answer_with(&request, Some("one"), None);
    r.until("stored", || b.s().answer(&first).expect("read").is_some()).await;
    b.door.displace(&request);
    let second = b.door.answer_with(&request, Some("two"), None);
    r.until("stored", || b.s().answer(&second).expect("read").is_some()).await;
    b.set_state(ANNA, CustomerState::Active);
    r.until("sent", || !b.texts(ANNA).is_empty()).await;
    assert_eq!(b.marks(&first), [PartMark::Dropped]);
    b.door.displace(&request);
    b.door.answer_with(&request, Some("three"), None);
    r.until("sent", || b.texts(ANNA).len() == 2).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["two", "three"]);
    assert_eq!(b.reports(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_withdrawn_answer_is_not_sent_but_the_next_one_is() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.set_state(ANNA, CustomerState::Left);
    let first = b.door.answer_with(&request, Some("one"), None);
    r.until("stored", || b.s().answer(&first).expect("read").is_some()).await;
    b.door.displace(&request);
    r.event(|e| *e == Event::Withdrawn { id: first.clone() }).await;
    b.set_state(ANNA, CustomerState::Active);
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty());
    assert_eq!(b.s().inbox().expect("inbox")[0].state, InboxState::Open);
    b.door.answer_with(&request, Some("two"), None);
    r.until("sent", || b.texts(ANNA) == ["two"]).await;
    r.stop().await;
}

#[tokio::test]
async fn an_answer_that_came_back_is_sent_after_all() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.set_state(ANNA, CustomerState::Left);
    let id = b.door.answer_with(&request, Some("one"), None);
    r.until("stored", || b.s().answer(&id).expect("read").is_some()).await;
    b.door.displace(&request);
    r.event(|e| matches!(e, Event::Withdrawn { .. })).await;
    b.set_state(ANNA, CustomerState::Active);
    b.door.answer_as(&request, &id, Some("one"), None);
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["one"]);
}

#[tokio::test]
async fn an_answer_replaced_after_the_queue_was_read_is_taken_as_it_is_now() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    r.stop().await;
    b.door.answer_with(&request, Some("one"), None);
    let mut read = b.door.barrier(Route::Queue, Point::After);
    let r = b.start();
    read.reached().await;
    b.door.displace(&request);
    b.door.answer_with(&request, Some("two"), None);
    read.open();
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["two"]);
}

#[tokio::test]
async fn a_replacement_has_its_own_place_in_the_queue() {
    // the replaced one is stored already, or not read yet
    for stored in [false, true] {
        let mut b = Bridge::new().await;
        let r = b.start();
        let (one, two) = (b.ask(&r, ANNA).await, b.ask(&r, ANNA).await);
        b.set_state(ANNA, CustomerState::Left);
        let second = Duration::from_secs(1);
        let old = |b: &Bridge| b.door.answer_with(&one, Some("old"), None);
        let id = stored.then(|| old(&b));
        if let Some(id) = &id {
            r.until("stored", || b.s().answer(id).expect("read").is_some()).await;
        }
        r.stop().await;
        if !stored {
            old(&b);
        }
        b.door.advance(second);
        b.door.answer_with(&two, Some("two"), None);
        b.set_state(ANNA, CustomerState::Active);
        if stored {
            b.telegram.stall(ANNA, true);
            b.set_state(ANNA, CustomerState::Left);
        }
        let mut read = b.door.barrier(Route::Queue, Point::After);
        let r = b.start();
        read.reached().await;
        b.door.advance(second);
        b.door.displace(&one);
        b.door.answer_with(&one, Some("new"), None);
        read.open();
        if stored {
            r.until("dropped", || b.marks(id.as_ref().expect("id")) == [PartMark::Dropped]).await;
            b.set_state(ANNA, CustomerState::Active);
            b.telegram.stall(ANNA, false);
        }
        r.until("both", || b.texts(ANNA).len() == 2).await;
        r.stop().await;
        assert_eq!(b.texts(ANNA), ["two", "new"], "stored before: {stored}");
    }
}

#[tokio::test]
async fn after_a_restart_an_answer_waits_until_the_door_says_that_it_still_holds() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (one, two, ben) = (b.ask(&r, ANNA).await, b.ask(&r, ANNA).await, b.ask(&r, BEN).await);
    b.set_state(ANNA, CustomerState::Left);
    b.set_state(BEN, CustomerState::Left);
    let ids = [b.door.answer_with(&one, Some("one"), None), b.door.answer_with(&two, Some("two"), None), b.door.answer(&ben)];
    r.until("stored", || ids.iter().all(|id| b.s().answer(id).expect("read").is_some())).await;
    r.stop().await;
    b.restart();
    b.set_state(ANNA, CustomerState::Active);
    b.set_state(BEN, CustomerState::Active);
    b.door.displace(&one);
    b.door.set_broken(&one, true);
    let mut look = b.door.barrier(Route::Queue, Point::Before);
    let r = b.start();
    look.reached().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(b.telegram.sent().len(), 0, "the door has not said anything yet");
    look.open();
    r.until("Ben", || b.texts(BEN) == ["Five."]).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty(), "the first one is in doubt and the second one behind it");
    b.door.set_broken(&one, false);
    r.until("Anna", || b.texts(ANNA) == ["two"]).await;
    assert_eq!(b.marks(&ids[0]), [PartMark::Dropped]);
    r.stop().await;
}

#[tokio::test]
async fn an_answer_that_cannot_be_read_holds_only_its_customers_later_ones() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (one, two, ben) = (b.ask(&r, ANNA).await, b.ask(&r, ANNA).await, b.ask(&r, BEN).await);
    b.door.set_broken(&one, true);
    b.door.answer_with(&one, Some("one"), None);
    b.door.answer_with(&two, Some("two"), None);
    b.door.answer(&ben);
    r.until("Ben", || b.texts(BEN) == ["Five."]).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty());
    b.door.set_broken(&one, false);
    r.until("Anna", || b.texts(ANNA) == ["one", "two"]).await;
    r.stop().await;
}

#[tokio::test]
async fn a_block_lifted_while_the_message_was_on_its_way_fails_nothing() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.stall(ANNA, true);
    b.telegram.fault("sendMessage", telegram::Fault::blocked());
    let id = b.door.answer(&request);
    r.until("on its way", || b.s().answer(&id).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
    b.say(ANNA, "I am back.");
    b.telegram.stall(ANNA, false);
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    assert_eq!((b.texts(ANNA), b.state(ANNA)), (vec!["Five.".to_owned()], CustomerState::Active));
    let events = r.stop().await;
    assert!(events.iter().any(|e| matches!(e, Event::NotSent { error: tg::Error::Blocked, .. })), "{events:?}");
}

// --- entries without a recipient ---

#[tokio::test]
async fn an_answer_to_an_undecided_message_waits_unconfirmed_until_the_operator_decides() {
    let mut b = Bridge::new().await;
    b.door.fault(Route::Submit, door::Fault::After(door::Break::Cut));
    b.door.fault(Route::Submit, door::Fault::refusal(400, "bad_request", None));
    b.say(ANNA, "Where is my parcel?");
    let r = b.start();
    let first = |b: &Bridge| b.s().inbox().expect("inbox").remove(0);
    r.until("undecided", || first(&b).state == InboxState::Undecided).await;
    let id = b.door.answer(&b.door.requests()[0].id);
    r.until("on the shelf", || !b.s().shelf().expect("read").is_empty()).await;
    b.quiet(&r).await;
    assert_eq!((b.calls("/confirm"), b.texts(ANNA).len()), (0, 0));
    b.s().rekey_body(&first(&b).key, 1).expect("the operator sends it again");
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    r.stop().await;
    assert_eq!((b.texts(ANNA), b.door.requests().len()), (vec!["Five.".to_owned()], 1));
}

#[tokio::test]
async fn what_has_no_recipient_is_said_once_and_left() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    let data = b.door.answer_with(&request, None, Some(json!({"n": 5})));
    let general = b.door.message(None);
    let strange = b.door.message(Some(&"f".repeat(64)));
    let unclaimed = |events: Vec<Event>| -> Vec<(String, Unclaimed)> {
        let found = events.into_iter().filter_map(|e| match e {
            Event::Unclaimed { id, why } => Some((id, why)),
            _ => None,
        });
        let mut found: Vec<_> = found.collect();
        found.sort_by_key(|(_, why)| *why as u8);
        found
    };
    r.until("all read", || b.calls(&strange) > 0 && unclaimed(r.events()).len() == 2).await;
    b.quiet(&r).await;
    assert_eq!(unclaimed(r.stop().await), [(data, Unclaimed::NoText), (general, Unclaimed::NoRequest)]);
    assert_eq!(b.s().inbox().expect("inbox")[0].ended, Some(Ended::NoText));
    b.restart();
    let r = b.start();
    b.quiet(&r).await;
    assert_eq!(unclaimed(r.stop().await), []);
    b.ahead = 8 * 86_400;
    b.restart();
    let r = b.start();
    b.quiet(&r).await;
    b.quiet(&r).await;
    assert_eq!(unclaimed(r.stop().await), [(strange.clone(), Unclaimed::UnknownRequest)]);
    assert!(b.s().shelf().expect("read").is_empty());
    assert_eq!((b.calls("/result"), b.calls("/confirm"), b.calls(&strange), b.telegram.sent().len()), (1, 0, 1, 0));
}

#[tokio::test]
async fn a_message_listed_without_its_request_is_read_to_find_it() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    let id = b.door.message(Some(&request));
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    assert_eq!(b.texts(ANNA), ["We are closed tomorrow."]);
    // about nothing, about something unknown, and about a report of ours
    let general = b.door.message(None);
    let strange = b.door.message(Some(&"f".repeat(64)));
    r.event(|e| *e == Event::Unclaimed { id: general.clone(), why: Unclaimed::NoRequest }).await;
    r.until("read", || b.calls(&strange) > 0).await;
    b.telegram.fault("sendMessage", telegram::Fault::error(400, "Bad Request: chat not found"));
    b.door.answer(&request);
    r.until("reported", || b.reports().len() == 1).await;
    let about_report = b.door.message(Some(&b.door.requests()[1].id));
    r.until("confirmed", || b.door.confirmed().contains(&about_report)).await;
    let read = |b: &Bridge| b.door.calls().iter().filter(|c| c.path.contains("/v1/messages/") && !c.path.ends_with("/confirm")).count();
    let before = read(&b);
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!((read(&b), b.telegram.sent().len()), (before, 1), "each is read once");
}

#[tokio::test]
async fn a_message_found_to_be_for_a_customer_waits_behind_their_earlier_answer() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let (one, ben) = (b.ask(&r, ANNA).await, b.ask(&r, BEN).await);
    b.door.set_broken(&one, true);
    b.door.answer_with(&one, Some("first"), None);
    b.door.advance(Duration::from_secs(1));
    b.door.message_with(Some(&one), Some("second"), None);
    b.door.message_with(Some(&ben), Some("Hi Ben."), None);
    r.until("Ben", || b.texts(BEN) == ["Hi Ben."]).await;
    b.quiet(&r).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty());
    b.door.set_broken(&one, false);
    r.until("both", || b.texts(ANNA).len() == 2).await;
    assert_eq!(b.texts(ANNA), ["first", "second"]);
    r.stop().await;
}

#[tokio::test]
async fn a_message_about_a_request_not_stored_yet_keeps_its_place() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let one = b.ask(&r, ANNA).await;
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "And the other one?");
    taken.reached().await;
    let two = b.door.requests()[1].id.clone();
    b.door.message_with(Some(&two), Some("first"), None);
    b.door.advance(Duration::from_secs(1));
    b.door.answer_with(&one, Some("second"), None);
    b.quiet(&r).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty(), "the message may be for her");
    taken.open();
    r.until("both", || b.texts(ANNA).len() == 2).await;
    assert_eq!(b.texts(ANNA), ["first", "second"]);
    let events = r.stop().await;
    assert!(!events.iter().any(|e| matches!(e, Event::Unclaimed { .. })), "{events:?}");
}

/// The queue is never read again.
fn blind(b: &Bridge) {
    for _ in 0..MANY {
        b.door.fault(Route::Queue, door::Fault::refusal(503, "busy", Some(0)));
    }
}

#[tokio::test]
async fn a_message_about_a_report_is_confirmed_though_the_queue_is_always_due() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.fault("sendMessage", telegram::Fault::error(400, "Bad Request: chat not found"));
    b.door.answer(&request);
    r.until("reported", || b.reports().len() == 1).await;
    b.door.set_slow(PACE.queue * 4);
    let about_report = b.door.message(Some(&b.door.requests()[1].id));
    r.until("confirmed", || b.door.confirmed().contains(&about_report)).await;
    r.stop().await;
    assert_eq!(b.calls(&format!("/v1/messages/{about_report}")), 1);
}

#[tokio::test]
async fn an_answer_listed_before_its_request_was_stored_needs_no_other_look_at_the_queue() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    b.door.answer(&b.door.requests()[0].id);
    b.quiet(&r).await;
    blind(&b);
    b.quiet(&r).await;
    taken.open();
    r.until("read", || b.texts(ANNA) == ["Five."]).await;
    r.stop().await;
}

#[tokio::test]
async fn an_answer_that_left_the_queue_on_its_way_out_is_checked_when_it_did_not_arrive() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (one, two) = (b.ask(&r, ANNA).await, b.ask(&r, ANNA).await);
    b.telegram.fault("sendMessage", telegram::Fault::retry_after(0));
    b.telegram.stall(ANNA, true);
    let first = b.door.answer_with(&one, Some("one"), None);
    r.until("on its way", || b.telegram.held() == 1).await;
    b.door.answer_with(&two, Some("two"), None);
    r.until("stored", || b.s().outbox().expect("read").len() == 2).await;
    let none = json!({"entries": [], "poll_after_seconds": 0}).to_string();
    b.door.fault(Route::Queue, door::Fault::Before(door::Break::Reply { status: 200, retry_after: None, body: none }));
    blind(&b);
    b.quiet(&r).await;
    assert_eq!(b.marks(&first), [PartMark::Sending]);
    b.telegram.stall(ANNA, false);
    r.until("both", || b.texts(ANNA) == ["one", "two"]).await;
    r.stop().await;
}

/// What the door has by now is past its retention.
fn expire(b: &Bridge) {
    b.door.set_retention(Duration::from_secs(1));
    b.door.advance(Duration::from_secs(5));
}

#[tokio::test]
async fn a_message_read_while_an_earlier_answer_holds_it_back_outlives_the_door() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let one = b.ask(&r, ANNA).await;
    b.door.set_broken(&one, true);
    b.door.answer_with(&one, Some("first"), None);
    let id = b.door.message_with(Some(&one), Some("second"), None);
    r.until("read", || b.calls(&id) > 0).await;
    b.quiet(&r).await;
    assert!(b.texts(ANNA).is_empty(), "the first one may still come");
    expire(&b);
    r.until("sent", || b.texts(ANNA) == ["second"]).await;
    r.stop().await;
}

#[tokio::test]
async fn a_message_read_before_its_request_was_stored_outlives_the_door() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    let id = b.door.message_with(Some(&b.door.requests()[0].id), Some("Wait."), None);
    r.until("read", || b.calls(&id) > 0).await;
    b.quiet(&r).await;
    expire(&b);
    b.quiet(&r).await;
    taken.open();
    r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
    r.stop().await;
}

#[tokio::test]
async fn a_text_read_early_is_kept_over_a_restart() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    r.until("taken", || b.door.requests().len() == 1).await;
    let request = b.door.requests()[0].id.clone();
    b.door.message_with(Some(&request), Some("Wait."), None);
    r.until("on the shelf", || !b.s().shelf().expect("read").is_empty()).await;
    r.stop().await;
    drop(taken);
    expire(&b);
    b.restart();
    let r = b.start();
    r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
    assert!(b.s().shelf().expect("read").is_empty());
    r.stop().await;
}

#[tokio::test]
async fn a_result_that_names_the_stored_answer_verifies_it_whatever_was_asked() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let one = b.ask(&r, ANNA).await;
    b.set_state(ANNA, CustomerState::Left);
    let first = b.door.answer(&one);
    r.event(|e| matches!(e, Event::Stored { .. })).await;
    b.door.set_broken(&one, true);
    b.door.displace(&one);
    b.door.answer_with(&one, Some("Six."), None);
    b.quiet(&r).await;
    blind(&b);
    b.quiet(&r).await;
    b.door.displace(&one);
    b.door.answer_as(&one, &first, Some("Five."), None);
    b.door.set_broken(&one, false);
    b.set_state(ANNA, CustomerState::Active);
    r.until("sent", || b.texts(ANNA) == ["Five."]).await;
    r.stop().await;
}

#[tokio::test]
async fn an_answer_verified_since_the_last_list_outlives_the_door() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let one = b.ask(&r, ANNA).await;
    b.set_state(ANNA, CustomerState::Left);
    let first = b.door.answer(&one);
    r.event(|e| matches!(e, Event::Stored { .. })).await;
    b.door.set_broken(&one, true);
    b.door.displace(&one);
    b.door.answer_with(&one, Some("Six."), None);
    b.quiet(&r).await;
    blind(&b);
    b.quiet(&r).await;
    b.door.displace(&one);
    b.door.answer_as(&one, &first, Some("Five."), None);
    b.door.set_broken(&one, false);
    let read = b.calls("/result");
    r.until("named", || b.calls("/result") >= read + 2).await;
    expire(&b);
    let read = b.calls("/result");
    r.until("deleted", || b.calls("/result") >= read + 2).await;
    b.set_state(ANNA, CustomerState::Active);
    r.until("sent", || b.texts(ANNA) == ["Five."]).await;
    r.stop().await;
}

#[tokio::test]
async fn an_answer_that_only_a_status_tells_of_is_read() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let one = b.ask(&r, ANNA).await;
    r.stop().await;
    blind(&b);
    b.door.answer(&one);
    b.hold = Duration::from_millis(200);
    let r = b.start();
    r.until("sent", || b.texts(ANNA) == ["Five."]).await;
    r.stop().await;
}

// --- the shelf ---

#[tokio::test]
async fn a_text_of_an_undecided_message_waits_for_the_decision() {
    for early in [true, false] {
        let mut b = Bridge::new().await;
        b.door.set_terse(true);
        let r = b.start();
        let mut lost = b.door.barrier(Route::Submit, Point::After);
        b.say(ANNA, "Where is my parcel?");
        lost.reached().await;
        let request = b.door.requests()[0].id.clone();
        let say = || b.door.message_with(Some(&request), Some("Wait."), None);
        if early {
            let id = say();
            r.until("read", || b.calls(&id) > 0).await;
        }
        b.door.fault(Route::Submit, door::Fault::refusal(400, "bad_request", None));
        drop(lost);
        let message = || b.s().inbox().expect("inbox")[0].clone();
        r.until("undecided", || message().state == InboxState::Undecided).await;
        if !early {
            let id = say();
            r.until("read", || b.calls(&id) > 0).await;
        }
        b.quiet(&r).await;
        expire(&b);
        b.quiet(&r).await;
        let m = message();
        b.s().decide(m.key.as_str(), m.undecided_keys(1).expect("undecided"), true).expect("decide");
        r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
        r.stop().await;
    }
}

#[tokio::test]
async fn whatever_is_listed_is_read_before_its_request_is_known() {
    for is_answer in [true, false] {
        let mut b = Bridge::new().await;
        let r = b.start();
        let mut taken = b.door.barrier(Route::Submit, Point::After);
        b.say(ANNA, "Where is my parcel?");
        taken.reached().await;
        let request = b.door.requests()[0].id.clone();
        if is_answer {
            b.door.answer_with(&request, Some("Wait."), None);
        } else {
            b.door.message_with(Some(&request), Some("Wait."), None);
        }
        b.quiet(&r).await;
        b.quiet(&r).await;
        expire(&b);
        b.quiet(&r).await;
        taken.open();
        r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
        r.stop().await;
    }
}

#[tokio::test]
async fn a_customer_with_a_text_on_the_shelf_is_not_removed() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    let r = b.start();
    let mut lost = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    lost.reached().await;
    let request = b.door.requests()[0].id.clone();
    let id = b.door.message_with(Some(&request), Some("Wait."), None);
    r.until("read", || b.calls(&id) > 0).await;
    b.quiet(&r).await;
    b.door.discard(&request);
    let mut slow = b.door.barrier(Route::Queue, Point::After);
    slow.reached().await;
    drop(lost);
    r.until("ended", || b.s().inbox().expect("inbox")[0].ended == Some(Ended::Discarded)).await;
    let refused = b.s().remove(TelegramId(ANNA), false).expect_err("not delivered");
    assert!(refused.to_string().contains("--discard"), "{refused}");
    let done = b.s().remove(TelegramId(ANNA), true).expect("discard");
    assert_eq!((done.removed, done.answers), (false, 1), "the DAO is told first");
    slow.open();
    r.until("reported", || b.reports().len() == 1).await;
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    r.stop().await;
    assert_eq!((b.reports()[0]["outcome"].clone(), b.reports()[0]["message"].clone()), (json!("failed"), json!(id)));
    assert!(b.s().remove(TelegramId(ANNA), false).expect("remove").removed);
    assert!(b.texts(ANNA).is_empty());
}

#[tokio::test]
async fn a_text_read_after_a_restore_waits_for_its_message() {
    let mut b = Bridge::new().await;
    b.door.set_terse(true);
    b.say(ANNA, "Where is my parcel?");
    b.restart();
    let (data, _) = paths(b.tmp.path());
    let backup = b.tmp.path().join("backup");
    drop(b.store.take());
    copy(&data, &backup);
    b.reopen();
    let r = b.start();
    r.until("taken", || b.door.requests().len() == 1).await;
    r.stop().await;
    drop(b.store.take());
    std::fs::remove_dir_all(&data).expect("remove");
    copy(&backup, &data);
    b.reopen();
    b.set_state(ANNA, CustomerState::Blocked);
    let id = b.door.message_with(Some(&b.door.requests()[0].id), Some("Wait."), None);
    let r = b.start();
    r.until("read", || b.calls(&id) > 0).await;
    b.quiet(&r).await;
    expire(&b);
    b.quiet(&r).await;
    b.set_state(ANNA, CustomerState::Active);
    r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
    r.stop().await;
}

#[tokio::test]
async fn a_full_shelf_keeps_no_known_request_waiting() {
    let mut b = Bridge::new().await;
    let foreign = |i: usize| "f".repeat(60) + &format!("{i:04}");
    for i in 0..SHELF_MAX {
        let parts = vec![Private::new("Hi.")];
        b.s().shelve(&NewAnswer { id: format!("s{i}"), request_id: foreign(i), closes_request: false, parts }).expect("shelve");
    }
    let r = b.start();
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    let request = b.door.requests()[0].id.clone();
    let early = b.door.message_with(Some(&request), Some("Wait."), None);
    b.quiet(&r).await;
    b.quiet(&r).await;
    assert_eq!(b.calls(&early), 0);
    taken.open();
    r.until("sent", || b.texts(ANNA) == ["Wait."]).await;
    // these say what they are about only when read
    b.door.set_terse(true);
    let strange = b.door.message(Some(&foreign(1)));
    b.door.message_with(Some(&request), Some("Still."), None);
    r.until("sent as well", || b.texts(ANNA) == ["Wait.", "Still."]).await;
    b.quiet(&r).await;
    assert_eq!(b.calls(&strange), 1);
    assert_eq!(b.s().shelf().expect("read").len(), SHELF_MAX);
    b.s().unshelve("s0").expect("room");
    r.until("read again", || b.s().shelf().expect("read").len() == SHELF_MAX).await;
    r.stop().await;
    assert_eq!(b.s().shelf().expect("read").len(), SHELF_MAX);
}

#[tokio::test]
async fn only_the_answer_read_last_stays_on_the_shelf() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    let request = b.door.requests()[0].id.clone();
    let first = b.door.answer(&request);
    r.until("the first", || b.s().shelf().expect("read").len() == 1).await;
    b.door.displace(&request);
    let second = b.door.answer_with(&request, Some("Six."), None);
    let is_there = |id: &str| b.s().shelf().expect("read").iter().map(|s| s.answer.id.as_str()).eq([id]);
    r.until("the second instead", || is_there(&second)).await;
    b.door.displace(&request);
    b.door.answer_as(&request, &first, Some("Five."), None);
    r.until("the first again", || is_there(&first)).await;
    expire(&b);
    r.stop().await;
    b.restart();
    let r = b.start();
    taken.open();
    r.until("sent", || b.texts(ANNA) == ["Five."]).await;
    r.stop().await;
}

/// `Anna`'s request, answered with "Five.", which is on the shelf: the reply to its submit is held.
async fn five_on_the_shelf(b: &mut Bridge, r: &Running) -> (String, door::Barrier) {
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    let request = b.door.requests()[0].id.clone();
    b.door.answer(&request);
    r.until("shelved", || b.s().shelf().expect("read").len() == 1).await;
    (request, taken)
}

#[tokio::test]
async fn an_answer_read_while_its_request_became_known_replaces_the_shelved_one() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (request, taken) = five_on_the_shelf(&mut b, &r).await;
    let mut read = b.door.barrier(Route::Result, Point::After);
    b.door.displace(&request);
    let six = b.door.answer_with(&request, Some("Six."), None);
    read.reached().await;
    let _second = b.door.barrier(Route::Result, Point::Before);
    taken.open();
    r.until("known", || b.s().request(&request).expect("read").is_some()).await;
    read.open();
    r.event(|e| matches!(e, Event::Stored { id, .. } if *id == six)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    r.stop().await;
    expire(&b);
    b.restart();
    let r = b.start();
    r.until("sent", || !b.texts(ANNA).is_empty()).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["Six."]);
}

#[tokio::test]
async fn an_expired_result_leaves_the_answer_it_named_before() {
    for known_meanwhile in [false, true] {
        let mut b = Bridge::new().await;
        let r = b.start();
        let mut taken = b.door.barrier(Route::Submit, Point::After);
        b.say(ANNA, "Where is my parcel?");
        taken.reached().await;
        let request = b.door.requests()[0].id.clone();
        let mut read = b.door.barrier(Route::Result, Point::Before);
        b.door.answer(&request);
        read.reached().await;
        // from now on the list names the older one
        blind(&b);
        b.door.displace(&request);
        b.door.answer_with(&request, Some("Six."), None);
        read.open();
        r.until("shelved", || b.s().shelf().expect("read").len() == 1).await;
        expire(&b);
        let before = b.calls("/result");
        r.until("expired", || b.calls("/result") >= before + 3).await;
        if known_meanwhile {
            let mut read = b.door.barrier(Route::Result, Point::After);
            read.reached().await;
            taken.open();
            r.until("known", || b.s().request(&request).expect("read").is_some()).await;
            read.open();
        } else {
            taken.open();
        }
        r.until("sent", || b.texts(ANNA) == ["Six."]).await;
        r.stop().await;
        assert!(b.reports().is_empty());
    }
}

#[tokio::test]
async fn a_shelved_answer_goes_when_a_newer_one_expired_or_was_withdrawn() {
    for expired in [true, false] {
        let mut b = Bridge::new().await;
        let r = b.start();
        let (request, _taken) = five_on_the_shelf(&mut b, &r).await;
        let mut read = b.door.barrier(Route::Result, Point::Before);
        b.door.displace(&request);
        b.door.answer_with(&request, Some("Six."), None);
        read.reached().await;
        if expired {
            expire(&b);
        } else {
            b.door.displace(&request);
        }
        read.open();
        r.until("off the shelf", || b.s().shelf().expect("read").is_empty()).await;
        r.stop().await;
    }
}

#[tokio::test]
async fn an_answer_without_text_replaces_the_shelved_one() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (request, taken) = five_on_the_shelf(&mut b, &r).await;
    b.door.displace(&request);
    b.door.answer_with(&request, None, Some(json!({"n": 6})));
    r.event(|e| matches!(e, Event::Unclaimed { why: Unclaimed::UnknownRequest, .. })).await;
    expire(&b);
    taken.open();
    r.until("known", || b.s().request(&request).expect("read").is_some()).await;
    r.stop().await;
    // asks for the status at once
    let r = b.start();
    r.until("ended", || b.s().inbox().expect("inbox")[0].state == InboxState::Closed).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!((b.texts(ANNA).len(), b.reports().len()), (0, 1));
}

#[tokio::test]
async fn a_repeated_submit_that_tells_of_an_expired_answer_reports_none_that_waits() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (_, lost) = five_on_the_shelf(&mut b, &r).await;
    expire(&b);
    drop(lost);
    r.until("sent", || b.texts(ANNA) == ["Five."]).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!(b.reports(), [] as [Value; 0]);
    let inbox = b.s().inbox().expect("inbox");
    assert_eq!((inbox.len(), inbox[0].state, inbox[0].ended), (1, InboxState::Closed, None));
}

#[tokio::test]
async fn an_answer_without_text_that_came_before_its_request_ends_it() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.say(ANNA, "Where is my parcel?");
    taken.reached().await;
    b.door.answer_with(&b.door.requests()[0].id, None, Some(json!({"n": 5})));
    r.event(|e| matches!(e, Event::Unclaimed { why: Unclaimed::UnknownRequest, .. })).await;
    taken.open();
    r.until("ended", || b.s().inbox().expect("inbox")[0].ended == Some(Ended::NoText)).await;
    r.stop().await;
    assert_eq!(b.calls("/result"), 2);
}

#[tokio::test]
async fn an_answer_to_a_report_that_became_known_during_the_read_goes_to_nobody() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.fault("sendMessage", telegram::Fault::error(400, "Bad Request: chat not found"));
    let mut taken = b.door.barrier(Route::Submit, Point::After);
    b.door.answer(&request);
    taken.reached().await;
    let mut read = b.door.barrier(Route::Result, Point::After);
    let id = b.door.answer(&b.door.requests()[1].id);
    read.reached().await;
    taken.open();
    r.until("known", || b.s().inbox().expect("inbox").iter().all(|m| m.request_id.is_some())).await;
    read.open();
    r.event(|e| *e == Event::Confirmed { id: id.clone() } || matches!(e, Event::ReportAnswered { id: i, .. } if *i == id)).await;
    r.until("confirmed", || b.door.confirmed().contains(&id)).await;
    r.stop().await;
    assert!(b.s().answer(&id).expect("read").is_none());
}

fn copy(from: &Path, to: &Path) {
    std::fs::DirBuilder::new().mode(0o700).create(to).expect("dir");
    for f in std::fs::read_dir(from).expect("read") {
        let f = f.expect("entry");
        if f.file_type().expect("type").is_file() {
            std::fs::copy(f.path(), to.join(f.file_name())).expect("copy");
        }
    }
}

// --- the door ---

#[tokio::test]
async fn a_text_gone_before_it_was_read_is_told_and_ends_the_request() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    r.stop().await;
    let id = b.door.answer(&request);
    b.door.fault(Route::Result, door::Fault::refusal(404, "not_found", None));
    let r = b.start();
    r.event(|e| *e == Event::Gone { id: id.clone() }).await;
    r.until("read later", || b.texts(ANNA) == ["Five."]).await;
    let request = b.ask(&r, ANNA).await;
    r.stop().await;
    b.door.answer(&request);
    b.door.advance(4 * DAY);
    let r = b.start();
    r.until("ended", || b.s().inbox().expect("inbox")[1].ended == Some(Ended::Expired)).await;
    r.until("reported", || b.reports().len() == 1).await;
    b.quiet(&r).await;
    r.stop().await;
    let want = json!({"v": 1, "source": "telegram", "kind": "delivery", "outcome": "expired", "request": request});
    assert_eq!(b.reports(), [want]);
    assert_eq!(b.texts(ANNA), ["Five."]);
}

#[tokio::test]
async fn a_lost_confirmation_is_repeated_and_the_message_is_not() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.door.fault(Route::Confirm, door::Fault::After(door::Break::Cut));
    let id = b.door.answer(&request);
    r.event(|e| *e == Event::Confirmed { id: id.clone() }).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!((b.calls("/confirm"), b.texts(ANNA).len()), (2, 1));
}

#[tokio::test]
async fn a_door_in_trouble_loses_nothing() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    r.stop().await;
    for route in [Route::Queue, Route::Result, Route::Confirm] {
        b.door.fault(route, door::Fault::Before(door::Break::Cut));
        b.door.fault(route, door::Fault::After(door::Break::Cut));
        b.door.fault(route, door::Fault::refusal(500, "internal", None));
    }
    b.door.answer(&request);
    let r = b.start();
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["Five."]);
}

// --- the end ---

#[tokio::test]
async fn a_stop_waits_a_little_for_what_is_on_its_way() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.stall(ANNA, true);
    let id = b.door.answer(&request);
    r.until("on its way", || b.s().answer(&id).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
    let events = r.stop().await;
    assert!(events.contains(&Event::Uncertain { id: id.clone(), request_id: request, part: 0 }), "{events:?}");
    assert_eq!(b.marks(&id), [PartMark::Uncertain]);
    b.telegram.stall(ANNA, false);
    b.s().resolve_part(&id, false).expect("resolve");

    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.telegram.stall(ANNA, true);
    let id = b.door.answer(&request);
    r.until("on its way", || b.s().answer(&id).expect("read").is_some_and(|o| o.parts[0].mark == PartMark::Sending)).await;
    r.stop.send(true).expect("running");
    b.telegram.stall(ANNA, false);
    r.stop().await;
    assert!(is_sent(&b.marks(&id)));
}

#[tokio::test]
async fn an_answer_for_a_removed_customer_has_no_recipient() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let (anna, ben) = (b.ask(&r, ANNA).await, b.ask(&r, BEN).await);
    b.door.answer(&anna);
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    b.quiet(&r).await;
    r.stop().await;
    b.door.displace(&anna);
    let id = b.door.answer_with(&anna, Some("Six."), None);
    b.s().remove_customer(TelegramId(ANNA)).expect("remove");
    let r = b.start();
    b.door.answer(&ben);
    r.until("Ben", || b.texts(BEN) == ["Five."]).await;
    r.until("on the shelf", || !b.s().shelf().expect("read").is_empty()).await;
    r.stop().await;
    b.ahead = 8 * 86_400;
    let r = b.start();
    r.event(|e| *e == Event::Unclaimed { id: id.clone(), why: Unclaimed::UnknownRequest }).await;
    r.stop().await;
    assert_eq!(b.texts(ANNA), ["Five."]);
}

#[tokio::test]
async fn what_ended_a_month_ago_is_forgotten() {
    let mut b = Bridge::new().await;
    let r = b.start();
    let request = b.ask(&r, ANNA).await;
    b.door.answer(&request);
    r.event(|e| matches!(e, Event::Confirmed { .. })).await;
    b.quiet(&r).await;
    r.stop().await;
    assert_eq!(b.s().inbox().expect("inbox").len(), 1);
    b.ahead = 31 * 86_400;
    let r = b.start();
    r.until("gone", || b.s().inbox().expect("inbox").is_empty()).await;
    r.stop().await;
    assert_eq!((b.s().outbox().expect("outbox"), b.s().request(&request).expect("read")), (vec![], None));
}

// --- a crash at any commit ---

/// Whether all that came from the door is with its customer and confirmed.
fn done(s: &Store) -> bool {
    let inbox = s.inbox().expect("inbox");
    inbox.iter().all(|m| m.state == InboxState::Closed) && s.outgoing().expect("outgoing").is_empty()
}

#[tokio::test]
#[ignore = "child process of the test below"]
async fn child() {
    let var = |name: &str| std::env::var(name).expect("set by the parent");
    let (data, key_file) = paths(Path::new(&var("MB_DIR")));
    let store = Arc::new(Store::open(&data, &key_file).expect("open"));
    store.abort_at(var("MB_AT").parse().expect("number"), var("MB_AFTER") == "true");
    let r = start(&store, &var("MB_DOOR"), &var("MB_TELEGRAM"), 0, PACE.hold);
    let finished = || {
        for o in store.outgoing().expect("outgoing").iter().filter(|o| o.uncertain_part().is_some()) {
            // the scripted doubt: the message did arrive
            store.resolve_part(&o.id, true).expect("resolve");
        }
        done(&store)
    };
    r.until("done", finished).await;
    r.stop().await;
}

#[tokio::test]
async fn a_crash_at_any_commit_repeats_nothing() {
    let (text, parts) = three_parts();
    let (mut arrived_all, mut lost_all) = (0, 0);
    // with a doubt, a delivery report is among the commits
    for (doubt, after) in [(false, false), (false, true), (true, false), (true, true)] {
        for at in 1.. {
            let mut b = Bridge::new().await;
            if doubt {
                b.telegram.fault("sendMessage", telegram::Fault::After(telegram::Break::Cut));
            }
            b.say(ANNA, "Where is my parcel?");
            drop(b.store.take());
            let child = Command::new(std::env::current_exe().expect("exe"))
                .args(["--exact", "child", "--ignored"])
                .env("MB_DIR", b.tmp.path())
                .env("MB_AT", at.to_string())
                .env("MB_AFTER", after.to_string())
                .env("MB_DOOR", b.door.origin())
                .env("MB_TELEGRAM", b.telegram.origin())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut child = child.expect("child");
            // the members answer whatever comes, reports as well
            let answer_all = |answers: &mut Vec<String>| {
                for r in &b.door.requests()[answers.len()..] {
                    answers.push(b.door.answer_with(&r.id, Some(&text), None));
                }
            };
            let mut answers = Vec::new();
            let status = loop {
                answer_all(&mut answers);
                if let Some(status) = child.try_wait().expect("wait") {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            };
            let (data, key_file) = paths(b.tmp.path());
            let store = Arc::new(Store::open(&data, &key_file).expect("open"));
            if status.success() {
                assert!(at > 10 && done(&store), "it ended before commit {at}");
                assert_eq!((b.reports().len(), b.texts(ANNA)), (usize::from(doubt), parts.clone()));
                assert!(b.door.confirmed().contains(&answers[0]));
                break;
            }
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(6), "commit {at}: not the crash");
            let r = start(&store, &b.door.origin(), &b.telegram.origin(), 0, PACE.hold);
            let from = Instant::now();
            // parts in doubt after the crash, and whether they had arrived
            let mut doubts: Vec<(usize, bool)> = Vec::new();
            while !(done(&store) && b.door.confirmed().len() == answers.len()) {
                assert!(from.elapsed() < Duration::from_secs(10), "commit {at}, after {after}: {:?}", r.events());
                answer_all(&mut answers);
                // the operator looks into the chat
                for o in store.outgoing().expect("outgoing") {
                    let Some(part) = o.uncertain_part() else { continue };
                    let arrived = b.texts(ANNA).contains(&parts[part]);
                    store.resolve_part(&o.id, arrived).expect("resolve");
                    doubts.push((part, arrived));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            r.stop().await;
            let at = format!("commit {at}, after {after}, {doubts:?}");
            let lost: Vec<usize> = doubts.iter().filter(|(_, arrived)| !arrived).map(|(part, _)| *part).collect();
            let kept = parts.iter().enumerate().filter(|(i, _)| !lost.contains(i)).map(|(_, p)| p);
            assert!(kept.eq(&b.texts(ANNA)), "{at}: all but the lost, once and in order");
            assert!(doubts.len() <= 1 + usize::from(doubt), "{at}: of the crash, and as scripted");
            let requests = b.door.requests();
            let report = json!({
                "v": 1, "source": "telegram", "kind": "delivery", "outcome": "uncertain",
                "request": requests[0].id, "answer": answers[0],
            });
            let reports = usize::from(doubt || !doubts.is_empty());
            assert_eq!(b.reports(), vec![report; reports], "{at}");
            assert_eq!(requests.len(), 1 + reports, "{at}: the message is there once");
            let (mut confirmed, mut want) = (b.door.confirmed(), answers.clone());
            confirmed.sort();
            want.sort();
            assert_eq!(confirmed, want, "{at}");
            lost_all += lost.len();
            arrived_all += doubts.len() - lost.len();
        }
    }
    assert!(lost_all > 0 && arrived_all > 0, "a crash before a send and one after: {lost_all}, {arrived_all}");
}
