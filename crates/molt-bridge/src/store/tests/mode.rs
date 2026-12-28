use redb::ReadableDatabase;
use crate::bridge::{self as b, Dao};
use crate::testing::dao::FakeDao;
use super::*;

const BOT: &str = "0123456789abcdef";
const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CODE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn dao(s: &Store) -> FakeDao {
    let d = FakeDao::new(RID, KEY);
    d.bot(BOT, "42", [3; 32], KEY, &s.ensure_machine_key().expect("identity").public());
    d.invite(BOT, BOT, &Private::new(CODE), 9000);
    d
}

async fn bot(d: &FakeDao) -> b::BotRow {
    d.bots().await.expect("bots").bots.pop().expect("bot")
}

fn counted(s: &Store) {
    assert_eq!(s.payload(), s.sum_rows().expect("sum"));
}

#[tokio::test]
async fn switch_is_one_commit_and_nine_stays_nine_until_then() {
    let p = Place::new();
    let s = p.create();
    let d = dao(&s);
    s.commit_batch(12, &[]).expect("offset");
    let before = Table::ALL.map(|t| raw_get(&s, t));
    drop(s);
    let mut s = p.open();
    assert_eq!(before, Table::ALL.map(|t| raw_get(&s, t)));
    assert!(matches!(s.bridge(), Err(Error::Illegal(_))));
    let named = bot(&d).await;
    s.kill_at(1, false);
    assert!(catch_unwind(AssertUnwindSafe(|| s.begin_bridge(RID, named, &Private::new(KEY), &[row(CHAT)], 0))).is_err_and(|e| e.is::<Killed>()));
    drop(s);
    let mut s = p.open();
    assert_eq!(before, Table::ALL.map(|t| raw_get(&s, t)));
    assert_eq!(s.db.begin_read().expect("read").list_tables().expect("tables").count(), Table::ALL.len()+4);
    s.customers().expect("still old");
    // the commit takes only the customers of the store, all of them
    for rows in [vec![], vec![row(CHAT), row(CHAT + 1)], vec![b::CustomerRow { state: C::Blocked, ..row(CHAT) }]] {
        assert!(matches!(s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &rows, 0), Err(Error::Illegal(_))));
    }
    assert_eq!(before, Table::ALL.map(|t| raw_get(&s, t)));
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0).expect("switch");
    counted(&s);
    assert!(matches!(s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0), Err(Error::Illegal(_))));
    drop(s);
    let s = p.open();
    let tx = s.db.begin_read().expect("read");
    assert!(matches!(db::check_schema(&tx, &s.sealer, 9), Err(Error::Schema { found: 10, known: 9 })));
    assert!(s.bridge().is_ok());
    assert_eq!(s.mark().expect("mark").map(offset), Some(12));
    assert!(matches!(s.customers(), Err(Error::Illegal(_))));
    assert!(matches!(s.commit_batch(14, &[]), Err(Error::Illegal(_))));
    assert!(matches!(s.undo_export(), Err(Error::Illegal(_))));
    assert!(matches!(s.overview(), Err(Error::Illegal(_))));
    counted(&s);
}

/// A switched store that still has a customer, an invitation and the key of the API key mode.
async fn switched(p: &Place) -> Store {
    let s = p.create();
    s.set_bot_name("fiction_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    s.commit_batch(12, &[]).expect("offset");
    s.create_invite(1, 9000).expect("invitation");
    drop(s);
    let mut s = p.open();
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0).expect("switch");
    s
}

const OLD: [Table; 7] = [Table::Customers, Table::Inbox, Table::Requests, Table::Outbox, Table::Versions, Table::Invites, Table::Shelf];

#[tokio::test]
async fn the_first_run_removes_what_the_api_key_mode_left_in_one_commit() {
    use crate::store::mode::Leftovers;
    let p = Place::new();
    let s = switched(&p).await;
    s.check_records().expect("valid");
    let b = s.bridge().expect("bridge");
    assert!(b.leftovers == Some(Leftovers { kept: false }) && b.old_key.as_deref() == db::door_key_id(KEY));
    let old = |s: &Store| OLD.map(|t| raw_get(s, t).len()).iter().sum::<usize>();
    let people = raw_get(&s, Table::People).len();
    assert!(old(&s) >= 2 && people == 1);
    let state = |s: &Store| Store::inspect(&p.data, &p.key, Some(s), false).expect("state");
    assert!(state(&s).bot.is_some() && state(&s).key.is_some());
    s.kill_at(1, false);
    assert!(catch_unwind(AssertUnwindSafe(|| s.end_api_mode())).is_err_and(|e| e.is::<Killed>()));
    drop(s);
    let s = p.open();
    assert!(old(&s) >= 2 && s.bridge().expect("bridge").leftovers == Some(Leftovers { kept: false }));
    assert!(s.end_api_mode().expect("removed"));
    counted(&s);
    drop(s);
    let s = p.open();
    let b = s.bridge().expect("bridge");
    assert!(b.leftovers.is_none() && b.old_key.as_deref() == db::door_key_id(KEY));
    assert!(old(&s) == 0 && raw_get(&s, Table::People).len() == people);
    assert!(state(&s).bot.is_none() && state(&s).key.is_none());
    assert_eq!(s.mark().expect("mark").map(offset), Some(12));
    assert!(matches!(s.compare_index().expect("index"), IndexCheck::Ok));
    s.check_records().expect("valid");
    counted(&s);
    assert!(s.end_api_mode().expect("nothing left"));
}

#[tokio::test]
async fn work_found_in_the_old_tables_keeps_them() {
    use crate::store::mode::Leftovers;
    for case in 0..3 {
        let p = Place::new();
        let s = switched(&p).await;
        match case {
            // somebody the bridge does not know as a person
            0 => s.transaction(true, |tx| tx.remove(Table::People, row(CHAT).customer.as_bytes())).expect("gone"),
            // a message that waits, one not finished
            1 => raw_put(&s, Table::Waiting, b"k", b"v"),
            _ => raw_put(&s, Table::Unfinished, b"k", b"v"),
        }
        let before = OLD.map(|t| raw_get(&s, t));
        assert!(!s.end_api_mode().expect("kept"), "{case}");
        assert!(s.bridge().expect("bridge").leftovers == Some(Leftovers { kept: true }));
        assert!(!s.end_api_mode().expect("kept"));
        assert!(before == OLD.map(|t| raw_get(&s, t)));
    }
}

#[tokio::test]
async fn an_answer_on_its_way_out_is_refused_by_the_switch_and_would_keep_the_old_tables() {
    use crate::store::answers::{OUTGOING, PLACES};
    use crate::store::mode::Leftovers;
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("fiction_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    drop(s);
    let clean = p.raw();
    let s = p.open();
    open_request(&s);
    assert!(s.store_answer(&answer("a1", &["On its way."])).expect("answer"));
    // its message is closed, so only the answer itself says that something is left
    assert!(raw_get(&s, Table::Unfinished).is_empty() && raw_get(&s, Table::Waiting).is_empty());
    assert_eq!(s.outgoing().expect("outgoing").len(), 1);
    let named = [OUTGOING, PLACES].map(|id| s.sealer.record_key(Table::Meta, id));
    let mut rows: Vec<_> = [Table::Inbox, Table::Requests, Table::Outbox, Table::Refs, Table::Totals]
        .into_iter().flat_map(|t| raw_get(&s, t).into_iter().map(move |(k, v)| (t, k, v))).collect();
    rows.extend(raw_get(&s, Table::Meta).into_iter().filter(|(k, _)| named.iter().any(|n| n.as_slice() == k.as_slice()))
        .map(|(k, v)| (Table::Meta, k, v)));
    drop(s);
    let mut s = p.open();
    let refused = s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0);
    assert!(matches!(refused, Err(Error::Illegal("finish outgoing answers first"))));
    drop(s);
    // `switch` lets no such store through; were its rows there all the same, the first run deletes nothing
    fs::write(p.data.join(DB_FILE), clean).expect("clean");
    let mut s = p.open();
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0).expect("switch");
    for (t, k, v) in &rows {
        raw_put(&s, *t, k, v);
    }
    let before = OLD.map(|t| raw_get(&s, t));
    assert!(!before[3].is_empty());
    assert!(!s.end_api_mode().expect("kept"));
    assert!(s.bridge().expect("bridge").leftovers == Some(Leftovers { kept: true }));
    assert!(before == OLD.map(|t| raw_get(&s, t)));
}

#[tokio::test]
async fn closed_messages_and_the_steps_seen_go_and_stay_as_they_should() {
    let p = Place::new();
    let s = p.create();
    s.set_bot_name("fiction_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    assert!(s.add_customer(&customer(1)).expect("customer"));
    // a step of somebody unknown: taken, and nothing kept of it
    let cap = WaitingCap { messages: 9, bytes: 999 };
    s.commit_intake(Cursor { offset: 12, received_at: 21 }, &[message(CHAT + 5, 11, TEXT)], cap).expect("step");
    let d = dao(&s);
    super::load::closed_history(&s, 0, 4);
    drop(s);
    let mut s = p.open();
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(1), row(CHAT)], 0).expect("switch");
    assert!(s.end_api_mode().expect("removed"));
    assert!(raw_get(&s, Table::Inbox).is_empty() && raw_get(&s, Table::Requests).is_empty());
    assert!(matches!(s.compare_index().expect("index"), IndexCheck::Ok));
    s.check_records().expect("valid");
    counted(&s);
    drop(s);
    let s = p.open();
    assert!(matches!(s.compare_index().expect("index"), IndexCheck::Ok));
    // the step seen before the switch is not taken a second time, a new one is
    let comes = |id| IntakeStep { update_id: id, at: id, ops: vec![IntakeOp::Redeem {
        user_id: TelegramId(CHAT + 9), code: Private::new(CODE), at: id, profile: profile("Aurelia"),
    }] };
    take(&s, Cursor { offset: 12, received_at: 21 }, &[comes(11)], &[]).expect("seen");
    assert!(due(&s).redemptions.is_empty());
    take(&s, Cursor { offset: 14, received_at: 21 }, &[comes(13)], &[]).expect("new");
    assert_eq!(due(&s).redemptions.len(), 1);
}

use b::{AdmissionState as A, CustomerState as C, EventResult as E, Signed};

async fn setup(p: &Place) -> (Store, FakeDao) {
    let mut s = p.bare();
    s.set_bot_name("fiction_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[], 0).expect("switch");
    (s, d)
}

fn row(chat: i64) -> b::CustomerRow {
    let context = b::context_id(&[3; 32], "telegram", "42", &chat.to_string());
    b::CustomerRow {
        customer: b::customer_id(BOT, &context), context_id: Some(context), context: None, generation: 1,
        state: C::Active, held_until: None,
    }
}

fn message(chat: i64, id: i64, text: &str) -> IntakeStep {
    IntakeStep { update_id: id, at: id, ops: vec![IntakeOp::Message(NewMessage {
        chat_id: TelegramId(chat), date: id, ..msg(id, text)
    })] }
}

fn start(code: &str) -> IntakeStep {
    IntakeStep { update_id: 1, at: 1, ops: vec![IntakeOp::Redeem {
        user_id: TelegramId(CHAT), code: Private::new(code), at: 1, profile: profile("Aurelia"),
    }] }
}

fn offset(mark: b::Mark) -> i64 {
    let b::Mark::Telegram { offset, .. } = mark else { panic!("not Telegram's") };
    offset
}

/// Telegram's steps as its connector hands them over.
fn take(s: &Store, c: Cursor, steps: &[IntakeStep], to_bot: &[i64]) -> crate::store::Result<()> {
    let steps = crate::telegram::inbound(steps, to_bot, &[], c.received_at).expect("one chat a step");
    s.bridge_intake(b::Mark::Telegram { offset: c.offset, received_at: c.received_at }, &steps).map(drop)
}

fn intake(s: &Store, steps: &[IntakeStep]) {
    let offset = steps.last().expect("steps").update_id + 1;
    take(s, Cursor { offset, received_at: 21 }, steps, &[]).expect("intake");
    assert_eq!(s.mark().expect("mark").map(self::offset), Some(offset));
    counted(s);
}

fn due(s: &Store) -> crate::store::mode::Due {
    s.due(21, "").expect("due")
}

#[tokio::test]
async fn intake_knows_only_open_codes_and_repeats_the_same_operation() {
    let p = Place::new();
    let (s, d) = setup(&p).await;
    intake(&s, &[start(&"a".repeat(64)), message(CHAT, 2, TEXT)]);
    assert!(due(&s).redemptions.is_empty());
    let mut row = bot(&d).await;
    row.invites[0].until = 1;
    s.set_bridge(RID, row).expect("expired");
    intake(&s, &[IntakeStep { update_id: 3, ..start(CODE) }]);
    assert!(due(&s).redemptions.is_empty());
    s.set_bridge(RID, bot(&d).await).expect("refresh");
    let steps = [IntakeStep { update_id: 4, ..start(CODE) }];
    intake(&s, &steps);
    let op = due(&s).redemptions.remove(0).op;
    drop(s);
    let s = p.open();
    intake(&s, &steps);
    assert!(due(&s).redemptions.remove(0).op == op);
    counted(&s);
}

#[tokio::test]
async fn admitted_keeps_ten_or_64_kib_other_ends_delete() {
    for state in [A::Used, A::Ended, A::WrongCode, A::Blocked, A::Expired, A::Declined, A::Admitted { generation: 1 }] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        intake(&s, &[start(CODE)]);
        let op = due(&s).redemptions.remove(0).op;
        s.redemption_answer(&CHAT.to_string(), &op, A::Pending).expect("pending");
        intake(&s, &(2..14).map(|id| message(CHAT, id, TEXT)).collect::<Vec<_>>());
        assert!(due(&s).events.is_empty());
        let admitted = state == A::Admitted { generation: 1 };
        s.redemption_answer(&CHAT.to_string(), &op, state).expect("answer");
        assert!(due(&s).redemptions.is_empty());
        assert_eq!(raw_get(&s, Table::Events).len(), if admitted { 10 } else { 0 });
        assert_eq!(due(&s).contacts.len(), usize::from(admitted));
        counted(&s);
    }
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE), message(CHAT, 2, &"x".repeat(65536)), message(CHAT, 3, TEXT)]);
    let op = due(&s).redemptions.remove(0).op;
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("answer");
    assert_eq!(raw_get(&s, Table::Events).len(), 1);
    counted(&s);
}

#[tokio::test]
async fn events_use_messenger_fields_and_the_known_generation() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    let edit = IntakeStep { update_id: 8, at: 10, ops: vec![IntakeOp::Message(NewMessage {
        update_id: 8, edit_date: Some(10), reply_to: Some(2), omitted: Some("photo".into()), ..msg(4, TEXT)
    })] };
    take(&s, Cursor { offset: 9, received_at: 13 }, &[edit], &[8]).expect("edit");
    let e = due(&s).events.remove(0);
    assert!(e.provider_event == "e:4:10:8" && e.at == 10 && e.omitted.as_deref() == Some("photo"));
    assert!(e.edits == Some(b::event_id(BOT, &e.context_id, 1, "m:4")));
    assert!(matches!(&e.reply_to, Some(b::Target::Message { reference }) if reference == "2"));
    e.signed_as("telegram", RID).expect("signed");
    counted(&s);
}

#[tokio::test]
async fn caps_count_excess_messages_and_bytes() {
    for (n, size) in [(100, 1), (16, 65536)] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        s.take_customers(&[row(CHAT)]).expect("page");
        intake(&s, &(1..=n+1).map(|i| message(CHAT, i, &"x".repeat(size))).collect::<Vec<_>>());
        assert_eq!(raw_get(&s, Table::Events).len(), n as usize);
        assert_eq!(due(&s).dropped, 1);
    }
}

#[tokio::test]
async fn answers_end_only_final_events_and_count_permanent_losses() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    intake(&s, &(1..=5).map(|i| message(CHAT, i, TEXT)).collect::<Vec<_>>());
    for r in [E::Held { until: 30 }, E::Limit { retry_after: 2 }, E::Paused, E::Unknown, E::UnknownCustomer,
        E::AfterEarlier, E::FileMissing, E::Stored, E::Duplicate, E::Conflict, E::StaleGeneration, E::TooLarge]
    {
        let e = due(&s).events.remove(0);
        let id = e.id();
        s.event_answers(&[(e.customer, id.clone(), r)]).expect("answer");
        if !matches!(r, E::Stored | E::Duplicate | E::Conflict | E::StaleGeneration | E::TooLarge) {
            assert!(due(&s).events[0].id() == id);
        }
        counted(&s);
    }
    assert!(due(&s).events.is_empty());
    assert_eq!(due(&s).dropped, 2);
}

#[tokio::test]
async fn generation_block_and_end_discard_but_hold_keeps() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    for gen in 1..=3 {
        s.take_customers(&[b::CustomerRow { generation: gen, ..row(CHAT) }]).expect("active");
        intake(&s, &[message(CHAT, gen.into(), TEXT)]);
        s.take_customers(&[b::CustomerRow { generation: gen, held_until: Some(22), ..row(CHAT) }]).expect("hold");
        assert!(due(&s).events.is_empty());
        assert_eq!(s.due(22, "").expect("released").events.len(), 1);
        if gen > 1 {
            let state = if gen == 2 { C::Blocked } else { C::Ended };
            s.take_customers(&[b::CustomerRow { generation: gen, state, ..row(CHAT) }]).expect("close");
            assert!(raw_get(&s, Table::Events).is_empty());
        }
        counted(&s);
    }
    assert_eq!(due(&s).dropped, 3);
}

#[tokio::test]
async fn contact_changes_once_and_outdated_advances_time() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    let change = |id, name| IntakeStep { update_id: id, at: 5, ops: vec![
        IntakeOp::Profile { user_id: TelegramId(CHAT), profile: profile(name) },
    ] };
    intake(&s, &[change(1, "Aurelia"), change(2, "Aurelia")]);
    let c = due(&s).contacts.remove(0);
    assert_eq!(c.at_ms, 5000);
    s.contact_answer(&c.customer, c.at_ms, b::ContactResult::Outdated { at_ms: 7000 }).expect("outdated");
    let c = due(&s).contacts.remove(0);
    assert_eq!(c.at_ms, 7001);
    s.contact_answer(&c.customer, c.at_ms, b::ContactResult::Stored).expect("stored");
    intake(&s, &[change(3, "Aurelia")]);
    assert!(due(&s).contacts.is_empty());
    intake(&s, &[change(4, "Alba")]);
    assert_eq!(due(&s).contacts[0].at_ms, 7002);
}

#[tokio::test]
async fn a_time_far_ahead_is_not_taken_from_the_door_and_the_intake_goes_on() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    let change = |id, name| IntakeStep { update_id: id, at: 5, ops: vec![
        IntakeOp::Profile { user_id: TelegramId(CHAT), profile: profile(name) },
    ] };
    intake(&s, &[change(1, "Aurelia")]);
    let c = due(&s).contacts.remove(0);
    let ahead = unix_now() as u64 * 1000 + 2 * 86_400_000;
    for at_ms in [ahead, u64::MAX - 1, u64::MAX] {
        let told = s.contact_answer(&c.customer, c.at_ms, b::ContactResult::Outdated { at_ms });
        assert!(matches!(told, Err(Error::Illegal(_))), "{at_ms}");
        assert_eq!(due(&s).contacts[0].at_ms, 5000);
    }
    intake(&s, &[change(2, "Alba")]);
    assert_eq!(due(&s).contacts[0].at_ms, 5001);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_round_opens_only_heads_in_turn() {
    async fn reads(n: i64) -> usize {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        s.take_customers(&(1..=20).map(row).collect::<Vec<_>>()).expect("page");
        intake(&s, &(1..=20*n).map(|i| message(1+i%20, i, TEXT)).collect::<Vec<_>>());
        seal::READS.with(|r| r.set(0));
        let batch = due(&s);
        let count = seal::READS.with(|r| r.get());
        assert_eq!(batch.events.len(), 20);
        let rotated = s.due(21, &batch.events[0].customer).expect("next");
        assert!(rotated.events[0].customer == batch.events[1].customer);
        count
    }
    let small = reads(5).await;
    assert_eq!(small, 41);
    assert_eq!(small, reads(100).await);
}

#[tokio::test]
async fn customers_who_rest_take_no_place_in_a_batch() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&(1..=34).map(row).collect::<Vec<_>>()).expect("page");
    intake(&s, &(1..=34).map(|i| message(i, i, TEXT)).collect::<Vec<_>>());
    let mut ids: Vec<_> = (1..=34).map(|i| row(i).customer).collect();
    ids.sort();
    let rest = &ids[..32];
    let batch = s.due_without(21, "", |c| rest.contains(&c.to_owned())).expect("due");
    assert_eq!(batch.events.iter().map(|e| e.customer.clone()).collect::<Vec<_>>(), ids[32..]);
}

#[tokio::test]
async fn making_the_index_anew_counts_the_bridges_rows_and_leaves_them_as_they_are() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&(1..=3).map(row).collect::<Vec<_>>()).expect("page");
    intake(&s, &(1..=6).map(|i| message(1 + i % 3, i, TEXT)).collect::<Vec<_>>());
    let before = Table::BRIDGE.map(|t| raw_get(&s, t));
    assert!(before[..3].iter().all(|rows| !rows.is_empty()));
    let rows = |t| raw_get(&s, t).len() as u64;
    // every row for its size, and messages and answers once more for what they say
    let all = Table::records(true).map(rows).sum::<u64>() + rows(Table::Inbox) + rows(Table::Outbox);
    let tx = begin_write(&s.db).expect("write");
    tx.delete_table(definition(Table::Totals)).expect("drop");
    tx.commit().expect("commit");
    drop(s);
    let mut last = (0, 0);
    let s = Store::open_with(&p.data, &p.key, &mut |done, total| {
        last = (done, total);
        true
    }).expect("open");
    assert_eq!(last, (all, all));
    assert!(before == Table::BRIDGE.map(|t| raw_get(&s, t)));
    counted(&s);
}

use b::{ActionView, DeliveryState as D, ReportResult as R, ReportTold, Step};

fn told(result: R) -> ReportTold {
    ReportTold { result, stop: None }
}

fn view() -> ActionView {
    ActionView { machine: None,
        action: RID.into(), bot: BOT.into(), customer: row(CHAT).customer, gen: 1, state: D::Waiting,
        until: Some(9000), stop: None, next: None, parts: None, results: Default::default(),
        contradicted: false, text: Some(Private::new("x".repeat(8193))), files: vec![], answers: vec![], begun: None,
    }
}

/// The `begun` this store told at `at`, as the DAO names it.
fn mine(s: &Store, at: u64) -> Option<b::BegunBy> {
    let key = s.machine_key().expect("read").expect("identity");
    Some(b::BegunBy { machine: key.public(), at })
}

fn ack(s: &Store) {
    let report = due(s).reports.remove(0);
    s.report_answer(&report, told(R::Stored), 0).expect("ack");
    counted(s);
}

fn accepted(part: u32) -> Step {
    Step::Accepted { part, reference: (part+10).to_string() }
}

#[tokio::test]
async fn delivery_waits_for_begun_and_each_prior_result() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    s.begin_delivery(&v, 1).expect("begin");
    assert!(matches!(s.send_part(&v, 0, 2), Err(Error::Illegal(_))));
    assert!(matches!(s.part_result(RID, accepted(0), 2), Err(Error::Illegal(_))));
    let r = due(&s).reports.remove(0);
    let Step::Begun { parts } = r.step else { panic!("begun") };
    assert_eq!(parts.len(), 3);
    v.parts = Some(parts);
    v.next = Some(0);
    v.state = D::Begun;
    v.begun = mine(&s, 1);
    assert!(matches!(s.send_part(&v, 0, 2), Err(Error::Illegal(_))));
    ack(&s);
    assert!(matches!(s.send_part(&v, 1, 2), Err(Error::Illegal(_))));
    let (_, text) = s.send_part(&v, 0, 2).expect("first");
    assert_eq!(text.expose().len(), 4096);
    assert!(matches!(s.send_part(&v, 0, 2), Err(Error::Illegal(_))));
    s.part_result(RID, accepted(0), 3).expect("result");
    v.results.insert(0, b::PartResult::Accepted { reference: "10".into() });
    v.next = Some(1);
    assert!(matches!(s.send_part(&v, 1, 4), Err(Error::Illegal(_))));
    ack(&s);
    assert!(matches!(s.end_delivery(RID, Step::Done, 4), Err(Error::Illegal(_))));
    s.send_part(&v, 1, 4).expect("second");
    drop(s);
    let s = p.open();
    let r = due(&s).reports.remove(0);
    assert!(matches!(r.step, Step::Uncertain { part: 1, .. }));
    drop(s);
    let s = p.open();
    assert!(due(&s).reports[0].signed_as("telegram", RID) == r.signed_as("telegram", RID));
    assert!(matches!(s.send_part(&v, 1, 5), Err(Error::Illegal(_))));
    ack(&s);
    s.resolve_delivery(RID, accepted(1), 6).expect("operator");
    assert!(matches!(s.resolve_delivery(RID, accepted(1), 7), Err(Error::Illegal(_))));
    ack(&s);
    s.end_delivery(RID, Step::Cancelled, 8).expect("cancel");
    assert_eq!(raw_get(&s, Table::Deliveries).len(), 1);
    ack(&s);
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn different_parts_need_the_operator() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let v = ActionView { parts: Some(vec![RID.into()]), next: Some(0), state: D::Begun, ..view() };
    assert!(matches!(s.begin_delivery(&v, 1), Err(Error::Illegal(_))));
    assert!(matches!(s.send_part(&v, 0, 1), Err(Error::Illegal(_))));
    assert!(due(&s).reports.is_empty());
    counted(&s);
}

#[tokio::test]
async fn backup_restore_and_doctor_check_both_directions_of_the_queue() {
    for orphan in [true, false] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        s.take_customers(&[row(CHAT)]).expect("page");
        intake(&s, &[message(CHAT, 1, TEXT)]);
        drop(s);
        let path = p.data.with_extension("archive");
        backup::make(&p.data, &p.key, &path).expect("backup");
        let dest = p.data.with_extension("restore");
        backup::restore(&dest, &p.key, &path, true).expect("verify");
        backup::restore(&dest, &p.key, &path, false).expect("restore");
        let s = Store::open(&dest, &p.key).expect("open");
        assert_eq!(due(&s).events.len(), 1);
        counted(&s);
        drop(s);
        let s = p.open();
        let e = due(&s).events.remove(0);
        s.transaction(true, |tx| {
            if orphan { tx.remove(Table::People, e.customer.as_bytes()) }
            else { tx.remove(Table::Events, e.id().as_bytes()) }
        }).expect("damage");
        counted(&s);
        assert!(Store::inspect(&p.data, &p.key, Some(&s), false).is_err());
        drop(s);
        assert!(backup::make(&p.data, &p.key, &path.with_extension("bad")).is_err());
    }
}

#[tokio::test]
async fn file_and_debug_hide_bridge_content() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE), message(CHAT, 2, TEXT)]);
    let debug = format!("{s:?} {:?}", due(&s).redemptions[0].code);
    drop(s);
    let raw = p.raw();
    for word in [TEXT, "Aurelia", CODE, &CHAT.to_string(), &row(CHAT).customer] {
        assert!(!debug.contains(word));
        assert!(!raw.windows(word.len()).any(|w| w == word.as_bytes()));
    }
}

#[tokio::test]
async fn random_orders_match_a_queue_model() {
    for mut seed in 1..=8u64 {
        let p = Place::new();
        let (mut s, _) = setup(&p).await;
        let (mut gen, mut active, mut held, mut dropped) = (1, true, false, 0);
        let mut ended = false;
        let mut model = std::collections::VecDeque::new();
        // what they wrote while blocked: let in with them, gone with their end
        let mut behind = Vec::new();
        s.take_customers(&[row(CHAT)]).expect("page");
        for id in 1..=80 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match seed >> 61 {
                0..=2 => {
                    intake(&s, &[message(CHAT, id, TEXT)]);
                    if active { model.push_back(format!("m:{id}")); }
                    else if !ended && behind.len() < 10 { behind.push(format!("m:{id}")); }
                }
                3 | 4 => {
                    if let Some(e) = due(&s).events.pop() {
                        let r = if seed & 1 == 0 { model.pop_front(); E::Stored } else { E::Unknown };
                        s.event_answers(&[(e.customer.clone(), e.id(), r)]).expect("result");
                    }
                }
                op => {
                    if op == 5 {
                        dropped += model.len() as u64;
                        model.clear();
                        active = false;
                        ended |= seed & 1 == 0;
                        if ended { behind.clear(); }
                    } else if op == 6 {
                        if ended {
                            intake(&s, &[IntakeStep { update_id: id, ..start(CODE) }]);
                            let r = due(&s).redemptions.remove(0);
                            assert_eq!(r.gen, gen+1);
                            s.redemption_answer(&CHAT.to_string(), &r.op, A::Admitted { generation: r.gen }).expect("return");
                            ended = false;
                        }
                        gen += u32::from(!active);
                        active = true;
                        held = false;
                        model.extend(behind.drain(..));
                    } else {
                        held = !held;
                    }
                    s.take_customers(&[b::CustomerRow {
                        generation: gen, held_until: held.then_some(30),
                        state: if active { C::Active } else if ended { C::Ended } else { C::Blocked },
                        ..row(CHAT)
                    }]).expect("page");
                }
            }
            if id % 23 == 0 { drop(s); s = p.open(); }
            let batch = due(&s);
            if ended { assert!(batch.contacts.is_empty()); }
            assert_eq!(batch.dropped, dropped);
            assert_eq!(batch.events.first().map(|e| &e.provider_event), model.front().filter(|_| !held));
            assert_eq!(raw_get(&s, Table::Events).len(), model.len());
            assert_eq!(s.bridge().expect("bridge").blocked().0, behind.len());
            counted(&s);
        }
    }
}

fn signed<T: Signed>(s: &Store, said: T) -> b::ByMachine<T> {
    let key = s.machine_key().expect("read").expect("identity");
    b::ByMachine { sig: said.sign_as("telegram", RID, &key).expect("sign"), pk: key.public(), said }
}

#[tokio::test]
async fn a_crash_at_every_commit_of_a_life() {
    for (after, cut_result) in [(false, false), (true, false), (false, true), (true, true)] {
        let p = Place::new();
        let (mut s, d) = setup(&p).await;
        macro_rules! cut {
            ($call:expr) => {{
                s.kill_at(1, after);
                let crash = catch_unwind(AssertUnwindSafe(|| $call));
                assert!(crash.is_err_and(|e| e.is::<Killed>()));
                drop(s);
                s = p.open();
                counted(&s);
                s.check_records().expect("after restart");
                if !after { $call.expect("retry"); }
                counted(&s);
            }};
        }
        let steps = [start(CODE), message(CHAT, 2, TEXT), message(CHAT, 3, "Second")];
        cut!(take(&s, Cursor { offset: 4, received_at: 4 }, &steps, &[]));
        let r = due(&s).redemptions.remove(0);
        let op = r.op.clone();
        let pending = d.redeem(signed(&s, r)).await.expect("redeem");
        assert_eq!(pending, A::Pending);
        cut!(s.redemption_answer(&CHAT.to_string(), &op, pending));
        d.admit(BOT, &op);
        d.advance(600);
        let r = due(&s).redemptions.remove(0);
        let admitted = d.redeem(signed(&s, r)).await.expect("redeem again");
        assert_eq!(admitted, A::Admitted { generation: 1 });
        let page = d.customers(BOT, "").await.expect("page");
        assert!(page[0].customer == row(CHAT).customer);
        cut!(s.redemption_answer(&CHAT.to_string(), &op, admitted));
        let c = due(&s).contacts.remove(0);
        let at = c.at_ms;
        let stored = d.contact(signed(&s, c)).await.expect("contact");
        cut!(s.contact_answer(&page[0].customer, at, stored));
        for n in 2..=3 {
            let e = due(&s).events.remove(0);
            assert!(e.provider_event == format!("m:{n}"));
            let id = e.id();
            assert_eq!(d.events(vec![signed(&s, e)]).await.expect("event"), [E::Stored]);
            let repeat = due(&s).events.remove(0);
            let result = d.events(vec![signed(&s, repeat)]).await.expect("repeat")[0];
            assert_eq!(result, E::Duplicate);
            cut!(s.event_answers(&[(page[0].customer.clone(), id.clone(), result)]));
        }
        assert!(due(&s).events.is_empty());
        let id = d.reply(&page[0].customer, &"x".repeat(8193), 9000);
        d.advance(600);
        let v = d.action(&id).await.expect("action");
        cut!(s.begin_delivery(&v, 1200));
        crate::telegram::split::LIMIT.set(2048);
        drop(s);
        s = p.open();
        let Step::Begun { parts } = due(&s).reports.remove(0).step else { panic!("begun") };
        assert_eq!(parts.len(), 3);
        macro_rules! report {
            () => {{
                let r = due(&s).reports.remove(0);
                assert_eq!(d.report(signed(&s, r)).await.expect("report").result, R::Stored);
                let r = due(&s).reports.remove(0);
                let answer = d.report(signed(&s, r)).await.expect("repeat");
                assert_eq!(answer.result, R::Duplicate);
                let r = due(&s).reports.remove(0);
                cut!(s.report_answer(&r, answer, 0));
            }};
        }
        report!();
        for part in 0..3 {
            let v = d.action(&id).await.expect("action");
            if cut_result {
                s.send_part(&v, part, 1201).expect("mark");
                counted(&s);
            } else {
                cut!(s.send_part(&v, part, 1201));
            }
            assert!(matches!(s.send_part(&v, part, 1201), Err(Error::Illegal(_))));
            let result = || if part == 1 { Step::Refused { part, reason: Private::new("refused") } }
                else { accepted(part) };
            let outcome = || if part == 2 { Step::Uncertain { part, reason: Private::new("timeout") } }
                else { result() };
            if cut_result {
                s.kill_at(1, after);
                let crash = catch_unwind(AssertUnwindSafe(|| s.part_result(&id, outcome(), 1202)));
                assert!(crash.is_err_and(|e| e.is::<Killed>()));
                drop(s);
                s = p.open();
            } else if !after {
                s.part_result(&id, outcome(), 1202).expect("result");
            }
            counted(&s);
            if part == 2 || after != cut_result {
                assert!(matches!(due(&s).reports[0].step, Step::Uncertain { part: n, .. } if n == part));
                report!();
                cut!(s.resolve_delivery(&id, result(), 1203));
            }
            report!();
        }
        crate::telegram::split::LIMIT.set(4096);
        cut!(s.end_delivery(&id, Step::Done, 1204));
        report!();
        let v = d.action(&id).await.expect("end");
        assert_eq!(v.state, D::Done);
        assert!(matches!(v.results[&1], b::PartResult::Refused { .. }));
        assert!(!d.broken() && !v.contradicted);
        assert!(raw_get(&s, Table::Deliveries).is_empty());
        d.end(&page[0].customer);
        let ended = d.customers(BOT, "").await.expect("ended");
        cut!(s.take_customers(&ended));
        d.invite(BOT, "2222222222222222", &Private::new(RID), 9000);
        let row = bot(&d).await;
        s.set_bridge(RID, row).expect("refresh");
        let steps = [IntakeStep { update_id: 4, ..start(RID) }, message(CHAT, 5, TEXT)];
        cut!(take(&s, Cursor { offset: 6, received_at: 6 }, &steps, &[]));
        let r = due(&s).redemptions.remove(0);
        assert_eq!(r.gen, 2);
        let op = r.op.clone();
        d.redeem(signed(&s, r)).await.expect("return");
        d.admit(BOT, &op);
        d.advance(600);
        let admitted = d.redeem(signed(&s, due(&s).redemptions.remove(0))).await.expect("answer");
        cut!(s.redemption_answer(&CHAT.to_string(), &op, admitted));
        assert_eq!(due(&s).events[0].gen, 2);
    }
}

#[tokio::test]
async fn stale_answers_and_a_bad_batch_change_nothing() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    intake(&s, &[message(CHAT, 1, TEXT), message(CHAT, 2, TEXT)]);
    let first = due(&s).events.remove(0);
    let id = first.id();
    let answer = (first.customer, id.clone(), E::Stored);
    let later = (answer.0.clone(), b::event_id(BOT, &row(CHAT).context_id.expect("context"), 1, "m:2"), E::Stored);
    assert!(matches!(s.event_answers(&[later]), Err(Error::Illegal(_))));
    assert!(due(&s).events[0].id() == id);
    s.event_answers(std::slice::from_ref(&answer)).expect("head");
    s.event_answers(&[answer]).expect("already gone");
    counted(&s);
}

#[tokio::test]
async fn an_existing_uncertain_action_needs_no_text_until_the_next_part() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    let text = v.text.take().expect("text");
    use sha2::{Digest, Sha256};
    let parts = crate::telegram::split::split(text.expose()).iter().map(|t| hex(&Sha256::digest(t))).collect();
    v.parts = Some(parts);
    v.next = Some(1);
    v.results.insert(0, b::PartResult::Uncertain { reason: Private::new("interrupted") });
    v.stop = Some(b::Stop::Uncertain);
    v.state = D::Uncertain;
    s.begin_delivery(&v, 1).expect("take over");
    assert!(due(&s).reports.is_empty());
    assert!(matches!(s.send_part(&v, 1, 2), Err(Error::Illegal(_))));
    s.resolve_delivery(RID, accepted(0), 3).expect("operator");
    ack(&s);
    v.stop = None;
    v.state = D::Begun;
    v.results.insert(0, b::PartResult::Accepted { reference: "10".into() });
    v.text = Some(text);
    s.send_part(&v, 1, 4).expect("second");
    counted(&s);
}

#[tokio::test]
async fn one_telegram_update_sets_one_contact_time() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    let chat = TelegramId(CHAT);
    intake(&s, &[IntakeStep { update_id: 8, at: 5, ops: vec![
        IntakeOp::Returned(chat), IntakeOp::Profile { user_id: chat, profile: profile("Aurelia") },
        IntakeOp::Message(msg(8, TEXT)),
    ] }]);
    assert_eq!(due(&s).contacts[0].at_ms, 5000);
}

#[tokio::test]
async fn switch_does_not_strand_unfinished_api_work() {
    let p = Place::new();
    let mut s = p.create();
    let d = dao(&s);
    s.commit_batch(2, &[msg(1, TEXT)]).expect("queued");
    assert!(matches!(s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0), Err(Error::Illegal(_))));
    assert_eq!(s.inbox().expect("still queued").len(), 1);
    counted(&s);
}

#[tokio::test]
async fn ending_a_told_contact_leaves_a_verifiable_store() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let op = due(&s).redemptions.remove(0).op;
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("admit");
    let c = due(&s).contacts.remove(0);
    s.contact_answer(&c.customer, c.at_ms, b::ContactResult::Stored).expect("stored");
    s.take_customers(&[b::CustomerRow { state: C::Ended, ..row(CHAT) }]).expect("end");
    s.check_records().expect("consistent end");
    counted(&s);
}

#[tokio::test]
async fn unknown_content_is_other_even_with_a_caption() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    let mut step = message(CHAT, 1, TEXT);
    let IntakeOp::Message(m) = &mut step.ops[0] else { panic!("message") };
    m.omitted = Some("new_kind".into());
    intake(&s, &[step]);
    let e = due(&s).events.pop().expect("caption");
    assert!(e.omitted.as_deref() == Some("other") && e.text.is_some());
}

#[tokio::test]
async fn takeover_refuses_a_gap_in_the_daos_results() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    use sha2::{Digest, Sha256};
    let text = v.text.as_ref().expect("text").expose();
    v.parts = Some(crate::telegram::split::split(text).iter().map(|t| hex(&Sha256::digest(t))).collect());
    v.next = Some(0);
    v.state = D::Begun;
    v.results.insert(1, b::PartResult::Accepted { reference: "11".into() });
    assert!(matches!(s.begin_delivery(&v, 1), Err(Error::Illegal(_))));
    counted(&s);
}

#[tokio::test]
async fn an_end_goes_over_a_doubt_but_done_does_not() {
    for end in [Step::Cancelled, Step::CustomerLeft] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
        let v = ActionView {
            state: D::Uncertain, stop: Some(b::Stop::Uncertain), text: None, parts: Some(vec![RID.into()]),
            results: [(0, b::PartResult::Uncertain { reason: Private::new("lost") })].into(), ..view()
        };
        s.begin_delivery(&v, 1).expect("doubt");
        assert!(matches!(s.end_delivery(RID, Step::Done, 2), Err(Error::Illegal(_))));
        s.end_delivery(RID, end, 2).expect("end");
        drop(s);
        let s = p.open();
        s.check_records().expect("valid");
        ack(&s);
        assert!(raw_get(&s, Table::Deliveries).is_empty());
    }
}

#[tokio::test]
async fn a_part_refused_for_now_goes_again_and_only_while_it_was_sending() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    s.begin_delivery(&v, 1).expect("begin");
    let Step::Begun { parts } = due(&s).reports.remove(0).step else { panic!("begun") };
    ack(&s);
    (v.parts, v.next, v.state, v.begun) = (Some(parts), Some(0), D::Begun, mine(&s, 1));
    assert!(matches!(s.part_not_sent(RID, 0, 0), Err(Error::Illegal(_))));
    s.send_part(&v, 0, 2).expect("first try");
    s.part_not_sent(RID, 0, 0).expect("later");
    drop(s);
    let s = p.open();
    assert!(due(&s).reports.is_empty(), "no doubt after a restart");
    s.send_part(&v, 0, 3).expect("second try");
    counted(&s);
}

#[tokio::test]
async fn leaving_without_a_known_name_tells_the_dao_nothing() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    intake(&s, &[IntakeStep { update_id: 1, at: 5, ops: vec![IntakeOp::Left(TelegramId(CHAT))] }]);
    assert!(due(&s).contacts.is_empty());
}

#[tokio::test]
async fn gone_event_does_not_undo_the_batch() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT), row(CHAT+1)]).expect("page");
    intake(&s, &[message(CHAT, 1, TEXT), message(CHAT+1, 2, TEXT)]);
    let batch = due(&s).events.into_iter().map(|e| (e.customer.clone(), e.id(), E::Stored)).collect::<Vec<_>>();
    s.take_customers(&[b::CustomerRow { state: C::Blocked, ..row(CHAT) }]).expect("block");
    s.event_answers(&batch).expect("other answer counts");
    assert!(due(&s).events.is_empty());
    assert_eq!(due(&s).dropped, 1);
}

#[tokio::test]
async fn stale_redemption_answers_do_nothing() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let op = due(&s).redemptions.remove(0).op;
    s.redemption_answer(&CHAT.to_string(), RID, A::Ended).expect("old operation");
    assert!(due(&s).redemptions[0].op == op);
    for _ in 0..2 {
        s.redemption_answer(&CHAT.to_string(), &op, A::Ended).expect("repeat");
    }
}

#[tokio::test]
async fn admission_preserves_the_page_that_arrived_first() {
    for (gen, state) in [(1, C::Blocked), (1, C::Ended), (2, C::Blocked), (2, C::Ended), (2, C::Unknown), (2, C::Active), (1, C::Active)] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        intake(&s, &[start(CODE), message(CHAT, 2, TEXT)]);
        let op = due(&s).redemptions.remove(0).op;
        s.take_customers(&[b::CustomerRow { generation: gen, state, held_until: Some(30), ..row(CHAT) }]).expect("page");
        s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("admitted");
        assert!(due(&s).events.is_empty() && due(&s).redemptions.is_empty());
        let kept = usize::from(gen == 1 && state == C::Active);
        assert_eq!(s.due(31, "").expect("after hold").events.len(), kept);
        assert_eq!(due(&s).contacts.len(), kept);
        assert_eq!(due(&s).dropped, 1 - kept as u64);
    }
}

#[tokio::test]
async fn operation_covers_invite_code_and_generation() {
    let mut ids = std::collections::BTreeSet::new();
    for (invite, code, gen) in [(BOT, CODE, 0), (BOT, CODE, 1), ("1111111111111111", CODE, 0), (BOT, RID, 0)] {
        let p = Place::new();
        let (s, d) = setup(&p).await;
        let mut bot = bot(&d).await;
        bot.invites[0].invite = invite.into();
        bot.invites[0].code = Private::new(b::code_hash(&b::decode(code).expect("code")));
        s.set_bridge(RID, bot).expect("invite");
        if gen > 0 {
            s.take_customers(&[b::CustomerRow { generation: gen, state: C::Ended, ..row(CHAT) }]).expect("ended");
        }
        intake(&s, &[start(code)]);
        assert!(ids.insert(due(&s).redemptions.remove(0).op));
    }
}

#[tokio::test]
async fn only_one_begun_can_wait_per_customer() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT), row(CHAT+1)]).expect("page");
    intake(&s, &[message(CHAT, 1, TEXT), message(CHAT+1, 2, TEXT)]);
    s.begin_delivery(&view(), 2).expect("first");
    let later = ActionView { action: CODE.into(), ..view() };
    assert!(s.begin_delivery(&later, 3).is_err());
    let other = ActionView { customer: row(CHAT+1).customer, ..later };
    s.begin_delivery(&other, 3).expect("other");
}

#[tokio::test]
async fn stored_parts_survive_a_changed_cut() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    intake(&s, &[message(CHAT, 1, TEXT)]);
    let mut v = view();
    s.begin_delivery(&v, 2).expect("begin");
    let Step::Begun { parts } = due(&s).reports.remove(0).step else { panic!("begun") };
    drop(s);
    crate::telegram::split::LIMIT.set(2048);
    let s = p.open();
    ack(&s);
    (v.parts, v.next, v.state, v.begun) = (Some(parts), Some(0), D::Begun, mine(&s, 2));
    assert_eq!(s.send_part(&v, 0, 3).expect("stored").1.expose().len(), 4096);
}

#[tokio::test]
async fn wrong_gen_replaces_the_operation_and_keeps_messages_in_one_commit() {
    for after in [true, false] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        let chat = &CHAT.to_string();
        intake(&s, &[start(CODE), message(CHAT, 2, TEXT)]);
        let r = due(&s).redemptions.remove(0);
        assert_eq!(r.gen, 1);
        for gen in [0, 1] { assert!(s.wrong_gen(chat, &r.op, gen).is_err()); }
        s.kill_at(1, after);
        let crash = catch_unwind(AssertUnwindSafe(|| s.wrong_gen(chat, &r.op, 7)));
        assert!(crash.is_err_and(|e| e.is::<Killed>()));
        drop(s);
        let s = p.open();
        assert_eq!(due(&s).redemptions[0].gen, if after { 7 } else { 1 });
        s.wrong_gen(chat, &r.op, 7).expect("retry");
        let next = due(&s).redemptions.remove(0);
        assert!(next.gen == 7 && r.op != next.op);
        s.redemption_answer(chat, &r.op, A::Ended).expect("old");
        s.redemption_answer(chat, &next.op, A::Admitted { generation: 7 }).expect("admit");
        s.wrong_gen(chat, &next.op, 7).expect("gone");
        assert_eq!(due(&s).events[0].gen, 7);
        s.check_records().expect("consistent");
    }
}

#[tokio::test]
async fn a_begun_refused_for_good_or_out_of_turn_ends_the_row_and_others_wait() {
    use b::{BridgeRefusal as No, Stop::*};
    for permanent in [No::Conflict, No::Stopped { stop: Ended }, No::Stopped { stop: Displaced },
        No::Stopped { stop: GenerationOver }]
    {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        s.take_customers(&[row(CHAT)]).expect("page");
        intake(&s, &[message(CHAT, 1, TEXT)]);
        s.begin_delivery(&view(), 2).expect("begin");
        let r = due(&s).reports.remove(0);
        for stop in [Held { until: 30 }, Paused, Waits, Unknown, Earlier] {
            s.report_refused(&r, &No::Stopped { stop }, 3).expect("wait");
            assert!(due(&s).reports[0].signed_as("telegram", RID) == r.signed_as("telegram", RID));
        }
        s.report_refused(&r, &permanent, 4).expect("end");
        drop(s);
        let s = p.open();
        assert!(raw_get(&s, Table::Deliveries).is_empty() && due(&s).reports.is_empty());
        assert_eq!(due(&s).conflicts, u64::from(permanent == No::Conflict));
    }
}

#[tokio::test]
async fn takeover_never_sends_the_missing_part_and_resumes_after_a_firm_result() {
    let mut seed = 7u64;
    for _ in 0..12 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let operator = seed & 1 == 0;
        let after = seed & 2 == 0;
        let late = seed >> 63 == 0;
        let p = Place::new();
        let (old, d) = setup(&p).await;
        intake(&old, &[start(CODE)]);
        let r = due(&old).redemptions.remove(0);
        let op = r.op.clone();
        d.redeem(signed(&old, r)).await.expect("redeem");
        d.admit(BOT, &op);
        d.advance(600);
        old.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
        d.contact(signed(&old, due(&old).contacts.remove(0))).await.expect("contact");
        let id = d.reply(&row(CHAT).customer, &"x".repeat(8193), 9000);
        d.advance(600);
        old.begin_delivery(&d.action(&id).await.expect("action"), 1200).expect("begin");
        d.report(signed(&old, due(&old).reports.remove(0))).await.expect("begun");
        ack(&old);
        old.send_part(&d.action(&id).await.expect("action"), 0, 1201).expect("sending");
        let place = Place::new();
        let mut s = place.bare();
        s.set_bot_name("fiction_bot").expect("name");
        s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        d.machine(BOT, KEY, &s.ensure_machine_key().expect("key").public());
        s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[], 0).expect("new machine");
        s.take_customers(&d.customers(BOT, "").await.expect("page")).expect("customers");
        let v = d.action(&id).await.expect("interrupted");
        s.kill_at(1, after);
        let crash = catch_unwind(AssertUnwindSafe(|| s.begin_delivery(&v, 1202)));
        assert!(crash.is_err_and(|e| e.is::<Killed>()));
        drop(s);
        let s = place.open();
        if !after { s.begin_delivery(&v, 1202).expect("take over"); }
        assert!(s.send_part(&v, 0, 1203).is_err());
        assert!(s.part_not_sent(&id, 0, 0).is_err());
        assert!(due(&s).reports.is_empty() && due(&s).uncertain == [(id.clone(), 0)]);
        old.part_result(&id, accepted(0), 1202).expect("late result");
        let acceptance = || d.report(signed(&old, due(&old).reports.remove(0)));
        if !late { acceptance().await.expect("first"); }
        if operator {
            let step = Step::Refused { part: 0, reason: Private::new("not sent") };
            s.resolve_delivery(&id, step, 1204).expect("operator");
            let r = due(&s).reports.remove(0);
            let result = d.report(signed(&s, r)).await.expect("resolution");
            s.report_answer(&due(&s).reports[0], result, 0).expect("stored");
        }
        if late { acceptance().await.expect("late"); }
        let v = d.action(&id).await.expect("settled");
        assert!(matches!(v.results[&0], b::PartResult::Accepted { .. }));
        assert_eq!((v.next, v.stop), (None, Some(Stop::Uncertain)));
        s.delivery_results(&v, 0).expect("next part in doubt");
        assert_eq!(due(&s).uncertain, [(id.clone(), 1)]);
        s.resolve_delivery(&id, accepted(1), 1205).expect("operator");
        tell(&s, &d).await;
        let v = d.action(&id).await.expect("settled");
        s.send_part(&v, 2, 1206).expect("next");
        assert!(due(&s).uncertain.is_empty());
        s.part_not_sent(&id, 2, 0).expect("retry");
        drop(s);
        let s = place.open();
        let v = ActionView { text: None, ..v };
        s.send_part(&v, 2, 1207).expect("keep cut");
        s.check_records().expect("consistent");
        assert!(!d.broken());
    }
}

#[tokio::test]
async fn late_result_settles_the_last_part_without_another_send() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    let mut v = ActionView {
        state: D::Uncertain, stop: Some(b::Stop::Uncertain), text: None,
        parts: Some(vec![RID.into()]), results: [(0, b::PartResult::Uncertain { reason: Private::new("") })].into(),
        ..view()
    };
    s.begin_delivery(&v, 1).expect("take over");
    v.results.insert(0, b::PartResult::Accepted { reference: "10".into() });
    (v.next, v.state, v.stop) = (None, D::Done, Some(b::Stop::Ended));
    s.delivery_results(&v, 0).expect("late result");
    assert!(due(&s).uncertain.is_empty() && due(&s).reports.is_empty());
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn missing_begun_waits() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[row(CHAT)]).expect("page");
    intake(&s, &[message(CHAT, 1, TEXT)]);
    s.begin_delivery(&view(), 2).expect("begin");
    let r = due(&s).reports.remove(0);
    s.report_refused(&r, &No::NotFound, 3).expect("wait");
    assert_eq!(due(&s).reports.len(), 1);
}

use b::{BridgeRefusal as No, Stop};

async fn reply(p: &Place, size: usize) -> (Store, FakeDao, FakeDao, String) {
    let (s, a) = setup(p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    let op = r.op.clone();
    a.redeem(signed(&s, r)).await.expect("redeem");
    a.admit(BOT, &op);
    a.advance(600);
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
    let other = a.node();
    let id = a.reply(&row(CHAT).customer, &"x".repeat(size), 9000);
    a.advance(600);
    s.begin_delivery(&a.action(&id).await.expect("action"), 1200).expect("begin");
    (s, a, other, id)
}

fn head(s: &Store) -> b::Report {
    due(s).reports.remove(0)
}

async fn tell(s: &Store, d: &FakeDao) {
    let result = d.report(signed(s, head(s))).await.expect("report");
    s.report_answer(&head(s), result, 1300).expect("answer");
}

#[tokio::test]
async fn behind_replays_only_reports() {
    for count in [1, 3] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, if count == 1 { 1 } else { 8193 }).await;
        let mut other = a.node();
        let stale = a.action(&id).await.expect("waiting");
        let mut bytes = vec![head(&s).signed_as("telegram", RID).expect("begun")];
        tell(&s, &a).await;
        if count == 3 {
            other = a.node();
            bytes.clear();
        }
        for part in 0..count {
            let v = a.action(&id).await.expect("action");
            s.send_part(&v, part, 1210).expect("send once");
            if part == 1 {
                s.part_result(&id, Step::Uncertain { part, reason: Private::new("lost") }, 1220).expect("doubt");
                bytes.push(head(&s).signed_as("telegram", RID).expect("doubt"));
                tell(&s, &a).await;
                s.resolve_delivery(&id, accepted(part), 1230).expect("resolve");
            } else {
                s.part_result(&id, accepted(part), 1240).expect("part");
            }
            bytes.push(head(&s).signed_as("telegram", RID).expect("result"));
            if part+1 < count {
                tell(&s, &a).await;
            } else if count == 3 {
                a.fault(b::Error::MaybeSent);
                assert_eq!(a.report(signed(&s, head(&s))).await, Err(b::Error::MaybeSent));
            }
            assert!(s.send_part(&v, part, 1250).is_err());
        }
        let no = if count == 1 { No::NotBegun } else { No::PartBefore { part: 0 } };
        assert_eq!(other.report(signed(&s, head(&s))).await, Err(b::Error::Refused(no.clone())));
        assert!(!s.report_refused(&head(&s), &no, 1260).expect("rewind"));
        for original in bytes {
            assert!(head(&s).signed_as("telegram", RID).expect("repeat") == original);
            tell(&s, &other).await;
        }
        assert!(s.delivery_results(&stale, 0).is_err());
        assert!(s.send_part(&stale, 0, 1300).is_err());
        s.check_records().expect("history");
        a.catch_up(&other);
        other.catch_up(&a);
        for d in [&a, &other] {
            let v = d.action(&id).await.expect("caught up");
            assert!(v.state == D::Done && !v.contradicted && !d.broken());
            assert_eq!(v.results.len(), count as usize);
        }
    }
}

#[tokio::test]
async fn missing_at_second_node() {
    for elapsed in [3540, 3601] {
        let p = Place::new();
        let (s, a, other, _) = reply(&p, 1).await;
        for t in [0, elapsed] {
            assert_eq!(other.report(signed(&s, head(&s))).await, Err(b::Error::Refused(No::NotFound)));
            assert_eq!(s.report_refused(&head(&s), &No::NotFound, t).expect("missing"), t >= 3600);
        }
        if elapsed < 3600 {
            other.catch_up(&a);
            tell(&s, &other).await;
        }
        assert_eq!(raw_get(&s, Table::Deliveries).is_empty(), elapsed >= 3600);
        assert!(!a.broken() && !other.broken());
    }
}

async fn result(p: &Place) -> (Store, ActionView) {
    let (s, a, _, id) = reply(p, 8193).await;
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("begun");
    s.send_part(&v, 0, 1201).expect("first");
    s.part_result(&id, accepted(0), 1202).expect("result");
    (s, v)
}

#[tokio::test]
async fn hour_resets_on_restart_or_unavailable_node() {
    for reset in [Some(No::NotSynced), Some(No::NoBridge), None] {
        let p = Place::new();
        let (mut s, _) = result(&p).await;
        let r = head(&s);
        assert!(!s.report_refused(&r, &No::NotFound, 100).expect("missing"));
        if let Some(no) = reset {
            s.report_refused(&r, &no, 300).expect("offline");
        } else {
            drop(s);
            s = p.open();
        }
        for t in [4000, 1, 7599, 7600] {
            assert_eq!(s.report_refused(&r, &No::NotFound, t).expect("wait"), t == 7600);
        }
    }
}

#[tokio::test]
async fn only_new_progress_ends_the_hour() {
    for progress in [false, true] {
        let p = Place::new();
        let (s, v) = result(&p).await;
        let r = head(&s);
        s.report_refused(&r, &No::NotBegun, 100).expect("behind");
        assert!(s.report_refused(&r, &No::Conflict, 200).is_err());
        ack(&s);
        if progress {
            ack(&s);
            assert!(s.delivery_results(&v, 0).is_err());
            assert!(s.send_part(&v, 0, 300).is_err());
            s.end_delivery(&v.action, Step::Cancelled, 400).expect("end");
        }
        s.report_refused(&head(&s), &No::NotBegun, 3700).expect("behind");
        assert_eq!(due(&s).stopped.is_empty(), progress);
    }
}

#[tokio::test]
async fn refusal_table() {
    use No::*;
    use Stop::*;
    let mut cases = vec![NoBridge, NotSynced, Busy, NotYourBot, Machine, Malformed { why: Private::new("fiction") },
        NotFound, Conflict, OpReused, WrongGen { gen: 2 }, Ahead, UnknownCustomer, NotBegun, PartBefore { part: 2 },
        InvalidKey, Forbidden, RateLimited, TooLarge, BadRequest, Other { status: 409 }];
    cases.extend([Waits, Displaced, Held { until: 1 }, Paused, GenerationOver, Earlier, Uncertain, Contradicts, Ended, Unknown]
        .map(|stop| Stopped { stop }));
    for no in cases {
        let p = Place::new();
        let (s, v) = result(&p).await;
        let r = head(&s);
        assert!(s.drop_delivery(&v.action).is_err());
        let gone = s.report_refused(&r, &no, 10).expect("refusal");
        assert_eq!(gone, no == Stopped { stop: Ended });
        match no {
            Stopped { stop: Ended } => assert!(raw_get(&s, Table::Deliveries).is_empty()),
            Conflict | Malformed { .. } | Stopped { stop: Displaced | GenerationOver } => {
                let word = match no {
                    Stopped { stop: Displaced } => "displaced".into(),
                    Stopped { .. } => "generation_over".into(),
                    _ => no.to_string(),
                };
                assert_eq!(due(&s).stopped, [(v.action.clone(), word)]);
                assert!(due(&s).reports.is_empty() && s.report_answer(&r, told(R::Stored), 0).is_err());
                assert!(s.end_delivery(&v.action, Step::Cancelled, 20).is_err());
                assert!(s.part_result(&v.action, accepted(1), 20).is_err());
                assert!(s.send_part(&v, 0, 20).is_err());
            }
            NotBegun => assert!(matches!(head(&s).step, Step::Begun { .. })),
            PartBefore { .. } | NotFound | NoBridge | NotSynced | Busy | Machine | NotYourBot | OpReused | WrongGen { .. }
            | Ahead | UnknownCustomer | InvalidKey | Forbidden | RateLimited | TooLarge | BadRequest | Other { .. }
            | Stopped { stop: Waits | Held { .. } | Paused | Earlier | Uncertain | Contradicts | Unknown | Seats { .. } } => {
                assert!(head(&s).signed_as("telegram", RID) == r.signed_as("telegram", RID));
            }
        }
        s.check_records().expect("valid");
    }
}

#[tokio::test]
async fn stopped_until_drop_or_dao_end_even_across_crash() {
    for end in [None, Some(D::Done), Some(D::Expired), Some(D::Cancelled), Some(D::CustomerLeft)] {
        for after in [false, true] {
            let p = Place::new();
            let (mut s, mut v) = result(&p).await;
            let r = head(&s);
            macro_rules! cut {
                ($call:expr) => {{
                    s.kill_at(1, after);
                    assert!(catch_unwind(AssertUnwindSafe(|| $call)).is_err_and(|e| e.is::<Killed>()));
                    drop(s);
                    s = p.open();
                    if !after { $call.expect("retry"); }
                    s.check_records().expect("after crash");
                }};
            }
            cut!(s.report_refused(&r, &No::NotBegun, 1));
            let begun = head(&s);
            cut!(s.report_answer(&begun, told(R::Duplicate), 0));
            cut!(s.report_refused(&r, &No::Conflict, 2));
            assert!(s.begin_delivery(&view(), 3).is_err());
            s.take_customers(&[b::CustomerRow { context: Some(Private::new("71")), ..row(71) }]).expect("page");
            s.begin_delivery(&ActionView { action: CODE.into(), customer: row(71).customer, ..view() }, 3).expect("other");
            ack(&s);
            if let Some(end) = end {
                v.state = end;
                cut!(s.delivery_results(&v, 0));
            } else {
                cut!(s.drop_delivery(&v.action));
                let cancel = head(&s);
                assert!(matches!(cancel.step, Step::Cancelled));
                cut!(s.report_answer(&cancel, told(R::Stored), 0));
            }
            s.begin_delivery(&view(), 4).expect("next");
        }
    }
}

#[tokio::test]
async fn four_contradictions_block_the_next_reply() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 1).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("action"), 0, 1201).expect("part");
    s.part_result(&id, accepted(0), 1202).expect("accepted");
    for i in 1..=4 {
        let r = b::Report { step: Step::Accepted { part: 0, reference: i.to_string() }, ..head(&s) };
        a.report(signed(&s, r)).await.expect("contradiction");
    }
    assert_eq!(a.report(signed(&s, head(&s))).await, Err(b::Error::Refused(No::Conflict)));
    s.report_refused(&head(&s), &No::Conflict, 1203).expect("stop");
    let next = a.reply(&row(CHAT).customer, "next", 9000);
    a.advance(600);
    let v = a.action(&next).await.expect("next");
    assert!(s.begin_delivery(&v, 1800).is_err());
    s.drop_delivery(&id).expect("cancel");
    tell(&s, &a).await;
    s.begin_delivery(&v, 1801).expect("begin");
    tell(&s, &a).await;
    s.send_part(&a.action(&next).await.expect("allowed"), 0, 1802).expect("send");
    assert!(!a.broken());
}

#[tokio::test]
async fn takeover_cannot_replay_an_absent_report() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    let v = ActionView {
        state: D::Uncertain, stop: Some(Stop::Uncertain), text: None,
        parts: Some(vec![RID.into()]), results: [(0, b::PartResult::Uncertain { reason: Private::new("") })].into(),
        ..view()
    };
    s.begin_delivery(&v, 1).expect("take over");
    s.resolve_delivery(RID, accepted(0), 2).expect("resolve");
    let r = head(&s);
    for no in [No::NotBegun, No::PartBefore { part: 0 }] {
        assert!(!s.report_refused(&r, &no, 3).expect("nothing earlier"));
        assert!(head(&s).signed_as("telegram", RID) == r.signed_as("telegram", RID));
    }
    s.report_refused(&r, &No::PartBefore { part: 0 }, 3603).expect("stop");
    assert_eq!(due(&s).stopped, [(RID.into(), "part_before".into())]);
}

#[tokio::test]
async fn stopped_doubt_cannot_be_resolved() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 1).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("action"), 0, 1201).expect("send");
    drop(s);
    let s = p.open();
    s.report_refused(&head(&s), &No::Conflict, 1202).expect("stop");
    assert!(s.resolve_delivery(&id, accepted(0), 1203).is_err());
    assert!(due(&s).uncertain.is_empty());
}

#[tokio::test]
async fn check_report_order_and_mark() {
    for damage in 0..3 {
        let p = Place::new();
        let (s, v) = result(&p).await;
        s.transaction(true, |tx| {
            let id = v.action.as_bytes();
            let mut d: serde_json::Value = tx.need(Table::Deliveries, id, "delivery")?;
            match damage {
                0 => d["next"] = 2.into(),
                1 => d["stored"] = 3.into(),
                _ => d["reports"].as_array_mut().expect("reports").reverse(),
            }
            tx.put(Table::Deliveries, id, &d)
        }).expect("damage");
        assert!(s.check_records().is_err());
    }
}

#[tokio::test]
async fn stale_view_cannot_change_results_before_a_reported_doubt() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("first"), 0, 1201).expect("send");
    s.part_result(&id, Step::Refused { part: 0, reason: Private::new("gone") }, 1202).expect("refused");
    tell(&s, &a).await;
    let mut stale = a.action(&id).await.expect("second");
    s.send_part(&stale, 1, 1203).expect("send");
    s.part_result(&id, Step::Uncertain { part: 1, reason: Private::new("lost") }, 1204).expect("lost");
    tell(&s, &a).await;
    stale.results.insert(0, b::PartResult::Accepted { reference: "77".into() });
    let before = raw_get(&s, Table::Deliveries);
    assert!(s.delivery_results(&stale, 0).is_err());
    assert!(before == raw_get(&s, Table::Deliveries));
}

#[tokio::test]
async fn initial_begun_keeps_other_refusals() {
    let p = Place::new();
    let (s, _, _, _) = reply(&p, 1).await;
    let r = head(&s);
    for no in [No::NotBegun, No::PartBefore { part: 0 }] {
        for now in [1, 3602] {
            assert!(!s.report_refused(&r, &no, now).expect("wait"));
            assert!(head(&s).signed_as("telegram", RID) == r.signed_as("telegram", RID));
        }
    }
}

#[tokio::test]
async fn stopped_customer_cannot_send_another_begun_delivery() {
    let p = Place::new();
    let (s, v) = result(&p).await;
    let r = head(&s);
    let mut next = ActionView {
        action: CODE.into(), state: D::Waiting, parts: None, next: None, results: Default::default(), begun: None, ..v
    };
    s.begin_delivery(&next, 1299).expect("begin");
    let begun = due(&s).reports.into_iter().find(|r| r.action == CODE).expect("begun");
    s.report_answer(&begun, told(R::Stored), 0).expect("stored");
    let Step::Begun { parts } = begun.step else { panic!("begun") };
    (next.state, next.parts, next.next, next.begun) = (D::Begun, Some(parts), Some(0), mine(&s, 1299));
    s.report_refused(&r, &No::Conflict, 1301).expect("stop");
    assert!(s.send_part(&next, 0, 1302).is_err());
    s.drop_delivery(&r.action).expect("cancel");
    ack(&s);
    s.send_part(&next, 0, 1303).expect("allowed");
}

#[tokio::test]
async fn admission_uses_the_active_generation() {
    let p = Place::new();
    let (s, a) = setup(&p).await;
    a.import(BOT, CHAT, C::Active);
    for _ in 0..2 {
        a.block(&row(CHAT).customer);
        a.bring_back(&row(CHAT).customer);
        a.advance(600);
    }
    intake(&s, &[start(CODE), message(CHAT, 2, TEXT)]);
    let r = due(&s).redemptions.remove(0);
    assert_eq!(r.gen, 1);
    let op = r.op.clone();
    let answer = a.redeem(signed(&s, r)).await.expect("already active");
    s.redemption_answer(&CHAT.to_string(), &op, answer).expect("admitted");
    let e = due(&s).events.remove(0);
    assert_eq!(e.gen, 3);
    assert_eq!(a.events(vec![signed(&s, e)]).await.expect("event"), [E::Stored]);
}

#[tokio::test]
async fn contradictory_begun_stops_immediately() {
    let p = Place::new();
    let (s, _, _, id) = reply(&p, 1).await;
    s.report_answer(&head(&s), told(R::Contradicts), 0).expect("stored");
    assert_eq!(due(&s).stopped, [(id, "contradicts".into())]);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn doubtful_view_preserves_local_sends_and_results() {
    for sent in 0..=2 {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        let mut v = a.action(&id).await.expect("begun");
        if sent > 0 { s.send_part(&v, 0, 1201).expect("send"); }
        if sent == 2 { s.part_result(&id, accepted(0), 1202).expect("accepted"); }
        (v.next, v.stop, v.state, v.text) = (None, Some(Stop::Uncertain), D::Uncertain, None);
        v.results.insert(0, b::PartResult::Uncertain { reason: Private::new("") });
        s.delivery_results(&v, 0).expect("take doubt");
        assert_eq!(due(&s).uncertain.len(), usize::from(sent == 0));
        assert_eq!(due(&s).reports.len(), usize::from(sent == 2));
        if sent == 1 { s.part_result(&id, accepted(0), 1203).expect("still sending"); }
        let other = Place::new();
        let (fresh, _) = setup(&other).await;
        fresh.begin_delivery(&v, 1204).expect("take over");
        assert_eq!(due(&fresh).uncertain, [(id, 0)]);
    }
}

#[tokio::test]
async fn operator_cancels_a_stopped_reply_at_the_door() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("accepted");
    s.report_refused(&head(&s), &No::Conflict, 1203).expect("stop");
    let next = a.reply(&row(CHAT).customer, "next", 9000);
    a.advance(600);
    s.drop_delivery(&id).expect("end");
    assert!(matches!(head(&s).step, Step::Cancelled));
    assert_eq!(a.action(&next).await.expect("held").stop, Some(Stop::Earlier));
    tell(&s, &a).await;
    assert_eq!(a.action(&next).await.expect("free").stop, None);
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn replay_at_an_expired_node_keeps_the_result() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 1).await;
    let other = a.node();
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    other.use_clock_for_begun();
    other.advance(8000);
    assert_eq!(other.report(signed(&s, head(&s))).await, Err(b::Error::Refused(No::NotBegun)));
    s.report_refused(&head(&s), &No::NotBegun, 9200).expect("replay");
    let no = No::Stopped { stop: Stop::Ended };
    assert_eq!(other.report(signed(&s, head(&s))).await, Err(b::Error::Refused(no.clone())));
    assert!(!s.report_refused(&head(&s), &no, 9201).expect("wait"));
    for stop in [Stop::Earlier, Stop::Displaced, Stop::GenerationOver, Stop::Paused, Stop::Uncertain,
        Stop::Held { until: 13000 }, Stop::Waits, Stop::Contradicts, Stop::Unknown]
    {
        assert!(!s.report_refused(&head(&s), &No::Stopped { stop }, 12799).expect("wait"));
        assert!(matches!(head(&s).step, Step::Begun { .. }));
    }
    s.report_refused(&head(&s), &no, 12800).expect("stop");
    assert_eq!(due(&s).stopped, [(id, "not_begun".into())]);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn malformed_first_begun_stops() {
    let p = Place::new();
    let (s, _, _, id) = reply(&p, 1).await;
    s.report_refused(&head(&s), &No::Malformed { why: Private::new("bad") }, 1200).expect("stop");
    assert_eq!(due(&s).stopped, [(id, "malformed".into())]);
    assert!(due(&s).reports.is_empty());
}

#[tokio::test]
async fn reused_op_ends_only_its_pending_row() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE), message(CHAT, 2, TEXT)]);
    let op = due(&s).redemptions.remove(0).op;
    s.op_reused(&CHAT.to_string(), &op).expect("refused");
    assert!(due(&s).redemptions.is_empty() && due(&s).events.is_empty());
    drop(s);
    let s = p.open();
    intake(&s, &[IntakeStep { update_id: 3, ..start(CODE) }]);
    s.op_reused(&CHAT.to_string(), &op).expect("stale");
    assert!(due(&s).redemptions[0].op != op);
    assert_eq!(due(&s).conflicts, 1);
}

#[tokio::test]
async fn contradictory_view_stops_new_and_existing_deliveries() {
    for existing in [false, true] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 1).await;
        tell(&s, &a).await;
        let mut v = a.action(&id).await.expect("begun");
        (v.next, v.stop, v.state, v.text) = (None, Some(Stop::Contradicts), D::Uncertain, None);
        v.contradicted = true;
        let fresh = Place::new();
        let s = if existing {
            s.delivery_results(&v, 0).expect("stop");
            s
        } else {
            let (fresh, _) = setup(&fresh).await;
            fresh.begin_delivery(&v, 1201).expect("take over");
            fresh
        };
        assert_eq!(due(&s).stopped, [(id, "contradicts".into())]);
        s.check_records().expect("valid");
    }
}

#[tokio::test]
async fn refused_cancellation_stays_visible_until_an_end() {
    let p = Place::new();
    let (s, mut v) = result(&p).await;
    s.report_refused(&head(&s), &No::Conflict, 1203).expect("stop");
    s.drop_delivery(&v.action).expect("end");
    s.report_refused(&head(&s), &No::Conflict, 1204).expect("refused");
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).stopped, [(v.action.clone(), "conflict".into())]);
    v.state = D::Cancelled;
    s.delivery_results(&v, 0).expect("ended");
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn ended_stop_settles_a_pending_cancellation() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 1).await;
    s.report_refused(&head(&s), &No::Malformed { why: Private::new("") }, 1200).expect("stop");
    s.drop_delivery(&id).expect("cancel");
    a.block(&row(CHAT).customer);
    let v = a.action(&id).await.expect("closed");
    assert_eq!((v.state, v.stop), (D::Waiting, Some(Stop::Ended)));
    s.delivery_results(&v, 0).expect("ended");
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn a_begun_delivery_this_store_does_not_know_has_its_next_part_in_doubt() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let parts = crate::telegram::split::split(view().text.as_ref().expect("text").expose()).iter()
        .map(|t| hex(&<sha2::Sha256 as sha2::Digest>::digest(t.as_bytes()))).collect();
    let v = ActionView {
        state: D::Begun, parts: Some(parts), next: Some(1),
        results: [(0, b::PartResult::Accepted { reference: "10".into() })].into(), ..view()
    };
    s.begin_delivery(&v, 2).expect("taken over");
    assert!(matches!(s.send_part(&v, 1, 3), Err(Error::Illegal(_))));
    assert!(matches!(due(&s).reports[0].step, Step::Uncertain { part: 1, .. }));
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_stored_begun_sends_nothing_while_a_stop_is_named() {
    use b::Stop::*;
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    s.begin_delivery(&v, 1).expect("begin");
    let Step::Begun { parts } = due(&s).reports.remove(0).step else { panic!("begun") };
    ack(&s);
    (v.parts, v.next, v.state, v.begun) = (Some(parts), Some(0), D::Begun, mine(&s, 1));
    let before = raw_get(&s, Table::Deliveries);
    for stop in [Waits, Displaced, Held { until: 30 }, Paused, GenerationOver, Earlier, Uncertain, Contradicts, Ended, Unknown] {
        v.stop = Some(stop);
        assert!(matches!(s.send_part(&v, 0, 2), Err(Error::Illegal(_))), "{stop:?}");
    }
    assert!(before == raw_get(&s, Table::Deliveries));
    v.stop = None;
    s.send_part(&v, 0, 2).expect("no stop");
}

fn left() -> IntakeStep {
    IntakeStep { update_id: 9, at: 9, ops: vec![IntakeOp::Left(TelegramId(CHAT))] }
}

#[tokio::test]
async fn a_lasting_stop_ends_a_begun_reply_after_its_results() {
    for case in 0..8 {
        let (sent, gone, by_view) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        // a displaced reply that never began is not found any more
        let stop = || if case % 3 == 0 && (sent || by_view) { a.displace(&id) } else { a.block(&row(CHAT).customer) };
        if gone && !sent { intake(&s, &[left()]); }
        // else the stop comes with the answer to the last report
        if !sent && !by_view { stop(); }
        tell(&s, &a).await;
        if sent {
            s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
            s.part_result(&id, accepted(0), 1202).expect("sent");
            if gone { intake(&s, &[left()]); }
            if !by_view { stop(); }
            tell(&s, &a).await;
        }
        if by_view {
            stop();
            s.delivery_results(&a.action(&id).await.expect("stopped"), 1300).expect("view");
        }
        drop(s);
        let s = p.open();
        let end = head(&s);
        assert!(if gone { matches!(end.step, Step::CustomerLeft) } else { matches!(end.step, Step::Cancelled) }, "case {case}");
        assert!(due(&s).stopped.is_empty() && due(&s).uncertain.is_empty());
        tell(&s, &a).await;
        assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken(), "case {case}");
        assert_eq!(a.action(&id).await.expect("ended").stop, Some(Stop::Ended));
        s.check_records().expect("valid");
    }
}

#[tokio::test]
async fn a_lasting_stop_waits_for_a_part_under_way_and_keeps_a_doubt_reported() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    a.block(&row(CHAT).customer);
    let v = a.action(&id).await.expect("stopped");
    s.delivery_results(&v, 1202).expect("view");
    assert!(due(&s).reports.is_empty());
    drop(s);
    let s = p.open();
    assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }));
    tell(&s, &a).await;
    assert!(matches!(head(&s).step, Step::Cancelled));
    tell(&s, &a).await;
    assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken());
    let v = a.action(&id).await.expect("ended");
    assert!(matches!(v.results.get(&0), Some(b::PartResult::Uncertain { .. })));
}

#[tokio::test]
async fn a_stop_that_passes_ends_nothing() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    a.hold(&row(CHAT).customer, 600);
    let answer = a.report(signed(&s, head(&s))).await.expect("begun under a hold");
    assert!(matches!(answer.stop, Some(Stop::Held { .. })));
    s.report_answer(&head(&s), answer, 1201).expect("answer");
    for stop in [Stop::Paused, Stop::Waits, Stop::Earlier, Stop::Uncertain, Stop::Unknown, Stop::Held { until: 9 }] {
        let v = ActionView { stop: Some(stop), text: None, ..a.action(&id).await.expect("held") };
        s.delivery_results(&v, 1202).expect("view");
        assert!(due(&s).reports.is_empty() && raw_get(&s, Table::Deliveries).len() == 1);
    }
    a.advance(600);
    s.send_part(&a.action(&id).await.expect("free"), 0, 1900).expect("send");
}

#[tokio::test]
async fn a_lasting_stop_is_kept_while_a_part_is_under_way() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let behind = a.node();
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    a.block(&row(CHAT).customer);
    s.delivery_results(&a.action(&id).await.expect("stopped"), 1202).expect("view");
    s.part_not_sent(&id, 0, 1203).expect("not sent");
    assert!(s.send_part(&behind.action(&id).await.expect("stale"), 0, 1204).is_err());
    assert!(matches!(head(&s).step, Step::Cancelled));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_lasting_stop_is_kept_while_reports_are_repeated() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("begun");
    s.send_part(&v, 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    assert!(!s.report_refused(&head(&s), &No::NotBegun, 1203).expect("behind"));
    let stop = ReportTold { result: R::Duplicate, stop: Some(Stop::GenerationOver) };
    s.report_answer(&head(&s), stop, 1204).expect("begun again");
    assert!(matches!(head(&s).step, Step::Accepted { part: 0, .. }));
    s.report_answer(&head(&s), told(R::Stored), 1205).expect("result");
    assert!(matches!(head(&s).step, Step::Cancelled));
    let next = ActionView { next: Some(1), results: [(0, b::PartResult::Accepted { reference: "10".into() })].into(), ..v };
    assert!(s.send_part(&next, 1, 1206).is_err());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_lasting_stop_ends_a_reply_another_machine_began() {
    let doubt = |stop| ActionView {
        state: D::Uncertain, stop: Some(stop), text: None, parts: Some(vec![RID.into()]),
        results: [(0, b::PartResult::Uncertain { reason: Private::new("") })].into(), ..view()
    };
    for known in [true, false] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        if known {
            s.begin_delivery(&doubt(Stop::Uncertain), 1).expect("take over");
            s.delivery_results(&doubt(Stop::GenerationOver), 2).expect("view");
        } else {
            s.begin_delivery(&doubt(Stop::Displaced), 2).expect("take over to end it");
        }
        drop(s);
        let s = p.open();
        assert!(matches!(head(&s).step, Step::Cancelled) && due(&s).uncertain.is_empty(), "known {known}");
        s.report_answer(&head(&s), ReportTold { result: R::Stored, stop: Some(Stop::Ended) }, 3).expect("end");
        assert!(raw_get(&s, Table::Deliveries).is_empty());
    }
}

#[tokio::test]
async fn a_node_that_knows_no_begun_ends_no_reply() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    tell(&s, &a).await;
    a.block(&row(CHAT).customer);
    let v = a.action(&id).await.expect("stopped");
    s.delivery_results(&v, 1300).expect("view");
    let behind = ActionView {
        state: D::Waiting, stop: Some(Stop::Ended), parts: None, next: None, results: Default::default(), text: None, ..v
    };
    let _ = s.delivery_results(&behind, 1301);
    assert!(matches!(head(&s).step, Step::Cancelled));
    tell(&s, &a).await;
    assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken());
}

#[tokio::test]
async fn a_lasting_stop_ends_a_reply_whose_part_a_crash_left_in_doubt() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    a.block(&row(CHAT).customer);
    s.delivery_results(&a.action(&id).await.expect("stopped"), 1202).expect("view");
    drop(s);
    let s = p.open();
    assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }));
    // a node that is behind names no stop
    s.report_answer(&head(&s), told(R::Stored), 1300).expect("answer");
    assert!(matches!(head(&s).step, Step::Cancelled));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_lasting_stop_seen_before_the_answer_to_begun_ends_the_reply() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    a.report(signed(&s, head(&s))).await.expect("answer lost");
    a.block(&row(CHAT).customer);
    s.delivery_results(&a.action(&id).await.expect("stopped"), 1202).expect("view");
    // a node that does not hold it yet cannot call it ended
    assert!(!s.report_refused(&head(&s), &No::Stopped { stop: Stop::Ended }, 1300).expect("kept"));
    assert_eq!(raw_get(&s, Table::Deliveries).len(), 1);
    s.report_answer(&head(&s), told(R::Duplicate), 1300).expect("answer");
    assert!(matches!(head(&s).step, Step::Cancelled));
    tell(&s, &a).await;
    assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken());
}

#[tokio::test]
async fn a_view_whose_begun_is_still_on_its_way_changes_nothing() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("result");
    tell(&s, &a).await;
    let stands = || {
        let d = s.deliveries().expect("rows").remove(0);
        (d.owes, d.stopped, d.idle, d.next, d.complete)
    };
    let before = stands();
    assert_eq!(before, (false, false, false, Some(1), false));
    // the node has the result and not yet the beginning
    let mut v = a.action(&id).await.expect("view");
    (v.parts, v.begun, v.next, v.stop) = (None, None, None, Some(Stop::Seats { have: 0, need: 2 }));
    s.delivery_results(&v, 1203).expect("nothing odd");
    assert_eq!(due(&s).seats, [(id.clone(), 0, 2)]);
    assert!(before == stands());
    v.results.clear();
    v.stop = Some(Stop::Seats { have: 1, need: 2 });
    s.delivery_results(&v, 1204).expect("nothing odd");
    assert!(before == stands());
    s.delivery_results(&a.action(&id).await.expect("view"), 1205).expect("whole again");
    assert!(before == stands() && due(&s).seats.is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_lasting_stop_beside_a_word_not_known_is_kept() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    a.report(signed(&s, head(&s))).await.expect("stored");
    let word = ReportTold { result: R::Unknown, stop: Some(Stop::GenerationOver) };
    assert!(!s.report_answer(&head(&s), word, 1300).expect("asked again"));
    tell(&s, &a).await;
    assert!(s.send_part(&a.action(&id).await.expect("no stop there"), 1, 1301).is_err());
    assert!(matches!(head(&s).step, Step::Cancelled));
}

#[tokio::test]
async fn a_part_leaves_only_what_enough_seats_hold() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    a.seats(1, 2);
    tell(&s, &a).await;
    assert_eq!(due(&s).seats, [(id.clone(), 1, 2)]);
    let v = a.action(&id).await.expect("begun");
    assert_eq!(v.stop, Some(Stop::Seats { have: 1, need: 2 }));
    assert!(s.send_part(&v, 0, 1201).is_err());
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).seats, [(id.clone(), 1, 2)]);
    assert!(due(&s).reports.is_empty() && due(&s).stopped.is_empty());
    a.seats(2, 2);
    s.send_part(&a.action(&id).await.expect("leave"), 0, 1202).expect("send");
    assert!(due(&s).seats.is_empty());
    s.part_result(&id, accepted(0), 1203).expect("sent");
    a.seats(1, 2);
    tell(&s, &a).await;
    assert_eq!(due(&s).seats, [(id.clone(), 1, 2)]);
    assert!(s.send_part(&a.action(&id).await.expect("waits"), 1, 1204).is_err());
    // another stop of now is no wait for seats
    a.seats(2, 2);
    a.hold(&row(CHAT).customer, 60);
    s.delivery_results(&a.action(&id).await.expect("held"), 1205).expect("view");
    assert!(due(&s).seats.is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn the_operator_ends_the_rest_of_a_reply_that_waits_for_seats() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    // its beginning is owed
    assert!(s.delivery_rest(&id).is_err() && s.end_rest(&id, 1200).is_err());
    a.seats(1, 2);
    tell(&s, &a).await;
    assert_eq!(s.delivery_rest(&id).expect("at rest"), (0, 0, 3));
    a.seats(2, 2);
    s.send_part(&a.action(&id).await.expect("leave"), 0, 1202).expect("send");
    // a part is on its way
    assert!(s.delivery_rest(&id).is_err() && s.end_rest(&id, 1203).is_err());
    s.part_result(&id, accepted(0), 1203).expect("sent");
    // its result is owed
    assert!(s.delivery_rest(&id).is_err() && s.end_rest(&id, 1203).is_err());
    a.seats(1, 2);
    tell(&s, &a).await;
    assert_eq!(s.delivery_rest(&id).expect("at rest"), (1, 0, 3));
    assert_eq!(due(&s).seats, [(id.clone(), 1, 2)]);
    s.end_rest(&id, 1204).expect("ended");
    assert!(matches!(head(&s).step, Step::Cancelled) && due(&s).seats.is_empty());
    assert!(matches!(s.delivery_rest(&id), Err(crate::store::Error::Illegal("nothing is left to settle"))));
    assert!(matches!(s.delivery_rest("none"), Err(crate::store::Error::Illegal("nothing is left to settle"))));
    assert!(s.end_rest(&id, 1205).is_err());
    assert!(s.send_part(&a.action(&id).await.expect("waits"), 1, 1205).is_err());
    s.check_records().expect("valid");
    // the DAO takes the end while the seats are missing
    tell(&s, &a).await;
    assert_eq!(a.action(&id).await.expect("ended").state, D::Cancelled);
    assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken());
}

#[tokio::test]
async fn the_rest_of_a_reply_stopped_meanwhile_is_not_ended() {
    for word in ["said_ended", "displaced"] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        s.send_part(&a.action(&id).await.expect("leave"), 0, 1202).expect("send");
        s.part_result(&id, accepted(0), 1203).expect("sent");
        if word == "displaced" {
            // the DAO refuses the result: no part is owed any more, and the reply is stopped
            s.report_refused(&head(&s), &No::Stopped { stop: Stop::Displaced }, 1204).expect("stop");
        } else {
            tell(&s, &a).await;
            assert_eq!(s.delivery_rest(&id).expect("the operator looks"), (1, 0, 3));
            a.said_ended(&id);
            s.delivery_results(&a.action(&id).await.expect("view"), 1204).expect("stop");
        }
        assert_eq!(due(&s).stopped, [(id.clone(), word.to_string())]);
        let before = raw_get(&s, Table::Deliveries);
        for r in [s.end_rest(&id, 1205), s.delivery_rest(&id).map(drop)] {
            assert!(matches!(r, Err(crate::store::Error::Illegal(why)) if why.contains("stopped")));
        }
        assert!(before == raw_get(&s, Table::Deliveries));
        // the plain word is the one for it
        s.drop_delivery(&id).expect("settled");
        s.check_records().expect("valid");
    }
}

#[tokio::test]
async fn a_new_token_or_key_is_one_commit_and_leaves_what_is_in_doubt() {
    for after in [false, true] {
        let p = Place::new();
        let (mut s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        s.send_part(&a.action(&id).await.expect("leave"), 0, 1202).expect("send");
        s.part_result(&id, Step::Uncertain { part: 0, reason: Private::new("lost") }, 1203).expect("doubt");
        let before = (s.mark().expect("mark"), due(&s).uncertain, s.deliveries().expect("rows").len(), s.backlog().expect("backlog"));
        let old = s.bridge_access().expect("access");
        let (token, key) = (Private::new("42:InventedNewToken"), Private::new("mrk_0123456789abcdef_InventedNewSecret"));
        for swap in 0..2 {
            s.kill_at(1, after);
            let crash = catch_unwind(AssertUnwindSafe(|| if swap == 0 { s.renew_credential(&token) } else { s.renew_key(&key) }));
            assert!(crash.is_err_and(|e| e.is::<Killed>()));
            drop(s);
            s = p.open();
            s.check_records().expect("after restart");
            // one or the other, never a half
            let now = s.bridge_access().expect("access");
            let (was, new) = if swap == 0 { (&old.credential, &token) } else { (&old.key, &key) };
            let got = if swap == 0 { &now.credential } else { &now.key };
            assert!(got == if after { new } else { was });
            if !after {
                if swap == 0 { s.renew_credential(&token) } else { s.renew_key(&key) }.expect("again");
            }
        }
        let now = s.bridge_access().expect("access");
        assert!(now.credential == token && now.key == key);
        // what the DAO takes of a customer was the old key's
        s.set_files_max(5);
        s.renew_key(&key).expect("key");
        assert_eq!(s.files_max(), None);
        assert!(before == (s.mark().expect("mark"), due(&s).uncertain, s.deliveries().expect("rows").len(), s.backlog().expect("backlog")));
        assert_eq!(due(&s).uncertain, [(id.clone(), 0)]);
    }
}

#[tokio::test]
async fn a_part_in_doubt_is_resolved_before_the_rest_is_ended() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("leave"), 0, 1202).expect("send");
    s.part_result(&id, Step::Uncertain { part: 0, reason: Private::new("lost") }, 1203).expect("doubt");
    tell(&s, &a).await;
    assert!(matches!(s.delivery_rest(&id), Err(crate::store::Error::Illegal(why)) if why.contains("resolve")));
    assert!(s.end_rest(&id, 1204).is_err());
    s.resolve_delivery(&id, accepted(0), 1205).expect("resolved");
    tell(&s, &a).await;
    assert_eq!(s.delivery_rest(&id).expect("at rest"), (1, 0, 3));
}

#[tokio::test]
async fn a_reply_without_seats_by_its_time_never_leaves() {
    for sent in [false, true] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        if sent {
            s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
            s.part_result(&id, accepted(0), 1202).expect("sent");
        }
        a.seats(1, 2);
        if sent { tell(&s, &a).await; }
        s.delivery_results(&a.action(&id).await.expect("waits"), 8999).expect("in time");
        assert!(due(&s).reports.is_empty());
        drop(s);
        let s = p.open();
        // the seats come, and the bridge looks again only after the time
        a.seats(2, 2);
        let v = a.action(&id).await.expect("leave too late");
        assert_eq!(v.stop, None);
        if sent {
            // results count whenever they come
            s.delivery_results(&v, 9001).expect("late");
            assert!(due(&s).reports.is_empty());
            s.send_part(&v, 1, 9001).expect("goes on");
            continue;
        }
        assert!(s.send_part(&v, 0, 9001).is_err());
        s.delivery_results(&v, 9001).expect("late");
        assert!(matches!(head(&s).step, Step::Cancelled));
        assert!(s.send_part(&v, 0, 9001).is_err());
        tell(&s, &a).await;
        assert!(raw_get(&s, Table::Deliveries).is_empty() && !a.broken());
    }
}

#[tokio::test]
async fn a_begun_that_is_not_its_own_sends_nothing() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    let by = own.begun.clone().expect("named");
    assert_eq!(by.at, 1200);
    // not named is not proven
    assert!(s.send_part(&ActionView { begun: None, ..a.action(&id).await.expect("begun") }, 0, 1201).is_err());
    let copy = ActionView { begun: Some(b::BegunBy { at: by.at + 1, ..by }), ..own };
    assert!(s.send_part(&copy, 0, 1201).is_err());
    s.delivery_results(&copy, 1201).expect("view");
    assert_eq!(due(&s).stopped, [(id.clone(), "contradicts".to_owned())]);
    assert!(s.send_part(&a.action(&id).await.expect("begun"), 0, 1202).is_err());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_stop_word_not_known_never_lets_a_part_leave() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    let answer = a.report(signed(&s, head(&s))).await.expect("begun");
    // the report is stored; the stop is no leave
    s.report_answer(&head(&s), ReportTold { stop: Some(Stop::Unknown), ..answer }, 1300).expect("answer");
    let v = a.action(&id).await.expect("begun");
    assert!(s.send_part(&ActionView { stop: Some(Stop::Unknown), ..v }, 0, 1301).is_err());
    assert!(due(&s).reports.is_empty() && due(&s).stopped.is_empty());
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1302).expect("a view without a stop");
}

#[tokio::test]
async fn the_named_machine_goes_on_from_anothers_begun_once_nothing_is_in_doubt() {
    let p = Place::new();
    let (s, _a) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    s.redemption_answer(&CHAT.to_string(), &r.op, A::Admitted { generation: 1 }).expect("customer");
    let text = "x".repeat(8193);
    let parts: Vec<_> = crate::telegram::split::split(&text).iter().map(|t| hex(&<sha2::Sha256 as sha2::Digest>::digest(t.as_bytes()))).collect();
    let by = Some(b::BegunBy { machine: "ab".repeat(32), at: 7 });
    let v = ActionView { parts: Some(parts), next: Some(0), state: D::Begun, text: Some(Private::new(text)), begun: by, ..view() };
    s.begin_delivery(&v, 1200).expect("taken over");
    assert!(s.send_part(&v, 0, 1201).is_err());
    s.resolve_delivery(RID, Step::Refused { part: 0, reason: Private::new("not sent") }, 1202).expect("operator");
    ack(&s);
    ack(&s);
    let results = [(0, b::PartResult::Refused { reason: Private::new("not sent") })].into();
    s.send_part(&ActionView { next: Some(1), results, ..v }, 1, 1203).expect("goes on");
}

#[tokio::test]
async fn a_begun_that_is_not_its_own_is_not_ended_by_this_copy() {
    for sending in [false, true] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        let own = a.action(&id).await.expect("begun");
        if sending { s.send_part(&own, 0, 1201).expect("send"); }
        let by = own.begun.clone().expect("named");
        let other = Some(b::BegunBy { at: by.at + 1, ..by });
        let copy = ActionView { begun: other.clone(), stop: Some(Stop::GenerationOver), ..own };
        s.delivery_results(&copy, 1202).expect("view");
        assert_eq!(due(&s).stopped, [(id.clone(), "contradicts".to_owned())]);
        assert!(due(&s).reports.is_empty());
        // a part under way keeps its row, whatever a node calls ended
        let ended = ActionView { begun: other, state: D::Cancelled, stop: Some(Stop::Ended), ..a.action(&id).await.expect("begun") };
        s.delivery_results(&ended, 1203).expect("view");
        assert_eq!(raw_get(&s, Table::Deliveries).len(), usize::from(sending));
        if sending { s.part_result(&id, accepted(0), 1204).expect("result kept"); }
        s.check_records().expect("valid");
    }
}

#[tokio::test]
async fn a_view_that_shows_the_begun_keeps_the_reply_from_a_node_that_is_behind() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    a.report(signed(&s, head(&s))).await.expect("answer lost");
    s.delivery_results(&a.action(&id).await.expect("begun"), 1201).expect("view");
    assert!(!s.report_refused(&head(&s), &No::Stopped { stop: Stop::Ended }, 1300).expect("kept"));
    assert_eq!(raw_get(&s, Table::Deliveries).len(), 1);
    assert!(matches!(head(&s).step, Step::Begun { .. }));
}

#[tokio::test]
async fn a_lasting_stop_that_refuses_a_repeated_begun_is_kept() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    assert!(!s.report_refused(&head(&s), &No::NotBegun, 1300).expect("repeat"));
    assert!(matches!(head(&s).step, Step::Begun { .. }));
    assert!(!s.report_refused(&head(&s), &No::Stopped { stop: Stop::GenerationOver }, 1301).expect("kept"));
    // a node that is behind stores both and names no stop
    tell(&s, &a).await;
    tell(&s, &a).await;
    assert!(s.send_part(&a.action(&id).await.expect("no stop there"), 1, 1302).is_err());
    assert!(matches!(head(&s).step, Step::Cancelled));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_first_part_that_surely_did_not_leave_is_still_bound_by_the_time() {
    for doubt in [false, true] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        tell(&s, &a).await;
        let v = a.action(&id).await.expect("begun");
        s.send_part(&v, 0, 8999).expect("send");
        if doubt {
            // it may have left: the time no longer counts
            s.part_result(&id, Step::Uncertain { part: 0, reason: Private::new("cut") }, 9000).expect("doubt");
            tell(&s, &a).await;
            let _ = s.delivery_results(&a.action(&id).await.expect("doubt"), 9001);
            assert!(due(&s).reports.is_empty());
            assert_eq!(due(&s).uncertain, [(id.clone(), 0)]);
            continue;
        }
        s.part_not_sent(&id, 0, 9000).expect("not sent");
        assert!(s.send_part(&v, 0, 9001).is_err());
        s.delivery_results(&v, 9001).expect("view");
        assert!(matches!(head(&s).step, Step::Cancelled));
    }
}

#[tokio::test]
async fn a_beginning_refused_as_uncertain_leaves_the_reply_to_the_operator() {
    let p = Place::new();
    let (s, _, _, id) = reply(&p, 1).await;
    assert!(s.report_refused(&head(&s), &No::Stopped { stop: Stop::Uncertain }, 1300).expect("refused"));
    let d = due(&s);
    assert!(d.reports.is_empty() && d.stopped == [(id.clone(), "said_ended".to_string())]);
    // the delivery stays, and is no reply without one
    assert!(s.deliveries().expect("rows").len() == 1 && d.doubts.is_empty() && s.said_ended_known().is_empty());
    s.check_records().expect("valid");
    s.drop_delivery(&id).expect("ended");
    let d = due(&s);
    assert!(d.owed == 1 && matches!(d.reports[0].step, Step::Cancelled));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_file_part_is_refused_in_its_turn_and_never_sent_as_a_text() {
    let p = Place::new();
    let (s, a) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    let op = r.op.clone();
    a.redeem(signed(&s, r)).await.expect("redeem");
    a.admit(BOT, &op);
    a.advance(600);
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
    let id = a.reply_files(&row(CHAT).customer, "x", &[("a.pdf", "application/pdf", b"one")], 9000);
    a.advance(600);
    s.begin_delivery(&a.action(&id).await.expect("action"), 1200).expect("begin");
    let Step::Begun { parts } = head(&s).step else { panic!("begun") };
    assert_eq!(parts.len(), 2);
    tell(&s, &a).await;
    // the file waits for the text before it, and the text is no file
    let v = a.action(&id).await.expect("begun");
    assert!(s.refuse_file(&v, 1, "no", 1201).is_err() && s.refuse_file(&v, 0, "no", 1201).is_err());
    s.send_part(&v, 0, 1201).expect("text");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("one part told");
    let rows = s.deliveries().expect("rows");
    assert!(rows[0].next == Some(1) && rows[0].file);
    assert!(s.send_part(&v, 1, 1203).is_err());
    // a store that comes back knows the file as one
    drop(s);
    let s = p.open();
    assert!(due(&s).uncertain.is_empty());
    s.refuse_file(&v, 1, "files not supported", 1203).expect("refused");
    assert!(s.refuse_file(&v, 1, "files not supported", 1203).is_err());
    assert!(matches!(&head(&s).step, Step::Refused { part: 1, reason } if reason.expose() == "files not supported"));
    s.check_records().expect("valid");
    tell(&s, &a).await;
    assert!(s.deliveries().expect("rows")[0].complete && !a.broken());
}

#[tokio::test]
async fn a_file_on_its_way_when_the_bridge_died_is_in_doubt() {
    let p = Place::new();
    let (s, a) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    let op = r.op.clone();
    a.redeem(signed(&s, r)).await.expect("redeem");
    a.admit(BOT, &op);
    a.advance(600);
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
    let id = a.reply_files(&row(CHAT).customer, "", &[("a.pdf", "application/pdf", b"one"), ("b.pdf", "application/pdf", b"two")], 9000);
    a.advance(600);
    s.begin_delivery(&a.action(&id).await.expect("action"), 1200).expect("begin");
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("begun");
    s.send_file(&v, 0, 1201).expect("on its way");
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).uncertain, [(id.clone(), 0)]);
    assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }));
    assert!(s.send_file(&v, 0, 1202).is_err() && s.send_file(&v, 1, 1202).is_err());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_refused_part_is_not_counted_as_sent_and_a_reply_with_no_part_left_is_not_ended_by_word() {
    let p = Place::new();
    let (s, a) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    let op = r.op.clone();
    a.redeem(signed(&s, r)).await.expect("redeem");
    a.admit(BOT, &op);
    a.advance(600);
    s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
    let id = a.reply_files(&row(CHAT).customer, "x", &[("a.pdf", "application/pdf", b"one")], 9000);
    a.advance(600);
    s.begin_delivery(&a.action(&id).await.expect("action"), 1200).expect("begin");
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("begun");
    s.send_part(&v, 0, 1201).expect("text");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    tell(&s, &a).await;
    assert_eq!(s.delivery_rest(&id).expect("at rest"), (1, 0, 2));
    let v = a.action(&id).await.expect("one part told");
    s.refuse_file(&v, 1, "not found", 1203).expect("refused");
    a.seats(1, 2);
    tell(&s, &a).await;
    assert_eq!(s.delivery_rest(&id).expect("at rest"), (1, 1, 2));
    assert!(matches!(s.end_rest(&id, 1204), Err(crate::store::Error::Illegal(why)) if why.contains("no part")));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_second_settle_sends_nothing_and_its_word_is_told_like_any_report() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    assert!(s.report_refused(&head(&s), &No::Stopped { stop: Stop::Uncertain }, 1300).expect("refused"));
    s.drop_delivery(&id).expect("first word");
    let first = head(&s);
    // a node that does not know the reply for an hour: the row waits for the operator again
    assert!(!s.report_refused(&first, &No::NotFound, 2000).expect("behind"));
    s.report_refused(&first, &No::NotFound, 5600).expect("stopped");
    assert_eq!(due(&s).stopped, [(id.clone(), "not_found".to_string())]);
    s.drop_delivery(&id).expect("second word");
    // nothing of it can leave for the customer
    let v = a.action(&id).await.expect("waiting");
    assert!(s.send_part(&v, 0, 5601).is_err());
    assert!(s.deliveries().expect("rows").iter().all(|d| d.idle || d.next.is_none()));
    // and the word is owed to the DAO as every report is
    let d = due(&s);
    assert!(d.stopped.is_empty() && d.owed == 1 && matches!(d.reports[0].step, Step::Cancelled));
    tell(&s, &a).await;
    assert_eq!(a.action(&id).await.expect("ended").state, D::Cancelled);
    assert!(due(&s).reports.is_empty() && !a.broken());
}

#[tokio::test]
async fn a_reply_shown_to_the_operator_is_kept_nowhere() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    let doubt = |parts| ActionView { state: D::Uncertain, stop: Some(Stop::Uncertain), text: None, parts, ..view() };
    // begun elsewhere or not; not an ordinary view, and not a part in doubt
    assert!(Store::said_ended(&doubt(None)) && Store::said_ended(&doubt(Some(vec!["7".repeat(64)]))));
    assert!(!Store::said_ended(&view()));
    let mut part = doubt(Some(vec!["7".repeat(64)]));
    part.results.insert(0, b::PartResult::Uncertain { reason: Private::new("") });
    assert!(!Store::said_ended(&part));
    assert!(s.said_ended_report(RID).expect("unknown").is_none());
    s.said_ended_seen(&doubt(None));
    let d = due(&s);
    assert!(d.reports.is_empty() && d.owed == 0 && d.stopped == [(RID.to_string(), "said_ended".to_string())]);
    assert_eq!(d.doubts, [(RID.to_string(), view().customer)]);
    let r = s.said_ended_report(RID).expect("report").expect("known");
    assert!(r.action == RID && matches!(r.step, Step::Cancelled));
    // asking for the report tells nothing and keeps nothing
    assert!(due(&s).reports.is_empty() && s.drop_delivery(RID).is_err());
    s.check_records().expect("valid");
    drop(s);
    let s = p.open();
    assert!(due(&s).stopped.is_empty() && s.said_ended_report(RID).expect("unknown").is_none());
    s.said_ended_seen(&doubt(None));
    s.said_ended_listed(&[RID.to_string()].into_iter().collect());
    assert_eq!(s.said_ended_known(), [RID.to_string()]);
    s.said_ended_listed(&Default::default());
    assert!(s.said_ended_known().is_empty());
    s.said_ended_seen(&doubt(None));
    s.said_ended_told(RID);
    assert!(due(&s).stopped.is_empty());
}

#[tokio::test]
async fn the_time_ends_nothing_the_dao_knows_more_of() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    drop(s);
    let path = p.data.with_extension("archive");
    backup::make(&p.data, &p.key, &path).expect("backup");
    let s = p.open();
    s.send_part(&a.action(&id).await.expect("begun"), 0, 1201).expect("send");
    s.part_result(&id, accepted(0), 1202).expect("sent");
    tell(&s, &a).await;
    drop(s);
    // the store of before the first part comes back
    let dest = p.data.with_extension("restore");
    backup::restore(&dest, &p.key, &path, false).expect("restore");
    let s = Store::open(&dest, &p.key).expect("open");
    let v = a.action(&id).await.expect("one part told");
    s.delivery_results(&v, 9001).expect("view");
    assert!(due(&s).reports.is_empty());
    s.send_part(&v, 1, 9001).expect("goes on");

    // two different begun wait for the operator, whatever the time
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let v = ActionView { state: D::Uncertain, stop: Some(Stop::Contradicts), ..a.action(&id).await.expect("begun") };
    s.delivery_results(&v, 9001).expect("view");
    assert_eq!(due(&s).stopped, [(id.clone(), "contradicts".to_owned())]);
    assert!(due(&s).reports.is_empty());
}

#[tokio::test]
async fn an_end_of_its_own_making_is_taken_back_when_another_begun_counts() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    s.delivery_results(&own, 9001).expect("late");
    assert!(matches!(head(&s).step, Step::Cancelled));
    let by = own.begun.clone().expect("named");
    let copy = ActionView { begun: Some(b::BegunBy { at: by.at + 1, ..by }), stop: Some(Stop::GenerationOver), ..own };
    s.delivery_results(&copy, 9002).expect("view");
    assert_eq!(due(&s).stopped, [(id.clone(), "contradicts".to_owned())]);
    assert!(due(&s).reports.is_empty());
    s.check_records().expect("valid");
    // the operator's own end stays
    s.drop_delivery(&id).expect("by hand");
    s.delivery_results(&copy, 9003).expect("view");
    assert!(matches!(head(&s).step, Step::Cancelled));
}

/// A reply stopped by another begun, with part 0 accepted and not told, that the DAO calls ended.
async fn closing(p: &Place) -> (Store, FakeDao, String) {
    let (s, a, _, id) = reply(p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    s.send_part(&own, 0, 1201).expect("send");
    let by = own.begun.clone().expect("named");
    let other = Some(b::BegunBy { at: by.at + 1, ..by });
    s.delivery_results(&ActionView { begun: other.clone(), ..own }, 1202).expect("another begun");
    s.part_result(&id, accepted(0), 1203).expect("sent");
    assert!(due(&s).reports.is_empty());
    let ended = ActionView { begun: other, state: D::Cancelled, stop: Some(Stop::Ended), ..a.action(&id).await.expect("begun") };
    s.delivery_results(&ended, 1204).expect("ended");
    (s, a, id)
}

#[tokio::test]
async fn what_a_part_came_to_is_told_after_the_dao_calls_the_reply_ended() {
    let p = Place::new();
    let (s, a, id) = closing(&p).await;
    assert!(due(&s).stopped.is_empty() && due(&s).uncertain.is_empty());
    assert!(matches!(head(&s).step, Step::Accepted { part: 0, .. }));
    s.check_records().expect("valid");
    // nothing more of it is sent or ended, and a later reply is not held back
    assert!(s.send_part(&a.action(&id).await.expect("begun"), 1, 1205).is_err());
    assert!(s.end_delivery(&id, Step::Cancelled, 1205).is_err());
    let later = ActionView { action: CODE.into(), ..view() };
    s.begin_delivery(&later, 1206).expect("later reply");
    drop(s);
    let s = p.open();
    let owed = || due(&s).reports.into_iter().find(|r| r.action == id).expect("still owed");
    let answer = a.report(signed(&s, owed())).await.expect("stored late");
    let r = owed();
    assert!(s.report_answer(&r, answer, 1300).expect("told"));
    assert!(raw_get(&s, Table::Deliveries).len() == 1 && !a.broken());
    assert!(matches!(a.action(&id).await.expect("kept").results.get(&0), Some(b::PartResult::Accepted { .. })));
}

#[tokio::test]
async fn a_refusal_ends_a_closing_row_at_once_or_after_an_hour() {
    for no in [No::Malformed { why: Private::new("") }, No::Conflict, No::Stopped { stop: Stop::Ended }] {
        let p = Place::new();
        let (s, ..) = closing(&p).await;
        assert!(s.report_refused(&head(&s), &no, 1300).expect("never"));
        assert!(raw_get(&s, Table::Deliveries).is_empty());
    }
    for no in [No::NotFound, No::NotBegun, No::PartBefore { part: 0 }] {
        let p = Place::new();
        let (s, ..) = closing(&p).await;
        assert!(!s.report_refused(&head(&s), &no, 1300).expect("behind"));
        assert!(!s.report_refused(&head(&s), &no, 4899).expect("behind"));
        // a node that is away starts the hour anew, as for every report
        assert!(!s.report_refused(&head(&s), &No::NotSynced, 4899).expect("away"));
        assert!(!s.report_refused(&head(&s), &no, 4900).expect("behind"));
        assert!(matches!(head(&s).step, Step::Accepted { part: 0, .. }));
        assert!(!s.report_refused(&head(&s), &no, 8499).expect("behind"));
        assert!(s.report_refused(&head(&s), &no, 8500).expect("an hour"));
        assert!(raw_get(&s, Table::Deliveries).is_empty());
    }
}

#[tokio::test]
async fn a_new_store_begins_in_the_bridge_mode() {
    let p = Place::new();
    let mut s = Store::create(&p.data, &p.key).expect("create");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    let access = || crate::store::mode::Access { key: Private::new(KEY), credential: Private::new(TOKEN) };
    let empty = crate::store::mode::Access { credential: Private::new(""), ..access() };
    assert!(s.found_bridge(RID, bot(&d).await, empty).is_err());
    s.found_bridge(RID, bot(&d).await, access()).expect("found");
    assert!(s.found_bridge(RID, bot(&d).await, access()).is_err());
    // nothing of the API key mode is there, and its commands are refused
    assert!(s.bot().expect("read").is_none() && s.mark().expect("mark").is_none());
    assert!(matches!(s.customers(), Err(Error::Illegal(_))));
    assert!(matches!(s.add_door_key(&Private::new(KEY)), Err(Error::Illegal(_))));
    let a = s.bridge_access().expect("access");
    assert!(a.key.expose() == KEY && a.credential.expose() == TOKEN);
    intake(&s, &[start(CODE)]);
    assert_eq!(due(&s).redemptions.len(), 1);
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).redemptions.len(), 1);
    s.check_records().expect("valid");
    drop(s);
    let path = p.data.with_extension("archive");
    backup::make(&p.data, &p.key, &path).expect("backup");
    backup::restore(&p.data.with_extension("restore"), &p.key, &path, false).expect("restore");

    // a store of the API key mode goes by the switch, which keeps its token
    let p = Place::new();
    let mut s = p.create();
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    assert!(s.found_bridge(RID, bot(&d).await, access()).is_err());
    s.begin_bridge(RID, bot(&d).await, &Private::new(KEY), &[row(CHAT)], 0).expect("switch");
    assert!(s.bridge_access().expect("access").credential.expose() == TOKEN);
}

#[tokio::test]
async fn the_operators_end_stays_after_an_end_of_the_bridges_own() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    s.delivery_results(&own, 9001).expect("late");
    s.report_refused(&head(&s), &No::Conflict, 9002).expect("stop");
    s.drop_delivery(&id).expect("by hand");
    let by = own.begun.clone().expect("named");
    s.delivery_results(&ActionView { begun: Some(b::BegunBy { at: by.at + 1, ..by }), ..own }, 9003).expect("view");
    assert!(due(&s).stopped.is_empty());
    assert!(matches!(head(&s).step, Step::Cancelled));
}

fn ended(v: ActionView) -> ActionView {
    ActionView { state: D::Cancelled, stop: Some(Stop::Ended), ..v }
}

#[tokio::test]
async fn a_reply_ended_elsewhere_goes() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    s.delivery_results(&ended(a.action(&id).await.expect("begun")), 1201).expect("ended by another");
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn another_word_of_the_dao_does_not_replace_a_refusal() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    s.send_part(&own, 0, 1201).expect("send");
    drop(s);
    let s = p.open();
    assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }));
    s.resolve_delivery(&id, accepted(0), 1202).expect("operator");
    s.report_refused(&head(&s), &No::Malformed { why: Private::new("") }, 1203).expect("stop");
    let two = ActionView { state: D::Uncertain, stop: Some(Stop::Contradicts), ..a.action(&id).await.expect("begun") };
    s.delivery_results(&two, 1204).expect("view");
    assert_eq!(due(&s).stopped, [(id.clone(), "malformed".to_owned())]);
    s.delivery_results(&ended(own), 1205).expect("ended");
    // the refused report is gone, what the operator settled is told
    assert!(matches!(head(&s).step, Step::Accepted { part: 0, .. }));
    let word = ReportTold { result: R::Unknown, stop: Some(Stop::Seats { have: 1, need: 2 }) };
    assert!(!s.report_answer(&head(&s), word, 1207).expect("asked again"));
    assert!(due(&s).seats.is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_closing_row_takes_nothing_new() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let own = a.action(&id).await.expect("begun");
    s.send_part(&own, 0, 1201).expect("send");
    let by = own.begun.clone().expect("named");
    let other = ActionView { begun: Some(b::BegunBy { at: by.at + 1, ..by }), ..a.action(&id).await.expect("begun") };
    s.delivery_results(&other, 1202).expect("another begun");
    drop(s);
    let s = p.open();
    s.delivery_results(&ended(other), 1203).expect("ended");
    assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }));
    assert!(s.resolve_delivery(&id, accepted(0), 1204).is_err());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_reply_of_more_parts_than_a_begun_may_name_never_begins_and_its_end_is_told() {
    for (parts, begins) in [(63, true), (64, false)] {
        let p = Place::new();
        let (s, a) = setup(&p).await;
        intake(&s, &[start(CODE)]);
        let r = due(&s).redemptions.remove(0);
        let op = r.op.clone();
        a.redeem(signed(&s, r)).await.expect("redeem");
        a.admit(BOT, &op);
        a.advance(600);
        s.redemption_answer(&CHAT.to_string(), &op, A::Admitted { generation: 1 }).expect("customer");
        let id = a.reply(&row(CHAT).customer, &"x".repeat(4096 * (parts - 1) + 1), 9000);
        a.advance(600);
        let v = a.action(&id).await.expect("action");
        s.begin_delivery(&v, 1200).expect("taken");
        assert_eq!(matches!(head(&s).step, Step::Begun { .. }), begins);
        if begins { continue; }
        assert!(matches!(head(&s).step, Step::Cancelled));
        assert!(s.send_part(&v, 0, 1201).is_err());
        s.check_records().expect("valid");
        tell(&s, &a).await;
        assert!(raw_get(&s, Table::Deliveries).is_empty());
        assert!(a.action(&id).await.expect("action").state == D::Cancelled && !a.broken());
    }
}

#[tokio::test]
async fn results_without_a_begun_are_no_leave_to_begin() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    s.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
    let mut v = view();
    v.results.insert(0, b::PartResult::Accepted { reference: "10".into() });
    assert!(matches!(s.begin_delivery(&v, 1), Err(Error::Illegal(_))));
    assert!(raw_get(&s, Table::Deliveries).is_empty());
}

#[tokio::test]
async fn what_a_blocked_customer_writes_waits_for_one_list_and_leaves_nothing() {
    const SECRET: &str = "a text only this test writes";
    let p = Place::new();
    let (s, _) = setup(&p).await;
    let blocked = |chat: i64| b::CustomerRow { state: C::Blocked, context: Some(Private::new(chat.to_string())), ..row(chat) };
    assert_eq!(s.take_customers(&[blocked(CHAT), b::CustomerRow { state: C::Ended, ..blocked(CHAT + 1) }]).expect("page"), 0);
    // the record as it is sealed; an event would hold the text too
    let held = |s: &Store| {
        assert!(due(s).events.is_empty());
        serde_json::to_string(&s.bridge().expect("bridge")).expect("json").contains(SECRET)
    };
    // an ended customer and a stranger get nothing kept
    intake(&s, &[message(CHAT + 1, 1, SECRET), message(CHAT + 2, 2, SECRET)]);
    assert!(!held(&s));
    intake(&s, &[message(CHAT, 3, SECRET)]);
    assert_eq!(s.bridge().expect("bridge").blocked(), (1, 0));
    assert!(held(&s));
    let mark = s.bridge().expect("bridge").starts_mark();
    // a list asked for before the message says nothing of it
    s.take_customers_after(&[blocked(CHAT)], mark - 1).expect("page");
    assert_eq!(s.bridge().expect("bridge").blocked(), (1, 0));
    s.take_customers_after(&[blocked(CHAT)], mark).expect("page");
    assert_eq!(s.bridge().expect("bridge").blocked(), (0, 1));
    assert!(!held(&s));
    assert!(due(&s).events.is_empty());
    // 64 KiB of one, and not a byte more
    intake(&s, &[message(CHAT, 4, &"x".repeat(65536))]);
    assert_eq!(s.bridge().expect("bridge").blocked(), (1, 1));
    intake(&s, &[message(CHAT, 5, "y")]);
    assert_eq!(s.bridge().expect("bridge").blocked(), (1, 2));
    s.take_customers_after(&[blocked(CHAT)], s.bridge().expect("bridge").starts_mark()).expect("page");
    assert_eq!(s.bridge().expect("bridge").blocked(), (0, 3));
    // ten of one, and no more than the bound of all together: the oldest go
    for id in 0..12 { intake(&s, &[message(CHAT, 10 + id, "x")]); }
    assert_eq!(s.bridge().expect("bridge").blocked(), (10, 5));
    let many: Vec<_> = (0..8).map(|n| blocked(CHAT + 10 + n)).collect();
    s.take_customers(&many).expect("page");
    for n in 0..8 {
        for id in 0..10 { intake(&s, &[message(CHAT + 10 + n, 100 + n * 10 + id, &format!("{n}-{id}"))]); }
    }
    assert_eq!(s.bridge().expect("bridge").blocked(), (64, 5 + 26));
    s.take_customers(&[b::CustomerRow { state: C::Active, generation: 2, ..blocked(CHAT + 11) }]).expect("let in");
    let texts = waiting_texts(&s);
    assert_eq!(texts, ["1-6", "1-7", "1-8", "1-9"]);
    // a customer no list names any more
    s.customers_whole_after(s.bridge().expect("bridge").starts_mark()).expect("whole");
    assert_eq!(s.bridge().expect("bridge").blocked(), (0, 5 + 26 + 60));
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_list_asked_for_before_a_start_does_not_judge_it() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(&format!("{:064x}", 0xfeed))]);
    let b = s.bridge().expect("bridge");
    let (rid, mark) = (b.rid.clone(), b.starts_mark());
    assert_eq!(b.starts(), (1, 0));
    s.set_bridge_after(&rid, b.row, mark - 1).expect("an older list");
    assert_eq!(s.bridge().expect("bridge").starts(), (1, 0));
    let row = s.bridge().expect("bridge").row;
    s.set_bridge_after(&rid, row, mark).expect("a newer list");
    assert_eq!(s.bridge().expect("bridge").starts(), (0, 0));
    assert!(due(&s).redemptions.is_empty());
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_customer_let_back_in_gets_all_they_wrote_in_its_order() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    // imported and blocked: their chat is not known before they write
    let imported = b::CustomerRow { state: C::Blocked, context_id: None, ..row(CHAT) };
    s.take_customers(std::slice::from_ref(&imported)).expect("page");
    intake(&s, &[message(CHAT, 1, "first")]);
    let mark = s.bridge().expect("bridge").starts_mark();
    intake(&s, &[message(CHAT, 2, "second")]);
    // a list begun between the two names them active: nothing stays behind to come after a later message
    s.take_customers_after(&[b::CustomerRow { state: C::Active, generation: 2, ..imported }], mark).expect("page");
    assert_eq!(s.bridge().expect("bridge").blocked(), (0, 0));
    intake(&s, &[message(CHAT, 3, "third")]);
    let texts = waiting_texts(&s);
    assert_eq!(texts, ["first", "second", "third"]);
    s.check_records().expect("valid");
}

/// The texts of the events that wait, in the order they go to the DAO; each is answered as stored.
fn waiting_texts(s: &Store) -> Vec<String> {
    let mut texts = Vec::new();
    loop {
        let events = due(s).events;
        if events.is_empty() { return texts; }
        texts.extend(events.iter().map(|e| e.text.as_ref().expect("text").expose().to_owned()));
        let batch = events.into_iter().map(|e| (e.customer.clone(), e.id(), E::Stored)).collect::<Vec<_>>();
        s.event_answers(&batch).expect("answers");
    }
}

/// The door's views of a reply of three parts another machine went on with, for the present one.
struct Door {
    parts: Vec<String>,
    pk: String,
}

impl Door {
    /// Right after the change: the first two parts in doubt.
    fn copied(&self) -> ActionView {
        self.doubts(2)
    }

    fn doubts(&self, n: u32) -> ActionView {
        let doubt = |part| (part, b::PartResult::Uncertain { reason: Private::new("") });
        ActionView {
            parts: Some(self.parts.clone()), state: D::Uncertain, stop: Some(Stop::Uncertain), next: None, text: None,
            results: (0..n).map(doubt).collect(), begun: Some(b::BegunBy { machine: "ab".repeat(32), at: 7 }),
            machine: Some(Some(self.pk.clone())), ..view()
        }
    }

    /// Later: `begun`, with these results and this next part.
    fn later(&self, results: &[(u32, bool)], next: Option<u32>) -> ActionView {
        ActionView {
            state: D::Begun, stop: None, next, text: Some(Private::new("x".repeat(8193))),
            results: results.iter().map(|(part, arrived)| (*part, if *arrived {
                b::PartResult::Accepted { reference: "operator".into() }
            } else {
                b::PartResult::Refused { reason: Private::new("not arrived") }
            })).collect(),
            ..self.copied()
        }
    }
}

async fn taken_over(p: &Place) -> (Store, Door) {
    let (s, door) = at_the_door(p).await;
    s.begin_delivery(&door.copied(), 1200).expect("taken over");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 0)]);
    (s, door)
}

async fn at_the_door(p: &Place) -> (Store, Door) {
    let (s, _a) = setup(p).await;
    intake(&s, &[start(CODE)]);
    let r = due(&s).redemptions.remove(0);
    s.redemption_answer(&CHAT.to_string(), &r.op, A::Admitted { generation: 1 }).expect("customer");
    let text = "x".repeat(8193);
    let parts = crate::telegram::split::split(&text).iter().map(|t| hex(&<sha2::Sha256 as sha2::Digest>::digest(t.as_bytes()))).collect();
    let door = Door { parts, pk: s.machine_key().expect("read").expect("identity").public() };
    (s, door)
}

fn found(part: u32, arrived: bool) -> Step {
    if arrived { Step::Accepted { part, reference: "operator".into() } } else { Step::Refused { part, reason: Private::new("not arrived") } }
}

#[tokio::test]
async fn a_doubt_only_copied_from_the_door_goes_when_the_door_names_that_part_next() {
    for arrived in [true, false] {
        // the operator of this bridge says what became of the first part; then the door or the operator is first
        for door_first in [false, true] {
            let p = Place::new();
            let (s, door) = taken_over(&p).await;
            if door_first {
                // settled elsewhere: the door names a result this bridge never told. Who told it may have gone on,
                // and after the loss of a store that is this very key: the doubt behind it stays for the operator
                let _ = s.delivery_results(&door.later(&[(0, arrived)], Some(1)), 1201);
                assert_eq!(due(&s).uncertain.len(), 1);
                assert!(s.send_part(&door.later(&[(0, arrived)], Some(1)), 1, 1202).is_err());
                continue;
            } else {
                s.resolve_delivery(RID, found(0, arrived), 1201).expect("operator");
                // the door has not heard of it: its doubt changes nothing here
                s.delivery_results(&door.copied(), 1202).expect("old word");
                ack(&s);
                s.delivery_results(&door.later(&[(0, arrived)], Some(1)), 1203).expect("view");
            }
            assert!(due(&s).uncertain.is_empty() && due(&s).reports.is_empty());
            // the second part was never sent by anyone: it takes the ordinary way, once
            let v = door.later(&[(0, arrived)], Some(1));
            s.send_part(&v, 1, 1204).expect("goes on");
            assert!(s.send_part(&v, 1, 1204).is_err());
            s.part_result(RID, accepted(1), 1205).expect("sent");
            ack(&s);
            s.send_part(&door.later(&[(0, arrived), (1, true)], Some(2)), 2, 1206).expect("the last");
            s.check_records().expect("valid");
        }
    }
}

#[tokio::test]
async fn a_copied_doubt_stays_unless_the_door_says_all_of_it() {
    let p = Place::new();
    let (s, door) = taken_over(&p).await;
    s.resolve_delivery(RID, found(0, true), 1201).expect("operator");
    ack(&s);
    let free = || door.later(&[(0, true)], Some(1));
    let stays = |v: ActionView, why: &str| {
        let _ = s.delivery_results(&v, 1203);
        assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)], "{why}");
        assert!(s.send_part(&free(), 1, 1204).is_err(), "{why}");
    };
    stays(door.copied(), "the door's doubt");
    stays(ActionView { machine: None, ..free() }, "a node that names no machine");
    stays(ActionView { machine: Some(None), ..free() }, "no machine named");
    stays(ActionView { machine: Some(Some("cd".repeat(32))), ..free() }, "another machine named");
    stays(ActionView { stop: Some(Stop::Seats { have: 1, need: 2 }), ..free() }, "a stop");
    stays(ActionView { next: None, ..free() }, "no part next");
    stays(ActionView { next: Some(2), ..free() }, "another part next");
    let mut doubtful = free();
    doubtful.results.insert(1, b::PartResult::Uncertain { reason: Private::new("") });
    stays(ActionView { next: None, ..doubtful }, "a part in doubt at the door");
    s.check_records().expect("valid");
    // and with all of it the doubt goes
    s.delivery_results(&free(), 1205).expect("view");
    assert!(due(&s).uncertain.is_empty());
    s.send_part(&free(), 1, 1206).expect("goes on");
}

#[tokio::test]
async fn a_doubt_of_its_own_send_stays_whatever_the_door_says() {
    // a part this machine began to send, cut off
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    tell(&s, &a).await;
    let v = a.action(&id).await.expect("begun");
    s.send_part(&v, 0, 1201).expect("send");
    s.part_result(&id, Step::Uncertain { part: 0, reason: Private::new("cut") }, 1202).expect("doubt");
    tell(&s, &a).await;
    // the door names the same doubt: it is no less this machine's own for that
    let doubt = a.action(&id).await.expect("doubt");
    assert!(doubt.state == D::Uncertain && doubt.next.is_none());
    s.delivery_results(&doubt, 1203).expect("view");
    let pk = s.machine_key().expect("read").expect("identity").public();
    let free = ActionView { machine: Some(Some(pk)), ..v };
    let _ = s.delivery_results(&free, 1203);
    assert_eq!(due(&s).uncertain, [(id.clone(), 0)]);
    assert!(s.send_part(&free, 0, 1204).is_err());

    // begun elsewhere and the store knows nothing of it: the doubt it tells itself is its own
    let p = Place::new();
    let (s, door) = at_the_door(&p).await;
    let free = || door.later(&[], Some(0));
    s.begin_delivery(&free(), 1200).expect("taken over");
    while !due(&s).reports.is_empty() { ack(&s); }
    let _ = s.delivery_results(&free(), 1201);
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 0)]);
    assert!(s.send_part(&free(), 0, 1202).is_err());

    // a copied doubt becomes its own with the send: a kill there leaves a doubt only the operator ends
    let p = Place::new();
    let (s, door) = taken_over(&p).await;
    s.resolve_delivery(RID, found(0, true), 1201).expect("operator");
    ack(&s);
    let free = door.later(&[(0, true)], Some(1));
    s.delivery_results(&free, 1203).expect("view");
    // a kill between the doubt's end and the send: the part is one never touched
    drop(s);
    let s = p.open();
    assert!(due(&s).uncertain.is_empty());
    s.send_part(&free, 1, 1204).expect("goes on");
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    while !due(&s).reports.is_empty() { ack(&s); }
    let _ = s.delivery_results(&free, 1300);
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    assert!(s.send_part(&free, 1, 1301).is_err());
    s.resolve_delivery(RID, found(1, true), 1302).expect("operator");
    s.check_records().expect("valid");
}

#[tokio::test]
async fn a_doubt_told_here_on_a_part_marked_as_copied_is_refused() {
    let p = Place::new();
    let (s, door) = taken_over(&p).await;
    s.resolve_delivery(RID, found(0, true), 1201).expect("operator");
    ack(&s);
    let free = door.later(&[(0, true)], Some(1));
    s.delivery_results(&free, 1202).expect("door cleared the copied doubt");
    s.send_part(&free, 1, 1203).expect("goes on");
    drop(s);
    let s = p.open();
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    s.check_records().expect("valid");
    s.transaction(true, |tx| {
        let mut d: serde_json::Value = tx.need(Table::Deliveries, RID.as_bytes(), "delivery")?;
        d["parts"][1]["copied"] = true.into();
        tx.put(Table::Deliveries, RID.as_bytes(), &d)
    }).expect("damage");
    assert!(s.check_records().is_err());
}

#[tokio::test]
async fn a_store_restored_with_the_copied_doubt_is_as_one_restored_with_a_part_never_touched() {
    let p = Place::new();
    let (s, door) = taken_over(&p).await;
    s.resolve_delivery(RID, found(0, true), 1201).expect("operator");
    ack(&s);
    drop(s);
    let path = p.data.with_extension("archive");
    backup::make(&p.data, &p.key, &path).expect("backup");
    let s = p.open();
    let free = door.later(&[(0, true)], Some(1));
    s.delivery_results(&free, 1203).expect("view");
    s.send_part(&free, 1, 1204).expect("sent by the store that is lost");
    drop(s);
    let dest = p.data.with_extension("restore");
    backup::restore(&dest, &p.key, &path, false).expect("restore");
    let s = Store::open(&dest, &p.key).expect("open");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    // `run` refuses this state until the operator accepts it: then the doubt is this store's own, and only they end it
    s.accept_old_state().expect("accepted");
    assert!(s.send_part(&free, 1, 1299).is_err());
    s.delivery_results(&free, 1300).expect("view");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    let Step::Uncertain { part: 1, reason } = head(&s).step else { panic!("no doubt told") };
    assert_eq!(reason.expose(), "restored state");
    ack(&s);
    s.delivery_results(&free, 1301).expect_err("a node that is behind");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    s.check_records().expect("valid");
    // accepted once, and no later part is held up by it
    s.resolve_delivery(RID, found(1, true), 1302).expect("operator");
    ack(&s);
    let next = door.later(&[(0, true), (1, true)], Some(2));
    s.delivery_results(&next, 1303).expect("view");
    s.send_part(&next, 2, 1304).expect("the next part");
}

#[tokio::test]
async fn an_old_state_takes_what_the_dao_knows_before_it_doubts() {
    let p = Place::new();
    let (s, a, _, id) = reply(&p, 8193).await;
    // the beginning is not told yet: the DAO is heard first
    s.accept_old_state().expect("accepted");
    s.accept_old_state().expect("cut off and accepted again");
    assert!(due(&s).uncertain.is_empty());
    tell(&s, &a).await;
    let begun = Step::Accepted { part: 0, reference: "10".into() };
    let r = b::Report { bot: BOT.into(), action: id.clone(), step: begun, at: 1250 };
    a.report(signed(&s, r)).await.expect("told by the store that is lost");
    let v = a.action(&id).await.expect("action");
    assert!(s.send_part(&v, 1, 1300).is_err());
    s.delivery_results(&v, 1301).expect("view");
    assert_eq!(due(&s).uncertain, [(id.clone(), 1)]);
    tell(&s, &a).await;
    assert!(!a.broken());
    s.check_records().expect("valid");
}

/// The end of a reply is told behind the doubt: `cancelled` alone would say that nothing of it left.
#[tokio::test]
async fn an_accepted_old_state_ends_no_reply_without_its_doubt() {
    for (stop, told_before) in [(None, true), (None, false), (Some(b::Stop::Displaced), true), (Some(b::Stop::Displaced), false)] {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        if told_before { tell(&s, &a).await; }
        s.accept_old_state().expect("accepted");
        let mut v = b::ActionView { stop, until: Some(1500), ..a.action(&id).await.expect("action") };
        if !told_before {
            // the DAO knows the beginning from the store that is lost
            let Step::Begun { parts } = head(&s).step else { panic!("begun") };
            (v.state, v.parts, v.begun) = (D::Begun, Some(parts), Some(b::BegunBy { machine: bot(&a).await.pk, at: head(&s).at }));
            s.delivery_results(&v, 1600).expect("view");
            assert!(matches!(head(&s).step, Step::Begun { .. }));
            tell(&s, &a).await;
        }
        s.delivery_results(&v, 1601).expect("view");
        assert!(matches!(head(&s).step, Step::Uncertain { part: 0, .. }), "{stop:?}");
        s.check_records().expect("valid");
        s.report_answer(&head(&s), told(R::Stored), 1602).expect("ack");
        if stop.is_some() {
            assert!(matches!(head(&s).step, Step::Cancelled));
        } else {
            assert_eq!(due(&s).uncertain, [(id, 0)]);
        }
    }
}

#[tokio::test]
async fn in_any_order_of_two_machines_no_part_leaves_twice() {
    struct Machine { p: Place, s: Option<Store>, pk: String }
    impl Machine {
        fn s(&self) -> &Store { self.s.as_ref().expect("open") }
        fn killed(&mut self) {
            drop(self.s.take());
            self.s = Some(self.p.open());
        }
    }
    // replies of which both machines sent a part, and of which the second sent two
    // and doubts that ended by the door's word alone
    let (mut both, mut went_on, mut freed) = (0, 0, 0);
    for mut seed in 1..=40u64 {
        let p = Place::new();
        let (s, a, _, id) = reply(&p, 8193).await;
        let pk = s.machine_key().expect("read").expect("identity").public();
        // the machine the members name later, with the same customer
        let p2 = Place::new();
        let mut s2 = p2.bare();
        s2.set_bot_name("fiction_bot").expect("name");
        s2.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let pk2 = s2.ensure_machine_key().expect("identity").public();
        a.machine(BOT, KEY, &pk2);
        s2.begin_bridge(RID, bot(&a).await, &Private::new(KEY), &[], 0).expect("switch");
        a.machine(BOT, KEY, &pk);
        s2.take_customers(&[b::CustomerRow { context: Some(Private::new(CHAT.to_string())), ..row(CHAT) }]).expect("page");
        let mut machines = [Machine { p, s: Some(s), pk }, Machine { p: p2, s: Some(s2), pk: pk2 }];
        let mut sent = Vec::new();
        let mut by = [0, 0];
        let (mut named, mut changes) = (0, 0);
        for step in 0..80u64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let (op, pick) = ((seed >> 60) as u8, (seed >> 40) & 0xff);
            let at = 1300 + step;
            // mostly the machine the members name, at times the other
            let which = if pick % 4 == 0 { 1 - named } else { named };
            let m = &mut machines[which];
            match op {
                0..=6 => {
                    let Ok(mut v) = a.action(&id).await else { continue };
                    // as a door does after a change: the part behind the one in doubt reads `uncertain` too
                    let last = v.results.iter().next_back().map(|(part, r)| (*part, matches!(r, b::PartResult::Uncertain { .. })));
                    if let (D::Uncertain, Some((part, true)), Some(parts)) = (v.state, last, &v.parts) {
                        if (part as usize) + 1 < parts.len() {
                            v.results.insert(part + 1, b::PartResult::Uncertain { reason: Private::new("") });
                        }
                    }
                    // a bridge that sees another key than its own sends no part and begins nothing
                    if v.machine.as_ref().and_then(|m| m.as_deref()) != Some(m.pk.as_str()) { continue; }
                    if !m.s().deliveries().expect("deliveries").iter().any(|d| d.action == id) {
                        let _ = m.s().begin_delivery(&v, at);
                        continue;
                    }
                    let doubt = |s: &Store| due(s).uncertain.first().map(|(_, part)| *part);
                    let before = doubt(m.s());
                    if m.s().delivery_results(&v, at).is_err() { continue; }
                    freed += usize::from(before.is_some_and(|part| doubt(m.s()) != before && !v.results.contains_key(&part)));
                    let Some(part) = v.next else { continue };
                    if m.s().send_part(&v, part, at).is_err() { continue; }
                    assert!(!sent.contains(&part), "seed {seed}: part {part} twice, after {sent:?}");
                    sent.push(part);
                    by[which] += 1;
                    match pick % 3 {
                        0 => m.s().part_result(&id, accepted(part), at).expect("result"),
                        1 => m.s().part_result(&id, Step::Uncertain { part, reason: Private::new("cut") }, at).expect("doubt"),
                        _ => m.killed(),
                    }
                }
                7..=11 => {
                    let Some(report) = due(m.s()).reports.into_iter().next() else { continue };
                    let _ = match a.report(signed(m.s(), head(m.s()))).await {
                        Ok(told) => m.s().report_answer(&report, told, at),
                        Err(b::Error::Refused(no)) => m.s().report_refused(&report, &no, at),
                        Err(_) => continue,
                    };
                }
                12 | 13 => {
                    let Some((_, part)) = due(m.s()).uncertain.into_iter().next() else { continue };
                    let _ = m.s().resolve_delivery(&id, found(part, pick & 1 == 0), at);
                }
                14 if changes < 3 => {
                    named = 1 - named;
                    changes += 1;
                    a.machine(BOT, KEY, &machines[named].pk);
                }
                _ => m.killed(),
            }
        }
        for m in &machines { m.s().check_records().expect("valid"); }
        both += usize::from(by[0] > 0 && by[1] > 0);
        went_on += usize::from(by[1] > 1);
    }
    assert!(both >= 5 && went_on >= 5 && freed >= 5, "{both} {went_on} {freed}");
}

#[tokio::test]
async fn every_copied_doubt_behind_the_part_told_here_goes_at_once() {
    let p = Place::new();
    let (s, door) = at_the_door(&p).await;
    s.begin_delivery(&door.doubts(3), 1200).expect("taken over");
    s.resolve_delivery(RID, found(0, true), 1201).expect("operator");
    ack(&s);
    s.delivery_results(&door.later(&[(0, true)], Some(1)), 1202).expect("view");
    assert!(due(&s).uncertain.is_empty());
    s.send_part(&door.later(&[(0, true)], Some(1)), 1, 1203).expect("second");
    s.part_result(RID, accepted(1), 1204).expect("sent");
    ack(&s);
    s.send_part(&door.later(&[(0, true), (1, true)], Some(2)), 2, 1205).expect("third");
    s.check_records().expect("valid");
}

#[tokio::test]
async fn after_the_loss_of_its_store_a_machine_does_not_follow_a_node_that_is_behind() {
    // this key sent the first part and told its doubt; then its store was lost
    let p = Place::new();
    let (s, door) = at_the_door(&p).await;
    let own = Some(b::BegunBy { machine: door.pk.clone(), at: 7 });
    // a node that heard of the doubt shows it; this store copies it, knowing no better
    s.begin_delivery(&ActionView { begun: own.clone(), ..door.doubts(1) }, 1200).expect("taken");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 0)]);
    // a node that is behind knows the beginning only, and names the part next
    let behind = || ActionView { begun: own.clone(), ..door.later(&[], Some(0)) };
    let _ = s.delivery_results(&behind(), 1201);
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 0)]);
    assert!(s.send_part(&behind(), 0, 1202).is_err());

    // the same one part on: the lost store told the first part and sent the second
    let p = Place::new();
    let (s, door) = at_the_door(&p).await;
    let mut shown = ActionView { begun: own.clone(), ..door.doubts(2) };
    shown.results.insert(0, b::PartResult::Accepted { reference: "1".into() });
    s.begin_delivery(&shown, 1200).expect("taken");
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    let behind = || ActionView { begun: own.clone(), ..door.later(&[(0, true)], Some(1)) };
    let _ = s.delivery_results(&behind(), 1201);
    assert_eq!(due(&s).uncertain, [(RID.to_string(), 1)]);
    assert!(s.send_part(&behind(), 1, 1202).is_err());
}
