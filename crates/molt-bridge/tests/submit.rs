//! From the store to the fake door and back.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use molt_bridge::consulate::{Api, Error};
use molt_bridge::flow::fair::Limits;
use molt_bridge::flow::gate::Gate;
use molt_bridge::flow::submit::{Event, Pace, Submitter};
use molt_bridge::net::{Client, Dialer};
use molt_bridge::store::{
    create_key_file, Bot, Customer, CustomerState, Ended, InboxRecord, InboxState, NewAnswer, NewMessage, PartMark,
    Private, Profile, Store, TelegramId,
};
use molt_bridge::testing::door::{self, key, Break, FakeDoor, Fault, Mode, Point, Route};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const DAY: Duration = Duration::from_secs(86_400);
const TEXT: &str = "Where is my parcel?";
const ANNA: i64 = 7_314_159_265;
const BEN: i64 = 5;
const PACE: Pace = Pace {
    first: Duration::from_millis(5),
    longest: Duration::from_millis(40),
    full: Duration::from_millis(100),
    status: Duration::from_millis(20),
    answered: Duration::from_millis(50),
};

/// A bridge without Telegram: its store on disk, and the loop while `run` lasts.
struct Bridge {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    key: PathBuf,
    door: FakeDoor,
    store: Option<Arc<Store>>,
    gate: Arc<Gate>,
    limits: Limits,
    updates: i64,
}

type Events = Arc<Mutex<Vec<Event>>>;

struct Running {
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), molt_bridge::store::Error>>,
    events: Events,
}

impl Running {
    async fn until(&self, done: impl Fn(&[Event]) -> bool) {
        let start = Instant::now();
        while !done(&self.events.lock().expect("events")) {
            let so_far = || format!("{:?}", self.events.lock().expect("events"));
            assert!(start.elapsed() < Duration::from_secs(20) && !self.task.is_finished(), "never done: {}", so_far());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn stop(self) -> Vec<Event> {
        self.stop.send(true).expect("running");
        let ended = tokio::time::timeout(Duration::from_millis(500), self.task).await.expect("did not stop");
        ended.expect("task").expect("store");
        let events = self.events.lock().expect("events").clone();
        events
    }
}

fn profile(first: &str) -> Profile {
    Profile {
        first_name: Private::new(first),
        last_name: Some(Private::new("Quillfeather")),
        username: Some(Private::new("aurelia_q")),
    }
}

impl Bridge {
    async fn new() -> Bridge {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key_file) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key_file).expect("key file");
        let store = Store::create(&data, &key_file).expect("create");
        store.set_bot(&Bot { id: 42, token: Private::new("42:x") }).expect("bot");
        store.add_door_key(&Private::new(key(0))).expect("key");
        for (id, name) in [(ANNA, "Aurelia"), (BEN, "Ben")] {
            let customer = Customer { user_id: TelegramId(id), profile: profile(name), state: CustomerState::Active };
            store.add_customer(&customer).expect("customer");
        }
        let door = FakeDoor::start().await;
        let (store, gate) = (Some(Arc::new(store)), Arc::new(Gate::new(60).expect("gate")));
        Bridge { _tmp: tmp, data, key: key_file, door, store, gate, limits: Limits::default(), updates: 0 }
    }

    fn s(&self) -> &Arc<Store> {
        self.store.as_ref().expect("open")
    }

    fn message(&mut self, m: NewMessage) {
        self.updates += 1;
        let m = NewMessage { update_id: self.updates, ..m };
        assert_eq!(self.s().commit_batch(self.updates + 1, &[m]).expect("batch").added, 1);
    }

    fn say(&mut self, who: i64, id: i64, text: &str) {
        self.message(text_of(who, id, text));
    }

    fn start(&self) -> Running {
        let api = Api::new(Client::new(&self.door.origin(), Dialer::loopback()).expect("client"));
        let submitter = Submitter::new(Arc::new(api), self.s().clone(), self.gate.clone(), self.limits, PACE);
        let (stop, stopped) = watch::channel(false);
        let events = Events::default();
        let sink = events.clone();
        let task = tokio::spawn(async move { submitter.run(stopped, move |e| sink.lock().expect("events").push(e)).await });
        Running { stop, task, events }
    }

    /// Runs the loop until `done`, then stops it. Returns what it reported.
    async fn run(&self, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let running = self.start();
        running.until(done).await;
        running.stop().await
    }

    /// Runs until the next call on the route is held at the door, and stops there.
    async fn cut(&self, route: Route, point: Point) -> Vec<Event> {
        let mut held = self.door.barrier(route, point);
        let running = self.start();
        held.reached().await;
        running.stop().await
    }

    /// Runs until nothing has happened for a while.
    async fn settle(&self) -> Vec<Event> {
        let running = self.start();
        let count = || (self.door.calls().len(), running.events.lock().expect("events").len());
        let (start, mut last, mut quiet) = (Instant::now(), count(), 0);
        // one look is not enough on a busy machine
        while quiet < 4 {
            assert!(start.elapsed() < Duration::from_secs(20), "never quiet");
            tokio::time::sleep(Duration::from_millis(150)).await;
            quiet = if last == count() { quiet + 1 } else { 0 };
            last = count();
        }
        running.stop().await
    }

    /// Ends the process and opens the store again.
    fn restart(&mut self) {
        let store = Arc::try_unwrap(self.store.take().expect("open")).expect("still in use");
        drop(store);
        self.store = Some(Arc::new(Store::open(&self.data, &self.key).expect("open")));
        self.gate = Arc::new(Gate::new(60).expect("gate"));
    }

    fn inbox(&self) -> Vec<InboxRecord> {
        self.s().inbox().expect("inbox")
    }

    fn states(&self) -> Vec<InboxState> {
        self.inbox().iter().map(|m| m.state).collect()
    }

    /// Texts of what the door took.
    fn taken(&self) -> Vec<String> {
        self.door.requests().into_iter().map(|r| r.text.unwrap_or_default()).collect()
    }

    fn statuses(&self) -> usize {
        self.door.calls().iter().filter(|c| c.path.ends_with("/status")).count()
    }

    fn renew(&self, n: u8) {
        self.door.renew(&key(n), DAY);
        self.s().add_door_key(&Private::new(key(n))).expect("renew");
    }
}

fn text_of(who: i64, id: i64, text: &str) -> NewMessage {
    NewMessage {
        update_id: 0,
        chat_id: TelegramId(who),
        message_id: id,
        date: 1_790_000_000 + id,
        edit_date: None,
        reply_to: None,
        text: Some(Private::new(text)),
        omitted: None,
    }
}

fn taken(events: &[Event]) -> usize {
    events.iter().filter(|e| matches!(e, Event::Taken { .. })).count()
}

fn failed(events: &[Event]) -> usize {
    events.iter().filter(|e| matches!(e, Event::Failed { .. })).count()
}

fn ended(events: &[Event]) -> Vec<Ended> {
    events.iter().filter_map(|e| if let Event::Ended { why, .. } = e { Some(*why) } else { None }).collect()
}

fn garbled(status: u16) -> Break {
    Break::Reply { status, retry_after: None, body: "<html>".into() }
}

// --- the request ---

#[tokio::test]
async fn a_message_becomes_one_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    let events = b.run(|e| taken(e) == 1).await;
    let (requests, inbox) = (b.door.requests(), b.inbox());
    let want = Event::Taken { key: inbox[0].key.clone(), request_id: requests[0].id.clone(), created: true };
    assert_eq!(events, [want]);
    assert_eq!((requests.len(), requests[0].text.as_deref()), (1, Some(TEXT)));
    assert_eq!(requests[0].idempotency_key, inbox[0].key.as_str());
    let customer = json!({
        "user_id": ANNA, "first_name": "Aurelia", "last_name": "Quillfeather", "username": "aurelia_q",
    });
    let json = json!({
        "v": 1, "source": "telegram", "kind": "message", "customer": customer, "sent_at": 1_790_000_001,
    });
    assert_eq!(requests[0].json, Some(json));
    assert_eq!((inbox[0].state, inbox[0].request_id.as_deref()), (InboxState::Open, Some(requests[0].id.as_str())));
    assert_eq!(inbox[0].received_at, Some(requests[0].received_at as i64));
}

#[tokio::test]
async fn text_and_names_arrive_unchanged() {
    let odd = "\"q\" \\ 'a'\r\n\ttab \u{0}\u{1}\u{7f} \u{202e}rtl \u{1f469}\u{200d}\u{1f680} e\u{301} \u{fffd} </script> {\"a\":1}  ";
    let mut b = Bridge::new().await;
    let who = Profile { first_name: Private::new(odd), last_name: Some(Private::new(odd)), username: Some(Private::new(odd)) };
    b.s().update_profile(TelegramId(ANNA), &who).expect("profile");
    b.say(ANNA, 1, odd);
    b.run(|e| taken(e) == 1).await;
    let r = &b.door.requests()[0];
    assert_eq!(r.text.as_deref(), Some(odd));
    let customer = &r.json.as_ref().expect("json")["customer"];
    for field in ["first_name", "last_name", "username"] {
        assert_eq!(customer[field], odd, "{field}");
    }
}

#[tokio::test]
async fn an_edit_and_a_reply_wait_for_the_id_they_name() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "first");
    b.message(NewMessage { edit_date: Some(1_790_000_050), ..text_of(ANNA, 1, "first, corrected") });
    // all three are there before the first has an id, and its reply gets lost
    b.message(NewMessage { reply_to: Some(1), ..text_of(ANNA, 2, "and this") });
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| taken(e) == 2).await;
    let id = |text: &str| b.door.requests().into_iter().find(|r| r.text.as_deref() == Some(text)).expect("taken").id;
    let details = |text: &str| -> Value {
        b.door.requests().into_iter().find(|r| r.text.as_deref() == Some(text)).expect("taken").json.expect("json")
    };
    let edit = details("first, corrected");
    assert_eq!((&edit["kind"], &edit["edits"]), (&json!("edit"), &json!(id("first"))));
    assert_eq!(edit["sent_at"], 1_790_000_050);
    b.door.discard(&id("first"));
    b.run(|e| taken(e) == 1).await;
    assert_eq!(details("and this")["reply_to"], id("first, corrected"));
}

#[tokio::test]
async fn a_reply_to_an_answer_names_its_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "question");
    b.run(|e| taken(e) == 1).await;
    let request_id = b.door.requests()[0].id.clone();
    let parts = vec![Private::new("five")];
    let answer = NewAnswer { id: "a1".into(), request_id: request_id.clone(), closes_request: true, parts };
    b.s().store_answer(&answer).expect("answer");
    b.s().mark_part("a1", 0, PartMark::Sending).expect("sending");
    b.s().mark_part("a1", 0, PartMark::Sent { message_id: Some(900) }).expect("sent");
    b.message(NewMessage { reply_to: Some(900), ..text_of(ANNA, 901, "thanks") });
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.door.requests()[1].json.as_ref().expect("json")["reply_to"], request_id);
}

// --- replies that say nothing certain ---

#[tokio::test]
async fn a_lost_reply_gives_one_request() {
    let faults = [
        (Fault::After(Break::Cut), false),
        (Fault::After(garbled(201)), false),
        (Fault::After(garbled(502)), false),
        (Fault::Before(Break::Cut), true),
        (Fault::refusal(503, "busy", Some(0)), true),
        (Fault::refusal(503, "not_synced", Some(0)), true),
        (Fault::refusal(418, "teapot", None), true),
    ];
    for (fault, created) in faults {
        let mut b = Bridge::new().await;
        b.say(ANNA, 1, TEXT);
        b.door.fault(Route::Submit, fault.clone());
        let events = b.run(|e| taken(e) == 1).await;
        assert_eq!(failed(&events), 1, "{fault:?}");
        assert!(matches!(events[1], Event::Taken { created: c, .. } if c == created), "{fault:?}: {events:?}");
        let sent = b.door.submits();
        assert_eq!((sent.len(), b.door.requests().len()), (2, 1), "{fault:?}");
        assert_eq!(sent[0], sent[1]);
    }
}

#[tokio::test]
async fn retry_after_is_waited_for() {
    for code in ["busy", "not_synced"] {
        let mut b = Bridge::new().await;
        b.say(ANNA, 1, TEXT);
        b.door.fault(Route::Submit, Fault::refusal(503, code, Some(1)));
        let start = Instant::now();
        b.run(|e| taken(e) == 1).await;
        assert!(start.elapsed() >= Duration::from_secs(1), "{code}");
    }
}

#[tokio::test]
async fn the_same_bytes_go_out_after_a_restart() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.cut(Route::Submit, Point::After).await;
    assert_eq!((b.door.submits().len(), b.door.requests().len(), b.states()), (1, 1, vec![InboxState::Submitting]));
    b.restart();
    // what is known by now would give another body
    b.s().update_profile(TelegramId(ANNA), &profile("Renamed")).expect("profile");
    b.run(|e| taken(e) == 1).await;
    let sent = b.door.submits();
    assert_eq!((sent.len(), &sent[0]), (2, &sent[1]));
    assert_eq!(b.door.requests().len(), 1);
}

#[tokio::test]
async fn a_door_that_is_not_there_loses_nothing() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.say(BEN, 2, "two");
    b.door.set_rest(false);
    b.run(|e| failed(e) >= 3).await;
    assert_eq!(b.states()[0], InboxState::Submitting);
    b.door.set_rest(true);
    b.run(|e| taken(e) == 2).await;
    assert_eq!(b.taken(), ["one", "two"]);
}

// --- keys ---

#[tokio::test]
async fn a_key_renewed_before_the_reply_gives_one_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.cut(Route::Submit, Point::After).await;
    b.renew(1);
    b.say(BEN, 2, "new");
    b.run(|e| taken(e) == 2).await;
    assert_eq!(b.door.requests().len(), 2);
    let calls = b.door.calls();
    let keys: Vec<_> = calls.iter().filter(|c| c.path == "/v1/requests").map(|c| c.key.clone()).collect();
    assert_eq!(keys.len(), 3);
    assert!(keys[..2].iter().all(|k| *k == key(0)) && keys[2] == key(1), "wrong keys");
}

/// Its key is dead at the door, and the reply to the only try got lost.
async fn with_an_undecided_message() -> Bridge {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.cut(Route::Submit, Point::After).await;
    b.renew(1);
    b.renew(2);
    b.say(ANNA, 2, "two");
    b.say(BEN, 3, "three");
    let undecided = Event::Undecided { key: b.inbox()[0].key.clone() };
    let events = b.run(|e| taken(e) == 1 && e.contains(&undecided)).await;
    assert_eq!(events.len(), 2, "{events:?}");
    b
}

#[tokio::test]
async fn a_body_that_may_be_taken_never_gets_another_key_by_itself() {
    let mut b = with_an_undecided_message().await;
    b.restart();
    b.settle().await;
    assert_eq!(b.states(), [InboxState::Undecided, InboxState::New, InboxState::Open]);
    assert_eq!(b.taken(), ["one", "three"], "the customer's next one waits, the others do not");
    assert_eq!(b.door.submits().len(), 3);
    // the operator takes the risk
    b.s().rekey_body(&b.inbox()[0].key, 3).expect("rekey");
    b.run(|e| taken(e) == 2).await;
    assert_eq!(b.taken(), ["one", "three", "two"]);
}

#[tokio::test]
async fn an_undecided_message_can_be_given_up() {
    let b = with_an_undecided_message().await;
    assert!(b.s().close_request(&b.inbox()[0].key, Ended::Lost).expect("close"));
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.taken(), ["one", "three", "two"]);
}

#[tokio::test]
async fn a_body_refused_from_the_start_goes_on_with_the_new_key() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.door.renew(&key(1), Duration::ZERO);
    b.run(|e| e.contains(&Event::KeyRefused { generation: 1 })).await;
    b.restart();
    b.s().add_door_key(&Private::new(key(1))).expect("renew");
    let commits = *b.s().commits().borrow();
    let events = b.run(|e| taken(e) == 1).await;
    assert_eq!(events[0], Event::Rekeyed { key: b.inbox()[0].key.clone(), generation: 2 });
    assert!(matches!(events[1], Event::Taken { created: true, .. }));
    assert_eq!(*b.s().commits().borrow() - commits, 4, "one before each call, one for each reply");
    assert_eq!((b.door.requests().len(), b.door.submits().len()), (1, 3));
}

#[tokio::test]
async fn a_body_refused_during_two_renewals_goes_on_with_the_last_key() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.door.fault(Route::Submit, Fault::refusal(401, "invalid_key", None));
    b.run(|e| e.contains(&Event::KeyRefused { generation: 1 })).await;
    b.restart();
    b.door.renew(&key(1), DAY);
    b.s().add_door_key(&Private::new(key(1))).expect("renew");
    let mut refusal = b.door.barrier(Route::Submit, Point::Before);
    let running = b.start();
    refusal.reached().await;
    for n in [2, 3] {
        b.door.renew(&key(n), Duration::ZERO);
        b.s().add_door_key(&Private::new(key(n))).expect("renew");
    }
    refusal.open();
    running.until(|e| taken(e) == 1).await;
    let events = running.stop().await;
    assert_eq!(events[0], Event::Rekeyed { key: b.inbox()[0].key.clone(), generation: 4 });
    assert_eq!((b.door.requests().len(), b.door.submits().len()), (1, 3));
}

#[tokio::test]
async fn a_forgotten_request_whose_key_is_dead_is_lost_and_not_doubled() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    b.renew(1);
    b.renew(2);
    b.restart();
    b.door.forget(&b.door.requests()[0].id);
    let events = b.run(|e| !ended(e).is_empty()).await;
    let id = b.inbox()[0].key.clone();
    assert_eq!(events, [Event::Missing { key: id.clone() }, Event::Ended { key: id, why: Ended::Lost }]);
    let calls = b.door.calls();
    let submits: Vec<_> = calls.iter().filter(|c| c.path == "/v1/requests").collect();
    assert!(submits.iter().all(|c| c.key == key(0)), "sent with another key");
    assert_eq!((submits.len(), b.door.requests().len()), (2, 0));
}

#[tokio::test]
async fn a_key_with_another_id_is_refused_and_changes_nothing() {
    let mut b = Bridge::new().await;
    let other = key(1).replace(door::KEY_ID, "fedcba9876543210");
    let refused = b.s().add_door_key(&Private::new(other));
    assert!(matches!(refused, Err(molt_bridge::store::Error::OtherDoorKey)));
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.door.requests()[0].key, key(0));
}

#[tokio::test]
async fn a_refused_key_stops_the_door_but_not_the_intake() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.run(|e| taken(e) == 1).await;
    b.door.renew(&key(1), Duration::ZERO);
    let running = b.start();
    let refused = |e: &[Event]| e.contains(&Event::KeyRefused { generation: 1 });
    running.until(refused).await;
    let calls = b.door.calls().len();
    // each commit wakes the loop
    b.say(ANNA, 2, "two");
    b.say(BEN, 3, "three");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(b.door.calls().len(), calls);
    assert_eq!(running.events.lock().expect("events").len(), 1, "one alert");
    b.gate.resume();
    running.until(|e| e.len() == 2).await;
    assert_eq!(b.door.calls().len(), calls + 1, "asked again on request");
    b.s().add_door_key(&Private::new(key(1))).expect("renew");
    running.until(|e| taken(e) == 2).await;
    running.stop().await;
    assert_eq!(b.taken(), ["one", "three", "two"], "the other customer's turn");
}

#[tokio::test]
async fn a_refused_key_is_tried_again_by_itself() {
    let mut b = Bridge::new().await;
    b.gate = Arc::new(Gate::new(60).expect("gate").with_key_retry(Duration::from_millis(100)));
    b.say(ANNA, 1, TEXT);
    let not_known_yet = || Fault::refusal(401, "invalid_key", None);
    b.door.fault(Route::Submit, not_known_yet());
    b.door.fault(Route::Submit, not_known_yet());
    let start = Instant::now();
    let events = b.run(|e| taken(e) == 1).await;
    assert!(start.elapsed() >= Duration::from_millis(200));
    assert_eq!(events[..2], [Event::KeyRefused { generation: 1 }, Event::KeyRefused { generation: 1 }]);
    assert_eq!((events.len(), b.door.submits().len()), (3, 3));
}

// --- delivery reports ---

/// An answer to the customer's message that certainly did not arrive.
fn fail_an_answer(b: &Bridge, message: usize) {
    let request_id = b.inbox()[message].request_id.clone().expect("taken");
    let id = b.door.answer(&request_id);
    let parts = vec![Private::new("Five.")];
    b.s().store_answer(&NewAnswer { id: id.clone(), request_id, closes_request: true, parts }).expect("answer");
    b.s().fail_answer(&id).expect("fail");
}

fn kinds(b: &Bridge) -> Vec<String> {
    let kind = |r: door::Taken| r.json.expect("json")["kind"].as_str().expect("kind").to_owned();
    b.door.requests().into_iter().map(kind).collect()
}

#[tokio::test]
async fn a_failed_delivery_becomes_a_request_and_follows_the_same_rules() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    fail_an_answer(&b, 0);
    b.restart();
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    b.run(|e| taken(e) == 1).await;
    let sent = b.door.submits();
    assert!(sent.len() >= 3 && sent[1..].iter().all(|s| *s == sent[1]));
    assert_eq!(kinds(&b), ["message", "delivery"]);
    let body = String::from_utf8(sent[1].clone()).expect("utf-8");
    for private in ["parcel", "Five", "Aurelia", "7314159265"] {
        assert!(!body.contains(private), "{private}");
    }
    let report = b.door.requests()[1].id.clone();
    b.door.discard(&report);
    let events = b.run(|e| !ended(e).is_empty()).await;
    assert_eq!(ended(&events), [Ended::Discarded]);
    assert_eq!((b.inbox().len(), b.states()[1]), (2, InboxState::Closed), "no report about a report");
}

#[tokio::test]
async fn customers_go_before_reports() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.say(BEN, 2, "two");
    b.run(|e| taken(e) == 2).await;
    fail_an_answer(&b, 0);
    fail_an_answer(&b, 1);
    b.say(ANNA, 3, "three");
    b.settle().await;
    assert_eq!(kinds(&b), ["message", "message", "message", "delivery"], "and one report at a time");
}

// --- limits and pauses ---

#[tokio::test]
async fn a_rate_limit_holds_all_customers() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.say(BEN, 2, "two");
    b.door.fault(Route::Submit, Fault::refusal(429, "rate_limited", Some(1)));
    let start = Instant::now();
    let running = b.start();
    running.until(|e| failed(e) == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.door.submits().len(), 1);
    running.until(|e| taken(e) == 2).await;
    running.stop().await;
    assert!(start.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn a_full_key_is_tried_again_and_a_pause_stops_only_submits() {
    let mut b = Bridge::new().await;
    // someone else uses up the key
    b.door.set_limits(door::Limits { open: 0, ..Default::default() });
    b.say(ANNA, 1, "one");
    b.run(|e| failed(e) == 2).await;
    b.door.set_limits(door::Limits::default());
    b.run(|e| taken(e) == 1).await;
    b.door.set_mode(Mode::Paused);
    b.say(ANNA, 2, "two");
    let asked = b.statuses();
    b.run(|e| failed(e) == 1).await;
    b.settle().await;
    assert!(b.statuses() > asked);
    assert_eq!(b.states(), [InboxState::Open, InboxState::Submitting]);
    b.door.set_mode(Mode::On);
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.taken(), ["one", "two"]);
}

#[tokio::test]
async fn a_flooding_customer_does_not_stop_another() {
    let mut b = Bridge::new().await;
    for id in 1..=30 {
        b.say(ANNA, id, &format!("flood {id}"));
    }
    b.say(BEN, 31, "hello");
    b.settle().await;
    assert_eq!(b.taken(), ["flood 1", "hello", "flood 2"]);
    // only the end of a request makes room, in the order of the messages
    let first = b.door.requests()[0].id.clone();
    b.door.discard(&first);
    b.settle().await;
    assert_eq!(b.taken()[3..], ["flood 3"]);
    assert_eq!(b.door.submits().len(), 4, "the door never had to refuse");
}

#[tokio::test]
async fn a_repeat_refused_as_malformed_is_left_to_the_operator() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.door.fault(Route::Submit, Fault::refusal(400, "bad_request", None));
    let undecided = Event::Undecided { key: b.inbox()[0].key.clone() };
    let events = b.run(|e| e.contains(&undecided)).await;
    assert_eq!((failed(&events), ended(&events)), (1, vec![]));
    b.restart();
    b.settle().await;
    assert_eq!((b.states(), b.door.submits().len()), (vec![InboxState::Undecided], 2));
    let key = b.inbox()[0].key.clone();
    b.door.fault(Route::Submit, Fault::refusal(400, "bad_request", None));
    b.s().rekey_body(&key, 1).expect("the operator sends it again");
    let events = b.run(|e| e.contains(&undecided)).await;
    assert_eq!((ended(&events), b.states()), (vec![], vec![InboxState::Undecided]), "it still may have been taken");
    b.s().rekey_body(&key, 1).expect("and again");
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.taken(), [TEXT], "the door knew it");
}

#[tokio::test]
async fn nobody_is_sent_while_blocked() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.say(BEN, 2, "two");
    b.s().set_customer_state(TelegramId(ANNA), CustomerState::Blocked).expect("block");
    let running = b.start();
    running.until(|e| taken(e) == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(b.taken(), ["two"]);
    b.s().set_customer_state(TelegramId(ANNA), CustomerState::Active).expect("unblock");
    running.until(|e| taken(e) == 2).await;
    running.stop().await;
}

// --- ends ---

#[tokio::test]
async fn a_message_refused_for_good_is_reported_and_blocks_nobody() {
    let long = "x".repeat(4096);
    for (fault, why) in [
        (None, Ended::TooLarge),
        (Some(Fault::refusal(409, "conflict", None)), Ended::Conflict),
        (Some(Fault::refusal(400, "bad_request", None)), Ended::BadRequest),
    ] {
        let mut b = Bridge::new().await;
        b.door.set_limits(door::Limits { bytes: 1024, ..Default::default() });
        b.say(ANNA, 1, &long);
        b.say(ANNA, 2, "short");
        fault.into_iter().for_each(|f| b.door.fault(Route::Submit, f));
        let events = b.run(|e| taken(e) == 1).await;
        assert_eq!(ended(&events), [why]);
        assert_eq!(b.taken(), ["short"]);
        let sent = b.door.submits();
        assert_eq!(sent.len(), 2);
        assert!(String::from_utf8_lossy(&sent[0]).contains(&long), "never shortened");
        let m = &b.inbox()[0];
        assert_eq!((m.state, m.ended, m.text.is_none(), m.body.is_none()), (InboxState::Closed, Some(why), true, true));
    }
}

#[tokio::test]
async fn a_discarded_request_is_seen_and_closed() {
    let mut b = Bridge::new().await;
    for id in 1..=3 {
        b.say(ANNA, id, &format!("m{id}"));
    }
    b.run(|e| taken(e) == 2).await;
    let first = b.door.requests()[0].id.clone();
    b.door.discard(&first);
    let events = b.run(|e| taken(e) == 1).await;
    assert_eq!(ended(&events), [Ended::Discarded]);
    assert_eq!(b.taken(), ["m1", "m2", "m3"]);
    let m = &b.inbox()[0];
    assert_eq!((m.state, m.ended, m.text.is_none()), (InboxState::Closed, Some(Ended::Discarded), true));
}

#[tokio::test]
async fn a_repeat_that_finds_the_request_discarded_closes_it() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.cut(Route::Submit, Point::After).await;
    b.door.requests().iter().for_each(|r| b.door.discard(&r.id));
    let events = b.run(|e| !ended(e).is_empty()).await;
    assert_eq!((taken(&events), ended(&events)), (1, vec![Ended::Discarded]));
    assert_eq!((b.states(), b.inbox()[0].ended), (vec![InboxState::Closed], Some(Ended::Discarded)));
}

#[tokio::test]
async fn an_answer_is_left_to_the_queue_until_it_is_gone() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    b.door.answer(&b.door.requests()[0].id);
    let id = b.inbox()[0].key.clone();
    let events = b.run(|e| !e.is_empty() && b.statuses() >= 3).await;
    assert_eq!(events, [Event::Answered { key: id }]);
    assert_eq!(b.states(), [InboxState::Open]);
    b.door.advance(3 * DAY);
    let events = b.run(|e| !ended(e).is_empty()).await;
    assert_eq!(ended(&events), [Ended::Expired]);
}

#[tokio::test]
async fn a_request_the_door_forgot_is_sent_once_more() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    let id = b.door.requests()[0].id.clone();
    b.door.forget(&id);
    let events = b.run(|e| taken(e) == 1).await;
    assert_eq!(events[0], Event::Missing { key: b.inbox()[0].key.clone() });
    assert_eq!(b.door.requests()[0].id, id);
    let sent = b.door.submits();
    assert_eq!((sent.len(), &sent[0]), (2, &sent[1]));
}

#[tokio::test]
async fn a_request_lost_twice_ends_whenever_the_bridge_restarts() {
    let no = || Fault::refusal(404, "not_found", None);
    for restarts in [[false; 3], [true, false, false], [false, true, false], [false, false, true], [true; 3]] {
        let mut b = Bridge::new().await;
        b.say(ANNA, 1, TEXT);
        b.run(|e| taken(e) == 1).await;
        b.door.fault(Route::Status, no());
        // the 404 is stored, its repeat not sent
        assert_eq!(b.cut(Route::Submit, Point::Before).await.len(), 1);
        assert_eq!(b.door.submits().len(), 2);
        if restarts[0] {
            b.restart();
        }
        assert!(b.inbox()[0].missing);
        // the repeat has arrived, its reply not
        b.cut(Route::Submit, Point::After).await;
        if restarts[1] {
            b.restart();
        }
        // taken again, not looked at yet
        assert_eq!(taken(&b.cut(Route::Status, Point::Before).await), 1);
        if restarts[2] {
            b.restart();
        }
        assert_eq!((b.states(), b.door.submits().len()), (vec![InboxState::Open], 4));
        b.door.fault(Route::Status, no());
        let events = b.run(|e| !e.is_empty()).await;
        assert_eq!(ended(&events), [Ended::Lost], "{restarts:?}");
        assert_eq!(b.door.submits().len(), 4, "{restarts:?}");
    }
}

#[tokio::test]
async fn a_request_found_again_may_get_lost_another_time() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.run(|e| taken(e) == 1).await;
    for _ in 0..2 {
        b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
        let running = b.start();
        running.until(|e| taken(e) == 1 && !b.inbox()[0].missing).await;
        assert_eq!(ended(&running.stop().await), []);
    }
}

/// Each refusal lets the next message go, without using up any limit.
#[tokio::test]
async fn a_run_of_refused_messages_does_not_hide_a_discarded_request() {
    let mut b = Bridge::new().await;
    b.say(BEN, 1, "short");
    b.run(|e| taken(e) == 1).await;
    b.door.discard(&b.door.requests()[0].id);
    b.door.set_limits(door::Limits { bytes: 10, per_minute: 1000, ..Default::default() });
    for id in 2..=40 {
        b.say(ANNA, id, "much too long");
    }
    let events = b.run(|e| ended(e).len() == 40).await;
    let at = ended(&events).iter().position(|e| *e == Ended::Discarded).expect("discarded");
    assert!(at <= 2, "seen after {at} others");
}

// --- restarts and races ---

#[tokio::test]
async fn a_restart_after_every_commit_gives_one_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.restart();
    assert_eq!(b.states(), [InboxState::New]);
    let at = |b: &Bridge| (b.states()[0], b.door.submits().len(), b.door.requests().len());
    // body stored, on its way
    b.cut(Route::Submit, Point::Before).await;
    b.restart();
    assert_eq!(at(&b), (InboxState::Submitting, 1, 0));
    // taken, reply lost
    b.cut(Route::Submit, Point::After).await;
    b.restart();
    assert_eq!(at(&b), (InboxState::Submitting, 2, 1));
    // id stored
    let events = b.run(|e| taken(e) == 1).await;
    assert!(matches!(events[..], [Event::Taken { created: false, .. }]), "{events:?}");
    b.restart();
    assert_eq!(at(&b), (InboxState::Open, 3, 1));
    // reopened, not sent again yet
    b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
    b.cut(Route::Submit, Point::Before).await;
    b.restart();
    assert_eq!(at(&b), (InboxState::Submitting, 4, 1));
    b.cut(Route::Status, Point::Before).await;
    b.restart();
    assert_eq!(at(&b), (InboxState::Open, 5, 1));
    // closed
    b.door.discard(&b.door.requests()[0].id);
    b.run(|e| !ended(e).is_empty()).await;
    b.restart();
    let calls = b.door.calls().len();
    b.settle().await;
    assert_eq!((b.door.calls().len(), at(&b)), (calls, (InboxState::Closed, 5, 1)));
    let sent = b.door.submits();
    assert!(sent.iter().all(|s| *s == sent[0]));
}

#[tokio::test]
async fn a_call_cut_off_by_stop_is_repeated() {
    for (point, there) in [(Point::Before, 0), (Point::After, 1)] {
        let mut b = Bridge::new().await;
        b.say(ANNA, 1, TEXT);
        assert_eq!(b.cut(Route::Submit, point).await, []);
        assert_eq!((b.states(), b.door.submits().len()), (vec![InboxState::Submitting], 1));
        assert_eq!(b.door.requests().len(), there);
        b.restart();
        b.run(|e| taken(e) == 1).await;
        assert_eq!((b.door.submits().len(), b.door.requests().len()), (2, 1));
    }
}

#[tokio::test]
async fn a_message_closed_during_the_call_keeps_its_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    let mut held = b.door.barrier(Route::Submit, Point::After);
    let running = b.start();
    held.reached().await;
    let key = b.inbox()[0].key.clone();
    assert!(!b.s().close_request(&key, Ended::Withdrawn).expect("close"));
    held.open();
    running.until(|e| !ended(e).is_empty()).await;
    let events = running.stop().await;
    let id = b.door.requests()[0].id.clone();
    let taken = Event::Taken { key: key.clone(), request_id: id.clone(), created: true };
    assert_eq!(events, [taken, Event::Ended { key: key.clone(), why: Ended::Withdrawn }]);
    assert_eq!(b.states(), [InboxState::Closed]);
    assert_eq!(b.s().request(&id).expect("read").expect("mapped").key, key);
}

#[tokio::test]
async fn a_message_closed_during_the_call_is_not_sent_again_once_refused() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.door.set_mode(Mode::Paused);
    let mut held = b.door.barrier(Route::Submit, Point::After);
    let running = b.start();
    held.reached().await;
    b.s().close_request(&b.inbox()[0].key, Ended::Withdrawn).expect("close");
    held.open();
    running.until(|e| !ended(e).is_empty()).await;
    running.stop().await;
    assert_eq!((b.states(), b.door.submits().len()), (vec![InboxState::Closed], 1));
}

#[tokio::test]
async fn an_answer_during_the_repeat_keeps_the_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.run(|e| taken(e) == 1).await;
    let id = b.door.requests()[0].id.clone();
    b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
    let mut held = b.door.barrier(Route::Submit, Point::After);
    let running = b.start();
    held.reached().await;
    let parts = vec![Private::new("five")];
    let answer = NewAnswer { id: "a1".into(), request_id: id.clone(), closes_request: true, parts };
    b.s().store_answer(&answer).expect("answer");
    held.open();
    b.message(NewMessage { edit_date: Some(1_790_000_050), ..text_of(ANNA, 1, "one, corrected") });
    running.until(|e| taken(e) == 1).await;
    running.stop().await;
    let edit = b.door.requests().into_iter().find(|r| r.id != id).expect("taken");
    assert_eq!(edit.json.expect("json")["edits"], id);
}

#[tokio::test]
async fn an_id_of_another_message_is_not_believed() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.run(|e| taken(e) == 1).await;
    let id = b.door.requests()[0].id.clone();
    b.say(BEN, 2, "two");
    let body = json!({"id": id, "status": "open"}).to_string();
    b.door.fault(Route::Submit, Fault::Before(Break::Reply { status: 201, retry_after: None, body }));
    let events = b.run(|e| taken(e) == 1).await;
    assert_eq!(failed(&events), 1);
    assert_eq!(b.taken(), ["one", "two"]);
}

#[tokio::test]
async fn a_request_known_once_gets_no_other_id() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.run(|e| taken(e) == 1).await;
    let id = b.door.requests()[0].id.clone();
    b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
    let body = json!({"id": "c".repeat(64), "status": "open"}).to_string();
    b.door.fault(Route::Submit, Fault::Before(Break::Reply { status: 201, retry_after: None, body }));
    let events = b.run(|e| taken(e) == 1).await;
    assert_eq!(failed(&events), 1);
    assert_eq!(b.inbox()[0].request_id.as_deref(), Some(id.as_str()));
}

// --- what is shown ---

#[tokio::test]
async fn no_event_shows_the_key_the_text_or_the_customer() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    let echo = json!({"error": format!("{TEXT} {}", key(0)), "message": TEXT, "id": TEXT}).to_string();
    for status in [200, 400, 401, 500] {
        b.door.fault(Route::Submit, Fault::Before(Break::Reply { status, retry_after: None, body: echo.clone() }));
    }
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    let mut seen = b.run(|e| taken(e) == 1).await;
    b.door.fault(Route::Status, Fault::Before(Break::Reply { status: 400, retry_after: None, body: echo }));
    seen.extend(b.run(|e| failed(e) == 1).await);
    b.door.renew(&key(1), Duration::ZERO);
    seen.extend(b.run(|e| e.iter().any(|e| matches!(e, Event::KeyRefused { .. }))).await);
    b.s().add_door_key(&Private::new(key(1))).expect("renew");
    b.door.discard(&b.door.requests()[0].id);
    seen.extend(b.run(|e| !ended(e).is_empty()).await);
    let mut shown = format!("{seen:?} {:?}", b.gate);
    for e in &seen {
        if let Event::Failed { error, .. } = e {
            shown += &error.to_string();
            assert!(!matches!(error, Error::InvalidKey));
        }
    }
    assert!(seen.len() >= 9, "{seen:?}");
    for secret in ["parcel", "Aurelia", "Quillfeather", "aurelia_q", "7314159265", &key(0)[21..30], &key(1)[21..30]] {
        assert!(!shown.contains(secret), "{secret}: {shown}");
    }
}
