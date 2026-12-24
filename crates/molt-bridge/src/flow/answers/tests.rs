use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::fetch::{holds, place, Fetch, Holds, Place, Standing, Step, Task, Work};
use super::send::{Mark, Next, Sends};
use super::{Call, Event, Pace};
use crate::consulate::{Answer, Doubt, Entry, Error, Queue, RequestResult, RequestStatus, Status};
use crate::flow::gate::{Gate, Poll};
use crate::net::{self, Kind};
use crate::store::{Note, OutboxRecord, Part, PartMark, Private, RequestRecord, TelegramId, Unclaimed, NOBODY};
use crate::telegram;

mod oracle;
mod simulation;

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
        holds: true,
        signs: 0,
        confirmed: false,
        reported: false,
        told: false,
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
        let good = outgoing.iter().map(|o| o.id.clone()).collect();
        self.next_of(outgoing, &Standing { good, ..Standing::default() })
    }
    fn next_of(&mut self, outgoing: &[OutboxRecord], standing: &Standing) -> Next {
        self.sends.next(outgoing, standing, &self.active, self.now)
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
    // a last part in doubt as well: only the operator knows whether it arrived
    for on_its_way in [vec![Sending], vec![Uncertain, Pending], vec![SENT, Uncertain]] {
        let mut all = vec![out(1, "a", &on_its_way), out(1, "b", &[Pending])];
        assert_eq!(p.next(&all), Next::Wait(None), "{on_its_way:?}");
        all.push(out(2, "c", &[Pending]));
        assert_eq!(p.next(&all), go(2, "c", 0));
    }
}

#[test]
fn nothing_goes_before_the_door_confirmed_it() {
    let mut p = post();
    let all = [out(1, "a", &[SENT, Pending]), out(1, "b", &[Pending]), out(2, "c", &[Pending])];
    let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
    let mut next = |good: &[&str], passed: &[&str]| p.next_of(&all, &Standing { good: ids(good), passed: ids(passed) });
    assert_eq!(next(&[], &[]), Next::Wait(None));
    assert_eq!(next(&["b", "c"], &[]), go(2, "c", 0), "b waits for a");
    assert_eq!(next(&["a", "b", "c"], &[]), go(1, "a", 1));
    assert_eq!(next(&["b", "c"], &["a"]), go(1, "b", 0), "but not for ever");
    assert_eq!(next(&[], &["a", "b", "c"]), Next::Wait(None));
    let doubt = [out(1, "a", &[Uncertain, Pending]), out(1, "b", &[Pending])];
    let standing = Standing { good: ids(&["b"]), passed: ids(&["a"]) };
    assert_eq!(p.next_of(&doubt, &standing), Next::Wait(None), "a doubt is the operator's");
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
    ] {
        let mut p = post();
        p.begin(1);
        assert_eq!(p.end(1, result.clone()), mark, "{result:?}");
        assert_eq!(p.waits(&[out(1, "a", &[Pending])]), Some(wait), "{result:?}");
        assert_eq!(p.next(&[out(2, "b", &[Pending])]), go(2, "b", 0), "{result:?}: only this customer");
    }
}

#[test]
fn too_many_messages_hold_the_chat_as_told_and_all_for_a_moment() {
    let many = |secs| Err(telegram::Error::RetryAfter(Duration::from_secs(secs)));
    let one = |chat: i64| [out(chat, "a", &[Pending])];
    for (told, mark) in [(37, 37), (0, 1), (u64::MAX, 86_400)] {
        let mut p = post();
        p.begin(1);
        assert_eq!(p.end(1, many(told)), Mark::Again(mark * SECOND));
        assert_eq!((p.waits(&one(1)), p.waits(&one(2))), (Some(mark.into()), Some(1)));
    }
    // sent before the pause: that says nothing about now
    let mut p = post();
    (1..=3).for_each(|chat| p.begin(chat));
    p.end(1, many(37));
    p.end(2, Ok(5));
    assert_eq!(p.waits(&one(4)), Some(1));
    p.now += SECOND;
    assert_eq!(p.next(&one(4)), go(4, "a", 0), "though an old one is still out");
    p.begin(4);
    assert_eq!(p.next(&one(5)), Next::Wait(None), "one alone tries");
    p.end(3, Ok(6));
    assert_eq!(p.next(&one(5)), Next::Wait(None), "whatever the old ones say");
    p.end(4, Ok(7));
    assert_eq!(p.next(&one(5)), go(5, "a", 0));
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
    let note = |why, about: Option<&str>| Note { id: "a".into(), why, about: about.map(str::to_owned) };
    let r = request(TelegramId(5));
    let report = request(NOBODY);
    for entry in [answer("a"), message("a", Some("r"))] {
        let known = |marks: &[PartMark]| place(&entry, Some(&out(5, "a", marks)), Some("r"), Some(&r), None);
        assert_eq!(place(&entry, None, Some("r"), Some(&r), None), Place::Read);
        assert_eq!(place(&entry, None, Some("r"), None, None), Place::Unclaimed(Unclaimed::UnknownRequest));
        assert_eq!(place(&entry, None, Some("r"), Some(&r), Some(&note(Unclaimed::NoText, None))), Place::Nothing, "read once is enough");
        // its request id was stored since
        assert_eq!(place(&entry, None, Some("r"), Some(&r), Some(&note(Unclaimed::UnknownRequest, None))), Place::Read);
        assert_eq!(place(&entry, None, Some("r"), Some(&report), None), Place::Report);
        for marks in [[Pending, Pending], [SENT, Uncertain], [SENT, Failed], [SENT, SENT]] {
            assert_eq!(known(&marks), Place::Nothing, "{marks:?}");
        }
        assert_eq!(known(&[SENT, Dropped]), Place::Read, "it holds again");
        let mute = place(&entry, Some(&out(5, "a", &[Dropped])), Some("r"), Some(&r), Some(&note(Unclaimed::NoText, None)));
        assert_eq!(mute, Place::Nothing, "read again, and no text any more");
        let replaced = |confirmed| OutboxRecord { holds: false, confirmed, ..out(5, "a", &[SENT]) };
        for confirmed in [false, true] {
            assert_eq!(place(&entry, Some(&replaced(confirmed)), Some("r"), Some(&r), None), Place::Read, "nothing to send, but it holds");
        }
        let confirmed = OutboxRecord { confirmed: true, ..out(5, "a", &[SENT]) };
        assert_eq!(place(&entry, Some(&confirmed), Some("r"), Some(&r), None), Place::Confirm, "the door forgot");
    }
    // the queue need not say what a message is about
    let terse = |request, note: Option<Note>| {
        place(&message("a", None), None, note.as_ref().and_then(|n| n.about.as_deref()), request, note.as_ref())
    };
    assert_eq!(terse(None, None), Place::Read);
    assert_eq!(terse(None, Some(note(Unclaimed::NoRequest, None))), Place::Unclaimed(Unclaimed::NoRequest));
    let unknown = || Some(note(Unclaimed::UnknownRequest, Some("r")));
    assert_eq!(terse(None, unknown()), Place::Unclaimed(Unclaimed::UnknownRequest));
    assert_eq!(terse(Some(&r), unknown()), Place::Read);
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

/// The facts, and what the store would say of the last list.
struct Desk {
    fetch: Fetch,
    gate: Gate,
    now: Instant,
    left: Vec<Work>,
}

fn desk() -> Desk {
    Desk { fetch: Fetch::new(Pace::default()), gate: Gate::new(60).expect("gate"), now: Instant::now(), left: vec![] }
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
    fn works(&mut self, outgoing: &[OutboxRecord]) -> Vec<Work> {
        self.fetch.works(self.left.clone(), outgoing, self.now)
    }
    fn next(&mut self, outgoing: &[OutboxRecord]) -> Step {
        let works = self.works(outgoing);
        self.fetch.next(&works, &self.gate, self.now)
    }
    /// Every task is of another customer, unless an answer to its request is stored.
    fn listed(&mut self, q: Queue, tasks: Vec<Task>, outgoing: &[OutboxRecord]) -> Option<Event> {
        let stored = |t: &Task| outgoing.iter().find(|o| Some(o.request_id.as_str()) == t.request_id()).map(|o| o.chat_id);
        let of = |(i, task)| Work { of: vec![stored(&task).unwrap_or(TelegramId(100 + i as i64))], task };
        self.listed_for(q, tasks.into_iter().enumerate().map(of).collect(), outgoing)
    }
    fn listed_for(&mut self, q: Queue, works: Vec<Work>, outgoing: &[OutboxRecord]) -> Option<Event> {
        self.left = works;
        self.fetch.listed(q, outgoing, self.now)
    }
    fn done(&mut self, task: &Task) {
        self.left.retain(|w| w.task != *task);
        self.fetch.done(task);
    }
    fn good(&mut self, outgoing: &[OutboxRecord]) -> Vec<String> {
        self.works(outgoing);
        let mut good: Vec<String> = self.fetch.standing(outgoing, self.now).good.into_iter().collect();
        good.sort();
        good
    }
    fn passed(&mut self, outgoing: &[OutboxRecord]) -> HashSet<String> {
        self.works(outgoing);
        self.fetch.standing(outgoing, self.now).passed
    }
    fn gone(&mut self, task: &Task, of: i64) -> bool {
        self.fetch.gone(task, &[TelegramId(of)], self.now)
    }
    fn failed(&mut self, call: Call, task: Option<&Task>, error: Error, outgoing: &[OutboxRecord]) -> Option<Event> {
        let works = self.works(outgoing);
        let work = task.map(|t| works.iter().find(|w| w.task == *t).expect("to be done"));
        let pass = self.gate.enter(1, self.now).expect("free");
        self.fetch.failed(call, work, error, &pass, self.now)
    }
    fn queue_failed(&mut self, error: Error) -> Option<Event> {
        self.failed(Call::Queue, None, error, &[])
    }
    fn read_failed(&mut self, id: &str, error: Error) -> Option<Event> {
        self.failed(Call::Read, Some(&read(id)), error, &[])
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
    for id in ["a", "b"] {
        assert_eq!(d.next(&[]), Step::Do(read(id)));
        d.done(&read(id));
    }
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
    let check = |id: &str| Step::Do(Task::Check { request_id: Some(format!("r-{id}")), id: id.into() });
    let waiting = [out(1, "a", &[SENT, Pending])];
    let mut d = desk();
    d.listed(list(vec![answer("a")]), vec![], &waiting);
    assert_eq!(d.waits(&waiting), Some(60), "still listed");
    d.listed(list(vec![]), vec![], &waiting);
    let Step::Do(task) = d.next(&waiting) else { panic!("no check") };
    assert_eq!(Step::Do(task.clone()), check("a"));
    assert!(d.good(&waiting).is_empty(), "nobody knows");
    d.done(&task);
    d.fetch.checked("a");
    assert_eq!(d.good(&waiting), ["a"]);
    d.listed(list(vec![]), vec![], &waiting);
    assert_eq!(d.waits(&waiting), Some(60), "it holds, once is enough");
    assert_eq!(d.good(&waiting), ["a"]);
    // nothing left to stop, or not now
    for o in [out(1, "b", &[SENT, Failed]), out(1, "b", &[Uncertain]), out(1, "b", &[Sending])] {
        let mut d = desk();
        d.listed(list(vec![]), vec![], std::slice::from_ref(&o));
        assert_eq!(d.waits(std::slice::from_ref(&o)), Some(60), "{:?}", o.parts);
    }
    // what was on its way out may be to do again
    d = desk();
    d.listed(list(vec![]), vec![], &[out(1, "a", &[Sending])]);
    assert_eq!(d.next(&[out(1, "a", &[Pending])]), check("a"));
    // a message can only be asked for itself
    let dao = [OutboxRecord { is_answer: false, ..out(1, "m", &[Pending]) }];
    d = desk();
    d.listed(list(vec![]), vec![], &dao);
    assert_eq!(d.next(&dao), Step::Do(Task::Check { request_id: None, id: "m".into() }));
    // its successor is read anyway
    let next = Task::Read { request_id: "r-a".into(), id: "a2".into() };
    d = desk();
    d.listed(list(vec![answer("a2")]), vec![next.clone()], &waiting);
    assert_eq!(d.next(&waiting), Step::Do(next.clone()));
    assert!(!matches!(d.next(&waiting), Step::Do(Task::Check { .. })));
    d.done(&next);
    // a full list may only have cut it off, so it is asked for as well
    d.listed(list((0..256).map(|i| answer(&i.to_string())).collect()), vec![], &waiting);
    assert_eq!(d.next(&waiting), check("a"));
}

#[test]
fn a_doubt_about_one_entry_holds_no_other() {
    for error in [Error::MaybeSent(Doubt::Unreadable(200)), Error::BadRequest, Error::Conflict] {
        let mut d = desk();
        let q = || list(vec![answer("a"), answer("b")]);
        d.listed(q(), vec![read("a"), read("b")], &[]);
        for pause in [1, 2, 4] {
            let want = Event::DoorFailed { call: Call::Read, error: error.clone(), pause: pause * SECOND };
            assert_eq!(d.read_failed("a", error.clone()), Some(want));
            assert_eq!(d.next(&[]), Step::Do(read("b")));
            d.done(&read("b"));
            assert_eq!(d.waits(&[]), Some(pause.into()));
            d.listed(q(), vec![read("a"), read("b")], &[]);
            assert_eq!(d.next(&[]), Step::Do(read("b")), "listed again, still paused");
            d.now += pause * SECOND;
            assert_eq!(d.next(&[]), Step::Do(read("a")));
        }
    }
    let mut d = desk();
    let sent = [out(1, "a", &[SENT]), out(1, "b", &[SENT])];
    d.listed(list(vec![]), vec![], &sent);
    d.failed(Call::Confirm, Some(&confirm("a")), Error::NotSynced(5 * SECOND), &sent);
    assert_eq!(d.next(&sent), Step::Do(confirm("b")));
    assert_eq!(d.waits(&sent[..1]), Some(5));
}

#[test]
fn an_entry_that_cannot_be_read_holds_the_later_ones_of_its_customer_for_ten_minutes() {
    let work = |chats: &[i64], task: Task| Work { task, of: chats.iter().map(|c| TelegramId(*c)).collect() };
    let q = || list(vec![answer("a"), answer("b"), answer("c")]);
    let tasks = || vec![work(&[1], read("a")), work(&[1], read("b")), work(&[2], read("c"))];
    let failing = || {
        let mut d = desk();
        d.listed_for(q(), tasks(), &[]);
        assert_eq!(d.next(&[]), Step::Do(read("a")));
        d.read_failed("a", Error::BadRequest);
        assert_eq!(d.next(&[]), Step::Do(read("c")));
        d.done(&read("c"));
        assert_eq!(d.waits(&[]), Some(1), "not b");
        d
    };
    // read after all, or gone at the door
    let mut d = failing();
    d.done(&read("a"));
    assert_eq!(d.next(&[]), Step::Do(read("b")));
    let mut d = failing();
    assert!(d.gone(&read("a"), 1) && !d.gone(&read("a"), 1), "said once");
    assert_eq!(d.next(&[]), Step::Do(read("b")));
    // off the queue
    let mut d = failing();
    d.listed_for(list(vec![answer("b")]), vec![work(&[1], read("b"))], &[]);
    assert_eq!(d.next(&[]), Step::Do(read("b")));
    // or for too long
    let mut d = failing();
    let from = d.now;
    let first = loop {
        d.now += SECOND;
        match d.next(&[]) {
            Step::Queue => drop(d.listed_for(q(), tasks()[..2].to_vec(), &[])),
            Step::Do(task) if task == read("a") => drop(d.read_failed("a", Error::BadRequest)),
            Step::Do(task) => break task,
            Step::Wait(until) => assert!(until.is_some_and(|t| t > d.now)),
        }
    };
    assert_eq!(first, read("b"));
    assert!((600..603).contains(&(d.now - from).as_secs()), "{:?}", d.now - from);

    // whose it is will be known once the requests on their way are stored
    let unknown = || Task::Unknown { id: "u".into() };
    let mut d = desk();
    let tasks = || vec![work(&[1, 2], unknown()), work(&[1], read("a")), work(&[2], read("b")), work(&[3], read("c"))];
    d.listed_for(q(), tasks(), &[]);
    assert_eq!(d.next(&[]), Step::Do(read("c")));
    d.done(&read("c"));
    assert_eq!(d.waits(&[]), Some(60));
    d.left[0].of = vec![TelegramId(1)];
    assert_eq!(d.next(&[]), Step::Do(read("b")), "it is not for them");
    d.done(&read("b"));
    d.left[0] = work(&[1], read("u"));
    assert_eq!(d.next(&[]), Step::Do(read("u")), "its request is stored now");
}

/// Asks for `a` and `b` of one customer and `c` of another until `b` has its turn.
fn until_b(d: &mut Desk, mut says: impl FnMut(&Step, Instant) -> Option<Error>) -> (Vec<Step>, Duration) {
    let q = || list(vec![answer("a"), answer("b"), answer("c")]);
    let tasks = || [(1, "a"), (1, "b"), (2, "c")].map(|(c, id)| Work { task: read(id), of: vec![TelegramId(c)] }).to_vec();
    let (from, mut steps) = (d.now, Vec::new());
    loop {
        assert!(d.now - from < 7200 * SECOND, "never");
        let step = d.next(&[]);
        if let Step::Wait(_) = step {
            d.now += SECOND;
            continue;
        }
        steps.push(step.clone());
        match (says(&step, d.now), &step) {
            (_, Step::Do(task)) if *task == read("b") => return (steps, d.now - from),
            (Some(e), Step::Queue) => drop(d.queue_failed(e)),
            (Some(e), Step::Do(task)) => drop(d.failed(Call::Read, Some(task), e, &[])),
            (None, Step::Queue) => drop(d.listed_for(q(), tasks(), &[])),
            (None, Step::Do(task)) => d.done(task),
            (_, Step::Wait(_)) => {}
        }
    }
}

#[test]
fn an_entry_that_the_door_refuses_like_a_call_too_many_holds_nobody_for_ever() {
    let closed = Error::NotSent(net::Error { host: "127.0.0.1".into(), kind: Kind::Connect });
    for error in [Error::Busy(5 * SECOND), Error::Paused(5 * SECOND), Error::RateLimited(5 * SECOND), Error::NotFound, closed] {
        let (steps, after) = until_b(&mut desk(), |step, _| (*step == Step::Do(read("a"))).then(|| error.clone()));
        assert!(steps[..4].contains(&Step::Do(read("c"))), "{error}: {:?}", &steps[..4]);
        assert!((600..=680).contains(&after.as_secs()), "{error}: {after:?}");
    }
}

#[test]
fn replacements_do_not_start_the_hold_again() {
    let stored = [out(1, "a", &[Pending])];
    let mut d = desk();
    let from = d.now;
    for i in 0.. {
        let next = Task::Read { request_id: "r-a".into(), id: format!("a{i}") };
        d.listed(list(vec![answer(&format!("a{i}"))]), vec![next.clone()], &stored);
        assert_eq!(d.next(&stored), Step::Do(next.clone()), "a new one is read at once");
        d.failed(Call::Read, Some(&next), Error::BadRequest, &stored);
        if !d.passed(&stored).is_empty() {
            break;
        }
        assert!(i < 9, "never");
        d.now += 200 * SECOND;
    }
    assert_eq!(d.now - from, 600 * SECOND);
}

#[test]
fn a_message_that_does_not_tell_whose_it_is_holds_nobody() {
    let mut d = desk();
    let message = Task::ReadMessage { id: "m".into() };
    let tasks = vec![Work { task: message.clone(), of: vec![] }, Work { task: read("a"), of: vec![TelegramId(1)] }];
    d.listed_for(list(vec![self::message("m", None), answer("a")]), tasks, &[]);
    assert_eq!(d.next(&[]), Step::Do(message.clone()));
    d.failed(Call::Read, Some(&message), Error::BadRequest, &[]);
    assert_eq!(d.next(&[]), Step::Do(read("a")));
}

#[test]
fn a_stored_answer_stands_once_the_door_named_it() {
    let dao = OutboxRecord { is_answer: false, ..out(1, "m", &[Pending]) };
    let stored = [out(1, "a", &[Pending]), out(2, "b", &[Pending]), dao];
    let mut d = desk();
    assert!(d.good(&stored).is_empty());
    d.queue_failed(Error::BadRequest);
    assert!(d.good(&stored).is_empty());
    d.listed(list(vec![answer("a")]), vec![], &stored);
    assert_eq!(d.good(&stored), ["a"]);
    let checks = [d.next(&stored), d.next(&stored)].map(|step| match step {
        Step::Do(task @ Task::Check { .. }) => task,
        other => panic!("no check: {other:?}"),
    });
    d.fetch.checked("m");
    assert_eq!(d.good(&stored), ["a", "m"]);
    let from = d.now;
    while d.passed(&stored).is_empty() {
        d.failed(Call::Read, checks.iter().find(|t| t.id() == "b"), Error::BadRequest, &stored);
        d.now += 60 * SECOND;
    }
    assert_eq!((d.now - from, d.good(&stored).len()), (600 * SECOND, 2));
    // its successor cannot be read
    let next = Task::Read { request_id: "r-b".into(), id: "b2".into() };
    let mut d = desk();
    d.listed(list(vec![answer("b2")]), vec![next.clone()], &stored);
    d.failed(Call::Read, Some(&next), Error::BadRequest, &stored);
    assert!(d.passed(&stored).is_empty());
    d.now += 600 * SECOND;
    assert_eq!(d.passed(&stored), HashSet::from(["b".to_owned()]));
    d.fetch.checked("b2");
    assert_eq!(d.good(&[out(2, "b2", &[Pending])]), ["b2"]);
}

#[test]
fn a_queue_that_cannot_be_read_is_tried_again() {
    let mut d = desk();
    for (error, pause) in [
        (Error::MaybeSent(Doubt::Unreadable(200)), 1),
        (Error::Unknown { status: 503, code: "other", retry_after: Some(9 * SECOND) }, 9),
        (Error::NotSynced(3 * SECOND), 4),
    ] {
        d.queue_failed(error.clone());
        assert_eq!(d.waits(&[]), Some(pause), "{error}");
        d.now += Duration::from_secs(pause);
    }
}

#[test]
fn a_refusal_that_concerns_the_key_holds_the_calls_it_names() {
    let sent = [out(1, "x", &[SENT])];
    let held = |error: Error, call| {
        let mut d = desk();
        assert_eq!(d.next(&[]), Step::Queue);
        d.listed(list(vec![answer("a")]), vec![read("a")], &[]);
        let task = if call == Call::Confirm { confirm("x") } else { read("a") };
        d.failed(call, Some(&task), error, &sent);
        d
    };
    let mut d = held(Error::RateLimited(20 * SECOND), Call::Read);
    assert_eq!(d.next(&sent), Step::Do(confirm("x")), "confirmations have their own budget");
    assert_eq!(d.waits(&[]), Some(20));
    let mut d = held(Error::RateLimited(20 * SECOND), Call::Confirm);
    assert_eq!(d.next(&sent), Step::Do(read("a")));
    d.done(&read("a"));
    assert_eq!(d.waits(&sent), Some(20));
    for (error, wait) in [(Error::Busy(10 * SECOND), 10), (Error::Paused(3600 * SECOND), 600)] {
        let mut d = held(error, Call::Read);
        assert_eq!(d.waits(&sent), Some(wait));
        d.now += Duration::from_secs(wait) + SECOND;
        assert!([d.next(&[]), d.next(&[])].contains(&Step::Do(read("a"))), "the task is not lost");
    }
}

#[test]
fn a_door_that_is_not_there_holds_all_and_a_refused_key_is_said_once() {
    let closed = Error::NotSent(net::Error { host: "127.0.0.1".into(), kind: Kind::Connect });
    for error in [closed, Error::Forbidden, Error::NotFound] {
        let mut d = desk();
        for pause in [1, 2, 4] {
            d.queue_failed(error.clone());
            assert_eq!(d.waits(&[out(1, "x", &[SENT])]), Some(pause), "{error}");
            assert!(d.gate.poll(Poll::Status, d.now).is_err());
            d.now += Duration::from_secs(pause);
        }
    }
    let mut d = desk();
    assert_eq!(d.queue_failed(Error::InvalidKey), Some(Event::KeyRefused { generation: 1 }));
    assert!(d.gate.refused_until(1, d.now).is_some());
    d.now += 300 * SECOND;
    assert_eq!(d.queue_failed(Error::InvalidKey), None);
}

#[test]
fn a_result_that_is_always_refused_takes_its_turn_like_the_others() {
    let sent = [out(9, "x", &[SENT])];
    for (ill, outgoing) in [(read("a"), &[][..]), (confirm("x"), &sent[..])] {
        for budget in [3, 60] {
            let mut d = Desk { gate: Gate::new(budget).expect("gate"), ..desk() };
            let mut open = vec!["a", "b", "c"];
            let from = d.now;
            while open.iter().any(|id| *id != "a") {
                assert!(d.now - from < 900 * SECOND, "{ill:?} alone, {open:?} wait");
                let step = d.next(outgoing);
                // slower than the head start of the others
                d.now += 3 * SECOND;
                match step {
                    Step::Queue => {
                        let q = Queue { poll_after: Some(SECOND), ..list(open.iter().map(|id| answer(id)).collect()) };
                        d.listed(q, open.iter().map(|id| read(id)).collect(), &[]);
                    }
                    Step::Do(task) if task == ill => {
                        let call = if ill == read("a") { Call::Read } else { Call::Confirm };
                        d.failed(call, Some(&ill), Error::Busy(60 * SECOND), outgoing);
                    }
                    Step::Do(task) => {
                        open.retain(|id| *id != task.id());
                        d.done(&task);
                    }
                    Step::Wait(until) => d.now = d.now.max(until.expect("something is left")),
                }
            }
        }
    }
}

#[test]
fn a_queue_that_is_always_refused_holds_up_no_entry() {
    let mut d = desk();
    d.listed(Queue { poll_after: Some(SECOND), ..list(vec![answer("a")]) }, vec![read("a")], &[]);
    let from = d.now;
    d.now += 3 * SECOND;
    d.read_failed("a", Error::BadRequest);
    loop {
        assert!(d.now - from < 300 * SECOND, "never");
        match d.next(&[]) {
            Step::Queue => drop(d.queue_failed(Error::Busy(20 * SECOND))),
            Step::Do(_) => break,
            Step::Wait(until) => d.now = until.expect("something is left"),
        }
    }
}

#[test]
fn a_replacement_that_is_gone_does_not_hold_the_customer_for_ever() {
    let stored = [out(1, "a", &[Pending])];
    let next = Task::Read { request_id: "r-a".into(), id: "b".into() };
    let mut d = desk();
    let from = d.now;
    d.listed(list(vec![answer("b")]), vec![next.clone()], &stored);
    while d.passed(&stored).is_empty() {
        assert!(d.now - from <= 700 * SECOND, "never");
        match d.next(&stored) {
            Step::Queue => drop(d.listed(list(vec![answer("b")]), vec![next.clone()], &stored)),
            Step::Do(task) => drop(d.gone(&task, 1)),
            Step::Wait(until) => d.now = until.expect("something is left"),
        }
    }
}

#[test]
fn others_that_are_always_refused_do_not_prolong_a_hold() {
    let work = |id, chat| Work { task: read(id), of: vec![TelegramId(chat)] };
    let told = HashMap::from([("a", 60), ("c", 5), ("x", 8), ("y", 57)]);
    let sent = [out(8, "x", &[SENT]), out(9, "y", &[SENT])];
    let mut d = desk();
    let from = d.now;
    loop {
        assert!(d.now - from < 1200 * SECOND, "never");
        match d.next(&sent) {
            Step::Queue => {
                let q = list(vec![answer("a"), answer("c"), answer("b")]);
                d.listed_for(q, vec![work("a", 1), work("c", 2), work("b", 1)], &sent);
            }
            Step::Do(task) if task == read("b") => break,
            Step::Do(task) => {
                let call = if task.request_id().is_some() { Call::Read } else { Call::Confirm };
                let told = Duration::from_secs(told[task.id()]);
                let error = if call == Call::Read { Error::RateLimited(told) } else { Error::Busy(told) };
                d.failed(call, Some(&task), error, &sent);
            }
            Step::Wait(until) => d.now = until.expect("something is left"),
        }
    }
    assert!(d.now - from >= 600 * SECOND, "too early");
}

#[test]
fn a_queue_that_is_always_refused_holds_up_no_confirmation() {
    let sent = [out(1, "x", &[SENT])];
    let mut d = desk();
    d.failed(Call::Confirm, Some(&confirm("x")), Error::Busy(60 * SECOND), &sent);
    let from = d.now;
    loop {
        assert!(d.now - from < 300 * SECOND, "never");
        match d.next(&sent) {
            Step::Queue => drop(d.queue_failed(Error::Busy(60 * SECOND))),
            Step::Do(task) => break assert_eq!(task, confirm("x")),
            Step::Wait(until) => d.now = until.expect("something is left"),
        }
    }
}

#[test]
fn an_unknown_entry_holds_nobody_for_ever_when_the_queue_is_refused() {
    let work = |task| Work { task, of: vec![TelegramId(1)] };
    let mut d = desk();
    let from = d.now;
    let tasks = vec![work(Task::Unknown { id: "a".into() }), work(read("b"))];
    d.listed_for(list(vec![answer("a"), answer("b")]), tasks, &[]);
    loop {
        assert!(d.now - from < 900 * SECOND, "never");
        match d.next(&[]) {
            Step::Queue => drop(d.queue_failed(Error::Busy(60 * SECOND))),
            Step::Do(task) => break assert_eq!(task, read("b")),
            Step::Wait(until) => d.now = until.expect("something is left"),
        }
    }
    assert!(d.now - from >= 600 * SECOND, "too early");
}

#[test]
fn a_failure_from_before_the_customer_waited_for_nothing_does_not_count() {
    let stored = [out(1, "a", &[Pending]), out(1, "b", &[Pending])];
    let mut d = desk();
    for _ in 0..2 {
        d.listed(list(vec![answer("b")]), vec![], &stored);
        let Step::Do(check) = d.next(&stored) else { panic!("no check") };
        d.failed(Call::Read, Some(&check), Error::Busy(5 * SECOND), &stored);
        assert!(d.passed(&stored).is_empty(), "failed only now");
        for _ in 0..20 {
            d.now += 60 * SECOND;
            assert_eq!(d.next(&stored), Step::Queue);
            d.listed(list(vec![answer("a"), answer("b")]), vec![], &stored);
        }
    }
}
