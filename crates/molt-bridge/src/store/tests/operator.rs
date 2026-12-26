use super::super::seal::{check_owner, is_credential};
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
        for discard in [false, true] {
            let e = s.remove(who, discard).expect_err("refused").to_string();
            assert!(e.contains(why), "{e}");
        }
        assert_eq!((s.inbox().expect("inbox"), s.outbox().expect("outbox")), before);
    };
    s.commit_batch(900, &[msg(77, "never sent")]).expect("batch");
    refused("open at the DAO");
    let request = s.message(&key).expect("read").expect("message").request_id.expect("id");
    s.store_answer(&NewAnswer { request_id: request, ..answer("a", &["one", "two"]) }).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    refused("being sent");
    s.mark_part("a", 0, PartMark::Uncertain).expect("uncertain");
    refused("uncertain");
    assert!(s.resolve("a", 1, true).is_err(), "the other part");
    s.resolve("a", 0, true).expect("resolve");
    assert!(s.resolve("a", 0, true).is_err(), "once");
    let e = s.remove(who, false).expect_err("not sent").to_string();
    assert!(e.contains("--discard"), "{e}");
    assert_eq!(marks(&s, "a"), [PartMark::Sent { message_id: None }, PartMark::Pending]);
    let done = s.remove(who, true).expect("discarded");
    assert_eq!(done, Removal { removed: false, messages: 1, answers: 1 }, "the DAO has to be told");
    assert_eq!(marks(&s, "a"), [PartMark::Sent { message_id: None }, PartMark::Failed]);
    refused("does not know of yet");
    let inbox = s.inbox().expect("inbox");
    assert!(inbox.iter().all(|m| m.report.is_some() || (m.state == InboxState::Closed && m.text.is_none())));
    s.reply(|tx| tx.set_confirmed("a")).expect("confirmed");
    assert_eq!(s.remove(who, false).expect("done"), Removal { removed: true, messages: 0, answers: 0 });
    assert_eq!(s.customer(who).expect("read"), None);
    assert!(s.inbox().expect("inbox").iter().all(|m| m.report.is_some()), "the DAO is still told");
}

#[test]
fn a_text_on_the_shelf_counts_for_a_removal_if_its_request_is_theirs() {
    let p = Place::new();
    let s = p.create();
    let news = |id: &str, request: &str| {
        s.shelve(&NewAnswer { request_id: request.into(), closes_request: false, ..answer(id, &["news"]) }).expect("shelve");
    };
    news("m1", "r1");
    news("m9", "r9");
    let key = open_request(&s);
    s.close_request(&key, Ended::Discarded).expect("closed");
    let before = s.shelf().expect("read");
    let who = TelegramId(CHAT);
    let e = s.remove(who, false).expect_err("not sent").to_string();
    assert!(e.contains("--discard"), "{e}");
    assert_eq!((s.shelf().expect("read"), s.outbox().expect("read")), (before, vec![]));
    let done = s.remove(who, true).expect("discarded");
    assert_eq!(done, Removal { removed: false, messages: 0, answers: 1 }, "the DAO has to be told");
    let told: Vec<_> = s.inbox().expect("inbox").into_iter().filter_map(|m| m.report).map(|r| (r.outcome, r.answer_id)).collect();
    assert_eq!(told, [(Outcome::Failed, Some("m1".into()))]);
    s.reply(|tx| tx.set_confirmed("m1")).expect("confirmed");
    assert!(s.remove(who, false).expect("nobody's does not count").removed);
    let left: Vec<String> = s.shelf().expect("read").into_iter().map(|s| s.answer.id).collect();
    assert_eq!(left, ["m9"]);
}

#[test]
fn messages_alone_go_with_the_customer() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, "one"), msg(2, "two")]).expect("batch");
    assert!(s.remove(TelegramId(CHAT), false).is_err());
    let done = s.remove(TelegramId(CHAT), true).expect("removed");
    assert_eq!(done, Removal { removed: true, messages: 2, answers: 0 });
    assert!(s.inbox().expect("inbox").is_empty());
}

/// Modes and owners as `write_credential` of systemd 257 leaves them.
#[test]
fn only_a_systemd_credential_may_be_roots() {
    let me = 1000;
    for credential in [false, true] {
        assert_eq!(check_owner(credential, 0o100_600, me, me, me), Ok(()));
        assert_eq!(check_owner(credential, 0o100_400, me, me, me), Ok(()), "a file system without access lists");
        // with an access list, which may name anybody
        assert_eq!(check_owner(credential, 0o100_440, 0, 0, me).is_ok(), credential);
        for (mode, uid, gid) in [(0o100_444, 0, 0), (0o100_640, 0, 0), (0o100_440, 0, me), (0o100_440, me, me), (0o100_400, 5, 5)] {
            assert!(check_owner(credential, mode, uid, gid, me).is_err(), "{mode:o} {uid} {gid}");
        }
    }
}

#[test]
fn a_credential_lies_right_in_the_directory_systemd_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (dir, file) = (tmp.path().join("credentials"), tmp.path().join("credentials/store.key"));
    fs::create_dir_all(dir.join("deeper")).expect("dir");
    for f in [&file, &tmp.path().join("store.key"), &dir.join("deeper/store.key")] {
        fs::write(f, "").expect("write");
    }
    symlink(tmp.path().join("store.key"), dir.join("link")).expect("link");
    let is = |f: &std::path::Path, d: Option<&std::path::Path>| is_credential(f, d.map(|d| d.as_os_str().to_owned()));
    assert!(is(&file, Some(&dir)));
    assert!(!is(&file, None) && !is(&file, Some("".as_ref())) && !is(&file, Some(tmp.path())));
    assert!(!is(&tmp.path().join("store.key"), Some(&dir)) && !is(&dir.join("deeper/store.key"), Some(&dir)));
    assert!(!is(&dir.join("link"), Some(&dir)), "leads out of it");
}

#[test]
fn the_same_secret_keeps_its_generation() {
    let p = Place::new();
    let s = p.create();
    let (one, two) = (Private::new(KEY), door_key("k2"));
    assert_eq!(s.add_door_key(&one).expect("the same"), 1);
    assert_eq!(s.add_door_key(&two).expect("new"), 2);
    assert_eq!(s.add_door_key(&two).expect("the same"), 2);
    assert!(s.add_door_key(&one).expect_err("older").to_string().contains("replaced"));
    assert_eq!(s.current_door_key().expect("read").expect("key").generation, 2);
}

#[test]
fn a_setup_and_a_renewed_token_are_one_commit_each() {
    let p = Place::new();
    let s = p.create();
    let commits = || *s.commits().borrow();
    let bot = |id, token: &str| Bot { id, token: Private::new(token) };
    let before = commits();
    s.renew_bot(&bot(42, "42:new"), "name").expect("renewed");
    assert_eq!(commits(), before + 1);
    s.set_up(&bot(42, "42:newer"), "other", &door_key("k2"), false).expect("set up");
    assert_eq!(commits(), before + 2);
    assert!(s.set_up(&bot(42, "42:x"), "x", &Private::new("mrk_0123456789abcdee_x"), false).is_err());
    assert!(s.renew_bot(&bot(43, "43:x"), "x").is_err());
    let name = s.bot_name().expect("read");
    assert_eq!((s.bot().expect("read"), name.as_deref()), (Some(bot(42, "42:newer")), Some("other")), "nothing by halves");
}

#[test]
fn a_removal_waits_for_the_confirmation() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a", &["one"])).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    s.mark_part("a", 0, PartMark::Sent { message_id: Some(1) }).expect("sent");
    let e = s.remove(TelegramId(CHAT), true).expect_err("unconfirmed").to_string();
    assert!(e.contains("does not know"), "{e}");
    s.reply(|tx| tx.set_confirmed("a")).expect("confirmed");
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
    let untold = || s.overview().expect("read").untold().map(|o| o.id.clone()).collect::<Vec<_>>();
    let to_confirm = || s.answer("a").expect("read").expect("answer").to_confirm();
    assert!(untold().is_empty(), "the report is on its way");
    assert!(s.settle_untold("a").expect_err("early").to_string().contains("on the way"));
    s.close_request(&report, Ended::Conflict).expect("ended");
    assert_eq!(untold(), ["a"]);
    assert!(!to_confirm());
    s.settle_untold("a").expect("settled");
    assert!(untold().is_empty() && to_confirm());
    assert!(s.settle_untold("a").is_err(), "once");
    assert!(s.settle_untold("b").expect_err("unknown").to_string().contains("unknown answer"));
}

#[test]
fn closing_an_undecided_report_settles_its_answer() {
    let p = Place::new();
    let s = p.create();
    let report = failed(&s);
    let decide = |sent, next, again| s.decide(report.as_str(), Keys { sent, next }, again);
    assert!(decide(1, 1, false).expect_err("early").to_string().contains("not undecided"));
    s.store_body(&report, &Private::new("{}"), 1).expect("body");
    s.leave_undecided(&report).expect("undecided");
    assert!(s.settle_untold("a").expect_err("first").to_string().contains("undecided report"));
    s.add_door_key(&door_key("k2")).expect("renewed");
    for again in [false, true] {
        assert!(matches!(decide(1, 1, again), Err(Error::Stale(Keys { sent: 1, next: 2 }))));
    }
    decide(1, 2, false).expect("closed");
    assert!(s.answer("a").expect("read").expect("answer").to_confirm());
}

#[test]
fn a_key_that_comes_back_is_the_same_secret_under_a_new_number() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(2, &[msg(1, TEXT), msg(2, "two")]).expect("batch");
    let keys: Vec<_> = s.inbox().expect("inbox").into_iter().map(|m| m.key).collect();
    for key in &keys {
        s.store_body(key, &Private::new("{}"), 1).expect("body");
    }
    s.leave_undecided(&keys[1]).expect("undecided");
    assert_eq!(s.add_door_key(&door_key("k2")).expect("renewed"), 2);
    let one = Private::new(KEY);
    assert!(s.renew_door_key(&one, false).is_err());
    assert_eq!(s.renew_door_key(&one, true).expect("back"), 3);
    assert_eq!(s.current_door_key().expect("read").expect("key").secret, one);
    assert_eq!((s.door_key(1).expect("read"), s.door_key(2).expect("read").is_some()), (None, true));
    let body = record(&s, &keys[0]).body.expect("body");
    assert!(body.key_generation == 3 && body.maybe_taken, "still a repeat with the same secret");
    // decided on while the other key was current
    let decide = |sent, next| s.decide(keys[1].as_str(), Keys { sent, next }, true);
    assert!(matches!(decide(1, 2), Err(Error::Stale(Keys { sent: 3, next: 3 }))));
    decide(3, 3).expect("again");
    assert!(record(&s, &keys[1]).body.expect("body").maybe_taken);
    assert_eq!(s.add_door_key(&door_key("k4")).expect("newer"), 4);
}

#[test]
fn machine_key_is_one_atomic_commit() {
    use std::os::unix::process::ExitStatusExt;

    let p = Place::new();
    let s = p.create();
    s.start_lineage(&Lineage::new().expect("random")).expect("start");
    let before = s.lineage().expect("read").expect("lineage");
    s.assert_index();
    drop(s);
    assert_eq!(run_child(&p, "machine").signal(), Some(6));
    let s = p.open();
    assert!(s.machine_key().expect("read").is_none());
    assert_eq!(s.lineage().expect("read"), Some(before.clone()));
    let key = s.ensure_machine_key().expect("create");
    assert_eq!(format!("{key:?}"), "MachineKey(..)");
    assert_eq!(s.ensure_machine_key().expect("again").public(), key.public());
    assert_eq!(s.lineage().expect("read").expect("lineage").commits, before.commits + 1);
    s.assert_index();
    drop(s);
    assert_eq!(p.open().machine_key().expect("read").expect("key").public(), key.public());
}
