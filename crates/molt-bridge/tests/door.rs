//! The REST client and the fake door it is tested against.

use std::time::Duration;

use molt_bridge::consulate::{Answer, Api, DaoMessage, Doubt, Entry, Error, Status};
use molt_bridge::net::{Client, Dialer, Kind, Outcome, Request};
use molt_bridge::store::Private;
use molt_bridge::testing::door::{key, Break, FakeDoor, Fault, Limits, Mode, Route};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DAY: Duration = Duration::from_secs(86_400);

fn api(d: &FakeDoor) -> Api {
    Api::new(Client::new(&d.origin(), Dialer::loopback()).expect("client"))
}

fn k(n: u8) -> Private {
    Private::new(key(n))
}

fn body(idem: &str, text: &str) -> Private {
    Private::new(json!({"idempotency_key": idem, "text": text, "json": {"v": 1}}).to_string())
}

async fn submit(d: &FakeDoor, idem: &str, text: &str) -> Result<(String, bool), Error> {
    api(d).submit(&k(0), &body(idem, text)).await.map(|a| (a.request.id, a.created))
}

/// Status, error code and `Retry-After` of a raw call with `key(0)`.
async fn raw(d: &FakeDoor, request: Request) -> (u16, String, Option<u64>) {
    let http = Client::new(&d.origin(), Dialer::loopback()).expect("client");
    let limits = molt_bridge::net::Limits { connect: DAY, total: Duration::from_secs(5), reply: 1 << 20 };
    let Outcome::Reply(r) = http.exchange(&request.bearer(key(0)), limits).await else { panic!("no reply") };
    let v: Value = serde_json::from_slice(&r.body).expect("json");
    assert_eq!(v["retry_after_seconds"].as_u64(), r.retry_after.map(|d| d.as_secs()));
    (r.status, v["error"].as_str().unwrap_or_default().into(), r.retry_after.map(|d| d.as_secs()))
}

async fn post(d: &FakeDoor, body: &str) -> (u16, String, Option<u64>) {
    raw(d, Request::post("/v1/requests", body)).await
}

// --- the client ---

#[tokio::test]
async fn a_submit_is_taken_once() {
    let d = FakeDoor::start().await;
    let first = api(&d).submit(&k(0), &body("a", "hi")).await.expect("submit");
    assert!(first.created);
    assert_eq!((first.request.status, first.request.poll_after), (Status::Open, Some(Duration::from_secs(60))));
    assert!(first.request.received_at.is_some());
    let again = api(&d).submit(&k(0), &body("a", "hi")).await.expect("repeat");
    assert_eq!((again.request.id, again.created), (first.request.id, false));
    assert_eq!(d.requests().len(), 1);
    assert_eq!(d.submits()[0], body("a", "hi").expose().as_bytes());
}

#[tokio::test]
async fn status_and_queue_are_read() {
    let d = FakeDoor::start().await;
    let (a, _) = submit(&d, "a", "one").await.expect("submit");
    let (b, _) = submit(&d, "b", "two").await.expect("submit");
    let api = api(&d);
    assert_eq!(api.status(&k(0), &a).await.expect("status").status, Status::Open);
    let answer = d.answer(&a);
    d.discard(&b);
    let message = d.message(Some(&b));
    let s = api.status(&k(0), &a).await.expect("status");
    assert_eq!((s.status, s.poll_after, s.expired), (Status::Answered, None, false));
    assert_eq!(api.status(&k(0), &b).await.expect("status").status, Status::Discarded);
    let q = api.queue(&k(0)).await.expect("queue");
    assert_eq!((q.entries.len(), q.unknown, q.poll_after), (2, 0, Some(Duration::from_secs(60))));
    let named = |e: &Entry| match e {
        Entry::Answer { request_id, answer_id, .. } => *request_id == a && *answer_id == answer,
        Entry::Message { id, about, .. } => *id == message && about.as_deref() == Some(&b),
    };
    assert!(q.entries.iter().all(named));
    api.confirm(&k(0), &answer).await.expect("confirm");
    api.confirm(&k(0), &answer).await.expect("confirm twice");
    api.confirm(&k(0), &message).await.expect("confirm");
    assert!(api.queue(&k(0)).await.expect("queue").entries.is_empty());
    assert_eq!(api.confirm(&k(0), &a).await, Err(Error::NotFound), "not by the request id");
}

#[tokio::test]
async fn what_a_later_version_adds_is_tolerated() {
    let d = FakeDoor::start().await;
    let id = "a".repeat(64);
    let say = |route, body: Value| {
        d.fault(route, Fault::Before(Break::Reply { status: 200, retry_after: None, body: body.to_string() }));
    };
    say(Route::Status, json!({"id": id, "status": "in_review", "intake": "blessed", "new": [1]}));
    let s = api(&d).status(&k(0), &id).await.expect("status");
    assert_eq!((s.status, s.poll_after, s.received_at), (Status::Other, None, None));
    say(Route::Queue, json!({"entries": [
        {"type": "message", "id": id, "available_until": 5, "mood": "good"},
        {"type": "invoice", "id": id, "available_until": 5},
        {"type": "answer", "id": id, "available_until": 5},
        {"type": "message", "id": "../confirm", "available_until": 5},
        {"type": 7},
        "x",
    ], "more": true}));
    let q = api(&d).queue(&k(0)).await.expect("queue");
    assert_eq!(q.entries, [Entry::Message { id, about: None, available_until: Some(5) }]);
    assert_eq!(q.unknown, 5);
}

#[tokio::test]
async fn every_error_of_the_guide_has_its_class() {
    let secs = Duration::from_secs;
    let unknown = |status, code| Error::Unknown { status, code, retry_after: None };
    let cases = [
        (400, "bad_request", None, Error::BadRequest),
        (401, "invalid_key", None, Error::InvalidKey),
        (403, "forbidden", None, Error::Forbidden),
        (404, "not_found", None, Error::NotFound),
        (409, "conflict", None, Error::Conflict),
        (413, "too_large", None, Error::TooLarge),
        (429, "limit_open", None, Error::LimitOpen),
        (429, "rate_limited", Some(37), Error::RateLimited(secs(37))),
        (429, "rate_limited", None, Error::RateLimited(secs(60))),
        (503, "not_synced", Some(5), Error::NotSynced(secs(5))),
        (503, "not_synced", None, Error::NotSynced(secs(60))),
        (503, "paused", Some(3600), Error::Paused(secs(3600))),
        (503, "paused", None, Error::Paused(secs(3600))),
        (503, "busy", Some(10), Error::Busy(secs(10))),
        (503, "busy", None, Error::Busy(secs(10))),
        // nothing final may follow from a reply that does not fit the guide
        (405, "bad_request", None, unknown(405, "bad_request")),
        (500, "conflict", None, unknown(500, "conflict")),
        (400, "too_large", None, unknown(400, "too_large")),
        (418, "teapot", None, unknown(418, "other")),
        (400, "Wh3re is\nmy parcel?", None, unknown(400, "other")),
    ];
    let d = FakeDoor::start().await;
    for (status, code, retry, want) in cases {
        d.fault(Route::Submit, Fault::refusal(status, code, retry));
        assert_eq!(submit(&d, "a", "hi").await, Err(want.clone()), "{status} {code}");
        d.fault(Route::Status, Fault::refusal(status, code, retry));
        assert_eq!(api(&d).status(&k(0), &"a".repeat(64)).await, Err(want), "{status} {code}");
    }
    d.fault(Route::Submit, Fault::refusal(502, "later", Some(9)));
    let later = Error::Unknown { status: 502, code: "other", retry_after: Some(secs(9)) };
    assert_eq!(submit(&d, "a", "hi").await, Err(later));
}

#[tokio::test]
async fn a_reply_that_says_nothing_certain_is_a_doubt() {
    let d = FakeDoor::start().await;
    let id = "a".repeat(64);
    let long = json!({"id": "a".repeat(65), "status": "open"}).to_string();
    let error = r#"{"error":"conflict","message":"x"}"#;
    let ok = json!({"id": id, "status": "open"}).to_string();
    let array = json!([id, "discarded", 5, null, false]).to_string();
    for (status, text) in [
        (200, ""), (200, "{\"id\":"), (200, "{}"), (201, long.as_str()), (200, error), (409, "<html>"), (503, ""),
        (302, error), (500, ok.as_str()), (202, ok.as_str()),
        // an array fills a struct by position
        (409, r#"["conflict",null]"#), (413, r#"["too_large",null]"#), (200, array.as_str()), (201, array.as_str()),
    ] {
        d.fault(Route::Submit, Fault::After(Break::Reply { status, retry_after: None, body: text.into() }));
        let got = submit(&d, "a", "hi").await;
        assert_eq!(got, Err(Error::MaybeSent(Doubt::Unreadable(status))), "{status} {text}");
    }
    d.fault(Route::Submit, Fault::After(Break::Cut));
    let got = submit(&d, "a", "hi").await;
    assert!(matches!(&got, Err(Error::MaybeSent(Doubt::Net(e))) if e.kind == Kind::Lost), "{got:?}");
    assert_eq!(d.requests().len(), 1);
}

#[tokio::test]
async fn only_objects_are_read() {
    let d = FakeDoor::start().await;
    let id = "a".repeat(64);
    let say = |route, body: Value| {
        d.fault(route, Fault::Before(Break::Reply { status: 200, retry_after: None, body: body.to_string() }));
    };
    let unreadable = Error::MaybeSent(Doubt::Unreadable(200));
    say(Route::Status, json!([id, "discarded", 5, null, false]));
    assert_eq!(api(&d).status(&k(0), &id).await, Err(unreadable.clone()));
    say(Route::Queue, json!([[], 60]));
    assert_eq!(api(&d).queue(&k(0)).await, Err(unreadable));
    say(Route::Queue, json!({"entries": [["message", id, null, null, 5]]}));
    let q = api(&d).queue(&k(0)).await.expect("queue");
    assert_eq!((q.entries.len(), q.unknown), (0, 1));
}

#[tokio::test]
async fn a_confirmation_names_what_it_confirms() {
    let d = FakeDoor::start().await;
    let id = "a".repeat(64);
    let other = json!({"id": "b".repeat(64)}).to_string();
    for body in ["", "{\"id\":", "{}", "null", &json!([id]).to_string(), &other] {
        d.fault(Route::Confirm, Fault::After(Break::Reply { status: 200, retry_after: None, body: body.into() }));
        let got = api(&d).confirm(&k(0), &id).await;
        assert_eq!(got, Err(Error::MaybeSent(Doubt::Unreadable(200))), "{body}");
    }
}

#[tokio::test]
async fn a_closed_port_is_not_sent() {
    let http = Client::new(&FakeDoor::start().await.origin(), Dialer::loopback()).expect("client");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let got = Api::new(http).queue(&k(0)).await;
    assert!(matches!(&got, Err(Error::NotSent(e)) if e.kind == Kind::Connect), "{got:?}");
}

#[tokio::test]
async fn an_id_or_key_that_does_not_fit_makes_no_call() {
    let d = FakeDoor::start().await;
    for id in ["", "../queue", &"A".repeat(64), &"a".repeat(63), &format!("{}?", "a".repeat(63))] {
        assert_eq!(api(&d).status(&k(0), id).await, Err(Error::NotFound));
        assert_eq!(api(&d).confirm(&k(0), id).await, Err(Error::NotFound));
    }
    assert_eq!(api(&d).queue(&Private::new("mrk_x\n")).await, Err(Error::InvalidKey));
    assert!(d.calls().is_empty());
}

#[tokio::test]
async fn no_error_shows_the_key_or_the_text() {
    let d = FakeDoor::start().await;
    let text = "Where is my parcel?";
    let mut seen = format!("{:?}", api(&d));
    for echo in [format!("{} {text}", key(0)), key(0), text.into(), "parcel".into()] {
        let body = |field: &str| json!({field: echo, "error": echo, "message": echo}).to_string();
        for (status, body) in [(400, body("x")), (200, body("id")), (400, echo.clone()), (200, echo.clone())] {
            d.fault(Route::Submit, Fault::Before(Break::Reply { status, retry_after: None, body }));
            let e = submit(&d, "a", text).await.expect_err("fault");
            seen += &format!("{e} {e:?}");
        }
    }
    submit(&d, "a", text).await.expect("submit");
    seen += &format!("{:?} {:?}", d.requests(), d.calls());
    for secret in [&key(0)[21..40], "parcel", "aaaa"] {
        assert!(!seen.contains(secret), "{seen}");
    }
}

// --- the fake keeps the contract ---

#[tokio::test]
async fn the_door_refuses_what_the_real_one_refuses() {
    let d = FakeDoor::start().await;
    let big = "x".repeat(65_536);
    let id = "b".repeat(64);
    let cases = [
        ("", 400, "bad_request"),
        ("[]", 400, "bad_request"),
        (r#"["k","a",null,null]"#, 400, "bad_request"),
        (r#"{"text":"a"}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"","text":"a"}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"ä","text":"a"}"#, 400, "bad_request"),
        (&format!(r#"{{"idempotency_key":"{}","text":"a"}}"#, "k".repeat(129)), 400, "bad_request"),
        (r#"{"idempotency_key":"k"}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","text":"","json":null}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","text":"a","extra":1}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","text":"a","text":"b"}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","text":7}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","json":{"a":[{"b":1,"b":2}]}}"#, 400, "bad_request"),
        (r#"{"idempotency_key":"k","json":[18446744073709551616]}"#, 400, "bad_request"),
        (&format!(r#"{{"idempotency_key":"k","text":"{big}","json":1}}"#), 413, "too_large"),
        (&format!(r#"{{"idempotency_key":"k","text":"{}"}}"#, "\\u0001".repeat(90_000)), 413, "too_large"),
        (r#"{"idempotency_key":"k","text":"a","about":"x"}"#, 404, "not_found"),
        (&format!(r#"{{"idempotency_key":"k","text":"a","about":"{id}"}}"#), 404, "not_found"),
    ];
    d.set_limits(Limits { polls_per_minute: 1000, ..Limits::default() });
    for (body, status, code) in cases {
        let shown: String = body.chars().take(80).collect();
        assert_eq!(post(&d, body).await, (status, code.into(), None), "{shown}");
    }
    assert!(d.requests().is_empty());
    let fits = format!(r#"{{"idempotency_key":"k","text":"{}","json":{{ "n" : 18446744073709551615 }}}}"#, "x".repeat(65_510));
    assert_eq!(post(&d, &fits).await.0, 201);
}

#[tokio::test]
async fn the_door_checks_path_method_query_and_body() {
    let d = FakeDoor::start().await;
    let id = "b".repeat(64);
    for (request, status, code) in [
        (Request::get("/v1/nothing"), 404, "not_found"),
        (Request::get("/v1/requests"), 405, "bad_request"),
        (Request::post("/v1/queue", ""), 405, "bad_request"),
        (Request::get("/v1/queue?x=1"), 400, "bad_request"),
        (Request::post(format!("/v1/queue/{id}/confirm"), "{}"), 400, "bad_request"),
        (Request::post(format!("/v1/queue/{id}/confirm"), ""), 404, "not_found"),
        (Request::get(format!("/v1/requests/{id}/status")), 404, "not_found"),
    ] {
        let what = format!("{request:?} {status}");
        assert_eq!(raw(&d, request).await, (status, code.into(), None), "{what}");
    }
    let port = d.origin().rsplit(':').next().expect("port").to_owned();
    let auth = format!("Authorization: Bearer {}", key(0));
    for (headers, status) in [
        (format!("Host: 127.0.0.1:{port}\r\n{auth}"), "200"),
        (format!("Host: localhost\r\n{auth}"), "200"),
        (format!("Host: example.org\r\n{auth}"), "403"),
        (format!("Host: 127.0.0.1:1\r\n{auth}"), "403"),
        (format!("Host: 127.0.0.1\r\nOrigin: null\r\n{auth}"), "403"),
        ("Host: 127.0.0.1".into(), "401"),
        (format!("Host: 127.0.0.1\r\n{auth}\r\n{auth}"), "401"),
    ] {
        let mut s = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await.expect("connect");
        let call = format!("GET /v1/queue HTTP/1.1\r\nConnection: close\r\n{headers}\r\n\r\n");
        s.write_all(call.as_bytes()).await.expect("write");
        let mut reply = String::new();
        s.read_to_string(&mut reply).await.expect("read");
        assert_eq!(reply.split(' ').nth(1), Some(status), "{headers}");
    }
}

#[tokio::test]
async fn one_name_stands_for_one_content() {
    let d = FakeDoor::start().await;
    d.set_limits(Limits { open: 1, ..Limits::default() });
    let (id, _) = submit(&d, "a", "one").await.expect("submit");
    assert_eq!(submit(&d, "a", "two").await, Err(Error::Conflict));
    // before the limits, and whatever the blanks in the JSON
    assert_eq!(submit(&d, "a", "one").await, Ok((id, false)));
    assert_eq!(post(&d, r#"{"json": {"v" :1},"text":"one","idempotency_key":"a"}"#).await.0, 200);
    assert_eq!(submit(&d, "b", "one").await, Err(Error::LimitOpen));
}

#[tokio::test]
async fn the_windows_slide() {
    let d = FakeDoor::start().await;
    d.set_limits(Limits { open: 100, per_minute: 2, per_hour: 3, ..Limits::default() });
    for idem in ["a", "b"] {
        submit(&d, idem, "x").await.expect("submit");
    }
    let limited = |r: Result<(String, bool), Error>, most: u64| match r {
        Err(Error::RateLimited(t)) => t.as_secs() <= most && t.as_secs() + 5 > most,
        _ => false,
    };
    assert!(limited(submit(&d, "c", "x").await, 60));
    d.advance(Duration::from_secs(60));
    submit(&d, "c", "x").await.expect("a minute later");
    // closing one frees no place in the windows
    d.requests().iter().for_each(|r| d.discard(&r.id));
    assert!(limited(submit(&d, "d", "x").await, 3540));
    d.advance(Duration::from_secs(3540));
    submit(&d, "d", "x").await.expect("an hour after the first");
}

#[tokio::test]
async fn polls_share_one_budget_and_confirms_have_their_own() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let answer = d.answer(&id);
    d.set_limits(Limits { polls_per_minute: 2, ..Limits::default() });
    let api = api(&d);
    api.status(&k(0), &id).await.expect("one");
    api.queue(&k(0)).await.expect("two");
    assert!(matches!(api.status(&k(0), &id).await, Err(Error::RateLimited(_))));
    assert!(matches!(api.queue(&k(0)).await, Err(Error::RateLimited(_))));
    api.confirm(&k(0), &answer).await.expect("confirm");
    d.advance(Duration::from_secs(60));
    api.queue(&k(0)).await.expect("a minute later");
}

#[tokio::test]
async fn pause_stops_submits_and_off_stops_all() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let paused = Error::Paused(Duration::from_secs(3600));
    d.set_mode(Mode::Paused);
    assert_eq!(submit(&d, "a", "x").await, Err(paused.clone()), "a repeat too");
    assert_eq!(post(&d, "{}").await.0, 400, "read before it is refused");
    api(&d).queue(&k(0)).await.expect("queue");
    d.set_mode(Mode::Off);
    assert_eq!(api(&d).status(&k(0), &id).await, Err(paused.clone()));
    assert_eq!(api(&d).queue(&k(0)).await, Err(paused));
    d.set_mode(Mode::On);
    assert_eq!(api(&d).status(&k(0), &id).await.expect("status").status, Status::Discarded);
}

#[tokio::test]
async fn a_renewed_key_overlaps_and_finds_stored_requests() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    d.renew(&key(1), DAY);
    let api = api(&d);
    for n in [0, 1] {
        assert_eq!(api.submit(&k(n), &body("a", "x")).await.expect("repeat").request.id, id);
    }
    d.advance(DAY);
    assert_eq!(api.submit(&k(0), &body("a", "x")).await, Err(Error::InvalidKey));
    d.renew(&key(2), DAY);
    assert_eq!(api.submit(&k(2), &body("a", "x")).await.expect("repeat").request.id, id);
    // once deleted, only the secret it came with still shows the same content
    d.discard(&id);
    d.advance(3 * DAY);
    assert_eq!(api.submit(&k(2), &body("a", "x")).await, Err(Error::Conflict));
}

#[tokio::test]
async fn a_closed_request_leaves_its_status() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let answer = d.answer(&id);
    d.advance(3 * DAY);
    let s = api(&d).status(&k(0), &id).await.expect("status");
    assert_eq!((s.status, s.expired, s.received_at), (Status::Answered, true, None));
    assert_eq!(api(&d).confirm(&k(0), &answer).await, Err(Error::NotFound));
    let again = api(&d).submit(&k(0), &body("a", "x")).await.expect("repeat");
    assert_eq!((again.request.id, again.request.expired, again.created), (id, true, false));
    assert!(d.requests().is_empty());
}

#[tokio::test]
async fn not_synced_and_busy() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let behind = Error::NotSynced(Duration::from_secs(60));
    d.set_behind(&id, true);
    assert_eq!(api(&d).status(&k(0), &id).await, Err(behind.clone()));
    assert_eq!(submit(&d, "a", "x").await, Err(behind.clone()));
    submit(&d, "b", "x").await.expect("another one");
    d.set_synced(false);
    assert_eq!(api(&d).queue(&k(0)).await, Err(behind));
    assert_eq!(api(&d).queue(&k(3)).await, Err(Error::InvalidKey), "a stranger learns nothing");
    d.set_synced(true);
    d.set_slow(Duration::from_millis(300));
    let (api, key) = (api(&d), k(0));
    let q = || api.queue(&key);
    let (a, b, c, e, f) = tokio::join!(q(), q(), q(), q(), q());
    let busy = [a, b, c, e, f].into_iter().filter(|r| *r == Err(Error::Busy(Duration::from_secs(10)))).count();
    assert_eq!(busy, 1);
}

// --- answers and messages ---

/// A valid id nobody has.
const NOBODY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[tokio::test]
async fn an_answer_is_read_once_released() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let api = api(&d);
    let key = k(0);
    let read = || api.result(&key, &id);
    let r = read().await.expect("open");
    assert_eq!((r.request.status, r.answer), (Status::Open, None));
    let answer = d.answer_with(&id, Some("Five \u{1f69a}\n"), Some(json!({"cartons": 5})));
    let r = read().await.expect("answered");
    assert_eq!((r.request.id.as_str(), r.request.status), (id.as_str(), Status::Answered));
    let want = Answer { id: answer.clone(), text: Some(Private::new("Five \u{1f69a}\n")), has_json: true, replaces: vec![] };
    assert_eq!(r.answer, Some(want.clone()));
    api.confirm(&k(0), &answer).await.expect("confirm");
    assert_eq!(read().await.expect("still readable").answer, Some(want));
    d.advance(3 * DAY);
    let r = read().await.expect("expired");
    assert_eq!((r.request.status, r.request.expired, r.answer), (Status::Answered, true, None));
    assert_eq!(api.result(&k(0), NOBODY).await, Err(Error::NotFound));
    assert_eq!(api.result(&k(0), &answer).await, Err(Error::NotFound), "not by the answer id");
}

#[tokio::test]
async fn an_answer_can_lack_text_or_json() {
    let d = FakeDoor::start().await;
    let api = api(&d);
    for (idem, text, json) in [("a", Some("Five."), None), ("b", None, Some(json!([5])))] {
        let (id, _) = submit(&d, idem, "x").await.expect("submit");
        d.answer_with(&id, text, json.clone());
        let a = api.result(&k(0), &id).await.expect("result").answer.expect("answer");
        assert_eq!((a.text.as_ref().map(Private::expose), a.has_json), (text, json.is_some()));
    }
}

#[tokio::test]
async fn a_displaced_answer_opens_the_request_until_the_next() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let api = api(&d);
    let first = d.answer(&id);
    api.confirm(&k(0), &first).await.expect("confirm");
    d.displace(&id);
    let r = api.result(&k(0), &id).await.expect("result");
    assert_eq!((r.request.status, r.answer), (Status::Open, None));
    assert!(api.queue(&k(0)).await.expect("queue").entries.is_empty());
    assert_eq!(api.confirm(&k(0), &first).await, Err(Error::NotFound), "it no longer holds");
    let second = d.answer_with(&id, Some("Six."), None);
    let a = api.result(&k(0), &id).await.expect("result").answer.expect("answer");
    assert_eq!((a.id.as_str(), a.replaces), (second.as_str(), vec![first.clone()]));
    let q = api.queue(&k(0)).await.expect("queue");
    assert!(matches!(&q.entries[..], [Entry::Answer { answer_id, .. }] if *answer_id == second));
    d.displace(&id);
    d.answer_as(&id, &first, Some("Five."), None);
    let a = api.result(&k(0), &id).await.expect("result").answer.expect("answer");
    assert_eq!((a.id, a.replaces), (first, vec![second]));
}

#[tokio::test]
async fn a_withdrawal_waits_for_the_members_and_loses_to_an_answer() {
    let d = FakeDoor::start().await;
    let (a, _) = submit(&d, "a", "x").await.expect("submit");
    let (b, _) = submit(&d, "b", "x").await.expect("submit");
    let cancel = |id: &str| Request::post(format!("/v1/requests/{id}/cancel"), "");
    let api = api(&d);
    for id in [&a, &b] {
        assert_eq!(raw(&d, cancel(id)).await.0, 200);
        let s = api.status(&k(0), id).await.expect("status");
        assert_eq!((s.status, s.poll_after), (Status::CancelRequested, Some(Duration::from_secs(10))));
    }
    d.withdraw(&a);
    d.answer(&b);
    assert_eq!(raw(&d, cancel(&a)).await.0, 200, "twice does no harm");
    assert_eq!(api.status(&k(0), &a).await.expect("status").status, Status::Withdrawn);
    assert_eq!(api.result(&k(0), &a).await.expect("result").answer, None);
    assert_eq!(api.status(&k(0), &b).await.expect("status").status, Status::Answered);
    assert_eq!(api.queue(&k(0)).await.expect("queue").entries.len(), 1);
    d.advance(3 * DAY);
    let s = api.status(&k(0), &a).await.expect("status");
    assert_eq!((s.status, s.expired), (Status::Withdrawn, true));
    assert_eq!(raw(&d, cancel(NOBODY)).await.0, 404);
    assert_eq!(raw(&d, Request::get(format!("/v1/requests/{a}/cancel"))).await.0, 405);
}

#[tokio::test]
async fn a_message_is_read_by_its_own_id() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let api = api(&d);
    let named = d.message_with(Some(&id), Some("Tomorrow."), None);
    let want = DaoMessage { id: named.clone(), about: Some(id.clone()), text: Some(Private::new("Tomorrow.")), has_json: false };
    assert_eq!(api.message(&k(0), &named).await, Ok(want.clone()));
    let free = d.message_with(None, None, Some(json!({"n": 1})));
    let bare = DaoMessage { id: free.clone(), about: None, text: None, has_json: true };
    assert_eq!(api.message(&k(0), &free).await, Ok(bare));
    api.confirm(&k(0), &named).await.expect("confirm");
    assert_eq!(api.message(&k(0), &named).await, Ok(want), "still readable");
    for wrong in [id.as_str(), NOBODY, "../queue"] {
        assert_eq!(api.message(&k(0), wrong).await, Err(Error::NotFound));
    }
    assert_eq!(api.result(&k(0), &named).await, Err(Error::NotFound), "a message is no request");
    d.advance(3 * DAY);
    assert_eq!(api.message(&k(0), &named).await, Err(Error::NotFound));
}

#[tokio::test]
async fn results_and_messages_count_as_polls_and_stop_with_the_rest() {
    let d = FakeDoor::start().await;
    let (id, _) = submit(&d, "a", "x").await.expect("submit");
    let message = d.message(None);
    let api = api(&d);
    d.set_limits(Limits { polls_per_minute: 2, ..Limits::default() });
    api.result(&k(0), &id).await.expect("one");
    api.message(&k(0), &message).await.expect("two");
    assert!(matches!(api.result(&k(0), &id).await, Err(Error::RateLimited(_))));
    assert!(matches!(api.message(&k(0), &message).await, Err(Error::RateLimited(_))));
    d.advance(Duration::from_secs(60));
    d.set_mode(Mode::Paused);
    api.result(&k(0), &id).await.expect("only submits are paused");
    d.set_mode(Mode::Off);
    assert!(matches!(api.message(&k(0), &message).await, Err(Error::Paused(_))));
}

#[tokio::test]
async fn a_result_or_message_that_does_not_fit_is_a_doubt() {
    let d = FakeDoor::start().await;
    let (id, other) = ("a".repeat(64), "c".repeat(64));
    let answered = |more: Value| {
        let mut v = json!({"id": id, "status": "answered", "answer_id": other, "text": "Five."});
        v.as_object_mut().expect("object").extend(more.as_object().expect("object").clone());
        v
    };
    let results = [
        answered(json!({"id": other})),
        answered(json!({"answer_id": null})),
        answered(json!({"answer_id": "../confirm"})),
        answered(json!({"text": null})),
        answered(json!({"text": 5})),
        answered(json!({"replaces": ["x"]})),
        json!([id, "answered", null, null, false]),
    ];
    let say = |route, body: &Value| {
        d.fault(route, Fault::Before(Break::Reply { status: 200, retry_after: None, body: body.to_string() }));
    };
    let doubt = Error::MaybeSent(Doubt::Unreadable(200));
    for body in results {
        say(Route::Result, &body);
        assert_eq!(api(&d).result(&k(0), &id).await, Err(doubt.clone()), "{body}");
    }
    say(Route::Result, &answered(json!({"mood": "good", "json": null})));
    let a = api(&d).result(&k(0), &id).await.expect("fits").answer.expect("answer");
    assert!(!a.has_json);
    let messages = [
        json!({"id": other, "text": "x"}),
        json!({"id": id}),
        json!({"id": id, "text": "x", "about": "x"}),
        json!([id, null, "x", null]),
    ];
    for body in messages {
        say(Route::Message, &body);
        assert_eq!(api(&d).message(&k(0), &id).await, Err(doubt.clone()), "{body}");
    }
}
