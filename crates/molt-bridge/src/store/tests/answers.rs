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
    Report { outcome, request_id: "r1".into(), answer_id: Some(answer.into()), is_answer: true }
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
    s.fail_answer("a1").expect("fail");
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
        if left { assert!(s.customer_left("a1", 1).expect("left")) } else { s.fail_answer("a1").expect("fail") }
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
    s.fail_answer("m1").expect("fail");
    let find = || s.inbox().expect("inbox").into_iter().find(|m| m.report.is_some()).expect("report");
    let m = find();
    assert_eq!((m.chat_id, m.state, m.text.is_none(), m.seq), (NOBODY, InboxState::New, true, 4));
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
    s.reply(|tx| tx.withdraw_answer("a1", true)).expect("withdraw");
    assert_eq!((marks(&s, "a1"), state_of(&s, &key)), (vec![DROPPED, DROPPED], InboxState::Open));
    let m = s.message(&key).expect("read").expect("message");
    assert!(m.body.is_some() && m.closed_at.is_none(), "it can be sent once more");
    s.store_answer(&answer("a2", &["x"])).expect("answer");
    s.reply(|tx| tx.withdraw_answer("a2", false)).expect("withdraw");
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
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
    s.reply(|tx| tx.set_confirmed("a1")).expect("twice");
    s.reply(|tx| tx.set_confirmed("a9")).expect("deleted meanwhile");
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
    assert!(matches!(s.remove_customer(TelegramId(CHAT)), Err(Error::Illegal(_))), "the door waits for a word");
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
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
    s.fail_answer("m2").expect("fail");
    assert!(!asked());
    assert_eq!(s.message(&key).expect("read").expect("message").body, None);
}

#[test]
fn entries_without_a_recipient_are_noted_once() {
    let p = Place::new();
    let s = p.create();
    let mut commits = s.commits();
    assert!(s.reply(|tx| tx.note("x", Unclaimed::NoText, None)).expect("note"));
    assert!(s.reply(|tx| tx.note("y", Unclaimed::UnknownRequest, None)).expect("note"));
    commits.borrow_and_update();
    assert!(!s.reply(|tx| tx.note("x", Unclaimed::NoText, None)).expect("note"));
    s.reply(|tx| tx.keep_notes(|_| true)).expect("keep");
    assert!(!commits.has_changed().expect("open"), "no write without news");
    drop(s);
    let s = p.open();
    s.reply(|tx| tx.keep_notes(|id| id == "y")).expect("keep");
    assert_eq!(s.notes().expect("notes"), [Note { id: "y".into(), why: Unclaimed::UnknownRequest, about: None }]);
    assert!(s.reply(|tx| tx.note("x", Unclaimed::NoText, None)).expect("note"), "listed again");
    assert!(s.reply(|tx| tx.note("y", Unclaimed::NoText, None)).expect("note"), "its request is known by now");
    let y = Note { id: "y".into(), why: Unclaimed::NoText, about: None };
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
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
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
    s.reply(|tx| tx.answer_without_text("r1")).expect("replaced");
    assert_eq!((marks(&s, "a1"), outgoing(&s)), (vec![DROPPED], vec![]));
    let find = || s.message(&key).expect("read").expect("message");
    assert_eq!((find().ended, find().text), (Some(Ended::NoText), None));
    s.reply(|tx| tx.answer_without_text("r1")).expect("again");
    s.store_answer(&answer("a2", &["y"])).expect("next");
    assert_eq!((find().ended, marks(&s, "a2")), (None, vec![PENDING]));
    assert!(matches!(s.reply(|tx| tx.answer_without_text("r9")), Err(Error::Unknown("request"))));
}

#[test]
fn a_withdrawn_part_that_did_not_go_stays_withdrawn() {
    for textless in [false, true] {
        let p = Place::new();
        let s = p.create();
        open_request(&s);
        s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
        s.begin_part("a1", 0).expect("begin");
        if textless { s.reply(|tx| tx.answer_without_text("r1")) } else { s.reply(|tx| tx.withdraw_answer("a1", true)) }.expect("no longer");
        s.mark_part("a1", 0, PENDING).expect("not sent");
        assert_eq!(marks(&s, "a1"), [DROPPED, DROPPED]);
        s.store_answer(&answer("a1", &["x", "y"])).expect("holds again");
        assert_eq!(marks(&s, "a1"), [PENDING, PENDING]);
    }
}

#[test]
fn an_answer_that_holds_again_while_on_its_way_is_sent() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    s.begin_part("a1", 0).expect("begin");
    s.reply(|tx| tx.withdraw_answer("a1", true)).expect("withdraw");
    assert!(!s.answer("a1").expect("read").expect("answer").holds);
    assert!(!s.store_answer(&answer("a1", &["x"])).expect("holds again"), "nothing new to send");
    s.mark_part("a1", 0, PENDING).expect("not sent");
    assert_eq!(marks(&s, "a1"), [PENDING]);
}

#[test]
fn a_sent_answer_that_holds_again_drops_the_one_that_replaced_it() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    send(&s, "a1", 0);
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
    s.store_answer(&answer("a2", &["y"])).expect("next");
    assert!(!s.store_answer(&answer("a1", &["x"])).expect("again"), "it was sent");
    assert_eq!((marks(&s, "a1"), marks(&s, "a2")), (vec![SENT], vec![DROPPED]));
    let holds = |id: &str| s.answer(id).expect("read").expect("answer").holds;
    assert!(holds("a1") && !holds("a2"));
    assert_eq!((state_of(&s, &key), outgoing(&s)), (InboxState::Closed, vec![]));
}

#[test]
fn a_block_that_the_customer_lifted_since_is_not_believed() {
    let state = |s: &Store| s.customer(TelegramId(CHAT)).expect("read").expect("customer").state;
    let ops = |s: &Store, ops: Vec<IntakeOp>| {
        let step = IntakeStep { update_id: 77, at: 9, ops };
        let cap = WaitingCap { messages: 9, bytes: 999 };
        s.commit_intake(Cursor { offset: 78, received_at: 9 }, &[step], cap).expect("intake");
    };
    let id = TelegramId(CHAT);
    for signs in [
        vec![IntakeOp::Left(id), IntakeOp::Returned(id)],
        // a bare /start, while the block itself was never seen
        vec![IntakeOp::Returned(id)],
        vec![IntakeOp::Message(msg(5, "are you there?"))],
        vec![],
    ] {
        let p = Place::new();
        let s = p.create();
        open_request(&s);
        s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
        s.begin_part("a1", 0).expect("begin");
        let back = !signs.is_empty();
        ops(&s, signs);
        assert_eq!(s.customer_left("a1", 0).expect("403"), !back);
        if back {
            assert_eq!((state(&s), marks(&s, "a1")), (CustomerState::Active, vec![PENDING, PENDING]));
            assert!(reports(&s).is_empty());
            s.begin_part("a1", 0).expect("begin");
            assert!(s.customer_left("a1", 0).expect("403"), "no sign since");
        }
        assert_eq!((state(&s), marks(&s, "a1")), (CustomerState::Left, vec![FAILED, FAILED]));
    }
}

#[test]
fn a_failed_answer_is_confirmed_once_its_report_is_taken() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x", "y"])).expect("answer");
    s.begin_part("a1", 0).expect("begin");
    s.mark_part("a1", 0, UNCERTAIN).expect("uncertain");
    let key = s.inbox().expect("inbox").into_iter().find(|m| m.report.is_some()).expect("report").key;
    s.store_body(&key, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&key, "r2", 9).expect("taken");
    assert!(!s.outgoing().expect("outgoing")[0].to_confirm(), "not settled");
    s.resolve_part("a1", false).expect("resolve");
    s.fail_answer("a1").expect("fail");
    assert_eq!(outgoing(&s), ["a1"]);
    assert!(s.outgoing().expect("outgoing")[0].to_confirm());
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
    assert!(outgoing(&s).is_empty());

    s.store_answer(&answer("a2", &["x"])).expect("answer");
    s.fail_answer("a2").expect("fail");
    assert!(outgoing(&s).is_empty(), "not reported yet");
    let key = s.inbox().expect("inbox").pop().expect("report").key;
    s.store_body(&key, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&key, "r3", 9).expect("taken");
    assert_eq!(outgoing(&s), ["a2"]);
}

#[test]
fn an_answer_that_expired_unread_is_reported_once() {
    let want = Report { outcome: Outcome::Expired, request_id: "r1".into(), answer_id: None, is_answer: true };
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.end_request(&key, Ended::Expired).expect("a status says so");
    assert_eq!(reports(&s), std::slice::from_ref(&want));
    assert!(!s.reply(|tx| tx.answer_expired("r1")).expect("a result as well"));
    assert_eq!(reports(&s), std::slice::from_ref(&want));
    // expired itself, it is no reason for another one
    let report = s.inbox().expect("inbox").pop().expect("report").key;
    s.store_body(&report, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&report, "r2", 9).expect("taken");
    assert!(!s.reply(|tx| tx.answer_expired("r2")).expect("expired"));
    assert_eq!((s.inbox().expect("inbox").len(), state_of(&s, &report)), (2, InboxState::Closed));

    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    assert!(s.reply(|tx| tx.answer_expired("r1")).expect("a result says so"));
    let m = s.message(&key).expect("read").expect("message");
    assert_eq!((m.ended, reports(&s)), (Some(Ended::Expired), vec![want.clone()]));
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    assert!(s.reply(|tx| tx.answer_expired("r1")).expect("the next one was never read"));
    assert_eq!((reports(&s), marks(&s, "a1")), (vec![want], vec![DROPPED]));
}

#[test]
fn the_deletion_spares_a_version_renewed_meanwhile() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, "x"), msg(2, "y")]).expect("batch");
    let versions = || -> Vec<Version> { s.all(Table::Versions).expect("versions") };
    let mut old = versions();
    old.iter_mut().for_each(|v| v.at -= MAP_KEPT);
    assert_eq!((s.delete_versions(&old, crate::store::db::unix_now() - MAP_KEPT).expect("delete"), versions().len()), ((), 2));
}

#[test]
fn a_failure_the_dao_was_not_told_of_is_never_forgotten() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    s.store_answer(&answer("a1", &["x"])).expect("answer");
    s.fail_answer("a1").expect("fail");
    let report = s.inbox().expect("inbox").pop().expect("report").key;
    s.store_body(&report, &Private::new("{}"), 1).expect("body");
    s.end_request(&report, Ended::BadRequest).expect("refused for good");
    let later = crate::store::db::unix_now() + MAP_KEPT + 60;
    let run = || {
        let mut sweep = Sweep::default();
        (0..9).map(|_| s.clean_up(later, &mut sweep, 2).expect("clean up")).sum::<usize>()
    };
    assert_eq!(run(), 1, "the report itself");
    assert!(s.message(&key).expect("read").is_some() && s.request("r1").expect("read").is_some());
    assert!(s.overview().expect("read").untold().map(|o| o.id.as_str()).eq(["a1"]));
    assert!(matches!(s.remove_customer(TelegramId(CHAT)), Err(Error::Illegal(_))));
    s.settle_untold("a1").expect("the operator told them");
    assert_eq!(run(), 0, "to be confirmed");
    s.reply(|tx| tx.set_confirmed("a1")).expect("confirmed");
    assert_eq!((run(), s.outbox().expect("outbox").len()), (1, 0));
}

#[test]
fn what_is_to_be_sent_keeps_the_order_of_the_queue() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    let dao = |id: &str| NewAnswer { closes_request: false, ..answer(id, &["x", "y"]) };
    let ids = |s: &Store| s.outgoing().expect("read").into_iter().map(|o| o.id).collect::<Vec<_>>();
    s.reply(|tx| tx.put_in_order(&["m1", "m2", "m3"])).expect("order");
    s.store_answer(&dao("m3")).expect("store");
    s.store_answer(&dao("m1")).expect("store");
    assert_eq!(ids(&s), ["m1", "m3"]);
    // off the queue, it keeps its place; listed anew it goes to the end
    s.reply(|tx| tx.put_in_order(&["m2", "m3"])).expect("order");
    s.store_answer(&dao("m2")).expect("store");
    assert_eq!(ids(&s), ["m1", "m2", "m3"]);
    s.reply(|tx| tx.put_in_order(&["m2", "m3", "m1"])).expect("order");
    assert_eq!(ids(&s), ["m2", "m3", "m1"]);
    drop(s);
    let s = p.open();
    assert_eq!(ids(&s), ["m2", "m3", "m1"]);
    // what has begun is ended first
    assert!(s.begin_part("m1", 0).expect("begin").is_some());
    assert_eq!(ids(&s), ["m1", "m2", "m3"]);
    // the places of what is over go
    s.reply(|tx| tx.put_in_order(&["m2", "m9"])).expect("order");
    s.reply(|tx| tx.put_in_order(&["m2"])).expect("order");
    let mut places: Vec<String> = s.places().expect("read").into_keys().collect();
    places.sort();
    assert_eq!(places, ["m1", "m2", "m3"]);
}

#[test]
fn a_shelved_text_without_a_request_is_given_up_and_noted_after_seven_days() {
    let p = Place::new();
    let s = p.create();
    let now = crate::store::unix_now();
    let new = NewAnswer { closes_request: false, ..answer("m1", &["news"]) };
    s.shelve(&NewAnswer { request_id: "r9".into(), ..new.clone() }).expect("shelve");
    s.shelve(&NewAnswer { id: "m2".into(), ..new }).expect("shelve");
    open_request(&s);
    assert!(s.clear_shelf(now + SHELF_KEPT - 5).expect("clear").is_empty());
    let commits = *s.commits().borrow();
    assert_eq!(s.clear_shelf(now + SHELF_KEPT + 5).expect("clear"), ["m1"]);
    assert_eq!(*s.commits().borrow(), commits + 1);
    assert_eq!(s.notes().expect("notes"), [Note { id: "m1".into(), why: Unclaimed::UnknownRequest, about: Some("r9".into()) }]);
    let left: Vec<String> = s.shelf().expect("read").into_iter().map(|s| s.answer.id).collect();
    assert_eq!(left, ["m2"], "its request is known");
}

#[test]
fn the_same_text_read_again_does_not_wait_longer() {
    let p = Place::new();
    let s = p.create();
    let new = answer("a1", &["x"]);
    s.shelve(&new).expect("shelve");
    let first = s.shelf().expect("read");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.shelve(&new).expect("again");
    assert_eq!(s.shelf().expect("read"), first);
    assert_eq!(s.clear_shelf(first[0].read_at + SHELF_KEPT).expect("clear"), ["a1"]);
    s.shelve(&new).expect("given up");
    assert!(s.shelf().expect("read").is_empty());
}

fn on_the_shelf(s: &Store) -> Vec<String> {
    s.shelf().expect("read").into_iter().map(|s| s.answer.id).collect()
}

#[test]
fn whatever_a_result_shows_takes_the_older_answer_off_the_shelf_in_one_commit() {
    type Shown = fn(&Store);
    let shown: [(Shown, bool, &[&str]); 5] = [
        (|s| s.shelve(&answer("a2", &["y"])).expect("shelve"), false, &["m1", "a2"]),
        (|s| s.reply(|tx| tx.drop_shelved("r1", "")).expect("drop"), false, &["m1"]),
        (|s| assert!(s.store_answer(&answer("a2", &["y"])).expect("store")), true, &["m1"]),
        (|s| s.reply(|tx| tx.answer_without_text("r1")).expect("no text"), true, &["m1"]),
        (|s| assert!(s.reply(|tx| tx.answer_expired("r1")).expect("expired")), true, &["m1"]),
    ];
    for (i, (show, is_known, want)) in shown.into_iter().enumerate() {
        let p = Place::new();
        let s = p.create();
        s.shelve(&NewAnswer { closes_request: false, ..answer("m1", &["news"]) }).expect("shelve");
        s.shelve(&answer("a1", &["x"])).expect("shelve");
        s.shelve(&NewAnswer { request_id: "r9".into(), ..answer("a9", &["x"]) }).expect("shelve");
        if is_known {
            open_request(&s);
        }
        let commits = *s.commits().borrow();
        show(&s);
        assert_eq!(*s.commits().borrow(), commits + 1, "{i}");
        let left: Vec<String> = on_the_shelf(&s).into_iter().filter(|id| id != "a9").collect();
        assert_eq!(left, want, "{i}");
        assert!(!s.claim("a1").expect("no longer there"), "{i}");
        assert!(s.answer("a1").expect("read").is_none(), "{i}");
    }
}

#[test]
fn an_answer_that_waits_did_not_expire() {
    let p = Place::new();
    let s = p.create();
    s.shelve(&answer("a1", &["x"])).expect("shelve");
    let key = open_request(&s);
    assert!(!s.end_request(&key, Ended::Expired).expect("on the shelf"));
    let m = s.message(&key).expect("read").expect("message");
    assert_eq!((m.state, m.answered), (InboxState::Open, true));
    assert!(s.claim("a1").expect("claim"));
    assert!(matches!(s.end_request(&key, Ended::Expired), Err(Error::Illegal(_))), "in the outbox");
    assert_eq!((state_of(&s, &key), marks(&s, "a1")), (InboxState::Closed, vec![PENDING]));
    assert!(reports(&s).is_empty() && on_the_shelf(&s).is_empty());
}

#[test]
fn a_shelf_is_full_by_number_or_by_size() {
    let p = Place::new();
    let s = p.create();
    let shelve = |i: usize, text: &str| {
        s.shelve(&NewAnswer { closes_request: false, ..answer(&format!("m{i}"), &[text]) }).expect("shelve");
    };
    (1..SHELF_MAX).for_each(|i| shelve(i, "x"));
    assert!(!is_full(&s.shelf().expect("read")));
    shelve(0, "x");
    assert!(is_full(&s.shelf().expect("read")));
    (1..SHELF_MAX).for_each(|i| s.unshelve(&format!("m{i}")).expect("unshelve"));
    shelve(1, &"x".repeat(SHELF_BYTES));
    assert!(is_full(&s.shelf().expect("read")));
}

#[test]
fn a_shelved_text_is_sealed_and_leaves_with_the_answer() {
    let p = Place::new();
    let s = p.create();
    let new = NewAnswer { closes_request: false, ..answer("m1", &["on the shelf"]) };
    s.shelve(&new).expect("shelve");
    drop(s);
    let s = p.open();
    assert_eq!(s.shelf().expect("read").into_iter().map(|s| s.answer).collect::<Vec<_>>(), std::slice::from_ref(&new));
    assert!(!format!("{:?}", s.shelf()).contains("on the shelf"));
    assert!(raw_get(&s, Table::Shelf).iter().all(|(_, v)| !v.windows(5).any(|w| w == b"shelf")));
    open_request(&s);
    assert!(s.store_answer(&new).expect("store"));
    assert!(s.shelf().expect("read").is_empty());
    s.shelve(&new).expect("shelve");
    s.unshelve("m1").expect("unshelve");
    assert!(s.shelf().expect("read").is_empty());
}
