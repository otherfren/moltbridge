use super::*;

const PENDING: PartMark = PartMark::Pending;
const FAILED: PartMark = PartMark::Failed;
const DROPPED: PartMark = PartMark::Dropped;
const UNCERTAIN: PartMark = PartMark::Uncertain;

fn send(s: &Store, id: &str, index: usize) {
    assert!(s.begin_part(id, index).expect("begin").is_some(), "{id} {index}");
    s.mark_part(id, index, SENT).expect("sent");
}

fn reports(s: &Store) -> Vec<Report> {
    s.inbox().expect("inbox").into_iter().filter_map(|m| m.report).collect()
}

fn report_of(outcome: Outcome, answer: &str) -> Report {
    Report { outcome, request_id: "r1".into(), answer_id: answer.into(), is_answer: true }
}

fn outgoing(s: &Store) -> Vec<String> {
    s.outgoing().expect("outgoing").into_iter().map(|o| o.id).collect()
}

fn state_of(s: &Store, key: &IdempotencyKey) -> InboxState {
    s.message(key).expect("read").expect("message").state
}

#[test]
fn a_part_begins_only_in_order_and_for_an_active_customer() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    assert_eq!(s.begin_part("a1", 1).expect("early"), None);
    for state in [CustomerState::Blocked, CustomerState::Left] {
        s.set_customer_state(TelegramId(CHAT), state).expect("state");
        assert_eq!(s.begin_part("a1", 0).expect("not active"), None);
        assert_eq!(marks(&s, "a1"), [PENDING, PENDING]);
    }
    s.set_customer_state(TelegramId(CHAT), CustomerState::Active).expect("state");
    assert_eq!(s.begin_part("a1", 0).expect("begin"), Some(Private::new("x")));
    assert_eq!(marks(&s, "a1"), [PartMark::Sending, PENDING]);
    assert_eq!(s.begin_part("a1", 0).expect("twice"), None);
    assert_eq!(s.begin_part("a1", 7).expect("no such part"), None);
}

#[test]
fn an_uncertain_part_is_reported_once_and_holds_the_later_ones() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y", "z"])).expect("answer");
    send(&s, "a1", 0);
    assert!(s.begin_part("a1", 1).expect("begin").is_some());
    s.mark_part("a1", 1, UNCERTAIN).expect("uncertain");
    let want = [report_of(Outcome::Uncertain, "a1")];
    assert_eq!(reports(&s), want);
    assert_eq!(s.begin_part("a1", 2).expect("held"), None);
    assert!(matches!(s.resolve_part("a9", true), Err(Error::Unknown("answer"))));
    assert_eq!(s.resolve_part("a1", false).expect("resolve"), 1);
    assert_eq!(marks(&s, "a1"), [SENT, FAILED, PENDING]);
    assert!(matches!(s.resolve_part("a1", true), Err(Error::Illegal(_))), "nothing uncertain");
    assert!(s.begin_part("a1", 2).expect("goes on").is_some());
    s.fail_answer("a1", false).expect("fail");
    assert_eq!(reports(&s), want, "one per answer");
}

#[test]
fn a_part_said_to_have_arrived_counts_as_sent() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    s.begin_part("a1", 0).expect("begin");
    s.mark_part("a1", 0, UNCERTAIN).expect("uncertain");
    s.resolve_part("a1", true).expect("resolve");
    assert_eq!(marks(&s, "a1"), [PartMark::Sent { message_id: None }]);
    assert!(s.outgoing().expect("outgoing")[0].to_confirm());
}

#[test]
fn an_interrupted_send_is_reported_by_the_next_start() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    s.begin_part("a1", 0).expect("begin");
    drop(s);
    for _ in 0..2 {
        let s = p.open();
        assert_eq!(marks(&s, "a1"), [UNCERTAIN, PENDING]);
        assert_eq!(reports(&s), [report_of(Outcome::Uncertain, "a1")]);
        assert_eq!(outgoing(&s), ["a1"]);
    }
}

#[test]
fn a_refusal_fails_the_rest_and_may_mark_the_customer() {
    let state = |s: &Store| s.customer(TelegramId(CHAT)).expect("read").expect("customer").state;
    for (before, left, after) in [
        (CustomerState::Active, false, CustomerState::Active),
        (CustomerState::Active, true, CustomerState::Left),
        (CustomerState::Blocked, true, CustomerState::Blocked),
    ] {
        let p = Place::new();
        let s = p.create();
        open_request(&s);
        s.store_answer(&answer("a1", &["x", "y", "z"])).expect("answer");
        send(&s, "a1", 0);
        s.begin_part("a1", 1).expect("begin");
        s.set_customer_state(TelegramId(CHAT), before).expect("state");
        s.fail_answer("a1", left).expect("fail");
        assert_eq!(marks(&s, "a1"), [SENT, FAILED, FAILED]);
        assert_eq!((state(&s), reports(&s)), (after, vec![report_of(Outcome::Failed, "a1")]));
        assert_eq!(outgoing(&s), Vec::<String>::new(), "never confirmed");
    }
}

#[test]
fn a_report_is_a_message_of_nobody() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    let m1 = NewAnswer { closes_request: false, ..answer("m1", &["wait"]) };
    s.store_answer(&m1).expect("message");
    s.fail_answer("m1", false).expect("fail");
    let find = || s.inbox().expect("inbox").into_iter().find(|m| m.report.is_some()).expect("report");
    let m = find();
    assert_eq!((m.chat_id, m.state, m.text.is_none(), m.seq), (NOBODY, InboxState::New, true, 3));
    assert!(!m.report.as_ref().expect("report").is_answer);
    assert!(m.key.as_str().starts_with("tg1:") && m.key.as_str().len() == 68);
    // through the same steps as any other, though there is no such customer
    s.store_body(&m.key, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&m.key, "r2", 9).expect("id");
    s.reopen_request(&m.key).expect("reopen");
    s.store_request_id(&m.key, "r2", 9).expect("id");
    assert!(s.close_report("r2").expect("close"));
    assert!(!s.close_report("r2").expect("answered once more"));
    let m = find();
    assert_eq!((m.state, m.ended, m.body.is_none(), m.closed_at.is_some()), (InboxState::Closed, None, true, true));
    assert!(matches!(s.close_report("r1"), Err(Error::Illegal(_))), "a customer's request");
    assert!(matches!(s.close_report("r9"), Err(Error::Unknown("request"))));
}

#[test]
fn a_new_answer_drops_what_is_not_sent_of_the_old() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.store_answer(&NewAnswer { closes_request: false, ..answer("m1", &["news"]) }).expect("message");
    s.store_answer(&answer("a1", &["x", "y", "z"])).expect("answer");
    send(&s, "m1", 0);
    s.store_answer(&NewAnswer { closes_request: false, ..answer("m2", &["more"]) }).expect("message");
    send(&s, "a1", 0);
    s.begin_part("a1", 1).expect("begin");
    s.store_answer(&answer("a2", &["better"])).expect("replacement");
    assert_eq!(marks(&s, "a1"), [SENT, PartMark::Sending, DROPPED], "one is on its way");
    assert_eq!(marks(&s, "m2"), [PENDING], "a message is no answer");
    s.mark_part("a1", 1, SENT).expect("sent");
    assert_eq!(outgoing(&s), ["m1", "m2", "a2"], "the old one is not confirmed");
    assert_eq!(state_of(&s, &key), InboxState::Closed);
    assert!(reports(&s).is_empty());
}

#[test]
fn an_answer_that_holds_again_is_sent_after_all() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    send(&s, "a1", 0);
    s.store_answer(&answer("a2", &["better"])).expect("replacement");
    assert!(s.store_answer(&answer("a1", &["x", "y"])).expect("again"));
    assert_eq!((marks(&s, "a1"), marks(&s, "a2")), (vec![SENT, PENDING], vec![DROPPED]));
    assert_eq!(s.begin_part("a1", 1).expect("begin"), Some(Private::new("y")));
    assert_eq!(s.request("r1").expect("read").expect("request").answers, ["a1", "a2"]);
    // cut elsewhere by another build: what is missing cannot be told
    s.mark_part("a1", 1, PENDING).expect("not sent");
    s.store_answer(&answer("a2", &["better"])).expect("again");
    s.store_answer(&answer("a1", &["x", "y1", "y2"])).expect("again");
    assert_eq!(marks(&s, "a1"), [SENT, FAILED]);
    assert_eq!(reports(&s), [report_of(Outcome::Failed, "a1")]);
}

#[test]
fn a_withdrawn_answer_opens_its_request_again() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    s.withdraw_answer("a1", true).expect("withdraw");
    assert_eq!((marks(&s, "a1"), state_of(&s, &key)), (vec![DROPPED, DROPPED], InboxState::Open));
    let m = s.message(&key).expect("read").expect("message");
    assert!(m.body.is_some() && m.closed_at.is_none(), "it can be sent once more");
    s.store_answer(&answer("a2", &["x"])).expect("answer");
    s.withdraw_answer("a2", false).expect("withdraw");
    assert_eq!((marks(&s, "a2"), state_of(&s, &key)), (vec![DROPPED], InboxState::Closed));
    assert!(outgoing(&s).is_empty() && reports(&s).is_empty());
}

#[test]
fn what_is_done_leaves_the_outgoing_list() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    assert_eq!(outgoing(&s), ["a1"]);
    send(&s, "a1", 0);
    assert_eq!(outgoing(&s), ["a1"], "to be confirmed");
    s.set_confirmed("a1").expect("confirmed");
    s.set_confirmed("a1").expect("twice");
    s.set_confirmed("a9").expect("deleted meanwhile");
    assert_eq!(outgoing(&s), Vec::<String>::new());
    // the list alone is read, not the history
    s.store_answer(&answer("a2", &["y"])).expect("answer");
    let old = s.sealer.record_key(Table::Outbox, b"a1");
    raw_put(&s, Table::Outbox, &old, b"broken");
    assert!(s.outbox().is_err());
    assert_eq!(outgoing(&s), ["a2"]);
    send(&s, "a2", 0);
}

#[test]
fn a_removed_customer_leaves_nothing_outgoing() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    send(&s, "a1", 0);
    s.remove_customer(TelegramId(CHAT)).expect("remove");
    assert_eq!(outgoing(&s), Vec::<String>::new());
}

#[test]
fn texts_go_with_the_commit_that_settles_the_last_answer() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    let texts = |id: &str| s.answer(id).expect("read").expect("answer").parts.iter().filter(|p| p.text.is_some()).count();
    let asked = || s.message(&key).expect("read").expect("message").text.is_some();
    s.store_answer(&NewAnswer { closes_request: false, ..answer("m1", &["wait"]) }).expect("message");
    send(&s, "m1", 0);
    assert!(texts("m1") == 0 && asked(), "the request is open");
    s.store_answer(&NewAnswer { closes_request: false, ..answer("m2", &["wait"]) }).expect("message");
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    send(&s, "a1", 0);
    assert_eq!(texts("a1"), 2, "an uncertain one has to be shown");
    send(&s, "a1", 1);
    assert!(texts("a1") == 0 && asked(), "m2 is not settled");
    s.fail_answer("m2", false).expect("fail");
    assert!(!asked());
    assert_eq!(s.message(&key).expect("read").expect("message").body, None);
}

#[test]
fn entries_without_a_recipient_are_noted_once() {
    let p = Place::new();
    let s = p.create();
    let mut commits = s.commits();
    assert!(s.note("x", Unclaimed::NoText).expect("note"));
    assert!(s.note("y", Unclaimed::UnknownRequest).expect("note"));
    commits.borrow_and_update();
    assert!(!s.note("x", Unclaimed::NoText).expect("note"));
    s.keep_notes(|_| true).expect("keep");
    assert!(!commits.has_changed().expect("open"), "no write without news");
    drop(s);
    let s = p.open();
    s.keep_notes(|id| id == "y").expect("keep");
    assert_eq!(s.notes().expect("notes"), [Note { id: "y".into(), why: Unclaimed::UnknownRequest }]);
    assert!(s.note("x", Unclaimed::NoText).expect("note"), "listed again");
    assert!(s.note("y", Unclaimed::NoText).expect("note"), "its request is known by now");
    let y = Note { id: "y".into(), why: Unclaimed::NoText };
    assert_eq!(s.notes().expect("notes").into_iter().filter(|n| n.id == "y").collect::<Vec<_>>(), [y]);
}

#[test]
fn a_closed_request_is_forgotten_after_thirty_days() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.commit_batch(12, &[msg(2, "refused"), msg(3, "still open")]).expect("batch");
    let keys: Vec<_> = s.inbox().expect("inbox").into_iter().map(|m| m.key).collect();
    s.close_request(&keys[1], Ended::Discarded).expect("close");
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    let count = |t| raw_get(&s, t).len();
    let run = |now: i64| {
        let mut sweep = Sweep::default();
        (0..9).map(|_| s.clean_up(now, &mut sweep, 2).expect("clean up")).sum::<usize>()
    };
    let now = crate::store::db::unix_now();
    assert_eq!(run(now + MAP_KEPT + 60), 1, "the answer is not sent");
    send(&s, "a1", 0);
    assert_eq!(run(now + MAP_KEPT + 60), 0, "nor confirmed");
    s.set_confirmed("a1").expect("confirmed");
    assert_eq!(run(now + MAP_KEPT - 60), 0);
    assert_eq!(s.message(&key).expect("read").expect("message").closed_at.map(|t| (t - now).abs() < 60), Some(true));
    assert_eq!(run(now + MAP_KEPT + 60), 1);
    assert_eq!([Table::Inbox, Table::Requests, Table::Outbox, Table::Versions].map(count), [1, 0, 0, 0]);
    assert_eq!(s.inbox().expect("inbox")[0].key, keys[2]);
}

#[test]
fn one_run_of_the_deletion_is_bounded() {
    let p = Place::new();
    let s = p.create();
    let many: Vec<_> = (1..=20).map(|i| msg(i, "x")).collect();
    s.commit_batch(30, &many).expect("batch");
    for m in s.inbox().expect("inbox") {
        s.close_request(&m.key, Ended::Discarded).expect("close");
    }
    let later = crate::store::db::unix_now() + MAP_KEPT + 60;
    let mut sweep = Sweep::default();
    let runs: Vec<usize> = (0..8).map(|_| s.clean_up(later, &mut sweep, 6).expect("clean up")).collect();
    assert_eq!(runs.iter().sum::<usize>(), 20, "{runs:?}");
    assert!(runs.iter().all(|n| *n <= 6), "{runs:?}");
    let mut commits = s.commits();
    commits.borrow_and_update();
    (0..8).for_each(|_| assert_eq!(s.clean_up(later, &mut sweep, 6).expect("clean up"), 0));
    assert!(!commits.has_changed().expect("open"), "nothing to delete, nothing written");
}

#[test]
fn a_part_that_did_not_go_is_dropped_if_the_answer_was_replaced_meanwhile() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    s.begin_part("a1", 0).expect("begin");
    s.store_answer(&answer("a2", &["y"])).expect("next");
    s.mark_part("a1", 0, PENDING).expect("not sent");
    assert_eq!((marks(&s, "a1"), marks(&s, "a2")), (vec![DROPPED], vec![PENDING]));
    s.begin_part("a2", 0).expect("begin");
    s.mark_part("a2", 0, PENDING).expect("not sent");
    assert_eq!(marks(&s, "a2"), [PENDING], "the newest stays");
}

#[test]
fn an_answer_nobody_can_read_ends_its_request_until_one_with_text_comes() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    s.answer_without_text("r1").expect("replaced");
    assert_eq!((marks(&s, "a1"), outgoing(&s)), (vec![DROPPED], vec![]));
    let find = || s.message(&key).expect("read").expect("message");
    assert_eq!((find().ended, find().text), (Some(Ended::NoText), None));
    s.answer_without_text("r1").expect("again");
    s.store_answer(&answer("a2", &["y"])).expect("next");
    assert_eq!((find().ended, marks(&s, "a2")), (None, vec![PENDING]));
    assert!(matches!(s.answer_without_text("r9"), Err(Error::Unknown("request"))));
}
