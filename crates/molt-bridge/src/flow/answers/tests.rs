use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::fetch::{holds, place, Fetch, Holds, Place, Step, Task};
use super::send::{Mark, Next, Sends};
use super::{Call, Event, Pace};
use crate::consulate::{Answer, Doubt, Entry, Error, Queue, RequestResult, RequestStatus, Status};
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{OutboxRecord, Part, PartMark, Private, RequestRecord, TelegramId, Unclaimed, NOBODY};
use crate::telegram;

const SECOND: Duration = Duration::from_secs(1);
const SENT: PartMark = PartMark::Sent { message_id: Some(9) };
use PartMark::{Dropped, Failed, Pending, Sending, Uncertain};

fn out(chat: i64, id: &str, marks: &[PartMark]) -> OutboxRecord {
    OutboxRecord {
        seq: 1,
        id: id.into(),
        request_id: format!("r-{id}"),
        chat_id: TelegramId(chat),
        is_answer: true,
        parts: marks.iter().map(|m| Part { text: Some(Private::new("x")), mark: *m }).collect(),
        confirmed: false,
        reported: false,
    }
}

// --- to Telegram ---

struct Post {
    sends: Sends,
    active: HashSet<TelegramId>,
    now: Instant,
}

fn post() -> Post {
    Post { sends: Sends::new(Pace::default()), active: (1..100).map(TelegramId).collect(), now: Instant::now() }
}

fn go(chat: i64, id: &str, index: usize) -> Next {
    Next::Go { id: id.into(), index, chat: TelegramId(chat) }
}

impl Post {
    fn next(&mut self, outgoing: &[OutboxRecord]) -> Next {
        self.sends.next(outgoing, &self.active, self.now)
    }
    fn begin(&mut self, chat: i64) {
        self.sends.begun(TelegramId(chat), self.now);
    }
    fn end(&mut self, chat: i64, result: Result<i64, telegram::Error>) -> Mark {
        self.sends.ended(TelegramId(chat), &result, self.now)
    }
    /// Seconds until the step after a wait.
    fn waits(&mut self, outgoing: &[OutboxRecord]) -> Option<u64> {
        match self.next(outgoing) {
            Next::Wait(until) => until.map(|t| (t - self.now).as_secs()),
            other => panic!("no wait: {other:?}"),
        }
    }
}

fn unreachable() -> telegram::Error {
    telegram::Error::NotSent(net::Error { host: "api".into(), kind: Kind::Connect })
}

#[test]
fn the_first_part_not_settled_goes_and_each_customer_keeps_the_order() {
    let mut p = post();
    assert_eq!(p.next(&[]), Next::Wait(None));
    assert_eq!(p.next(&[out(1, "a", &[SENT, Pending, Pending]), out(1, "b", &[Pending])]), go(1, "a", 1));
    assert_eq!(p.next(&[out(1, "a", &[Failed, Pending])]), go(1, "a", 1), "an operator resolved the first");
    assert_eq!(p.next(&[out(1, "a", &[SENT, Dropped]), out(1, "b", &[Pending])]), go(1, "b", 0));
    for on_its_way in [vec![Sending], vec![Uncertain, Pending]] {
        let mut all = vec![out(1, "a", &on_its_way), out(1, "b", &[Pending])];
        assert_eq!(p.next(&all), Next::Wait(None), "{on_its_way:?}");
        all.push(out(2, "c", &[Pending]));
        assert_eq!(p.next(&all), go(2, "c", 0));
    }
    // nothing of it is still to come, so nothing can overtake
    assert_eq!(p.next(&[out(1, "a", &[SENT, Uncertain]), out(1, "b", &[Pending])]), go(1, "b", 0));
}

#[test]
fn nothing_goes_to_a_customer_who_is_not_active() {
    let mut p = post();
    p.active.remove(&TelegramId(1));
    assert_eq!(p.next(&[out(1, "a", &[Pending])]), Next::Wait(None));
    assert_eq!(p.next(&[out(1, "a", &[Pending]), out(2, "b", &[Pending])]), go(2, "b", 0));
}

#[test]
fn one_message_a_second_to_each_and_one_at_a_time() {
    let mut p = post();
    let all = [out(1, "a", &[Pending, Pending]), out(2, "b", &[Pending])];
    p.begin(1);
    assert_eq!(p.next(&all), go(2, "b", 0), "a slow one holds up nobody");
    assert_eq!(p.next(&all[..1]), Next::Wait(None));
    p.now += 5 * SECOND;
    assert_eq!(p.end(1, Ok(77)), Mark::Sent(77));
    let rest = [out(1, "a", &[SENT, Pending])];
    assert_eq!(p.waits(&rest), Some(1), "from the arrival");
    p.now += SECOND;
    assert_eq!(p.next(&rest), go(1, "a", 1));
}

#[test]
fn thirty_a_second_in_all_and_the_one_waiting_longest_first() {
    let mut p = post();
    let all: Vec<OutboxRecord> = (1..=40).map(|c| out(c, &format!("a{c}"), &[Pending])).collect();
    let mut served = Vec::new();
    while let Next::Go { chat, .. } = p.next(&all) {
        p.begin(chat.0);
        p.end(chat.0, Ok(1));
        served.push(chat.0);
    }
    assert_eq!(served, (1..=30).collect::<Vec<_>>());
    assert_eq!(p.waits(&all), Some(1));
    p.now += SECOND;
    assert_eq!(p.next(&all), go(31, "a31", 0), "before the first gets a second one");
}

#[test]
fn every_outcome_of_a_send() {
    use telegram::Error as T;
    let rejected = T::Rejected { status: 400, description: "chat not found" };
    for (result, mark, wait) in [
        (Ok(5), Mark::Sent(5), 1),
        (Err(rejected), Mark::Fail { left: false }, 1),
        (Err(T::Blocked), Mark::Fail { left: true }, 1),
        (Err(T::RetryAfter(37 * SECOND)), Mark::Again(37 * SECOND), 37),
        (Err(T::RetryAfter(Duration::ZERO)), Mark::Again(SECOND), 1),
    ] {
        let mut p = post();
        p.begin(1);
        assert_eq!(p.end(1, result.clone()), mark, "{result:?}");
        assert_eq!(p.waits(&[out(1, "a", &[Pending])]), Some(wait), "{result:?}");
        assert_eq!(p.next(&[out(2, "b", &[Pending])]), go(2, "b", 0), "{result:?}: only this customer");
    }
    let mut p = post();
    p.begin(1);
    p.end(1, Err(T::RetryAfter(Duration::MAX)));
    assert_eq!(p.waits(&[out(1, "a", &[Pending])]), Some(86_400));
}

#[test]
fn without_telegram_all_wait_and_one_tries() {
    let all = [out(1, "a", &[Pending]), out(2, "b", &[Pending]), out(3, "c", &[Pending])];
    let mut p = post();
    for chat in 1..=3 {
        p.begin(chat);
    }
    // three at once are one failure
    for chat in 1..=3 {
        assert_eq!(p.end(chat, Err(unreachable())), Mark::Again(SECOND));
    }
    for pause in [1, 2, 4] {
        assert_eq!(p.waits(&all), Some(pause));
        p.now += Duration::from_secs(pause);
        let Next::Go { chat, .. } = p.next(&all) else { panic!("nobody tries") };
        p.begin(chat.0);
        assert_eq!(p.next(&all), Next::Wait(None), "the others wait for this one");
        p.end(chat.0, Err(unreachable()));
    }
    p.now += 60 * SECOND;
    p.begin(1);
    p.end(1, Ok(1));
    assert!(matches!(p.next(&all), Next::Go { .. }));
    p.begin(2);
    assert_eq!(p.next(&all), go(3, "c", 0));
    // not repeated, but the next one could meet the same trouble
    let mut p = post();
    p.begin(1);
    assert_eq!(p.end(1, Err(telegram::Error::MaybeSent(telegram::Doubt::Server(502)))), Mark::Uncertain);
    assert_eq!(p.waits(&all[1..]), Some(1));
    for error in [telegram::Error::BadToken, telegram::Error::Conflict] {
        let mut p = post();
        p.begin(1);
        let Mark::Again(pause) = p.end(1, Err(error.clone())) else { panic!("{error}: nothing was sent") };
        assert_eq!(p.waits(&all), Some(pause.as_secs()), "{error}");
    }
}

// --- from the door ---

fn answer(id: &str) -> Entry {
    Entry::Answer { request_id: format!("r-{id}"), answer_id: id.into(), available_until: None }
}

fn message(id: &str, about: Option<&str>) -> Entry {
    Entry::Message { id: id.into(), about: about.map(str::to_owned), available_until: None }
}

fn request(chat: TelegramId) -> RequestRecord {
    let key = serde_json::from_value(serde_json::json!("tg1:x")).expect("key");
    RequestRecord { request_id: "r".into(), key, chat_id: chat, message_id: 1, answers: vec![] }
}

#[test]
fn every_entry_has_its_place() {
    let r = request(TelegramId(5));
    let report = request(NOBODY);
    for entry in [answer("a"), message("a", Some("r"))] {
        let known = |marks: &[PartMark]| place(&entry, Some(&out(5, "a", marks)), Some(&r), None);
        assert_eq!(place(&entry, None, Some(&r), None), Place::Read);
        assert_eq!(place(&entry, None, None, None), Place::Unclaimed(Unclaimed::UnknownRequest));
        assert_eq!(place(&entry, None, Some(&r), Some(Unclaimed::NoText)), Place::Nothing, "read once is enough");
        // its request id was stored since
        assert_eq!(place(&entry, None, Some(&r), Some(Unclaimed::UnknownRequest)), Place::Read);
        assert_eq!(place(&entry, None, Some(&report), None), Place::Report);
        for marks in [[Pending, Pending], [SENT, Uncertain], [SENT, Failed], [SENT, SENT]] {
            assert_eq!(known(&marks), Place::Nothing, "{marks:?}");
        }
        assert_eq!(known(&[SENT, Dropped]), Place::Read, "it holds again");
        let confirmed = OutboxRecord { confirmed: true, ..out(5, "a", &[SENT]) };
        assert_eq!(place(&entry, Some(&confirmed), Some(&r), None), Place::Confirm, "the door forgot");
    }
    assert_eq!(place(&message("a", None), None, None, None), Place::Unclaimed(Unclaimed::NoRequest));
}

fn status(status: Status, expired: bool) -> RequestStatus {
    RequestStatus { id: "r".into(), status, received_at: None, poll_after: None, expired }
}

#[test]
fn an_answer_off_the_queue_holds_unless_the_door_says_otherwise() {
    let says = |s, expired, id: Option<&str>| {
        let answer = id.map(|id| Answer { id: id.into(), text: None, has_json: true, replaces: vec![] });
        holds("a", &RequestResult { request: status(s, expired), answer })
    };
    assert_eq!(says(Status::Answered, false, Some("a")), Holds::Yes);
    assert_eq!(says(Status::Answered, true, None), Holds::Yes, "only its text is deleted");
    assert_eq!(says(Status::Answered, false, Some("b")), Holds::Replaced);
    for s in [Status::Open, Status::CancelRequested, Status::Other] {
        assert_eq!(says(s, false, None), Holds::No { open: true });
    }
    for s in [Status::Discarded, Status::Withdrawn] {
        assert_eq!(says(s, false, None), Holds::No { open: false });
        assert_eq!(says(s, true, None), Holds::No { open: false });
    }
}

struct Desk {
    fetch: Fetch,
    gate: Gate,
    now: Instant,
}

fn desk() -> Desk {
    Desk { fetch: Fetch::new(Pace::default()), gate: Gate::new(60).expect("gate"), now: Instant::now() }
}

fn read(id: &str) -> Task {
    Task::Read { request_id: format!("r-{id}"), id: id.into() }
}

fn confirm(id: &str) -> Task {
    Task::Confirm { id: id.into() }
}

fn list(entries: Vec<Entry>) -> Queue {
    Queue { entries, unknown: 0, poll_after: Some(60 * SECOND) }
}

impl Desk {
    fn next(&mut self, outgoing: &[OutboxRecord]) -> Step {
        self.fetch.next(outgoing, &self.gate, self.now)
    }
    fn listed(&mut self, q: Queue, tasks: Vec<Task>, outgoing: &[OutboxRecord]) -> Option<Event> {
        self.fetch.listed(&q, tasks, outgoing, self.now)
    }
    fn failed(&mut self, call: Call, id: Option<&str>, error: Error) -> Option<Event> {
        self.fetch.failed(call, id, error, (&self.gate, 1), self.now)
    }
    fn waits(&mut self, outgoing: &[OutboxRecord]) -> Option<u64> {
        match self.next(outgoing) {
            Step::Wait(until) => until.map(|t| (t - self.now).as_secs()),
            other => panic!("no wait: {other:?}"),
        }
    }
}

#[test]
fn the_queue_is_read_then_worked_off_then_waited_for() {
    let mut d = desk();
    assert_eq!(d.next(&[]), Step::Queue);
    assert_eq!(d.listed(list(vec![answer("a"), answer("b")]), vec![read("a"), read("b")], &[]), None);
    assert!(!d.fetch.is_done());
    for id in ["a", "b"] {
        assert_eq!(d.next(&[]), Step::Do(read(id)));
        d.fetch.done(&read(id), false);
    }
    assert!(d.fetch.is_done());
    assert_eq!(d.waits(&[]), Some(60));
    // what is sent is confirmed at once, before anything else
    assert_eq!(d.next(&[out(1, "x", &[Pending]), out(1, "a", &[SENT])]), Step::Do(confirm("a")));
    d.now += 60 * SECOND;
    assert_eq!(d.next(&[]), Step::Queue);
    d.listed(Queue { poll_after: None, ..list(vec![]) }, vec![], &[]);
    assert_eq!(d.waits(&[]), Some(60));
    d.listed(Queue { poll_after: Some(Duration::MAX), ..list(vec![]) }, vec![], &[]);
    assert_eq!(d.waits(&[]), Some(3600));
    d.listed(Queue { poll_after: Some(Duration::ZERO), ..list(vec![]) }, vec![], &[]);
    assert_eq!(d.waits(&[]), Some(1));
}

#[test]
fn unreadable_entries_are_said_when_their_number_changes() {
    let mut d = desk();
    let said = |d: &mut Desk, unknown| d.listed(Queue { unknown, ..list(vec![]) }, vec![], &[]);
    assert_eq!(said(&mut d, 2), Some(Event::Unreadable { entries: 2 }));
    assert_eq!(said(&mut d, 2), None);
    assert_eq!(said(&mut d, 0), None);
    assert_eq!(said(&mut d, 1), Some(Event::Unreadable { entries: 1 }));
}

#[test]
fn a_stored_answer_that_left_the_queue_is_checked() {
    let check = |id: &str| Step::Do(Task::Check { request_id: format!("r-{id}"), id: id.into() });
    let waiting = [out(1, "a", &[SENT, Pending])];
    let mut d = desk();
    d.listed(list(vec![answer("a")]), vec![], &waiting);
    assert_eq!(d.waits(&waiting), Some(60), "still listed");
    d.listed(list(vec![]), vec![], &waiting);
    let Step::Do(task) = d.next(&waiting) else { panic!("no check") };
    assert_eq!(Step::Do(task.clone()), check("a"));
    d.fetch.done(&task, true);
    d.listed(list(vec![]), vec![], &waiting);
    assert_eq!(d.waits(&waiting), Some(60), "it holds, once is enough");
    // no check: nothing left to stop, a DAO message, one whose successor is read anyway
    for o in [out(1, "b", &[SENT]), out(1, "b", &[Uncertain]), OutboxRecord { is_answer: false, ..out(1, "b", &[Pending]) }] {
        let mut d = desk();
        d.listed(list(vec![]), vec![], std::slice::from_ref(&o));
        assert!(d.fetch.is_done(), "{:?}", o.parts);
    }
    let next = Task::Read { request_id: "r-a".into(), id: "a2".into() };
    d = desk();
    d.listed(list(vec![answer("a2")]), vec![next.clone()], &waiting);
    d.fetch.done(&next, false);
    assert!(d.fetch.is_done());
    // a full list may leave it out
    d.listed(list((0..256).map(|i| answer(&i.to_string())).collect()), vec![], &waiting);
    assert!(d.fetch.is_done());
}

#[test]
fn a_doubt_about_one_entry_holds_no_other() {
    for error in [Error::MaybeSent(Doubt::Unreadable(200)), Error::BadRequest, Error::Conflict] {
        let mut d = desk();
        let q = || list(vec![answer("a"), answer("b")]);
        d.listed(q(), vec![read("a"), read("b")], &[]);
        for pause in [1, 2, 4] {
            let want = Event::DoorFailed { call: Call::Read, error: error.clone(), pause: pause * SECOND };
            assert_eq!(d.failed(Call::Read, Some("a"), error.clone()), Some(want));
            assert_eq!(d.next(&[]), Step::Do(read("b")));
            d.fetch.done(&read("b"), false);
            assert_eq!(d.waits(&[]), Some(pause.into()));
            d.listed(q(), vec![read("a")], &[]);
            assert_eq!(d.waits(&[]), Some(pause.into()), "listed again, still paused");
            d.now += pause * SECOND;
            assert_eq!(d.next(&[]), Step::Queue);
            d.listed(q(), vec![read("a"), read("b")], &[]);
            assert_eq!(d.next(&[]), Step::Do(read("a")));
        }
    }
    let mut d = desk();
    let sent = [out(1, "a", &[SENT]), out(1, "b", &[SENT])];
    d.listed(list(vec![]), vec![], &sent);
    d.failed(Call::Confirm, Some("a"), Error::NotSynced(5 * SECOND));
    assert_eq!(d.next(&sent), Step::Do(confirm("b")));
    assert_eq!(d.waits(&sent[..1]), Some(5));
}

#[test]
fn a_queue_that_cannot_be_read_is_tried_again() {
    let mut d = desk();
    for (error, pause) in [
        (Error::MaybeSent(Doubt::Unreadable(200)), 1),
        (Error::Unknown { status: 503, code: "other", retry_after: Some(9 * SECOND) }, 9),
        (Error::NotSynced(3 * SECOND), 4),
    ] {
        d.failed(Call::Queue, None, error.clone());
        assert_eq!(d.waits(&[]), Some(pause), "{error}");
        d.now += Duration::from_secs(pause);
    }
}

#[test]
fn a_refusal_that_concerns_the_key_holds_the_calls_it_names() {
    let sent = [out(1, "x", &[SENT])];
    let held = |error: Error, call| {
        let mut d = desk();
        d.listed(list(vec![answer("a")]), vec![read("a")], &[]);
        d.failed(call, Some("a"), error);
        d
    };
    let mut d = held(Error::RateLimited(20 * SECOND), Call::Read);
    assert_eq!(d.next(&sent), Step::Do(confirm("x")), "confirmations have their own budget");
    assert_eq!(d.waits(&[]), Some(20));
    let mut d = held(Error::RateLimited(20 * SECOND), Call::Confirm);
    assert_eq!(d.next(&sent), Step::Do(read("a")));
    d.fetch.done(&read("a"), false);
    assert_eq!(d.waits(&sent), Some(20));
    for (error, wait) in [(Error::Busy(10 * SECOND), 10), (Error::Paused(3600 * SECOND), 600)] {
        let mut d = held(error, Call::Read);
        assert_eq!(d.waits(&sent), Some(wait));
        d.now += Duration::from_secs(wait);
        assert_eq!(d.next(&[]), Step::Do(read("a")), "the task is not lost");
    }
}

#[test]
fn a_door_that_is_not_there_holds_all_and_a_refused_key_is_said_once() {
    let closed = Error::NotSent(net::Error { host: "127.0.0.1".into(), kind: Kind::Connect });
    for error in [closed, Error::Forbidden, Error::NotFound] {
        let mut d = desk();
        for pause in [1, 2, 4] {
            d.failed(Call::Queue, None, error.clone());
            assert_eq!(d.waits(&[out(1, "x", &[SENT])]), Some(pause), "{error}");
            assert!(d.gate.poll(Poll::Status, d.now).is_err());
            d.now += Duration::from_secs(pause);
        }
    }
    let mut d = desk();
    assert_eq!(d.failed(Call::Queue, None, Error::InvalidKey), Some(Event::KeyRefused { generation: 1 }));
    assert!(d.gate.refused_until(1, d.now).is_some());
    assert_eq!(d.failed(Call::Queue, None, Error::InvalidKey), None);
}
