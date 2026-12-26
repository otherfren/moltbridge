use std::panic::{catch_unwind, AssertUnwindSafe};

use redb::ReadableDatabase;

use super::*;

impl Store {
    pub(crate) fn assert_index(&self) {
        assert_eq!(self.compare_index().expect("compare"), IndexCheck::Ok);
        assert_eq!(self.payload(), self.sum_rows().expect("bytes"));
    }
}

#[test]
fn index_survives_each_commit() {
    for n in 1..=10 {
        for after in [false, true] {
            let p = Place::new();
            let s = p.create();
            s.start_lineage(&Lineage::new().expect("random")).expect("lineage");
            s.kill_at(n, after);
            let stop = catch_unwind(AssertUnwindSafe(|| {
                let key = open_request(&s);
                s.store_answer(&NewAnswer { closes_request: false, ..answer("a", &["part"]) }).expect("answer");
                s.mark_part("a", 0, PartMark::Sending).expect("sending");
                s.mark_part("a", 0, SENT).expect("sent");
                s.reply(|tx| tx.set_confirmed("a")).expect("confirmed");
                s.close_request(&key, Ended::Discarded).expect("closed");
                assert_eq!(s.clean_up(i64::MAX, &mut Sweep::default(), 100).expect("sweep"), 1);
                s.remove(TelegramId(CHAT), false).expect("remove");
            }));
            assert!(stop.expect_err("kill").is::<Killed>());
            s.assert_index();
            drop(s);
            p.open().assert_index();
        }
    }
}

#[test]
fn index_stamp() {
    let p = Place::new();
    let s = p.create();
    s.start_lineage(&Lineage::new().expect("random")).expect("lineage");
    open_request(&s);
    let tx = begin_write(&s.db).expect("write");
    for table in Table::INDEX {
        tx.delete_table(definition(table)).expect("drop");
    }
    tx.commit().expect("commit");
    let lineage = s.lineage().expect("lineage");
    s.kill_at(1, false);
    let stopped = catch_unwind(AssertUnwindSafe(|| s.rebuild()));
    assert!(stopped.expect_err("rebuild killed").is::<Killed>());
    assert!(s.db.begin_read().expect("read").open_table(definition(Table::Totals)).is_err());
    drop(s);
    let s = p.open();
    assert_eq!(s.lineage().expect("unchanged"), lineage);
    s.assert_index();
    let rows = index_rows(&s);
    drop(s);
    assert!(rows == index_rows(&p.open()), "second open did not reseal");
}

#[test]
fn a_rebuild_says_what_the_commits_wrote() {
    let s = Place::new().create();
    s.start_lineage(&Lineage::new().expect("random")).expect("lineage");
    let now = unix_now();
    for i in 1..=8 {
        let version = NewMessage { update_id: i, edit_date: (i > 1).then_some(now + i), ..msg(1 + i % 2, &format!("v{i}")) };
        s.commit_batch(i + 1, &[version]).expect("version");
        let key = s.inbox().expect("read").into_iter().max_by_key(|m| m.seq).expect("version").key;
        if i > 6 {
            continue;
        }
        s.store_body(&key, &Private::new("{}"), 1).expect("body");
        // half of them outside the hour that is counted
        s.store_request_id(&key, &format!("r{i}"), now - 1200 * i).expect("taken");
        if i == 5 {
            continue;
        }
        if i > 3 {
            s.close_request(&key, Ended::Discarded).expect("close");
            continue;
        }
        let id = format!("a{i}");
        s.store_answer(&NewAnswer { request_id: format!("r{i}"), ..answer(&id, &["one", "two"]) }).expect("answer");
        if i == 3 {
            s.fail_answer(&id).expect("failed");
            continue;
        }
        for part in 0..2 {
            s.mark_part(&id, part, PartMark::Sending).expect("sending");
            // the first answer names one message for both parts
            let message_id = Some(900 + if i == 1 { 0 } else { part as i64 });
            s.mark_part(&id, part, PartMark::Sent { message_id }).expect("sent");
        }
    }
    let opened = || Table::INDEX.map(|t| {
        raw_get(&s, t).into_iter().map(|(k, v)| (s.sealer.open(t, &k, &v).expect("open").to_vec(), k)).collect::<Vec<_>>()
    });
    let written = opened();
    assert!(written.iter().all(|rows| !rows.is_empty()));
    s.assert_index();
    s.rebuild().expect("rebuild");
    assert!(opened() == written, "another index");
}

#[test]
fn a_reference_too_many_or_changed_is_a_mismatch() {
    let s = Place::new().create();
    open_request(&s);
    let (k, v) = raw_get(&s, Table::Refs).pop().expect("row");
    for refs in [r#"{"messages":{"1":"r1","2":"r2"},"answers":{}}"#, r#"{"messages":{"1":"r2"},"answers":{}}"#,
        r#"{"messages":{"1":"r1"},"answers":{"1":"r1"}}"#, "damaged"]
    {
        raw_put(&s, Table::Refs, &k, &s.sealer.seal(Table::Refs, &k, refs.as_bytes()).expect("seal"));
        assert_eq!(s.compare_index().expect("compare"), IndexCheck::Mismatch(vec!["refs"]), "{refs}");
    }
    raw_put(&s, Table::Refs, &k, &v);
    s.assert_index();
    for refs in [r#"{"messages":{"9":"r9"},"answers":{}}"#, r#"{"messages":{},"answers":{}}"#] {
        raw_put(&s, Table::Refs, b"nobody", &s.sealer.seal(Table::Refs, b"nobody", refs.as_bytes()).expect("seal"));
        assert_eq!(s.compare_index().expect("compare"), IndexCheck::Mismatch(vec!["refs"]), "{refs}");
    }
}

#[test]
fn a_stopped_rebuild_leaves_no_index() {
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a", &["part"])).expect("answer");
    s.commit_batch(40, &(12..40).map(|i| msg(i, TEXT)).collect::<Vec<_>>()).expect("batch");
    let tx = begin_write(&s.db).expect("write");
    tx.delete_table(definition(Table::Totals)).expect("drop");
    tx.commit().expect("commit");
    drop(s);
    // in the second pass, in the one over the sizes, and at once
    let rows = || {
        let db = redb::Database::open(p.data.join(DB_FILE)).expect("database");
        let tx = db.begin_read().expect("read");
        assert!(tx.open_table(definition(Table::Totals)).is_err(), "half an index");
        [Table::Unfinished, Table::Refs, Table::Waiting].map(|t| {
            let table = tx.open_table(definition(t)).expect("table");
            table.iter().expect("rows").map(|r| r.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())).expect("row")).collect::<Vec<_>>()
        })
    };
    let before = rows();
    let mut all = u64::MAX;
    for share in [10, 2, 1] {
        let mut asked = Vec::new();
        let stopped = Store::open_with(&p.data, &p.key, &mut |done, total| {
            all = total;
            asked.push(done);
            done <= total - total / share
        });
        assert!(matches!(stopped, Err(Error::Stopped)));
        assert_eq!(asked.last(), Some(&(all - all / share + 1)), "went on");
        assert!(rows() == before, "changed at {share}");
    }
    // the last look comes when all is written, before the commit
    let mut looks = 0;
    let stopped = Store::open_with(&p.data, &p.key, &mut |done, total| {
        looks += usize::from(done == total);
        looks < 2
    });
    assert!(matches!(stopped, Err(Error::Stopped)) && rows() == before);
    p.open().assert_index();
}

#[test]
fn index_mismatch_does_not_stop_backup() {
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("bridge_bot").expect("bot name");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    open_request(&s);
    s.commit_batch(12, &[msg(11, TEXT)]).expect("waiting");
    s.assert_index();
    for (table, field, value) in [
        (Table::Unfinished, "date", 1),
        (Table::Totals, "payload", 0),
    ] {
        let (k, v) = raw_get(&s, table).pop().expect("row");
        let plain = s.sealer.open(table, &k, &v).expect("open");
        let mut row: serde_json::Value = serde_json::from_slice(&plain).expect("row");
        row[field] = value.into();
        let blob = s.sealer.seal(table, &k, &serde_json::to_vec(&row).expect("json")).expect("seal");
        raw_put(&s, table, &k, &blob);
        assert_eq!(s.compare_index().expect("compare"), IndexCheck::Mismatch(vec![table.name()]));
        raw_put(&s, table, &k, &v);
    }
    let tx = begin_write(&s.db).expect("write");
    tx.delete_table(definition(Table::Refs)).expect("drop");
    tx.open_table(definition(Table::Refs)).expect("empty");
    tx.commit().expect("commit");
    assert_eq!(s.compare_index().expect("compare"), IndexCheck::Mismatch(vec!["refs"]));
    drop(s);
    let file = p.data.with_extension("backup");
    let (_, report) = backup::make(&p.data, &p.key, &file).expect("backup");
    assert_eq!(report["index"], "mismatch");
    assert_eq!(report["index_tables"], serde_json::json!(["refs"]));
    let restored = p.data.with_extension("restored");
    backup::restore(&restored, &p.key, &file, false).expect("restore");
    let db = redb::Database::open(restored.join(DB_FILE)).expect("db");
    assert_eq!(db.begin_read().expect("read").list_tables().expect("tables").count(), Table::ALL.len());
    drop(db);
    Store::open(&restored, &p.key).expect("rebuild").assert_index();
    let file = p.data.with_extension("good");
    assert_eq!(backup::make(&restored, &p.key, &file).expect("backup").1["index"], "ok");
}

#[test]
#[cfg(debug_assertions)]
fn index_writes_cannot_be_bypassed() {
    for table in [Table::Inbox, Table::Outbox] {
        for put in [true, false] {
            let s = Store::in_memory().expect("store");
            let result = catch_unwind(AssertUnwindSafe(|| s.write(|tx| {
                if put { tx.put(table, b"x", &false) } else { tx.remove(table, b"x") }
            })));
            assert!(result.is_err(), "generic write accepted");
        }
    }
}

#[test]
fn older_build_changes_the_stamp() {
    let p = Place::new();
    let s = p.create();
    s.start_lineage(&Lineage::new().expect("random")).expect("start");
    open_request(&s);
    s.store_answer(&answer("a", &["first", "second"])).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    s.mark_part("a", 0, PartMark::Uncertain).expect("report");
    s.resolve("a", 0, true).expect("resolve");
    s.mark_part("a", 1, PartMark::Sending).expect("second");
    let lineage = s.lineage().expect("lineage");
    assert!(!raw_get(&s, Table::Totals).is_empty(), "missing stamp before settlement");
    // Already reported, so the older settlement changes neither seq nor lineage.
    let mut o = s.answer("a").expect("read").expect("answer");
    assert!(o.reported);
    o.parts[1].mark = PartMark::Uncertain;
    let k = s.sealer.record_key(Table::Outbox, b"a");
    let v = s.sealer.seal(Table::Outbox, &k, &serde_json::to_vec(&o).expect("answer")).expect("seal");
    raw_put(&s, Table::Outbox, &k, &v);
    drop(s);
    let s = p.open();
    assert_eq!(s.lineage().expect("lineage"), lineage);
    s.assert_index();
    let mut next = lineage.expect("lineage");
    next.commits += 1;
    let k = s.sealer.record_key(Table::Meta, b"lineage");
    let v = s.sealer.seal(Table::Meta, &k, &serde_json::to_vec(&next).expect("lineage")).expect("seal");
    raw_put(&s, Table::Meta, &k, &v);
    assert_eq!(s.compare_index().expect("compare"), IndexCheck::Rebuild);
    drop(s);
    p.open().assert_index();
}

fn index_rows(s: &Store) -> [Vec<(Vec<u8>, Vec<u8>)>; Table::INDEX.len()] {
    Table::INDEX.map(|t| raw_get(s, t))
}

#[test]
fn closed_versions_and_sent_parts_leave_with_their_request() {
    let p = Place::new();
    let s = p.create();
    let now = unix_now();
    for i in 1..=6 {
        let version = NewMessage {
            update_id: i, edit_date: (i > 1).then_some(now + i), reply_to: Some(900), ..msg(1, &format!("v{i}"))
        };
        s.commit_batch(i + 1, &[version]).expect("version");
        if i == 6 {
            break;
        }
        let key = s.inbox().expect("read").pop().expect("version").key;
        s.store_body(&key, &Private::new("{}"), 1).expect("body");
        s.store_request_id(&key, &format!("r{i}"), now - 120).expect("taken");
        if i == 1 {
            s.store_answer(&answer("a", &["part"])).expect("answer");
            s.mark_part("a", 0, PartMark::Sending).expect("sending");
            s.mark_part("a", 0, SENT).expect("sent");
            s.reply(|tx| tx.set_confirmed("a")).expect("confirmed");
        } else {
            s.close_request(&key, Ended::Discarded).expect("close");
        }
    }
    let edit = s.inbox().expect("read").pop().expect("edit");
    assert_eq!(s.request_of(&edit, 1).expect("edit").as_deref(), Some("r5"));
    assert_eq!(s.request_of(&edit, 900).expect("reply").as_deref(), Some("r1"));
    assert_eq!(s.submissions().expect("recent").1.len(), 5);
    crate::flow::submit::check_decisions(&s);
    assert_eq!(s.clean_up(i64::MAX, &mut Sweep::default(), 100).expect("sweep"), 5);
    s.assert_index();
    crate::flow::submit::check_decisions(&s);
    assert!(s.submissions().expect("recent").1.is_empty());
    assert_eq!(s.request_of(&edit, 900).expect("reply"), None);
    assert_eq!(s.request_of(&edit, 1).expect("edit"), None);
}

#[test]
fn reports_do_not_share_a_reference_row() {
    let s = Place::new().create();
    open_request(&s);
    s.store_answer(&answer("a", &["part"])).expect("answer");
    s.fail_answer("a").expect("failed");
    let report = s.submissions().expect("reports").0.pop().expect("report");
    s.store_body(&report.key, &Private::new("{}"), 1).expect("body");
    s.store_request_id(&report.key, "delivery", 7).expect("taken");
    assert_eq!(raw_get(&s, Table::Refs).len(), 1);
    s.rebuild().expect("rebuild");
    assert_eq!(raw_get(&s, Table::Refs).len(), 1);
    s.assert_index();
}

#[test]
fn higher_index_version_is_rebuilt() {
    let p = Place::new();
    let s = p.create();
    let (k, v) = raw_get(&s, Table::Totals).pop().expect("totals");
    let plain = s.sealer.open(Table::Totals, &k, &v).expect("open");
    let mut row: serde_json::Value = serde_json::from_slice(&plain).expect("row");
    row["stamp"]["version"] = u32::MAX.into();
    let blob = s.sealer.seal(Table::Totals, &k, &serde_json::to_vec(&row).expect("json")).expect("seal");
    raw_put(&s, Table::Totals, &k, &blob);
    assert_eq!(s.compare_index().expect("compare"), IndexCheck::Rebuild);
    drop(s);
    let s = p.open();
    assert!(raw_get(&s, Table::Totals)[0].1 != blob, "higher version reused");
    s.assert_index();
}

#[test]
fn backup_recognizes_an_absent_index() {
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("bridge_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("random")).expect("finish");
    let tx = begin_write(&s.db).expect("write");
    for t in Table::INDEX {
        tx.delete_table(definition(t)).expect("drop");
    }
    tx.commit().expect("drop index");
    drop(s);
    let (_, report) = backup::make(&p.data, &p.key, &p.data.with_extension("archive")).expect("backup");
    assert_eq!(report["index"], "rebuild");
}

#[test]
fn deleting_text_does_not_change_tracking() {
    let s = Place::new().create();
    let key = open_request(&s);
    s.store_answer(&answer("a", &["part"])).expect("answer");
    s.mark_part("a", 0, PartMark::Sending).expect("sending");
    s.mark_part("a", 0, SENT).expect("sent");
    s.write(|tx| tx.track("a", false)).expect("untrack");
    s.delete_text(&key).expect("delete text");
    assert!(s.outgoing().expect("outgoing").is_empty());
}

impl Store {
    pub(crate) fn change_index_date(&self) {
        let (k, v) = raw_get(self, Table::Waiting).pop().expect("waiting");
        let plain = self.sealer.open(Table::Waiting, &k, &v).expect("open");
        let mut row: db::index::Waiting = serde_json::from_slice(&plain).expect("row");
        row.values_mut().next().expect("first").date += 1;
        let blob = self.sealer.seal(Table::Waiting, &k, &serde_json::to_vec(&row).expect("json")).expect("seal");
        raw_put(self, Table::Waiting, &k, &blob);
    }
}

#[test]
fn waiting_transitions() {
    let p = Place::new();
    let s = p.create();
    let batch: Vec<_> = (1..=5).map(|i| msg(i, TEXT)).collect();
    s.commit_batch(6, &batch).expect("batch");
    let rows = s.inbox().expect("messages");
    let check = |head: Option<i64>| {
        s.assert_index();
        crate::flow::submit::check_decisions(&s);
        let (items, _) = s.submissions().expect("submissions");
        assert!(items.iter().filter(|m| m.state == InboxState::New).map(|m| m.message_id).eq(head));
        assert!(s.unfinished().expect("answers").iter().all(|m| m.state != InboxState::New));
    };
    check(Some(1));
    s.close_request(&rows[2].key, Ended::Withdrawn).expect("withdraw");
    check(Some(1));
    s.set_customer_state(TelegramId(CHAT), CustomerState::Blocked).expect("block");
    assert!(!s.store_body(&rows[0].key, &Private::new("{}"), 1).expect("blocked"));
    check(Some(1));
    s.set_customer_state(TelegramId(CHAT), CustomerState::Active).expect("active");
    let seen = s.submissions().expect("before").0.remove(0);
    assert!(s.store_body(&rows[0].key, &Private::new("{}"), 1).expect("send"));
    assert!(s.for_submit(&seen).expect("stale").is_none());
    check(Some(2));
    s.store_request_id(&rows[0].key, "r1", 7).expect("taken");
    check(Some(2));
    s.close_request(&rows[0].key, Ended::Discarded).expect("close");
    check(Some(2));
    s.close_request(&rows[4].key, Ended::Withdrawn).expect("tail");
    check(Some(2));
    s.close_request(&rows[1].key, Ended::Withdrawn).expect("head");
    check(Some(4));
    assert!(s.remove(TelegramId(CHAT), true).expect("remove").removed);
    check(None);
}

#[tokio::test]
async fn mixed_waiting_views() {
    use serde_json::json;
    use InboxState::*;
    let p = Place::new();
    let s = p.create();
    open_request(&s);
    s.store_answer(&answer("a", &["part"])).expect("answer");
    s.fail_answer("a").expect("failed");
    s.write(|tx| tx.report_expired("another")).expect("expiry");
    for id in [2, 3] {
        s.add_customer(&customer(id)).expect("customer");
    }
    let batch: Vec<_> = [CHAT, CHAT, CHAT, CHAT, 2, 2, 3].into_iter().zip(11..).map(|(id, i)| NewMessage {
        chat_id: TelegramId(id), edit_date: (i == 14).then_some(42), ..msg(i, TEXT)
    }).collect();
    assert_eq!(s.commit_batch(18, &batch).expect("batch"), added(7));
    s.set_customer_state(TelegramId(2), CustomerState::Blocked).expect("block");
    s.set_customer_state(TelegramId(3), CustomerState::Left).expect("leave");
    for m in &batch[..2] {
        let key = s.sealer.idempotency_key(42, m);
        assert!(s.store_body(&key, &Private::new("{}"), 1).expect("body"));
        if m.message_id == 11 {
            s.leave_undecided(&key).expect("undecided");
        }
    }
    s.assert_index();
    crate::flow::submit::check_decisions(&s);
    let full = s.inbox().expect("full");
    let heads = s.submissions().expect("submissions").0;
    let (status, customers) = crate::control::views(s, &p.data).await;
    let count = |state| full.iter().filter(|m| m.report.is_none() && m.state == state).count();
    let oldest = full.iter().filter(|m| m.report.is_none() && matches!(m.state, New | Undecided | Submitting))
        .map(|m| m.edit_date.unwrap_or(m.date)).min().expect("oldest");
    assert_eq!(status["messages"], json!({
        "new": count(New), "submitting": count(Submitting), "undecided": count(Undecided),
        "open": count(Open), "closed": count(Closed), "oldest_waiting_s": status["now"].as_i64().expect("now") - oldest
    }));
    let new = |id| full.iter().filter(|m| m.chat_id.0 == id && m.state == New).count();
    assert_eq!(status["held"], json!({"customer_blocked": new(2), "customer_left": new(3),
        "earlier_message_undecided": new(CHAT)}));
    assert_eq!(status["requests"]["reports_unfinished"], new(0));
    assert_eq!(status["untold"], json!([]));
    let list = customers["customers"].as_array().expect("customers");
    assert_eq!(list.len(), 3);
    for (row, id) in list.iter().zip([2, 3, CHAT]) {
        let theirs = || full.iter().filter(|m| m.chat_id.0 == id);
        assert_eq!(row["id"], id);
        assert_eq!(row["waiting"], theirs().filter(|m| matches!(m.state, New | Undecided | Submitting)).count());
        assert_eq!(row["open"], theirs().filter(|m| m.state == Open).count());
        let keys: Vec<_> = theirs().filter(|m| m.state == Undecided).map(|m| m.key.as_str()).collect();
        assert_eq!(row["undecided"], json!(keys));
    }
    let mut chats = std::collections::HashSet::new();
    let expected = full.iter().filter(|m| m.state != Closed && (m.state != New || chats.insert(m.chat_id)));
    assert!(heads.into_iter().eq(expected.map(Unfinished::from)));
}

#[test]
fn waiting_comparison_and_rebuild() {
    let p = Place::new();
    let s = p.create();
    s.commit_batch(3, &[msg(1, TEXT), msg(2, TEXT)]).expect("batch");
    s.change_index_date();
    assert_eq!(s.compare_index().expect("compare"), IndexCheck::Mismatch(vec!["waiting"]));
    let tx = begin_write(&s.db).expect("write");
    tx.delete_table(definition(Table::Waiting)).expect("drop");
    tx.commit().expect("commit");
    assert_eq!(s.compare_index().expect("compare"), IndexCheck::Rebuild);
    drop(s);
    let s = p.open();
    s.assert_index();
    assert_eq!(s.submissions().expect("rebuilt").0.len(), 1);
}
