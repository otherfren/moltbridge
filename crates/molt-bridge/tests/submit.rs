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
use molt_bridge::testing::door::{self, key, Break, FakeDoor, Fault, Mode, Route};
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
            assert!(start.elapsed() < Duration::from_secs(3) && !self.task.is_finished(), "never done: {}", so_far());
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

    /// Runs until nothing has happened for a while.
    async fn settle(&self) -> Vec<Event> {
        let running = self.start();
        let count = || (self.door.calls().len(), running.events.lock().expect("events").len());
        let (start, mut last) = (Instant::now(), (usize::MAX, 0));
        while last != count() {
            last = count();
            assert!(start.elapsed() < Duration::from_secs(5), "never quiet");
            tokio::time::sleep(Duration::from_millis(150)).await;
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
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    // what is known by now would give another body
    b.s().update_profile(TelegramId(ANNA), &profile("Renamed")).expect("profile");
    b.run(|e| taken(e) == 1).await;
    let sent = b.door.submits();
    assert!(sent.len() >= 2 && sent.iter().all(|s| *s == sent[0]));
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
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.renew(1);
    b.say(BEN, 2, "new");
    b.run(|e| taken(e) == 2).await;
    assert_eq!(b.door.requests().len(), 2);
    let calls = b.door.calls();
    let keys: Vec<_> = calls.iter().filter(|c| c.path == "/v1/requests").map(|c| c.key.clone()).collect();
    let old = keys.iter().take(keys.len() - 1).all(|k| *k == key(0));
    assert!(old && keys.last() == Some(&key(1)), "{keys:?}");
}

#[tokio::test]
async fn a_key_renewed_twice_still_gives_one_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.renew(1);
    b.renew(2);
    let events = b.run(|e| taken(e) == 1).await;
    let id = b.inbox()[0].key.clone();
    assert_eq!(events[0], Event::Rekeyed { key: id, generation: 3 });
    assert!(matches!(events[1], Event::Taken { created: false, .. }));
    assert_eq!(b.door.requests().len(), 1);
    let sent = b.door.submits();
    assert_eq!(sent.first(), sent.last());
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
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.door.requests().iter().for_each(|r| b.door.discard(&r.id));
    b.run(|e| taken(e) == 1).await;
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
    for _ in 0..2 {
        b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
    }
    let events = b.run(|e| !ended(e).is_empty()).await;
    assert_eq!((ended(&events), b.door.submits().len()), (vec![Ended::Lost], 3));
}

// --- restarts and races ---

#[tokio::test]
async fn a_restart_after_every_commit_gives_one_request() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.restart();
    assert_eq!(b.states(), [InboxState::New]);
    // body stored, not sent
    b.door.fault(Route::Submit, Fault::Before(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    assert_eq!(b.states(), [InboxState::Submitting]);
    // taken, reply lost
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    // another key stored for the body, its reply lost as well
    b.renew(1);
    b.renew(2);
    b.door.fault(Route::Submit, Fault::refusal(401, "invalid_key", None));
    b.door.fault(Route::Submit, Fault::After(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    assert_eq!(b.inbox()[0].body.as_ref().expect("body").key_generation, 3);
    b.run(|e| taken(e) == 1).await;
    // id stored
    b.restart();
    let sent = b.door.submits().len();
    b.settle().await;
    assert_eq!(b.door.submits().len(), sent, "an open request is only asked for");
    assert!(b.statuses() > 0);
    // reopened, not sent again yet
    b.door.fault(Route::Status, Fault::refusal(404, "not_found", None));
    b.door.fault(Route::Submit, Fault::Before(Break::Cut));
    b.run(|e| failed(e) == 1).await;
    b.restart();
    assert_eq!(b.states(), [InboxState::Submitting]);
    b.run(|e| taken(e) == 1).await;
    // closed
    assert_eq!(b.door.requests().len(), 1);
    b.door.discard(&b.door.requests()[0].id);
    b.run(|e| !ended(e).is_empty()).await;
    b.restart();
    let calls = b.door.calls().len();
    b.settle().await;
    assert_eq!((b.door.calls().len(), b.states()), (calls, vec![InboxState::Closed]));
    let sent = b.door.submits();
    assert!(sent.iter().all(|s| *s == sent[0]));
}

#[tokio::test]
async fn a_call_cut_off_by_stop_is_repeated() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, TEXT);
    b.door.set_slow(Duration::from_secs(30));
    let running = b.start();
    running.until(|_| b.states() == [InboxState::Submitting]).await;
    running.stop().await;
    b.door.set_slow(Duration::ZERO);
    b.restart();
    b.run(|e| taken(e) == 1).await;
    assert_eq!(b.door.requests().len(), 1);
}

#[tokio::test]
async fn a_message_closed_during_the_call_stays_closed() {
    let mut b = Bridge::new().await;
    b.say(ANNA, 1, "one");
    b.door.set_slow(Duration::from_millis(100));
    let running = b.start();
    running.until(|_| b.states() == [InboxState::Submitting]).await;
    b.s().close_request(&b.inbox()[0].key, Ended::Withdrawn).expect("close");
    b.say(BEN, 2, "two");
    running.until(|e| taken(e) == 1).await;
    running.stop().await;
    assert_eq!(b.states(), [InboxState::Closed, InboxState::Open]);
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
