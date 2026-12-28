//! Telegram and intake against the fake Bot API.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use molt_bridge::flow::intake::{decide, WAITING_CAP};
use molt_bridge::net::{Client, Dialer, Kind};
use molt_bridge::store::{
    create_key_file, Bot, Cursor, Customer, CustomerState, Dropped, InboxRecord, IntakeResult, OutboxRecord, Private,
    Store, TelegramId, WaitingCap,
};
use molt_bridge::bridge::Carried;
use molt_bridge::telegram::{Api, Batch, Content, Doubt, Download, Error, Event, Pace, Poller};
use molt_bridge::testing::telegram::{Break, FakeTelegram, Fault, Person, BOT_ID, TOKEN};
use serde_json::{json, Value};
use tokio::sync::watch;

const SECOND: Duration = Duration::from_secs(1);
const DAY: Duration = Duration::from_secs(86_400);
const SECRET: &str = "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
const PACE: Pace = Pace {
    poll: SECOND, first: Duration::from_millis(10), longest: Duration::from_millis(40),
    storage: Duration::from_millis(10),
};

struct Place {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    key: PathBuf,
}

impl Place {
    fn new() -> Place {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        Place { _tmp: tmp, data, key }
    }
    fn create(&self) -> Store {
        let s = Store::create(&self.data, &self.key).expect("create");
        s.set_bot(&Bot { id: BOT_ID, token: Private::new(TOKEN) }).expect("bot");
        s
    }
    fn open(&self) -> Store {
        Store::open(&self.data, &self.key).expect("open")
    }
}

fn api_at(origin: &str) -> Api {
    Api::new(Client::new(origin, Dialer::loopback()).expect("client"), Private::new(TOKEN)).expect("api")
}

fn api(t: &FakeTelegram) -> Api {
    api_at(&t.origin())
}

fn aurelia() -> Person {
    Person {
        last_name: Some("Quillfeather".into()),
        username: Some("aurelia_q".into()),
        ..Person::new(7_314_159_265, "Aurelia")
    }
}

/// A person the bot may write to.
fn met(t: &FakeTelegram) -> TelegramId {
    t.message(&Person::new(5, "Eve"), "/start");
    TelegramId(5)
}

/// Sends the person's `/start` link; the poll that follows admits them.
fn invite(t: &FakeTelegram, s: &Store, who: &Person) {
    let (code, _) = s.create_invite(t.now(), t.now() + 3600).expect("invite");
    t.message(who, &format!("/start {}", code.expose()));
}

/// One poll and one commit, as the loop does it.
async fn step(t: &FakeTelegram, s: &Store) -> IntakeResult {
    let batch = api(t).get_updates(s.offset().expect("offset"), 100, Duration::ZERO).await.expect("poll");
    commit(t, s, batch)
}

fn commit(t: &FakeTelegram, s: &Store, batch: Batch) -> IntakeResult {
    let cursor = Cursor { offset: batch.next_offset.expect("an update"), received_at: t.now() };
    s.commit_intake(cursor, &decide(batch.updates), WAITING_CAP).expect("commit")
}

fn state(s: &Store, who: &Person) -> Option<CustomerState> {
    s.customer(TelegramId(who.id)).expect("read").map(|c| c.state)
}

/// Text, omitted kind and reply target of every stored message.
fn inbox(s: &Store) -> Vec<(Option<String>, Option<String>, Option<i64>)> {
    let text = |t: Option<Private>| t.map(|t| t.expose().to_owned());
    s.inbox().expect("inbox").into_iter().map(|m| (text(m.text), m.omitted, m.reply_to)).collect()
}

fn texts(s: &Store) -> Vec<String> {
    inbox(s).into_iter().map(|m| m.0.unwrap_or_default()).collect()
}

/// Runs the poller until `done`, then stops it. Returns what it reported.
async fn run(t: &FakeTelegram, s: &Arc<Store>, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
    let poller = Poller::new(Arc::new(api(t)), s.clone(), PACE).with_clock(t.clock());
    let (stop, stopped) = watch::channel(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let task = tokio::spawn(async move { poller.run(stopped, || true, move |e| sink.lock().expect("events").push(e)).await });
    let start = Instant::now();
    while !done(&events.lock().expect("events")) {
        let so_far = || format!("{:?}", events.lock().expect("events"));
        assert!(start.elapsed() < Duration::from_secs(10), "never done: {}", so_far());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.send(true).expect("running");
    let ended = tokio::time::timeout(Duration::from_millis(500), task).await.expect("did not stop").expect("task");
    ended.expect("store");
    let events = events.lock().expect("events").clone();
    events
}

// --- methods ---

#[tokio::test]
async fn get_me_names_the_bot() {
    let t = FakeTelegram::start().await;
    let me = api(&t).get_me().await.expect("getMe");
    assert_eq!((me.id, me.is_bot), (TelegramId(BOT_ID), true));
    assert_eq!(me.username, Some(Private::new("bridge_bot")));
}

#[tokio::test]
async fn a_message_goes_out_plain_and_without_a_preview() {
    let t = FakeTelegram::start().await;
    let eve = met(&t);
    let text = "<b>1 * 2</b> _https://example.org_ \u{1f4e6}";
    let id = api(&t).send_message(eve, text).await.expect("send");
    let sent = t.sent();
    assert_eq!((sent.len(), sent[0].message_id, sent[0].text.as_str()), (1, id, text));
    let want = json!({"chat_id": 5, "text": text, "link_preview_options": {"is_disabled": true}});
    assert_eq!(sent[0].params, want);
}

#[tokio::test]
async fn a_document_goes_out_with_its_bytes_its_name_and_its_type() {
    let t = FakeTelegram::start().await;
    let eve = met(&t);
    let bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).chain(*b"\r\n--").collect();
    let id = api(&t).send_document(eve, "Bericht \u{e4}\"\r\n.pdf", "application/pdf", bytes.clone(), Some(7)).await.expect("send");
    let sent = t.sent();
    assert_eq!((sent.len(), sent[0].message_id), (1, id));
    let (name, mime, got) = sent[0].file.clone().expect("file");
    assert_eq!((name.as_str(), mime.as_str()), ("Bericht \u{e4}.pdf", "application/pdf"));
    assert!(got == bytes);
    let want = json!({"chat_id": 5, "reply_parameters": {"message_id": 7, "allow_sending_without_reply": true}});
    assert_eq!(sent[0].params, want);
    api(&t).send_document(eve, "", "no type", vec![1], None).await.expect("send");
    let sent = t.sent();
    assert_eq!(sent[1].params, json!({"chat_id": 5}));
    assert_eq!(sent[1].file, Some(("file".into(), "application/octet-stream".into(), vec![1])));
}

#[tokio::test]
async fn a_document_is_refused_or_in_doubt_as_a_message_is() {
    let cases = [
        (Fault::retry_after(7), Some(Error::RetryAfter(Duration::from_secs(7))), false),
        (Fault::blocked(), Some(Error::Blocked), false),
        (Fault::error(400, "Bad Request: chat not found"), Some(Error::Rejected { status: 400, description: "chat not found" }), false),
        (Fault::Before(Break::Cut), None, false),
        (Fault::After(Break::Cut), None, true),
    ];
    for (fault, want, taken) in cases {
        let t = FakeTelegram::start().await;
        let eve = met(&t);
        t.fault("sendDocument", fault);
        let e = api(&t).send_document(eve, "a.txt", "text/plain", b"one".to_vec(), None).await.expect_err("fault");
        match want {
            Some(want) => assert_eq!(e, want),
            None => assert!(matches!(e, Error::MaybeSent(Doubt::Net(_))), "{e:?}"),
        }
        assert_eq!(t.sent().len() == 1, taken);
    }
}

#[tokio::test]
async fn a_poll_asks_for_three_kinds_and_stays_below_fifty_seconds() {
    let t = FakeTelegram::start().await;
    t.message(&aurelia(), "hi");
    api(&t).get_updates(None, 100, Duration::from_secs(3600)).await.expect("poll");
    let polls = t.polls();
    assert_eq!((polls[0].offset, polls[0].timeout), (None, 49));
    assert_eq!(polls[0].allowed_updates, ["message", "edited_message", "my_chat_member"]);
}

#[tokio::test]
async fn a_token_that_does_not_fit_a_path_is_refused() {
    for bad in ["", "123", "123:", ":abc", "12a:abc", "123:a/b", "123:a?b", "123:a#b", "123:a b", "123:a\n", "123:a%2f"] {
        let http = Client::new("http://127.0.0.1:9", Dialer::loopback()).expect("client");
        assert_eq!(Api::new(http, Private::new(bad)).err(), Some(Error::BadToken), "{bad:?}");
    }
}

// --- error classes ---

fn after(status: u16, body: &str) -> Fault {
    Fault::After(Break::Reply { status, body: body.into() })
}

/// The error of one `sendMessage`, and whether the fake took the message.
async fn send_with(fault: Fault) -> (Error, bool) {
    let t = FakeTelegram::start().await;
    let eve = met(&t);
    t.fault("sendMessage", fault);
    let e = api(&t).send_message(eve, "hello").await.expect_err("fault");
    (e, t.sent().len() == 1)
}

#[tokio::test]
async fn certain_refusals_of_a_message() {
    let cases = [
        (Fault::retry_after(7), Error::RetryAfter(Duration::from_secs(7))),
        (Fault::error(429, "Too Many Requests"), Error::RetryAfter(Duration::from_secs(5))),
        (Fault::blocked(), Error::Blocked),
        (Fault::error(403, "Forbidden: user is deactivated"), Error::Blocked),
        (Fault::conflict(), Error::Conflict),
        (Fault::bad_token(), Error::BadToken),
        (Fault::error(404, "Not Found"), Error::BadToken),
        (
            Fault::error(400, "Bad Request: chat not found"),
            Error::Rejected { status: 400, description: "chat not found" },
        ),
    ];
    for (fault, want) in cases {
        assert_eq!(send_with(fault).await, (want, false));
    }
}

#[tokio::test]
async fn a_message_that_may_have_been_sent() {
    let error_500 = r#"{"ok":false,"error_code":500,"description":"Internal Server Error"}"#;
    let error_200 = r#"{"ok":false,"error_code":400,"description":"Bad Request"}"#;
    let cases = [
        (Fault::error(500, "Internal Server Error"), Doubt::Server(500), false),
        (after(502, "<html>Bad Gateway</html>"), Doubt::Server(502), true),
        (after(500, error_500), Doubt::Server(500), true),
        (after(500, r#"{"ok":true,"result":{"message_id":1}}"#), Doubt::Server(500), true),
        (after(200, ""), Doubt::Unreadable(200), true),
        (after(200, "{\"ok\":true"), Doubt::Unreadable(200), true),
        (after(200, "{\"ok\":true}"), Doubt::Unreadable(200), true),
        (after(200, "{\"ok\":true,\"result\":true}"), Doubt::Unreadable(200), true),
        (after(200, error_200), Doubt::Unreadable(200), true),
        (after(400, "<html>"), Doubt::Unreadable(400), true),
        (after(403, "<html>"), Doubt::Unreadable(403), true),
        (after(429, "slow down"), Doubt::Unreadable(429), true),
        (after(400, r#"{"ok":true,"result":{"message_id":1}}"#), Doubt::Unreadable(400), true),
        (after(302, error_200), Doubt::Unreadable(302), true),
        // a refusal counts only when it is whole and agrees with the status
        (after(429, error_500), Doubt::Unreadable(429), true),
        (after(429, r#"{"ok":false,"parameters":{"retry_after":1}}"#), Doubt::Unreadable(429), true),
        (after(403, r#"{"ok":false}"#), Doubt::Unreadable(403), true),
        (after(400, r#"{"ok":false,"error_code":"400"}"#), Doubt::Unreadable(400), true),
        (after(400, r#"{"ok":false,"error_code":400.0}"#), Doubt::Unreadable(400), true),
        (after(404, r#"{"ok":false,"error_code":null}"#), Doubt::Unreadable(404), true),
        (after(400, r#"{"error_code":400}"#), Doubt::Unreadable(400), true),
        (after(400, "[false,null,400,null,null]"), Doubt::Unreadable(400), true),
        (after(200, r#"{"ok":true,"result":[7]}"#), Doubt::Unreadable(200), true),
        // refused and done at once
        (after(429, r#"{"ok":false,"error_code":429,"result":{"message_id":1}}"#), Doubt::Unreadable(429), true),
        (after(403, r#"{"ok":false,"error_code":403,"result":true}"#), Doubt::Unreadable(403), true),
    ];
    for (fault, doubt, taken) in cases {
        let what = format!("{fault:?}");
        assert_eq!(send_with(fault).await, (Error::MaybeSent(doubt), taken), "{what}");
    }
    for (fault, taken) in [(Fault::Before(Break::Cut), false), (Fault::After(Break::Cut), true)] {
        let (e, sent) = send_with(fault).await;
        assert!(matches!(&e, Error::MaybeSent(Doubt::Net(n)) if n.kind == Kind::Lost), "{e:?}");
        assert_eq!(sent, taken);
    }
}

#[tokio::test]
async fn nobody_is_written_to_who_never_wrote() {
    let t = FakeTelegram::start().await;
    let e = api(&t).send_message(TelegramId(6), "hello").await.expect_err("unknown chat");
    assert_eq!(e, Error::Rejected { status: 400, description: "chat not found" });
    assert_eq!(t.sent(), []);
}

#[tokio::test]
async fn a_failed_dial_is_not_sent() {
    let gone = FakeTelegram::start().await.origin();
    // the fake's port is closed once its task is gone
    tokio::time::sleep(Duration::from_millis(50)).await;
    let e = api_at(&gone).send_message(TelegramId(5), "hello").await.expect_err("closed");
    assert!(matches!(&e, Error::NotSent(n) if n.kind == Kind::Connect), "{e:?}");
}

#[tokio::test]
async fn blocked_is_said_of_messages_only() {
    let t = FakeTelegram::start().await;
    t.fault("getUpdates", Fault::error(403, "Forbidden: x"));
    let e = api(&t).get_updates(None, 100, Duration::ZERO).await.expect_err("fault");
    assert_eq!(e, Error::Rejected { status: 403, description: "other reason" });
}

#[tokio::test]
async fn an_error_shows_none_of_telegrams_words() {
    let t = FakeTelegram::start().await;
    let eve = met(&t);
    for words in ["parcel", "Bad Request: parcel", "Bad Request: chat not found parcel"] {
        t.fault("sendMessage", Fault::error(400, words));
        let e = api(&t).send_message(eve, "parcel").await.expect_err("fault");
        assert!(!format!("{e} {e:?}").contains("parcel"), "{e:?}");
    }
    api(&t).send_message(eve, "parcel").await.expect("sent");
    let anna = Person { last_name: Some("parcel".into()), ..Person::new(7, "parcel") };
    assert!(!format!("{:?} {anna:?}", t.sent()).contains("parcel"));
}

#[tokio::test]
async fn no_error_shows_the_token() {
    let t = FakeTelegram::start().await;
    let long = format!("{TOKEN}\n{SECRET} {}", "x".repeat(1000));
    let faults = || {
        [
            Fault::error(400, &long),
            Fault::error(400, &format!("{}{SECRET}", "y".repeat(190))),
            Fault::error(500, &long),
            after(200, &long),
            after(400, &long),
            Fault::retry_after(1),
            Fault::blocked(),
            Fault::conflict(),
            Fault::bad_token(),
            Fault::Before(Break::Cut),
        ]
    };
    let (api, eve) = (api(&t), met(&t));
    let mut seen = format!("{api:?}");
    for f in faults() {
        t.fault("sendMessage", f);
        let e = api.send_message(eve, "hello").await.expect_err("fault");
        seen += &format!("{e} {e:?}");
    }
    let p = Place::new();
    let s = Arc::new(p.create());
    faults().into_iter().for_each(|f| t.fault("getUpdates", f));
    let events = run(&t, &s, |e| e.len() >= 10).await;
    seen += &format!("{events:?}");
    for part in [SECRET, &SECRET[..10], &SECRET[20..]] {
        assert!(!seen.contains(part), "{seen}");
    }
}

// --- crash points ---

#[tokio::test]
async fn a_batch_lost_before_its_commit_comes_again() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = p.create();
    invite(&t, &s, &aurelia());
    t.message(&aurelia(), "Where is my parcel?");
    let batch = api(&t).get_updates(s.offset().expect("offset"), 100, Duration::ZERO).await.expect("poll");
    assert_eq!(batch.updates.len(), 2);
    drop((batch, s));
    let s = p.open();
    assert_eq!((s.offset().expect("offset"), t.pending().len()), (None, 2));
    assert_eq!(step(&t, &s).await.added, 1);
    assert_eq!(texts(&s), ["Where is my parcel?"]);
}

#[tokio::test]
async fn a_batch_committed_but_not_confirmed_adds_nothing_twice() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = p.create();
    invite(&t, &s, &aurelia());
    t.message(&aurelia(), "Where is my parcel?");
    step(&t, &s).await;
    drop(s);
    let s = p.open();
    assert_eq!(t.pending().len(), 2, "Telegram does not know yet");
    // even if Telegram ignored the offset and sent it all again
    let again = api(&t).get_updates(None, 100, Duration::ZERO).await.expect("poll");
    assert_eq!(commit(&t, &s, again).added, 0);
    t.message(&aurelia(), "And now?");
    assert_eq!(step(&t, &s).await.added, 1);
    assert_eq!(texts(&s), ["Where is my parcel?", "And now?"]);
    assert_eq!(t.pending().len(), 1);
}

#[tokio::test]
async fn a_replay_does_not_take_what_came_before_the_admission() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = p.create();
    let id = t.message(&aurelia(), "early");
    t.edit(&aurelia(), id, json!({"text": "early edit"}));
    invite(&t, &s, &aurelia());
    t.message(&aurelia(), "hello");
    let r = step(&t, &s).await;
    assert_eq!((r.added, r.refused), (1, 2));
    let before = holdings(&s);
    let again = api(&t).get_updates(None, 100, Duration::ZERO).await.expect("poll");
    assert_eq!(again.updates.len(), 4);
    assert_eq!(commit(&t, &s, again), IntakeResult::default());
    assert_eq!(holdings(&s), before);
}

#[tokio::test]
async fn a_reply_lost_after_telegram_confirmed_loses_nothing() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    step(&t, &s).await;
    t.message(&aurelia(), "one");
    t.fault("getUpdates", Fault::After(Break::Cut));
    t.fault("getUpdates", after(200, "{\"ok\":true,\"result\":[{\"update"));
    run(&t, &s, |_| !s.inbox().expect("inbox").is_empty()).await;
    assert_eq!(texts(&s), ["one"]);
}

// --- updates ---

#[tokio::test]
async fn ids_that_start_again_lower_are_taken() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    run(&t, &s, |_| state(&s, &aurelia()).is_some()).await;
    let high = s.offset().expect("offset").expect("set");
    t.quiet_week(1000);
    t.message(&aurelia(), "back from holiday");
    t.message(&aurelia(), "still there?");
    run(&t, &s, |_| texts(&s).len() == 2 && t.pending().is_empty()).await;
    assert_eq!(s.offset().expect("offset"), Some(1002));
    assert!(high > 1002);
}

/// Telegram takes an offset near its queue at its word and forgets what lies below.
#[tokio::test]
async fn ids_that_start_again_close_to_the_old_offset_are_taken() {
    // first new id against the old offset, number of messages
    for (from, count) in [(-1, 1), (-3, 3), (-2, 5), (-20, 15), (-1, 0), (0, 2), (7, 1)] {
        let (t, p) = (FakeTelegram::start().await, Place::new());
        let s = Arc::new(p.create());
        invite(&t, &s, &aurelia());
        run(&t, &s, |_| state(&s, &aurelia()).is_some() && t.pending().is_empty()).await;
        let old = s.offset().expect("offset").expect("set");
        t.quiet_week(old + from);
        let want: Vec<String> = (0..count).map(|i| format!("m{i}")).collect();
        for m in &want {
            t.message(&aurelia(), m);
        }
        let polls = t.polls().len();
        run(&t, &s, |_| t.polls().len() > polls && t.pending().is_empty()).await;
        assert_eq!(texts(&s), want, "restart at {from}");
        if count > 0 {
            assert_eq!(s.offset().expect("offset"), Some(old + from + count));
        }
    }
}

/// Updates count from when they happened, up to a day before they arrive, and Telegram
/// applies the offset again when a waiting poll ends.
#[tokio::test]
async fn a_poll_never_carries_the_offset_across_the_quiet_week() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    // the last update of all, fetched almost a day late
    t.advance(DAY - 2 * SECOND);
    run(&t, &s, |_| state(&s, &aurelia()).is_some() && t.pending().is_empty()).await;
    let old = s.offset().expect("offset").expect("set");
    t.advance(6 * DAY - 20 * SECOND);
    let waiting = Arc::new(tokio::sync::Notify::new());
    let seen = waiting.clone();
    t.on_poll(move |_| seen.notify_one());
    let polls = Pace { poll: 45 * SECOND, ..PACE };
    let poller = Poller::new(Arc::new(api(&t)), s.clone(), polls).with_clock(t.clock());
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(async move { poller.run(stopped, || true, |_| {}).await });
    waiting.notified().await;
    // the week ends during the poll, and the ids start again just below the offset
    t.advance(30 * SECOND);
    t.restart_ids(old - 1);
    t.message(&aurelia(), "hello");
    let start = Instant::now();
    while texts(&s).is_empty() && start.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.send(true).expect("running");
    task.await.expect("task").expect("store");
    assert_eq!(texts(&s), ["hello"]);
}

#[tokio::test]
async fn the_offset_rests_before_the_sixth_quiet_day_ends() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    let last = async || {
        let polls = t.polls().len();
        run(&t, &s, |_| t.polls().len() > polls && t.pending().is_empty()).await;
        t.polls().last().expect("poll").offset
    };
    last().await;
    let offset = s.offset().expect("offset");
    t.advance(6 * DAY - 3600 * SECOND);
    assert_eq!(last().await, offset, "an hour less than six days");
    t.advance(SECOND);
    assert_eq!(last().await, None, "longer");
    t.message(&aurelia(), "hello");
    assert_eq!(last().await, s.offset().expect("offset"), "after an update");
    assert_eq!(texts(&s), ["hello"]);
}

#[tokio::test]
async fn a_broken_update_is_counted_and_blocks_nothing() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    t.message(&aurelia(), "before");
    let chat = json!({"id": 5, "type": "private"});
    t.push(json!({"message": {"message_id": "x", "chat": chat, "date": 1}}));
    t.push(json!({"message": 5}));
    t.push(json!({"my_chat_member": {"chat": chat}}));
    t.message(&aurelia(), "after");
    // the last one broken: its id still counts
    let last = t.push(json!({"edited_message": []}));
    let events = run(&t, &s, |_| s.offset().expect("offset") == Some(last + 1)).await;
    let counted: Vec<_> = events.iter().map(|e| matches!(e, Event::Batch { received: 7, unreadable: 4, .. })).collect();
    assert_eq!(counted, [true], "{events:?}");
    assert_eq!(texts(&s), ["before", "after"]);
}

#[tokio::test]
async fn an_update_without_a_usable_id_never_confirms_anything() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    let id = |id| json!({"update_id": id});
    let huge = [json!(i32::MAX), json!(1_i64 << 40), json!(i64::MAX)].map(id);
    let bad = [json!("7"), json!(-5), json!(0), json!(null)].map(id);
    let shapes = [json!([870_000_005]), json!([870_000_005, null]), json!(870_000_005), json!(null)];
    let all: Vec<Value> = [&huge[..], &bad, &shapes].concat();
    for update in &all {
        t.fault("getUpdates", after(200, &json!({"ok": true, "result": [update]}).to_string()));
    }
    let events = run(&t, &s, |e| e.len() >= all.len()).await;
    assert!(events.iter().all(|e| matches!(e, Event::Stuck { unreadable: 1, .. })), "{events:?}");
    assert_eq!(s.offset().expect("offset"), None);
    assert!(t.polls().iter().all(|p| p.offset.is_none()));
}

#[tokio::test]
async fn every_kind_of_message_from_a_customer() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a) = (p.create(), aurelia());
    invite(&t, &s, &a);
    let first = t.message(&a, "first");
    // the replied message comes whole, with shapes this build need not know
    let reply = json!({"message_id": first, "date": 1, "chat": {"id": a.id}, "text": 5});
    t.post(&a, json!({"text": "reply", "reply_to_message": reply}));
    t.post(&a, json!({"photo": [{"file_id": "f"}], "caption": "look"}));
    t.post(&a, json!({"animation": {}, "document": {}}));
    t.post(&a, json!({"venue": {}, "location": {}}));
    t.post(&a, json!({"voice": {}}));
    t.post(&a, json!({"rich_message": {"blocks": []}}));
    t.post(&a, json!({"hologram": {}, "caption": "new"}));
    // written by the app: no message of the customer
    t.post(&a, json!({"pinned_message": {}}));
    t.post(&a, json!({"message_auto_delete_timer_changed": {}}));
    assert_eq!(step(&t, &s).await.added, 8);
    let row = |t: Option<&str>, o: Option<&str>, r| (t.map(str::to_owned), o.map(str::to_owned), r);
    let want = [
        row(Some("first"), None, None),
        row(Some("reply"), None, Some(first)),
        row(Some("look"), Some("photo"), None),
        row(None, Some("animation"), None),
        row(None, Some("venue"), None),
        row(None, Some("voice"), None),
        row(None, Some("rich_message"), None),
        row(Some("new"), Some("other"), None),
    ];
    assert_eq!(inbox(&s), want);
}

#[tokio::test]
async fn a_file_is_known_by_telegrams_id_with_its_name_type_and_sizes() {
    let t = FakeTelegram::start().await;
    let a = aurelia();
    let doc = json!({"file_id": "d1", "file_name": "Bericht.pdf", "mime_type": "application/pdf", "file_size": 70});
    let first = t.post(&a, json!({"document": doc, "caption": "look"}));
    let sizes = json!([{"file_id": "s", "file_size": 10}, {"file_id": "m", "file_size": 20}, {"file_id": "l"}]);
    let photo = t.post(&a, json!({"photo": sizes}));
    let voice = t.post(&a, json!({"voice": {"file_id": "v1", "mime_type": "audio/ogg"}}));
    // an animation comes with a document beside it, and is one file
    t.post(&a, json!({"animation": {"file_id": "a1"}, "document": {"file_id": "a2"}}));
    // no file: a kind the bridge does not bring, one without an id, and a name too long for an event
    t.post(&a, json!({"sticker": {"file_id": "x"}}));
    t.post(&a, json!({"video": {}}));
    t.post(&a, json!({"audio": {"file_id": "long", "file_name": "n".repeat(257)}}));
    let batch = api(&t).get_updates(None, 100, Duration::ZERO).await.expect("updates");
    let files: Vec<_> = batch.updates.iter().map(|u| match &u.content {
        Content::Message(m) => m.file.clone(),
        _ => None,
    }).collect();
    let carried = |sources: &[(&str, Option<u64>)], name: String, mime: &str| Some(Carried {
        sources: sources.iter().map(|(id, size)| (Private::new(*id), *size)).collect(),
        name: Private::new(name), mime: Private::new(mime),
    });
    assert_eq!(files, [
        carried(&[("d1", Some(70))], "Bericht.pdf".into(), "application/pdf"),
        carried(&[("s", Some(10)), ("m", Some(20)), ("l", None)], format!("photo-{photo}"), "image/jpeg"),
        carried(&[("v1", None)], format!("voice-{voice}"), "audio/ogg"),
        carried(&[("a1", None)], format!("animation-{}", voice + 1), "video/mp4"),
        None,
        None,
        carried(&[("long", None)], format!("audio-{}", voice + 4), "application/octet-stream"),
    ]);
    assert!(first < photo);
}

#[tokio::test]
async fn a_customers_file_comes_whole_or_not_at_all() {
    let t = FakeTelegram::start().await;
    let api = api(&t);
    let bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    t.hold_file("d1", Some(&bytes));
    t.hold_file("big", None);
    assert!(api.download("d1", 70_000, &|| false).await == Download::Bytes(bytes.clone()));
    // cut off while reading, whatever was said before
    assert_eq!(api.download("d1", 69_999, &|| false).await, Download::TooLarge);
    assert_eq!(api.download("big", 70_000, &|| false).await, Download::TooLarge);
    assert_eq!(api.download("none", 70_000, &|| false).await, Download::Gone);
    assert_eq!(t.downloads(), ["documents/d1", "documents/d1"]);
    t.fault("getFile", Fault::retry_after(7));
    assert_eq!(api.download("d1", 70_000, &|| false).await, Download::Failed(Some(Duration::from_secs(7))));
    t.fault("getFile", Fault::Before(Break::Cut));
    assert_eq!(api.download("d1", 70_000, &|| false).await, Download::Failed(None));
    // the file's own call breaks off, and a refusal too long to read is no word about its size
    let before = t.downloads().len();
    t.fault("download", Fault::After(Break::Cut));
    assert_eq!(api.download("d1", 70_000, &|| false).await, Download::Failed(None));
    t.fault("download", Fault::error(500, &"x".repeat(2 << 20)));
    assert_eq!(api.download("d1", 70_000, &|| false).await, Download::Failed(None));
    assert_eq!(t.downloads().len(), before + 2);
    // stopped between the two calls: the second does not begin
    assert_eq!(api.download("d1", 70_000, &|| true).await, Download::Failed(None));
    assert_eq!(t.downloads().len(), before + 2);
}

#[tokio::test]
async fn a_download_goes_nowhere_but_below_the_file_root() {
    let t = FakeTelegram::start().await;
    let api = api(&t);
    // a path that leads elsewhere is not asked for at all
    for id in ["../x", "a/../b", "/abs", "x?y=1", "http://example.org/x", "a b", "%2e%2e", "a//b", ""] {
        t.hold_file(id, Some(b"x"));
        assert_eq!(api.download(id, 9, &|| false).await, Download::Gone, "{id}");
    }
    assert!(t.downloads().is_empty());
    // and a redirect is not followed
    t.hold_file("d1", Some(b"x"));
    t.redirect("http://127.0.0.1:9/elsewhere");
    assert_eq!(api.download("d1", 9, &|| false).await, Download::Gone);
    assert_eq!(t.downloads(), ["documents/d1"]);
}

#[tokio::test]
async fn edits_count_by_their_text() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a) = (p.create(), aurelia());
    invite(&t, &s, &a);
    let id = t.message(&a, "one");
    t.edit(&a, id, json!({"text": "two"}));
    t.edit(&a, id, json!({"text": "three"}));
    t.edit(&a, id, json!({"text": "two"}));
    t.advance(Duration::from_secs(5));
    t.edit(&a, id, json!({"text": "two"}));
    assert_eq!(step(&t, &s).await.added, 4);
    assert_eq!(texts(&s), ["one", "two", "three", "two"]);
    let rows = s.inbox().expect("inbox");
    assert!(rows.iter().all(|m| m.message_id == id));
    assert_eq!(rows[1].edit_date, rows[2].edit_date);
    assert!(rows[0].edit_date.is_none() && rows[1].edit_date.is_some());
}

// --- who is heard ---

type Holdings = (Vec<Customer>, Vec<InboxRecord>, Vec<OutboxRecord>, Vec<Dropped>);

/// Everything the store shows, without the cursor. What it keeps inside is compared in
/// the store's own tests.
fn holdings(s: &Store) -> Holdings {
    (
        s.customers().expect("customers"),
        s.inbox().expect("inbox"),
        s.outbox().expect("outbox"),
        s.dropped().expect("dropped"),
    )
}

#[tokio::test]
async fn strangers_groups_and_channels_leave_nothing_and_hear_nothing() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    step(&t, &s).await;
    let before = holdings(&s);
    let stranger = Person { username: Some("zz_stranger".into()), ..Person::new(6_020_304_050, "Zebulon") };
    let id = t.message(&stranger, "zz unwanted text");
    t.message(&stranger, "/start");
    t.message(&stranger, "/start 0123456789abcdef0123456789abcdef");
    t.edit(&stranger, id, json!({"text": "zz unwanted edit"}));
    t.block(&stranger);
    t.unblock(&stranger);
    let member = json!({"id": aurelia().id, "is_bot": false, "first_name": "Aurelia"});
    for kind in ["group", "supergroup", "channel"] {
        let chat = json!({"id": -100_200_300, "type": kind, "title": "zz group"});
        let m = json!({"message_id": 1, "date": 1, "chat": chat, "from": member, "text": "zz group text"});
        t.push(json!({"message": m}));
        t.push(json!({"edited_message": m}));
        // an anonymous post names no sender
        t.push(json!({"message": {"message_id": 2, "date": 1, "chat": chat, "text": "zz group post"}}));
        t.push(json!({"my_chat_member": {"chat": chat, "new_chat_member": {"status": "member"}}}));
    }
    let events = run(&t, &s, |_| t.pending().is_empty()).await;
    assert!(events.iter().all(|e| matches!(e, Event::Batch { unreadable: 0, .. })), "{events:?}");
    assert_eq!(holdings(&s), before);
    assert_eq!(t.sent(), []);
    drop(s);
    let raw = fs::read(p.data.join("bridge.redb")).expect("raw file");
    let has = |needle: &[u8]| raw.windows(needle.len()).any(|w| w == needle);
    for text in ["Zebulon", "zz_stranger", "zz unwanted", "zz group", "6020304050"] {
        assert!(!has(text.as_bytes()), "{text}");
    }
    assert!(!has(&stranger.id.to_le_bytes()) && !has(&stranger.id.to_be_bytes()));
}

#[tokio::test]
async fn an_invitation_works_once_and_start_is_no_request() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a, b) = (p.create(), aurelia(), Person::new(8, "Bertram"));
    let (code, _) = s.create_invite(t.now(), t.now() + 3600).expect("invite");
    let link = format!("/start {}", code.expose());
    t.message(&a, &link);
    t.message(&b, &link);
    t.message(&b, "me too");
    t.message(&a, "/start");
    t.message(&a, &link);
    t.message(&a, "/start@bridge_bot");
    let id = t.message(&a, "/start is broken");
    t.edit(&a, id, json!({"text": "/start"}));
    let r = step(&t, &s).await;
    assert_eq!((r.admitted, r.added, r.refused), (vec![TelegramId(a.id)], 1, 1));
    assert_eq!((state(&s, &a), state(&s, &b)), (Some(CustomerState::Active), None));
    assert_eq!(texts(&s), ["/start is broken"]);
}

#[tokio::test]
async fn an_expired_invitation_admits_nobody() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = p.create();
    let (code, _) = s.create_invite(t.now(), t.now() + 60).expect("invite");
    t.advance(Duration::from_secs(60));
    t.message(&aurelia(), &format!("/start {}", code.expose()));
    step(&t, &s).await;
    assert_eq!(state(&s, &aurelia()), None);
}

#[tokio::test]
async fn a_customer_blocks_and_comes_back_but_not_past_the_operator() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a) = (p.create(), aurelia());
    invite(&t, &s, &a);
    t.block(&a);
    step(&t, &s).await;
    assert_eq!(state(&s, &a), Some(CustomerState::Left));
    t.unblock(&a);
    t.message(&a, "/start");
    t.message(&a, "back");
    step(&t, &s).await;
    assert_eq!((state(&s, &a), texts(&s).len()), (Some(CustomerState::Active), 1));

    s.set_customer_state(TelegramId(a.id), CustomerState::Blocked).expect("operator");
    let blocked = s.customer(TelegramId(a.id)).expect("read").expect("customer");
    t.block(&a);
    t.unblock(&a);
    t.message(&a, "/start");
    t.message(&a, "let me in");
    step(&t, &s).await;
    let hidden = Person { username: Some("other".into()), ..Person::new(a.id, "Renamed") };
    let id = t.message(&hidden, "new name");
    t.edit(&hidden, id, json!({"text": "new name, edited"}));
    step(&t, &s).await;
    assert_eq!((state(&s, &a), texts(&s).len()), (Some(CustomerState::Blocked), 1));
    assert_eq!(s.customer(TelegramId(a.id)).expect("read"), Some(blocked), "nothing new about them");
}

/// Nobody can write to a bot they block, so the message itself is proof.
#[tokio::test]
async fn a_message_brings_back_a_customer_whose_unblock_was_lost() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a) = (p.create(), aurelia());
    invite(&t, &s, &a);
    let id = t.message(&a, "one");
    t.block(&a);
    step(&t, &s).await;
    t.unblock(&a);
    t.advance(Duration::from_secs(25 * 3600));
    t.edit(&a, id, json!({"text": "an edit is no proof"}));
    step(&t, &s).await;
    assert_eq!((state(&s, &a), texts(&s).len()), (Some(CustomerState::Left), 1));
    t.message(&a, "two");
    step(&t, &s).await;
    assert_eq!((state(&s, &a), texts(&s)), (Some(CustomerState::Active), vec!["one".into(), "two".into()]));
}

#[tokio::test]
async fn the_profile_follows_telegram() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a) = (p.create(), aurelia());
    invite(&t, &s, &a);
    step(&t, &s).await;
    let names = || {
        let p = s.customer(TelegramId(a.id)).expect("read").expect("customer").profile;
        let show = |x: Option<Private>| x.map(|x| x.expose().to_owned());
        (p.first_name.expose().to_owned(), show(p.last_name), show(p.username))
    };
    assert_eq!(names(), ("Aurelia".into(), Some("Quillfeather".into()), Some("aurelia_q".into())));
    t.message(&Person { username: Some("aq".into()), ..Person::new(a.id, "Aura") }, "hi");
    step(&t, &s).await;
    assert_eq!(names(), ("Aura".into(), None, Some("aq".into())));
}

// --- cap ---

#[tokio::test]
async fn a_flooding_customer_is_capped_while_another_goes_on() {
    assert_eq!(WAITING_CAP, WaitingCap { messages: 100, bytes: 1 << 20 });
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let (s, a, b) = (Arc::new(p.create()), aurelia(), Person::new(8, "Bertram"));
    invite(&t, &s, &a);
    invite(&t, &s, &b);
    for i in 0..130 {
        t.message(&a, &format!("flood {i}"));
    }
    t.message(&b, "a quiet question");
    let events = run(&t, &s, |_| t.pending().is_empty()).await;
    let rows = s.inbox().expect("inbox");
    let of = |who: &Person| rows.iter().filter(|m| m.chat_id == TelegramId(who.id)).count();
    assert_eq!((of(&a), of(&b)), (100, 1));
    let reported: u64 = events
        .iter()
        .filter_map(|e| if let Event::Batch { result, .. } = e { Some(&result.dropped) } else { None })
        .flatten()
        .map(|d| d.count)
        .sum();
    assert_eq!(reported, 30);
    assert_eq!(s.dropped().expect("dropped"), [Dropped { user_id: TelegramId(a.id), count: 30 }]);
}

// --- loop ---

#[tokio::test]
async fn faults_are_reported_waited_out_and_lose_nothing() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    t.message(&aurelia(), "patient");
    let server_error = Fault::error(502, "Bad Gateway");
    let faults =
        [server_error.clone(), Fault::conflict(), Fault::bad_token(), Fault::retry_after(1), server_error];
    faults.into_iter().for_each(|f| t.fault("getUpdates", f));
    let start = Instant::now();
    let events = run(&t, &s, |_| !s.inbox().expect("inbox").is_empty()).await;
    let ms = Duration::from_millis;
    let failed: Vec<_> = events
        .iter()
        .filter_map(|e| if let Event::Failed { error, pause } = e { Some((error.clone(), *pause)) } else { None })
        .collect();
    let server = || Error::MaybeSent(Doubt::Server(502));
    let want = [
        (server(), ms(10)),
        (Error::Conflict, ms(20)),
        // no quick repair: the longest pause at once
        (Error::BadToken, ms(40)),
        (Error::RetryAfter(ms(1000)), ms(1000)),
        (server(), ms(40)),
    ];
    assert_eq!(failed, want);
    assert!(start.elapsed() >= ms(1100), "{:?}", start.elapsed());
    assert_eq!(texts(&s), ["patient"]);
}

#[tokio::test]
async fn a_batch_the_store_refuses_is_never_confirmed() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    // without a bot every commit fails
    let s = Arc::new(Store::create(&p.data, &p.key).expect("create"));
    t.message(&aurelia(), "one");
    let (_stop, stopped) = watch::channel(false);
    let ended = Poller::new(Arc::new(api(&t)), s.clone(), PACE).run(stopped, || true, |_| {}).await;
    assert!(ended.is_err(), "{ended:?}");
    assert_eq!((t.pending().len(), t.polls().len(), t.polls()[0].offset), (1, 1, None));
}

#[tokio::test]
async fn every_offset_sent_was_committed_when_it_arrived() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (store, sink) = (s.clone(), seen.clone());
    t.on_poll(move |poll| {
        let committed = store.offset().expect("offset");
        sink.lock().expect("seen").push((poll.offset, committed));
    });
    invite(&t, &s, &aurelia());
    for i in 1..4 {
        t.message(&aurelia(), &format!("m{i}"));
        run(&t, &s, |_| texts(&s).len() == i && t.pending().is_empty()).await;
    }
    let seen = seen.lock().expect("seen");
    assert!(seen.len() >= 4 && seen.iter().all(|(sent, committed)| sent == committed), "{seen:?}");
}

#[tokio::test]
async fn a_stop_ends_a_long_poll_and_a_pause_at_once() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    for wait in [None, Some(3600)] {
        wait.into_iter().for_each(|n| t.fault("getUpdates", Fault::retry_after(n)));
        let polls = t.polls().len();
        // `run` fails if the poller needs more than half a second to stop
        run(&t, &s, |_| t.polls().len() > polls).await;
    }
    let (stop, stopped) = watch::channel(false);
    drop(stop);
    let polls = t.polls().len();
    Poller::new(Arc::new(api(&t)), s, PACE).run(stopped, || true, |_| {}).await.expect("store");
    assert_eq!(t.polls().len(), polls, "no owner, no poll");
}

#[tokio::test]
async fn a_batch_too_large_to_read_is_fetched_in_smaller_ones() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    for i in 0..5 {
        // 3 MB each, 8 MiB is the most one reply may have
        t.post(&aurelia(), json!({"text": format!("m{i}"), "padding": "x".repeat(3_000_000)}));
    }
    run(&t, &s, |_| texts(&s).len() == 5).await;
    let limits: Vec<i64> = t.polls().iter().map(|p| p.limit).collect();
    assert_eq!(limits[0], 100);
    assert!(limits.iter().any(|l| *l < 5), "{limits:?}");
}

#[tokio::test]
async fn an_empty_reply_without_a_wait_does_not_spin() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    for _ in 0..50 {
        t.fault("getUpdates", after(200, "{\"ok\":true,\"result\":[]}"));
    }
    let start = Instant::now();
    run(&t, &s, |_| start.elapsed() > Duration::from_millis(200)).await;
    assert!(t.polls().len() <= 25, "{}", t.polls().len());
}

// --- the fake itself ---

#[tokio::test]
async fn the_fake_keeps_the_queue_rules() {
    let t = FakeTelegram::start().await;
    let api = api(&t);
    let a = aurelia();
    let first = t.push(json!({"message": Value::Null}));
    for _ in 0..4 {
        t.message(&a, "x");
    }
    let ids = |b: Batch| b.next_offset;
    let poll = |offset, limit| api.get_updates(offset, limit, Duration::ZERO);
    assert_eq!(ids(poll(None, 2).await.expect("poll")), Some(first + 2));
    assert_eq!(t.pending().len(), 5, "reading confirms nothing");
    poll(Some(first + 2), 100).await.expect("poll");
    assert_eq!(t.pending().len(), 3);
    // far beyond the end: ignored
    assert_eq!(ids(poll(Some(first + 1000), 100).await.expect("poll")), Some(first + 5));
    assert_eq!(t.pending().len(), 3);
    t.advance(Duration::from_secs(24 * 3600));
    assert!(t.pending().is_empty(), "24 hours");
    // the second poller ends the first
    let old = tokio::spawn({
        let api = api_at(&t.origin());
        async move { api.get_updates(None, 100, Duration::from_secs(20)).await }
    });
    let arrived = async {
        while t.polls().len() < 4 {
            assert!(!old.is_finished(), "ended without reaching the fake");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), arrived).await.expect("the poll never arrived");
    poll(None, 100).await.expect("poll");
    assert_eq!(old.await.expect("task").err(), Some(Error::Conflict));
}

#[tokio::test]
async fn pressure_during_a_long_poll_repeats_the_batch() {
    let (t, p) = (FakeTelegram::start().await, Place::new());
    let s = Arc::new(p.create());
    invite(&t, &s, &aurelia());
    step(&t, &s).await;
    let offset = s.offset().expect("offset");
    let (room, available) = watch::channel(true);
    let (asked, mut checks) = watch::channel(0);
    let (started, mut polls) = watch::channel(0);
    t.on_poll(move |_| started.send_modify(|n| *n += 1));
    let poller = Poller::new(Arc::new(api(&t)), s.clone(), PACE).with_clock(t.clock());
    let room_left = move || {
        asked.send_modify(|n| *n += 1);
        *available.borrow()
    };
    let (stop, stopped) = watch::channel(false);
    let test = async {
        polls.changed().await.expect("long poll");
        room.send_replace(false);
        t.message(&aurelia(), "waiting");
        drop(checks.wait_for(|n| *n >= 3).await.expect("checked again"));
        assert_eq!(s.offset().expect("unchanged"), offset);
        assert!(s.inbox().expect("empty").is_empty());
        assert_eq!(*polls.borrow(), 1);
        room.send_replace(true);
        drop(polls.wait_for(|n| *n >= 3).await.expect("confirmed"));
        stop.send_replace(true);
    };
    let work = async { tokio::join!(poller.run(stopped, room_left, |_| {}), test).0.expect("poller") };
    tokio::time::timeout(5 * SECOND, work).await.expect("recovery");
    assert_eq!(t.polls()[2].offset, offset);
    assert_eq!(texts(&s), ["waiting"]);
}

// --- the bridge mode's way out ---

/// A text as a round sends it.
async fn leave(api: &molt_bridge::telegram::Api, context: &str, answers: Option<&str>) -> molt_bridge::flow::bridge::Sent {
    use molt_bridge::flow::bridge::{Attempt, Connector, NoSend, Piece, Sent, Stopping, LEAVE};
    let attempt = Attempt {
        action: "a".into(), part: 0, context: Private::new(context), answers: answers.map(Into::into),
        piece: Piece::Text(Private::new("hello")), by: std::time::Instant::now() + LEAVE,
    };
    match api.ready(attempt) {
        Ok(ready) => api.send(ready, &Stopping::default()).await,
        Err(NoSend::Refuse(reason)) => Sent::Refused { reason, left: false },
        Err(no @ NoSend::Soon) => panic!("{no:?}"),
        Err(NoSend::Wait(why)) => panic!("{why}"),
    }
}

#[tokio::test]
async fn a_part_of_the_bridge_mode_is_tied_to_the_message_it_answers() {
    use molt_bridge::flow::bridge::Sent;
    let t = FakeTelegram::start().await;
    met(&t);
    let api = api(&t);
    for (answers, message) in [(Some("m:7"), Some(7)), (Some("e:8:9:10"), Some(8)), (None, None), (Some("x:1"), None)] {
        let sent = leave(&api, "5", answers).await;
        let last = t.sent().pop().expect("sent");
        assert_eq!(sent, Sent::Accepted { reference: last.message_id.to_string() });
        let want = message.map_or(Value::Null, |id| json!({"message_id": id, "allow_sending_without_reply": true}));
        assert_eq!(last.params["reply_parameters"], want, "{answers:?}");
    }
}

#[tokio::test]
async fn what_telegram_says_of_a_part_is_one_of_four_ends() {
    use molt_bridge::flow::bridge::Sent;
    let cases = [
        (Fault::blocked(), Sent::Refused { reason: "blocked", left: true }),
        (Fault::error(400, "Bad Request: message is too long"), Sent::Refused { reason: "message is too long", left: false }),
        (Fault::retry_after(7), Sent::NotSent { wait: 7 }),
        (Fault::Before(Break::Cut), Sent::Uncertain { reason: "no answer" }),
        (after(500, ""), Sent::Uncertain { reason: "no answer" }),
        (Fault::conflict(), Sent::NotSent { wait: 5 }),
    ];
    for (fault, want) in cases {
        let t = FakeTelegram::start().await;
        met(&t);
        t.fault("sendMessage", fault);
        assert_eq!(leave(&api(&t), "5", None).await, want);
    }
    let t = FakeTelegram::start().await;
    assert_eq!(leave(&api(&t), "five", None).await, Sent::Refused { reason: "no chat", left: false });
    assert_eq!(t.send_calls(), 0);
}
