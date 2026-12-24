use super::super::seal::check_owner;
use super::*;

#[test]
fn a_lineage_counts_commits_but_not_the_one_at_open() {
    let p = Place::new();
    let s = p.create();
    assert_eq!(s.lineage().expect("read"), None);
    s.start_lineage(&Lineage::new().expect("random")).expect("start");
    let before = s.lineage().expect("read").expect("some");
    s.set_bot_name("b").expect("name");
    s.set_bot_name("b").expect("the same");
    let key = open_request(&s);
    let request = s.message(&key).expect("read").expect("message").request_id.expect("id");
    s.store_answer(&NewAnswer { request_id: request, ..answer("a", &["one"]) }).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    let after = s.lineage().expect("read").expect("some");
    assert!(after.id == before.id && after.commits > before.commits + 3);
    drop(s);
    for _ in 0..2 {
        let s = p.open();
        assert_eq!(marks(&s, "a"), [PartMark::Uncertain]);
        assert_eq!(s.lineage().expect("read"), Some(after.clone()));
    }
}

#[test]
fn what_a_removal_drops_and_what_it_waits_for() {
    let p = Place::new();
    let s = p.create();
    let key = open_request(&s);
    let who = s.message(&key).expect("read").expect("message").chat_id;
    let refused = |why: &str| {
        let before = (s.inbox().expect("inbox"), s.outbox().expect("outbox"));
        let e = s.drop_unsent(who).expect_err("refused").to_string();
        assert!(e.contains(why), "{e}");
        assert_eq!((s.inbox().expect("inbox"), s.outbox().expect("outbox")), before);
    };
    s.commit_batch(900, &[msg(77, "never sent")]).expect("batch");
    refused("open at the DAO");
    let request = s.message(&key).expect("read").expect("message").request_id.expect("id");
    s.store_answer(&NewAnswer { request_id: request, ..answer("a", &["one", "two"]) }).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    refused("uncertain");
    s.mark_part("a", 0, PartMark::Uncertain).expect("uncertain");
    refused("uncertain");
    s.resolve_part("a", true).expect("resolve");
    assert!(!s.drop_unsent(who).expect("dropped"), "the DAO has to be told");
    assert!(!s.drop_unsent(who).expect("again"));
    assert_eq!(marks(&s, "a"), [PartMark::Sent { message_id: None }, PartMark::Failed]);
    let inbox = s.inbox().expect("inbox");
    assert!(inbox.iter().all(|m| m.report.is_some() || (m.state == InboxState::Closed && m.text.is_none())));
    s.set_confirmed("a").expect("confirmed");
    assert!(s.drop_unsent(who).expect("done"));
    s.remove_customer(who).expect("removed");
    assert_eq!(s.customer(who).expect("read"), None);
    assert!(s.inbox().expect("inbox").iter().all(|m| m.report.is_some()), "the DAO is still told");
}

/// Modes and owners as `write_credential` of systemd 257 leaves them.
#[test]
fn a_systemd_credential_is_a_key_file() {
    let me = 1000;
    assert_eq!(check_owner(0o100_600, me, me, me), Ok(()));
    assert_eq!(check_owner(0o100_400, me, me, me), Ok(()), "a file system without access lists");
    assert_eq!(check_owner(0o100_440, 0, 0, me), Ok(()), "root's, with an access list");
    for (mode, uid, gid) in [(0o100_444, 0, 0), (0o100_640, 0, 0), (0o100_440, 0, me), (0o100_440, me, me), (0o100_400, 5, 5)] {
        assert!(check_owner(mode, uid, gid, me).is_err(), "{mode:o} {uid} {gid}");
    }
}

#[test]
fn a_removal_waits_for_the_confirmation() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a", &["one"])).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    s.mark_part("a", 0, PartMark::Sent { message_id: Some(1) }).expect("sent");
    let e = s.drop_unsent(TelegramId(CHAT)).expect_err("unconfirmed").to_string();
    assert!(e.contains("does not know"), "{e}");
    s.set_confirmed("a").expect("confirmed");
    assert!(s.drop_unsent(TelegramId(CHAT)).expect("nothing left"));
    s.remove_customer(TelegramId(CHAT)).expect("removed");
}

/// A failed answer, and its report as the operator finds it.
fn failed(s: &Store) -> IdempotencyKey {
    open_request(s);
    s.store_answer(&answer("a", &["one"])).expect("answer");
    s.fail_answer("a").expect("failed");
    s.inbox().expect("inbox").into_iter().find(|m| m.report.is_some()).expect("report").key
}

#[test]
fn a_failed_answer_whose_report_ended_is_the_operators_to_settle() {
    let p = Place::new();
    let s = p.create();
    let report = failed(&s);
    let to_confirm = || s.answer("a").expect("read").expect("answer").to_confirm();
    assert!(s.untold().expect("read").is_empty(), "the report is on its way");
    assert!(s.settle_untold("a").expect_err("early").to_string().contains("on the way"));
    s.close_request(&report, Ended::Conflict).expect("ended");
    assert_eq!(s.untold().expect("read"), ["a"]);
    assert!(!to_confirm());
    s.settle_untold("a").expect("settled");
    assert!(s.untold().expect("read").is_empty() && to_confirm());
    assert!(s.settle_untold("a").is_err(), "once");
    assert!(s.settle_untold("b").expect_err("unknown").to_string().contains("unknown answer"));
}

#[test]
fn closing_an_undecided_report_settles_its_answer() {
    let p = Place::new();
    let s = p.create();
    let report = failed(&s);
    assert!(s.close_undecided(&report).is_err());
    s.store_body(&report, &Private::new("{}"), 1).expect("body");
    s.leave_undecided(&report).expect("undecided");
    assert!(s.settle_untold("a").expect_err("first").to_string().contains("undecided report"));
    s.close_undecided(&report).expect("closed");
    assert!(s.answer("a").expect("read").expect("answer").to_confirm());
}
