use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::body::build;
use super::decide::{Act, Now, Step, Submits};
use super::{Call, Event, Pace};
use crate::consulate::{Accepted, Doubt, Error, RequestStatus, Status};
use crate::flow::fair::Limits;
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{
    Ended, IdempotencyKey, InboxRecord, InboxState, OutboxRecord, Part, PartMark, Private, Profile, StoredBody,
    TelegramId,
};

const WALL: i64 = 1_790_000_000;

fn key(name: &str) -> IdempotencyKey {
    serde_json::from_value(json!(name)).expect("key")
}

/// Message `id` of customer `who`; the ids also give the order.
fn msg(who: i64, id: i64, state: InboxState) -> InboxRecord {
    InboxRecord {
        seq: id.unsigned_abs(),
        key: key(&format!("tg1:{who}-{id}")),
        chat_id: TelegramId(who),
        message_id: id,
        date: WALL - 500,
        edit_date: None,
        reply_to: None,
        text: Some(Private::new("hi")),
        omitted: None,
        body: Some(StoredBody { json: Private::new("{}"), key_generation: 1 }),
        request_id: (state == InboxState::Open).then(|| format!("r{id}")),
        received_at: (state == InboxState::Open).then_some(WALL - 7200),
        state,
        ended: None,
    }
}

fn who() -> Profile {
    Profile { first_name: Private::new("Aurelia"), last_name: None, username: None }
}

// --- body ---

fn details(m: &InboxRecord, inbox: &[InboxRecord], outbox: &[OutboxRecord]) -> Value {
    let v: Value = serde_json::from_str(build(m, &who(), inbox, outbox).expose()).expect("json");
    v["json"].clone()
}

#[test]
fn the_body_names_what_is_known_and_nothing_else() {
    let m = msg(5, 1, InboxState::New);
    let body: Value = serde_json::from_str(build(&m, &who(), &[], &[]).expose()).expect("json");
    let want = json!({"idempotency_key": "tg1:5-1", "text": "hi", "json": {
        "v": 1, "source": "telegram", "kind": "message", "sent_at": WALL - 500,
        "customer": {"user_id": 5, "first_name": "Aurelia"},
    }});
    assert_eq!(body, want);
    let photo = InboxRecord { text: None, omitted: Some("photo".into()), edit_date: Some(WALL), ..m };
    let full = Profile { last_name: Some(Private::new("Q")), username: Some(Private::new("a_q")), ..who() };
    let body: Value = serde_json::from_str(build(&photo, &full, &[], &[]).expose()).expect("json");
    let want = json!({"idempotency_key": "tg1:5-1", "json": {
        "v": 1, "source": "telegram", "kind": "edit", "sent_at": WALL, "omitted": "photo",
        "customer": {"user_id": 5, "first_name": "Aurelia", "last_name": "Q", "username": "a_q"},
    }});
    assert_eq!(body, want);
}

#[test]
fn an_edit_and_a_reply_name_the_newest_request_before_them() {
    let version = |seq, state| InboxRecord { seq, message_id: 1, request_id: None, ..msg(5, seq as i64, state) };
    let with_id = |seq, id: &str| InboxRecord { request_id: Some(id.into()), ..version(seq, InboxState::Closed) };
    let inbox = [
        with_id(1, "first"),
        with_id(2, "second"),
        // refused by the door, so it is no request
        version(3, InboxState::Closed),
        InboxRecord { chat_id: TelegramId(6), ..with_id(4, "of another customer") },
        with_id(9, "later"),
    ];
    let edit = InboxRecord { edit_date: Some(WALL), ..version(5, InboxState::New) };
    assert_eq!(details(&edit, &inbox, &[])["edits"], "second");
    let reply = |to| InboxRecord { reply_to: Some(to), ..msg(5, 6, InboxState::New) };
    let d = details(&reply(1), &inbox, &[]);
    assert_eq!((&d["reply_to"], d.get("edits")), (&json!("second"), None));
    assert_eq!(details(&reply(77), &inbox, &[]).get("reply_to"), None, "unknown");
    let part = |id| Part { text: None, mark: PartMark::Sent { message_id: Some(id) } };
    let answer = |chat, request: &str| OutboxRecord {
        seq: 1,
        id: "a".into(),
        request_id: request.into(),
        chat_id: TelegramId(chat),
        parts: vec![part(76), part(77)],
    };
    let outbox = [answer(6, "of another customer"), answer(5, "answered")];
    assert_eq!(details(&reply(77), &inbox, &outbox)["reply_to"], "answered");
}

// --- decisions ---

struct Desk {
    submits: Submits,
    gate: Gate,
    active: HashSet<TelegramId>,
    now: Now,
    current: u32,
}

const SECOND: Duration = Duration::from_secs(1);

fn desk() -> Desk {
    let limits = Limits { open: 100, per_minute: 100, per_hour: 400, polls_per_minute: 60 };
    Desk {
        submits: Submits::new(limits, Pace::default()),
        gate: Gate::new(60).expect("gate"),
        active: (1..100).map(TelegramId).collect(),
        now: Now { wall: WALL, mono: Instant::now() },
        current: 1,
    }
}

impl Desk {
    fn next(&mut self, inbox: &[InboxRecord]) -> Step {
        self.submits.next(inbox, &self.active, &self.gate, self.now)
    }
    fn submitted(&mut self, inbox: &[InboxRecord], i: usize, result: Result<Accepted, Error>) -> (Act, Event) {
        self.submits.submitted((&inbox[i], 1), result, (&self.gate, self.current), inbox, self.now)
    }
    fn asked(&mut self, m: &InboxRecord, result: Result<RequestStatus, Error>) -> (Act, Option<Event>) {
        self.submits.asked(m, result, (&self.gate, self.current), self.now)
    }
    fn pass(&mut self, by: Duration) {
        self.now.mono += by;
        self.now.wall += by.as_secs() as i64;
    }
    /// Seconds until the step after a wait.
    fn waits(&mut self, inbox: &[InboxRecord]) -> Option<u64> {
        match self.next(inbox) {
            Step::Wait(until) => until.map(|t| (t - self.now.mono).as_secs()),
            other => panic!("no wait: {other:?}"),
        }
    }
}

fn is(status: Status) -> RequestStatus {
    let poll_after = (status == Status::Open).then_some(60 * SECOND);
    RequestStatus { id: "r".into(), status, received_at: Some(WALL), poll_after, expired: false }
}

fn closed() -> Error {
    Error::NotSent(net::Error { host: "127.0.0.1".into(), kind: Kind::Connect })
}

use InboxState::{New, Open, Submitting};

#[test]
fn a_rate_limit_and_a_pause_hold_every_submit_but_no_poll() {
    for error in [Error::RateLimited(37 * SECOND), Error::Paused(37 * SECOND)] {
        let mut d = desk();
        let inbox = [msg(1, 1, Submitting), msg(2, 2, New), msg(3, 3, Open)];
        assert_eq!(d.next(&inbox), Step::Submit(0));
        let (act, event) = d.submitted(&inbox, 0, Err(error.clone()));
        assert_eq!((act, event), (Act::None, Event::Failed { call: Call::Submit, error, pause: 37 * SECOND }));
        assert_eq!(d.next(&inbox), Step::Ask(2));
        d.asked(&inbox[2], Ok(is(Status::Open)));
        assert_eq!(d.waits(&inbox), Some(37));
        d.pass(37 * SECOND);
        assert_eq!(d.next(&inbox), Step::Submit(1), "the other customer's turn");
    }
}

#[test]
fn a_full_key_waits_a_minute_or_for_the_end_of_a_request() {
    let mut d = desk();
    let mut inbox = [msg(1, 1, Submitting), msg(2, 2, New), msg(3, 3, Open)];
    d.asked(&inbox[2], Ok(is(Status::Open)));
    d.submitted(&inbox, 0, Err(Error::LimitOpen));
    assert_eq!(d.waits(&inbox), Some(60));
    let still = inbox.clone();
    inbox[2].state = InboxState::Closed;
    assert_eq!(d.next(&inbox), Step::Submit(1));
    d.asked(&still[2], Ok(is(Status::Open)));
    d.submitted(&still, 0, Err(Error::LimitOpen));
    d.pass(59 * SECOND);
    assert_eq!(d.waits(&still), Some(1));
    d.pass(SECOND);
    assert!(matches!(d.next(&still), Step::Submit(_)));
}

#[test]
fn an_answer_seen_by_a_poll_makes_room() {
    let mut d = desk();
    let inbox = [msg(1, 1, Open), msg(1, 2, Open), msg(1, 3, New)];
    d.asked(&inbox[0], Ok(is(Status::Open)));
    d.asked(&inbox[1], Ok(is(Status::Open)));
    assert_eq!(d.waits(&inbox), Some(60));
    let key = inbox[0].key.clone();
    assert_eq!(d.asked(&inbox[0], Ok(is(Status::Answered))), (Act::None, Some(Event::Answered { key })));
    assert_eq!(d.asked(&inbox[0], Ok(is(Status::Answered))), (Act::None, None), "said once");
    assert_eq!(d.next(&inbox), Step::Submit(2));
}

#[test]
fn a_doubt_concerns_one_message_and_doubles_its_pause() {
    let doubts: [(Error, [u64; 3]); 5] = [
        (Error::MaybeSent(Doubt::Unreadable(502)), [1, 2, 4]),
        (Error::Busy(10 * SECOND), [10, 10, 10]),
        (Error::NotSynced(3 * SECOND), [3, 3, 4]),
        (Error::Unknown { status: 418, code: "other", retry_after: None }, [1, 2, 4]),
        (Error::Unknown { status: 503, code: "bad_request", retry_after: Some(9 * SECOND) }, [9, 9, 9]),
    ];
    for (error, pauses) in doubts {
        let mut d = desk();
        let inbox = [msg(1, 1, Submitting), msg(1, 2, New), msg(2, 3, New)];
        for pause in pauses {
            assert!(matches!(d.next(&inbox), Step::Submit(0 | 2)), "{error}");
            let (act, _) = d.submitted(&inbox, 0, Err(error.clone()));
            assert_eq!(act, Act::None);
            assert_eq!(d.next(&inbox), Step::Submit(2), "another customer goes on");
            assert_eq!(d.waits(&inbox[..2]), Some(pause), "{error}");
            d.pass(Duration::from_secs(pause));
            assert_eq!(d.next(&inbox[..2]), Step::Submit(0), "the same message first");
        }
    }
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    for _ in 0..40 {
        d.submitted(&inbox, 0, Err(Error::MaybeSent(Doubt::Unreadable(502))));
    }
    assert_eq!(d.waits(&inbox), Some(60));
}

#[test]
fn a_door_that_is_not_there_holds_all_calls() {
    for error in [closed(), Error::NotFound, Error::Forbidden] {
        let mut d = desk();
        let inbox = [msg(1, 1, Submitting), msg(2, 2, New), msg(3, 3, Open)];
        for pause in [1, 2, 4] {
            let (act, _) = d.submitted(&inbox, 0, Err(error.clone()));
            assert_eq!(act, Act::None, "{error}: the message is not to blame");
            assert_eq!(d.waits(&inbox), Some(pause), "{error}");
            assert!(d.gate.poll(Poll::Queue, d.now.mono).is_err(), "{error}");
            d.pass(Duration::from_secs(pause));
        }
        assert!(matches!(d.next(&inbox), Step::Submit(_)));
    }
}

#[test]
fn final_refusals_end_the_message() {
    let ends = [(Error::TooLarge, Ended::TooLarge), (Error::BadRequest, Ended::BadRequest), (Error::Conflict, Ended::Conflict)];
    for (error, why) in ends {
        let mut d = desk();
        let mut inbox = [msg(1, 1, Submitting), msg(1, 2, New)];
        let key = inbox[0].key.clone();
        assert_eq!(d.submitted(&inbox, 0, Err(error)), (Act::End(why), Event::Ended { key, why }));
        inbox[0].state = InboxState::Closed;
        assert_eq!(d.next(&inbox), Step::Submit(1), "the later message is not blocked");
    }
}

#[test]
fn a_refused_key_stops_or_is_replaced() {
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    assert_eq!(d.submitted(&inbox, 0, Err(Error::InvalidKey)), (Act::None, Event::KeyRefused { generation: 1 }));
    assert!(d.gate.refuses(1));
    let mut d = Desk { current: 3, ..desk() };
    let key = inbox[0].key.clone();
    let want = (Act::Rekey, Event::Rekeyed { key, generation: 3 });
    assert_eq!(d.submitted(&inbox, 0, Err(Error::InvalidKey)), want);
    assert!(!d.gate.refuses(3));
    assert_eq!(d.next(&inbox), Step::Submit(0), "at once");
    let (act, event) = d.asked(&msg(1, 1, Open), Err(Error::InvalidKey));
    assert_eq!((act, event), (Act::None, Some(Event::KeyRefused { generation: 3 })));
    assert!(d.gate.refuses(3));
}

#[test]
fn what_the_door_took_is_followed() {
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    let taken = |request| Ok(Accepted { request, created: true });
    let (act, _) = d.submitted(&inbox, 0, taken(is(Status::Open)));
    assert_eq!(act, Act::Accept { request_id: "r".into(), received_at: WALL, then: None });
    assert_eq!(d.waits(&[msg(1, 1, Open)]), Some(60));
    // a clock ahead of ours, or none at all
    for received_at in [Some(WALL + 99), None] {
        let (act, _) = d.submitted(&inbox, 0, taken(RequestStatus { received_at, ..is(Status::Open) }));
        assert_eq!(act, Act::Accept { request_id: "r".into(), received_at: WALL, then: None });
    }
    let (act, _) = d.submitted(&inbox, 0, taken(is(Status::Discarded)));
    assert!(matches!(act, Act::Accept { then: Some(Ended::Discarded), .. }), "already over");
}

#[test]
fn a_status_ends_a_request_only_when_no_answer_can_come() {
    let expired = RequestStatus { expired: true, ..is(Status::Answered) };
    for (status, why) in [
        (is(Status::Discarded), Ended::Discarded),
        (is(Status::Withdrawn), Ended::Withdrawn),
        (expired, Ended::Expired),
    ] {
        let m = msg(1, 1, Open);
        let want = (Act::End(why), Some(Event::Ended { key: m.key.clone(), why }));
        assert_eq!(desk().asked(&m, Ok(status)), want);
    }
    for (status, secs) in [(Status::Open, 60), (Status::CancelRequested, 60), (Status::Other, 60), (Status::Answered, 600)] {
        let mut d = desk();
        let m = msg(1, 1, Open);
        assert_eq!(d.asked(&m, Ok(is(status))).0, Act::None);
        assert_eq!(d.waits(&[m]), Some(secs), "{status:?}");
    }
}

#[test]
fn open_requests_are_asked_in_turn_and_below_half_the_budget() {
    let mut d = desk();
    let inbox: Vec<InboxRecord> = (1..=40).map(|i| msg(i, i, Open)).collect();
    let mut asked = Vec::new();
    while let Step::Ask(i) = d.next(&inbox) {
        d.asked(&inbox[i], Ok(is(Status::Open)));
        asked.push(i);
    }
    assert_eq!(asked, (0..29).collect::<Vec<_>>());
    d.pass(61 * SECOND);
    while let Step::Ask(i) = d.next(&inbox) {
        d.asked(&inbox[i], Ok(is(Status::Open)));
        asked.push(i);
    }
    assert_eq!(asked[29..], (29..40).chain(0..18).collect::<Vec<_>>());
}

#[test]
fn a_refused_poll_holds_all_polls_or_only_its_own() {
    let inbox = [msg(1, 1, Open), msg(2, 2, Open), msg(3, 3, New)];
    for error in [Error::RateLimited(20 * SECOND), Error::Busy(20 * SECOND)] {
        let mut d = desk();
        d.asked(&inbox[0], Err(error));
        assert_eq!(d.next(&inbox), Step::Submit(2), "submits go on");
        assert_eq!(d.waits(&inbox[..2]), Some(20));
    }
    // a status is only refused as paused when the whole Consulate is off
    let mut d = desk();
    d.asked(&inbox[0], Err(Error::Paused(3600 * SECOND)));
    assert_eq!(d.waits(&inbox), Some(3600));
    for error in [Error::NotSynced(20 * SECOND), Error::MaybeSent(Doubt::Unreadable(200)), Error::BadRequest, Error::Conflict] {
        let mut d = desk();
        let (act, _) = d.asked(&inbox[0], Err(error));
        assert_eq!(act, Act::None);
        assert_eq!(d.next(&inbox[..2]), Step::Ask(1));
    }
}

#[test]
fn a_request_the_door_does_not_know_is_sent_once_more() {
    let mut d = desk();
    let (open, again) = ([msg(1, 1, Open)], [msg(1, 1, Submitting)]);
    let key = open[0].key.clone();
    let round = |d: &mut Desk| {
        assert_eq!(d.next(&open), Step::Ask(0));
        assert_eq!(d.asked(&open[0], Err(Error::NotFound)), (Act::Reopen, Some(Event::Missing { key: key.clone() })));
        assert_eq!(d.next(&again), Step::Submit(0));
        d.submitted(&again, 0, Ok(Accepted { request: is(Status::Open), created: false }));
        assert_eq!(d.next(&open), Step::Ask(0), "looked at right away");
    };
    round(&mut d);
    d.asked(&open[0], Ok(is(Status::Open)));
    d.pass(60 * SECOND);
    round(&mut d);
    let lost = (Act::End(Ended::Lost), Some(Event::Ended { key: key.clone(), why: Ended::Lost }));
    assert_eq!(d.asked(&open[0], Err(Error::NotFound)), lost);
}

#[test]
fn no_wait_is_longer_than_an_hour_or_an_overflow() {
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    d.submitted(&inbox, 0, Err(Error::Paused(Duration::MAX)));
    assert_eq!(d.waits(&inbox), Some(3600));
    let mut d = desk();
    d.submitted(&inbox, 0, Err(Error::Busy(Duration::MAX)));
    assert_eq!(d.waits(&inbox), Some(3600));
    let mut d = desk();
    let open = [msg(1, 1, Open)];
    d.asked(&open[0], Ok(RequestStatus { poll_after: Some(Duration::MAX), ..is(Status::Open) }));
    assert_eq!(d.waits(&open), Some(3600));
}
