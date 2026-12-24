//! One reply of the door is one commit, so a crash leaves all of it or nothing.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Instant;

use super::super::desk::{Desk, Reply};
use super::super::fetch::{Step, Task};
use super::super::Pace;
use super::{answer, list, message};
use crate::consulate::{Answer, DaoMessage, Entry, RequestResult, RequestStatus, Status};
use crate::flow::gate::Gate;
use crate::store::{
    Bot, Customer, CustomerState, Ended, InboxRecord, InboxState, Killed, NewAnswer, NewMessage, Private, Profile, Store,
    TelegramId, Unclaimed,
};

const ANNA: TelegramId = TelegramId(1);

struct Bridge {
    store: Arc<Store>,
    desk: Desk,
    gate: Gate,
}

impl Bridge {
    /// Her message is on its way.
    fn new() -> Bridge {
        let store = Arc::new(Store::in_memory().expect("store"));
        store.set_bot(&Bot { id: 42, token: Private::new("42:x") }).expect("bot");
        store.add_door_key(&Private::new("mrk_0123456789abcdef_first")).expect("door key");
        let profile = Profile { first_name: Private::new("A"), last_name: None, username: None };
        store.add_customer(&Customer { user_id: ANNA, profile, state: CustomerState::Active }).expect("customer");
        let new = NewMessage {
            update_id: 1,
            chat_id: ANNA,
            message_id: 1,
            date: 1_790_000_000,
            edit_date: None,
            reply_to: None,
            text: Some(Private::new("?")),
            omitted: None,
        };
        store.commit_batch(1, &[new]).expect("batch");
        let b = Bridge { desk: Desk::new(store.clone(), Pace::default()), gate: Gate::new(60).expect("gate"), store };
        assert!(b.store.store_body(&b.inbox()[0].key, &Private::new("{}"), 1).expect("body"));
        b
    }

    fn inbox(&self) -> Vec<InboxRecord> {
        self.store.inbox().expect("read")
    }

    /// The door's reply to her submit is in.
    fn known(&self) {
        self.store.accepted(&self.inbox()[0].key, "r-a", 7, false, None).expect("request id");
    }

    fn shelved(&self) -> usize {
        self.store.shelf().expect("read").len()
    }

    /// Makes the next call; `meanwhile` something happens. The bridge dies with the first
    /// commit, if it is to. Returns the task.
    fn call(&mut self, reply: Reply, dies: bool, meanwhile: impl FnOnce(&Bridge)) -> Option<Task> {
        let now = Instant::now();
        let view = self.desk.view(now, &|_| ()).expect("view");
        let step = self.desk.next(&view, &self.gate, now);
        meanwhile(self);
        let commits = self.store.commits();
        let before = *commits.borrow();
        if dies {
            self.store.kill_at(1, true);
        }
        let done = catch_unwind(AssertUnwindSafe(|| {
            let pass = self.gate.enter(1, now).expect("free");
            self.desk.replied(&step, Ok(reply), &view, &pass, now, &|_| ()).expect("replied");
        }));
        self.store.spare();
        assert!(done.is_ok() || (dies && done.is_err_and(|e| e.is::<Killed>())));
        if dies {
            self.desk = Desk::new(self.store.clone(), Pace::default());
        }
        let commits = *commits.borrow() - before;
        assert!(commits <= 1, "{commits} commits for {step:?}");
        if let Step::Do(task) = step { Some(task) } else { None }
    }

    fn list(&mut self, entries: Vec<Entry>) {
        assert_eq!(self.call(Reply::Queue(list(entries)), false, |_| ()), None);
    }
}

fn result(status: Status, expired: bool, answer: Option<(&str, Option<&str>)>) -> Reply {
    let request = RequestStatus { id: "r-a".into(), status, received_at: None, poll_after: None, expired };
    let answer = answer.map(|(id, text)| Answer {
        id: id.into(),
        text: text.map(Private::new),
        has_json: text.is_none(),
        replaces: vec![],
    });
    Reply::Result(RequestResult { request, answer })
}

fn shelve(b: &Bridge, id: &str) {
    let parts = vec![Private::new("Five.")];
    b.store.shelve(&NewAnswer { id: id.into(), request_id: "r-a".into(), closes_request: true, parts }).expect("shelve");
}

/// "Five." is on the shelf, and the door names a newer answer, "a".
fn replaced() -> Bridge {
    let mut b = Bridge::new();
    shelve(&b, "old");
    b.list(vec![answer("a")]);
    b
}

#[test]
fn a_newer_answer_that_expired_leaves_nothing_of_the_older_one() {
    for dies in [false, true] {
        let mut b = replaced();
        let task = b.call(result(Status::Answered, true, None), dies, Bridge::known);
        assert_eq!(task, Some(Task::Read { request_id: "r-a".into(), id: "a".into() }));
        b.desk.view(Instant::now(), &|_| ()).expect("view");
        assert_eq!((b.store.outbox().expect("read"), b.shelved()), (vec![], 0), "dies: {dies}");
        let inbox = b.inbox();
        assert_eq!((inbox[0].state, inbox[0].ended), (InboxState::Closed, Some(Ended::Expired)));
        assert_eq!(inbox.iter().filter(|m| m.report.is_some()).count(), 1);
    }
}

#[test]
fn a_result_with_no_answer_leaves_nothing_of_the_older_one() {
    for (dies, status) in [false, true].into_iter().flat_map(|d| [(d, Status::Open), (d, Status::Discarded)]) {
        let mut b = replaced();
        b.call(result(status, false, None), dies, Bridge::known);
        b.desk.view(Instant::now(), &|_| ()).expect("view");
        assert_eq!((b.store.outbox().expect("read"), b.shelved()), (vec![], 0), "dies: {dies}, {status:?}");
        assert_eq!(b.inbox()[0].state, InboxState::Open, "the status tells how it ended");
    }
}

#[test]
fn an_answer_without_text_is_noted_as_it_ends_the_request() {
    for dies in [false, true] {
        let mut b = replaced();
        b.call(result(Status::Answered, false, Some(("a", None))), dies, Bridge::known);
        let notes = b.store.notes().expect("read");
        assert_eq!(notes.iter().map(|n| (n.id.as_str(), n.why)).collect::<Vec<_>>(), [("a", Unclaimed::NoText)]);
        assert_eq!((b.inbox()[0].ended, b.shelved()), (Some(Ended::NoText), 0), "dies: {dies}");
    }
}

#[test]
fn a_list_brings_its_order_and_takes_old_notes_at_once() {
    for dies in [false, true] {
        let mut b = Bridge::new();
        b.list(vec![message("m", None)]);
        let general = DaoMessage { id: "m".into(), about: None, text: Some(Private::new("x")), has_json: false };
        b.call(Reply::Message(general), false, |_| ());
        assert_eq!(b.store.notes().expect("read").len(), 1);
        b.desk = Desk::new(b.store.clone(), Pace::default());
        assert_eq!(b.call(Reply::Queue(list(vec![answer("a")])), dies, |_| ()), None);
        assert!(b.store.places().expect("read").contains_key("a") && b.store.notes().expect("read").is_empty(), "dies: {dies}");
    }
}

#[test]
fn a_reply_without_news_is_no_commit() {
    let mut b = Bridge::new();
    b.known();
    b.list(vec![answer("a")]);
    b.call(result(Status::Answered, false, Some(("a", Some("Six.")))), false, |_| ());
    let commits = *b.store.commits().borrow();
    b.desk = Desk::new(b.store.clone(), Pace::default());
    b.list(vec![answer("a")]);
    assert_eq!(*b.store.commits().borrow(), commits);
}
