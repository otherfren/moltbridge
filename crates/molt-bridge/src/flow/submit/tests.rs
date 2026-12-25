use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::body::{self, report_body};
use super::decide::{Act, Now, Step, Submits};
use super::{Call, Event, Pace};
use crate::consulate::{Accepted, Doubt, Error, RequestStatus, Status};
use crate::flow::fair::Limits;
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{
    Ended, IdempotencyKey, InboxRecord, InboxState, Outcome, OutboxRecord, Part, PartMark, Private, Profile, Report,
    StoredBody, TelegramId, Unfinished, NOBODY,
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
        body: (state != InboxState::New).then(|| StoredBody { json: Private::new("{}"), key_generation: 1, maybe_taken: true }),
        request_id: (state == InboxState::Open).then(|| format!("r{id}")),
        received_at: (state == InboxState::Open).then_some(WALL - 7200),
        missing: false,
        answered: false,
        state,
        closing: None,
        ended: None,
        closed_at: None,
        report: None,
    }
}

fn who() -> Profile {
    Profile { first_name: Private::new("Aurelia"), last_name: None, username: None }
}

// --- body ---

/// The request that a message of this chat became, or that it answered. Of several
/// versions the newest before `m`; refused ones never became a request.
fn request_of<'a>(
    m: &InboxRecord,
    message_id: i64,
    inbox: &'a [InboxRecord],
    outbox: &'a [OutboxRecord],
) -> Option<&'a str> {
    let earlier = inbox.iter().filter(|o| o.chat_id == m.chat_id && o.message_id == message_id && o.seq < m.seq);
    let newest = earlier.filter(|o| o.request_id.is_some()).max_by_key(|o| o.seq);
    let sent = PartMark::Sent { message_id: Some(message_id) };
    let answer = || outbox.iter().find(|o| o.chat_id == m.chat_id && o.parts.iter().any(|p| p.mark == sent));
    newest.and_then(|o| o.request_id.as_deref()).or_else(|| answer().map(|o| o.request_id.as_str()))
}

fn build(m: &InboxRecord, who: &Profile, inbox: &[InboxRecord], outbox: &[OutboxRecord]) -> Private {
    let request = |id| request_of(m, id, inbox, outbox);
    body::build(m, who, m.edit_date.and_then(|_| request(m.message_id)), m.reply_to.and_then(request))
}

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
        is_answer: true,
        parts: vec![part(76), part(77)],
        holds: true,
        signs: 0,
        confirmed: false,
        reported: false,
        told: false,
    };
    let outbox = [answer(6, "of another customer"), answer(5, "answered")];
    assert_eq!(details(&reply(77), &inbox, &outbox)["reply_to"], "answered");
}

#[test]
fn a_report_names_the_answer_and_no_customer() {
    let report = |outcome, is_answer| Report { outcome, request_id: "r7".into(), answer_id: Some("a7".into()), is_answer };
    let m = InboxRecord { chat_id: NOBODY, text: None, report: Some(report(Outcome::Uncertain, true)), ..msg(0, 1, InboxState::New) };
    let body = |m: &InboxRecord| -> Value { serde_json::from_str(report_body(m).expect("a report").expose()).expect("json") };
    let want = json!({"idempotency_key": "tg1:0-1", "json": {
        "v": 1, "source": "telegram", "kind": "delivery", "outcome": "uncertain", "request": "r7", "answer": "a7",
    }});
    assert_eq!(body(&m), want);
    let m = InboxRecord { report: Some(report(Outcome::Failed, false)), ..m };
    let want = json!({"idempotency_key": "tg1:0-1", "json": {
        "v": 1, "source": "telegram", "kind": "delivery", "outcome": "failed", "request": "r7", "message": "a7",
    }});
    assert_eq!(body(&m), want);
    let expired = Report { answer_id: None, ..report(Outcome::Expired, true) };
    let want = json!({"idempotency_key": "tg1:0-1", "json": {
        "v": 1, "source": "telegram", "kind": "delivery", "outcome": "expired", "request": "r7",
    }});
    assert_eq!(body(&InboxRecord { report: Some(expired), ..m }), want);
    assert_eq!(report_body(&msg(5, 1, InboxState::New)), None);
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

pub(crate) fn check_decisions(s: &crate::store::Store) {
    let now = super::run::now();
    let active = s.customers().expect("customers").into_iter()
        .filter(|c| c.state == crate::store::CustomerState::Active).map(|c| c.user_id).collect();
    let decide = |rows: &[Unfinished], recent: &[(TelegramId, i64)]| {
        let mut submits = Submits::new(Limits::default(), Pace::default());
        let gate = Gate::new(60).expect("gate");
        match submits.next(rows, recent, &active, &gate, now) {
            Step::Submit(i) => Step::Submit(rows[i].seq as usize),
            Step::Ask(i) => Step::Ask(rows[i].seq as usize),
            wait => wait,
        }
    };
    let (rows, recent) = s.submissions().expect("index");
    let inbox = s.inbox().expect("inbox");
    let full: Vec<_> = inbox.iter().map(Unfinished::from).collect();
    assert_eq!(decide(&rows, &recent), decide(&full, &[]));
    let outbox = s.outbox().expect("outbox");
    for m in inbox.iter().filter(|m| m.report.is_none()) {
        for id in [Some(m.message_id), m.reply_to].into_iter().flatten() {
            assert_eq!(s.request_of(m, id).expect("refs").as_deref(), request_of(m, id, &inbox, &outbox));
        }
    }
}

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
        let rows: Vec<_> = inbox.iter().map(Unfinished::from).collect();
        self.submits.next(&rows, &[], &self.active, &self.gate, self.now)
    }
    fn submitted(&mut self, inbox: &[InboxRecord], i: usize, result: Result<Accepted, Error>) -> (Act, Event) {
        let pass = self.gate.enter(self.current, self.now.mono).expect("free");
        let rows: Vec<_> = inbox.iter().map(Unfinished::from).collect();
        self.submits.submitted((&rows[i], 1), result, &pass, &rows, self.now)
    }
    fn asked(&mut self, m: &InboxRecord, result: Result<RequestStatus, Error>) -> (Act, Option<Event>) {
        let pass = self.gate.enter(self.current, self.now.mono).expect("free");
        self.submits.asked(&Unfinished::from(m), result, &pass, self.now)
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
    assert_eq!(d.next(&still), Step::Ask(2), "due as well, and its turn");
    d.asked(&still[2], Ok(is(Status::Open)));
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
    assert_eq!(d.asked(&inbox[0], Ok(is(Status::Answered))), (Act::Known { answered: true }, Some(Event::Answered { key })));
    let stored = InboxRecord { answered: true, ..inbox[0].clone() };
    assert_eq!(d.asked(&stored, Ok(is(Status::Answered))), (Act::None, None), "said once");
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
        assert!(!matches!(d.next(&inbox), Step::Wait(_)));
    }
}

#[test]
fn final_refusals_end_the_message() {
    let ends = [(Error::TooLarge, Ended::TooLarge), (Error::BadRequest, Ended::BadRequest), (Error::Conflict, Ended::Conflict)];
    for (error, why) in ends {
        let mut d = desk();
        let mut inbox = [msg(1, 1, New), msg(1, 2, New)];
        let key = inbox[0].key.clone();
        assert_eq!(d.submitted(&inbox, 0, Err(error)), (Act::End(why), Event::Ended { key, why }));
        inbox[0].state = InboxState::Closed;
        assert_eq!(d.next(&inbox), Step::Submit(1), "the later message is not blocked");
    }
}

#[test]
fn a_malformed_repeat_may_only_be_an_incomplete_one() {
    let key = msg(1, 1, New).key;
    let undecided = (Act::Undecided, Event::Undecided { key: key.clone() });
    assert_eq!(desk().submitted(&[msg(1, 1, Submitting)], 0, Err(Error::BadRequest)), undecided);
    // the door took these very bytes once
    let again = Event::Failed { call: Call::Submit, error: Error::BadRequest, pause: SECOND };
    assert_eq!(desk().submitted(&[missing(1, 1, Submitting)], 0, Err(Error::BadRequest)), (Act::None, again));
    let ended = (Act::End(Ended::BadRequest), Event::Ended { key, why: Ended::BadRequest });
    for m in [msg(1, 1, New), refused(1, 1)] {
        assert_eq!(desk().submitted(&[m], 0, Err(Error::BadRequest)), ended);
    }
}

/// Every try so far was refused for certain.
fn refused(who: i64, id: i64) -> InboxRecord {
    let body = StoredBody { json: Private::new("{}"), key_generation: 1, maybe_taken: false };
    InboxRecord { body: Some(body), ..msg(who, id, Submitting) }
}

/// The door did not know it, whatever happened since.
fn missing(who: i64, id: i64, state: InboxState) -> InboxRecord {
    InboxRecord { missing: true, request_id: Some(format!("r{id}")), ..msg(who, id, state) }
}

#[test]
fn a_refused_key_is_replaced_only_when_nothing_can_be_doubled() {
    let key = msg(1, 1, New).key;
    let stops = Event::KeyRefused { generation: 1 };
    for (m, act) in [
        (msg(1, 1, New), Act::NotTaken),
        (refused(1, 1), Act::NotTaken),
        (msg(1, 1, Submitting), Act::None),
        (missing(1, 1, Submitting), Act::None),
    ] {
        let mut d = desk();
        assert_eq!(d.submitted(&[m], 0, Err(Error::InvalidKey)), (act, stops.clone()));
        assert!(d.gate.refused_until(1, d.now.mono).is_some());
    }
    for (m, act, event) in [
        (refused(1, 1), Act::Rekey, Event::Rekeyed { key: key.clone(), generation: 3 }),
        (msg(1, 1, Submitting), Act::Undecided, Event::Undecided { key: key.clone() }),
        (missing(1, 1, Submitting), Act::End(Ended::Lost), Event::Ended { key: key.clone(), why: Ended::Lost }),
    ] {
        let mut d = Desk { current: 3, ..desk() };
        assert_eq!(d.submitted(&[m], 0, Err(Error::InvalidKey)), (act, event));
        assert!(d.gate.refused_until(3, d.now.mono).is_none());
    }
    let mut d = Desk { current: 3, ..desk() };
    let (act, event) = d.asked(&msg(1, 1, Open), Err(Error::InvalidKey));
    assert_eq!((act, event), (Act::None, Some(Event::KeyRefused { generation: 3 })));
    assert!(d.gate.refused_until(3, d.now.mono).is_some());
}

#[test]
fn only_a_certain_refusal_of_a_first_try_is_one() {
    let certain = [
        closed(), Error::Forbidden, Error::NotFound, Error::LimitOpen, Error::RateLimited(SECOND), Error::Paused(SECOND),
    ];
    // these say nothing about a request the door may have
    let open = [
        Error::Busy(SECOND), Error::NotSynced(SECOND), Error::MaybeSent(Doubt::Unreadable(502)),
        Error::Unknown { status: 418, code: "other", retry_after: None },
    ];
    for (errors, act) in [(&certain[..], Act::NotTaken), (&open[..], Act::None)] {
        for error in errors {
            for m in [msg(1, 1, New), refused(1, 1)] {
                assert_eq!(desk().submitted(&[m], 0, Err(error.clone())).0, act, "{error}");
            }
            for m in [msg(1, 1, Submitting), missing(1, 1, Submitting)] {
                assert_eq!(desk().submitted(&[m], 0, Err(error.clone())).0, Act::None, "{error}: maybe taken before");
            }
        }
    }
}

#[test]
fn what_was_refused_for_certain_waits_like_a_new_message() {
    let mut d = desk();
    let inbox = [refused(1, 1), msg(2, 2, New)];
    assert_eq!(d.next(&inbox), Step::Submit(0));
    d.active.remove(&TelegramId(1));
    assert_eq!(d.next(&inbox), Step::Submit(1));
    assert_eq!(d.next(&[msg(1, 1, Submitting)]), Step::Submit(0), "maybe taken: the outcome must be known");
}

#[test]
fn an_undecided_message_holds_back_its_customer_only() {
    let mut d = desk();
    d.submits = Submits::new(Limits { open: 2, ..Limits::default() }, Pace::default());
    let inbox = [msg(1, 1, InboxState::Undecided), msg(1, 2, New), msg(2, 3, New)];
    assert_eq!(d.next(&inbox), Step::Submit(2));
    assert_eq!(d.waits(&inbox[..2]), None);
}

#[test]
fn submits_and_polls_take_turns() {
    let mut d = desk();
    // refused for good one after the other, so no limit ever holds them
    let mut inbox: Vec<InboxRecord> = (1..=20).map(|i| msg(1, i, New)).collect();
    inbox.extend((21..=24).map(|i| msg(i, i, Open)));
    let mut steps = Vec::new();
    for _ in 0..8 {
        match d.next(&inbox) {
            Step::Submit(i) => {
                d.submitted(&inbox, i, Err(Error::TooLarge));
                inbox[i].state = InboxState::Closed;
                steps.push('s');
            }
            Step::Ask(i) => {
                d.asked(&inbox[i], Ok(is(Status::Open)));
                steps.push('a');
            }
            Step::Wait(_) => panic!("both are waiting"),
        }
    }
    assert_eq!(String::from_iter(steps), "sasasasa");
    assert!(matches!(d.next(&inbox), Step::Submit(_)), "nothing left to ask");
}

#[test]
fn what_the_door_took_is_followed() {
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    let taken = |request| Ok(Accepted { request, created: true });
    let (act, _) = d.submitted(&inbox, 0, taken(is(Status::Open)));
    assert_eq!(act, Act::Accept { request_id: "r".into(), received_at: WALL, answered: false, then: None });
    assert_eq!(d.waits(&[msg(1, 1, Open)]), Some(60));
    // a clock ahead of ours, or none at all
    for received_at in [Some(WALL + 99), None] {
        let (act, _) = d.submitted(&inbox, 0, taken(RequestStatus { received_at, ..is(Status::Open) }));
        assert_eq!(act, Act::Accept { request_id: "r".into(), received_at: WALL, answered: false, then: None });
    }
    let (act, _) = d.submitted(&inbox, 0, taken(is(Status::Answered)));
    assert!(matches!(act, Act::Accept { answered: true, then: None, .. }));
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
        let mut d = desk();
        assert_eq!(d.asked(&m, Ok(status)), want);
        assert_eq!(d.waits(&[m]), Some(600), "an answer on the shelf may keep it open");
    }
    for (status, secs) in [(Status::Open, 60), (Status::CancelRequested, 60), (Status::Other, 60), (Status::Answered, 600)] {
        let mut d = desk();
        let m = InboxRecord { answered: status == Status::Answered, ..msg(1, 1, Open) };
        assert_eq!(d.asked(&m, Ok(is(status))).0, Act::None);
        assert_eq!(d.waits(&[m]), Some(secs), "{status:?}");
    }
    // stored whenever it changes
    let act = |answered, status| desk().asked(&InboxRecord { answered, ..msg(1, 1, Open) }, Ok(is(status))).0;
    assert_eq!(act(false, Status::Answered), Act::Known { answered: true });
    assert_eq!(act(true, Status::Open), Act::Known { answered: false });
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
    assert_eq!(d.waits(&inbox), Some(600), "asked again after ten minutes");
    for error in [Error::NotSynced(20 * SECOND), Error::MaybeSent(Doubt::Unreadable(200)), Error::BadRequest, Error::Conflict] {
        let mut d = desk();
        let (act, _) = d.asked(&inbox[0], Err(error));
        assert_eq!(act, Act::None);
        assert_eq!(d.next(&inbox[..2]), Step::Ask(1));
    }
}

#[test]
fn a_request_the_door_does_not_know_is_sent_once_more() {
    let key = msg(1, 1, New).key;
    // each step as after a restart: the record says it all
    let known = msg(1, 1, Open);
    let want = (Act::Reopen, Some(Event::Missing { key: key.clone() }));
    assert_eq!(desk().asked(&known, Err(Error::NotFound)), want);
    let lost = (Act::End(Ended::Lost), Some(Event::Ended { key: key.clone(), why: Ended::Lost }));
    let again = missing(1, 1, Open);
    assert_eq!(desk().asked(&again, Err(Error::NotFound)), lost);
    assert_eq!(desk().asked(&again, Ok(is(Status::Open))), (Act::Known { answered: false }, None));
    assert_eq!(desk().asked(&again, Ok(is(Status::Answered))), (Act::Known { answered: true }, Some(Event::Answered { key })));
    assert_eq!(desk().asked(&known, Ok(is(Status::Open))), (Act::None, None));
}

#[test]
fn a_repeated_request_is_looked_at_before_all_else() {
    let mut d = desk();
    let sent = [msg(2, 1, New), missing(1, 2, Submitting), msg(3, 3, Open)];
    let taken = Accepted { request: is(Status::Open), created: false };
    d.submitted(&sent, 1, Ok(taken));
    let inbox = [msg(2, 1, New), msg(3, 3, Open), missing(1, 2, Open)];
    assert_eq!(d.next(&inbox), Step::Ask(2));
    d.asked(&inbox[1], Ok(is(Status::Open)));
    assert_eq!(d.next(&inbox), Step::Ask(2), "even out of turn");
    assert_eq!(desk().next(&inbox), Step::Ask(2), "after a restart too");
    d.asked(&inbox[2], Err(Error::NotSynced(9 * SECOND)));
    assert_eq!(d.next(&inbox), Step::Submit(0), "but nobody waits for it");
}

#[test]
fn a_missing_request_that_cannot_be_read_takes_its_turn_with_the_others() {
    let mut d = desk();
    let inbox = [missing(1, 1, Open), msg(2, 2, Open), msg(3, 3, Open), msg(4, 4, New)];
    let mut steps = Vec::new();
    for _ in 0..6 {
        d.pass(SECOND);
        match d.next(&inbox) {
            Step::Ask(i) => {
                let result = if i == 0 { Err(Error::NotSynced(Duration::ZERO)) } else { Ok(is(Status::Open)) };
                d.asked(&inbox[i], result);
                steps.push(i);
            }
            Step::Submit(i) => {
                d.submitted(&inbox, i, Err(Error::LimitOpen));
                steps.push(i);
            }
            Step::Wait(_) => {}
        }
    }
    assert_eq!(steps[..4], [0, 3, 1, 2]);
}

/// What changes between the choice of a message and its submit.
#[cfg(feature = "testing")]
mod in_between {
    use std::sync::Arc;

    use super::super::Submitter;
    use super::*;
    use crate::consulate::Api;
    use crate::net::{Client, Dialer};
    use crate::store::{create_key_file, Bot, Customer, CustomerState, NewMessage, Store};
    use crate::testing::door::{key, FakeDoor};

    const WHO: TelegramId = TelegramId(1);

    /// Submits the only message as it was before `change`. Returns the calls and the state.
    async fn submit(
        before: impl Fn(&Store, &IdempotencyKey), change: impl Fn(&Store, &IdempotencyKey),
    ) -> crate::store::Result<(usize, InboxState)> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let key_file = tmp.path().join("bridge.key");
        create_key_file(&key_file).expect("key file");
        let store = Arc::new(Store::create(&tmp.path().join("data"), &key_file).expect("create"));
        store.set_bot(&Bot { id: 42, token: Private::new("42:x") }).expect("bot");
        store.add_door_key(&Private::new(key(0))).expect("key");
        store.add_customer(&Customer { user_id: WHO, profile: who(), state: CustomerState::Active }).expect("customer");
        let m = NewMessage {
            update_id: 1,
            chat_id: WHO,
            message_id: 1,
            date: WALL,
            edit_date: None,
            reply_to: None,
            text: Some(Private::new("hi")),
            omitted: None,
        };
        store.commit_batch(2, &[m]).expect("batch");
        let id = store.inbox().expect("inbox")[0].key.clone();
        let door = FakeDoor::start().await;
        let api = Api::new(Client::new(&door.origin(), Dialer::loopback()).expect("client"));
        let gate = Arc::new(Gate::new(60).expect("gate"));
        let submitter = Submitter::new(Arc::new(api), store.clone(), gate.clone(), Limits::default(), Pace::default());
        before(&store, &id);
        let seen = submitter.read().expect("read");
        change(&store, &id);
        let mut submits = Submits::new(Limits::default(), Pace::default());
        let pass = gate.enter(seen.key.as_ref().expect("key").generation, Instant::now()).expect("free");
        submitter.submit(&seen, &seen.inbox[0], &pass, &mut submits, &mut |_| {}).await?;
        Ok((door.calls().len(), store.inbox().expect("inbox")[0].state))
    }

    fn refused(s: &Store, id: &IdempotencyKey) {
        assert!(s.store_body(id, &Private::new("{}"), 1).expect("body"));
        s.not_taken(id).expect("refused");
    }

    fn block(s: &Store, _: &IdempotencyKey) {
        s.set_customer_state(WHO, CustomerState::Blocked).expect("block");
    }

    fn close(s: &Store, id: &IdempotencyKey) {
        assert!(s.close_request(id, Ended::Withdrawn).expect("close"));
    }

    #[tokio::test]
    async fn a_wrong_index_stops_the_submitter() {
        let change = |s: &Store, _: &IdempotencyKey| s.change_index_date();
        let err = submit(change, |_, _| {}).await.expect_err("wrong index");
        assert!(matches!(err, crate::store::Error::Inconsistent));
    }

    #[tokio::test]
    async fn a_blocked_customer_is_not_sent() {
        assert_eq!(submit(|_, _| {}, block).await.expect("blocked"), (0, New));
        assert_eq!(submit(refused, block).await.expect("blocked"), (0, Submitting));
    }

    #[tokio::test]
    async fn a_closed_message_is_not_sent() {
        assert_eq!(submit(|_, _| {}, close).await.expect("closed"), (0, InboxState::Closed));
        assert_eq!(submit(refused, close).await.expect("closed"), (0, InboxState::Closed));
    }
}

#[test]
fn no_wait_is_longer_than_an_hour_or_an_overflow() {
    let mut d = desk();
    let inbox = [msg(1, 1, Submitting)];
    d.submitted(&inbox, 0, Err(Error::RateLimited(Duration::MAX)));
    assert_eq!(d.waits(&inbox), Some(3600));
    let mut d = desk();
    d.submitted(&inbox, 0, Err(Error::Paused(3600 * SECOND)));
    assert_eq!(d.waits(&inbox), Some(600));
    let mut d = desk();
    d.submitted(&inbox, 0, Err(Error::Busy(Duration::MAX)));
    assert_eq!(d.waits(&inbox), Some(3600));
    let mut d = desk();
    let open = [msg(1, 1, Open)];
    d.asked(&open[0], Ok(RequestStatus { poll_after: Some(Duration::MAX), ..is(Status::Open) }));
    assert_eq!(d.waits(&open), Some(3600));
}
