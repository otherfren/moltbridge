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
    let row = bot(&d).await;
    s.kill_at(1, false);
    assert!(catch_unwind(AssertUnwindSafe(|| s.begin_bridge(RID, row))).is_err_and(|e| e.is::<Killed>()));
    drop(s);
    let mut s = p.open();
    assert_eq!(before, Table::ALL.map(|t| raw_get(&s, t)));
    assert_eq!(s.db.begin_read().expect("read").list_tables().expect("tables").count(), Table::ALL.len()+4);
    s.customers().expect("still old");
    s.begin_bridge(RID, bot(&d).await).expect("switch");
    counted(&s);
    assert!(matches!(s.begin_bridge(RID, bot(&d).await), Err(Error::Illegal(_))));
    drop(s);
    let s = p.open();
    let tx = s.db.begin_read().expect("read");
    assert!(matches!(db::check_schema(&tx, &s.sealer, 9), Err(Error::Schema { found: 10, known: 9 })));
    assert!(s.bridge().is_ok());
    assert_eq!(s.offset().expect("offset"), Some(12));
    assert!(matches!(s.customers(), Err(Error::Illegal(_))));
    assert!(matches!(s.commit_batch(14, &[]), Err(Error::Illegal(_))));
    assert!(matches!(s.undo_export(), Err(Error::Illegal(_))));
    assert!(matches!(s.overview(), Err(Error::Illegal(_))));
    counted(&s);
}

use b::{AdmissionState as A, CustomerState as C, EventResult as E, Signed};

async fn setup(p: &Place) -> (Store, FakeDao) {
    let mut s = p.create();
    s.set_bot_name("fiction_bot").expect("name");
    s.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let d = dao(&s);
    s.begin_bridge(RID, bot(&d).await).expect("switch");
    (s, d)
}

fn row(chat: i64) -> b::CustomerRow {
    let context = b::context_id(&[3; 32], "telegram", "42", &chat.to_string());
    b::CustomerRow {
        customer: b::customer_id(BOT, &context), context_id: Some(context), context: None, gen: 1,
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

fn intake(s: &Store, steps: &[IntakeStep]) {
    let offset = steps.last().expect("steps").update_id + 1;
    s.bridge_intake(Cursor { offset, received_at: 21 }, steps, &[]).expect("intake");
    assert_eq!(s.offset().expect("offset"), Some(offset));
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
    for state in [A::Used, A::Ended, A::WrongCode, A::Blocked, A::Expired, A::Declined, A::Admitted] {
        let p = Place::new();
        let (s, _) = setup(&p).await;
        intake(&s, &[start(CODE)]);
        let op = due(&s).redemptions.remove(0).op;
        s.redemption_answer(TelegramId(CHAT), &op, A::Pending, None).expect("pending");
        intake(&s, &(2..14).map(|id| message(CHAT, id, TEXT)).collect::<Vec<_>>());
        assert!(due(&s).events.is_empty());
        let admitted = state == A::Admitted;
        s.redemption_answer(TelegramId(CHAT), &op, state, admitted.then(|| row(CHAT))).expect("answer");
        assert!(due(&s).redemptions.is_empty());
        assert_eq!(raw_get(&s, Table::Events).len(), if admitted { 10 } else { 0 });
        assert_eq!(due(&s).contacts.len(), usize::from(admitted));
        counted(&s);
    }
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE), message(CHAT, 2, &"x".repeat(65536)), message(CHAT, 3, TEXT)]);
    let op = due(&s).redemptions.remove(0).op;
    s.redemption_answer(TelegramId(CHAT), &op, A::Admitted, Some(row(CHAT))).expect("answer");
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
    s.bridge_intake(Cursor { offset: 9, received_at: 13 }, &[edit], &[8]).expect("edit");
    let e = due(&s).events.remove(0);
    assert!(e.provider_event == "e:4:10:8" && e.at == 10 && e.omitted.as_deref() == Some("photo"));
    assert!(e.edits == Some(b::event_id(BOT, &e.context_id, 1, "m:4")));
    assert!(matches!(&e.reply_to, Some(b::Target::Message { reference }) if reference == "2"));
    e.signed_bytes(RID).expect("signed");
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
        s.take_customers(&[b::CustomerRow { gen, ..row(CHAT) }]).expect("active");
        intake(&s, &[message(CHAT, gen.into(), TEXT)]);
        s.take_customers(&[b::CustomerRow { gen, held_until: Some(22), ..row(CHAT) }]).expect("hold");
        assert!(due(&s).events.is_empty());
        assert_eq!(s.due(22, "").expect("released").events.len(), 1);
        if gen > 1 {
            let state = if gen == 2 { C::Blocked } else { C::Ended };
            s.take_customers(&[b::CustomerRow { gen, state, ..row(CHAT) }]).expect("close");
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

use b::{ActionView, DeliveryState as D, ReportResult as R, Step};

fn view() -> ActionView {
    ActionView {
        action: RID.into(), bot: BOT.into(), customer: row(CHAT).customer, gen: 1, state: D::Waiting,
        until: Some(9000), stop: None, next: None, parts: None, results: Default::default(),
        contradicted: false, text: Some(Private::new("x".repeat(8193))), files: vec![],
    }
}

fn ack(s: &Store) {
    let report = due(s).reports.remove(0);
    s.report_answer(&report, R::Stored).expect("ack");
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
    assert!(due(&s).reports[0].signed_bytes(RID) == r.signed_bytes(RID));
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
        assert!(Store::inspect(&p.data, &p.key, Some(&s)).is_err());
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
        let mut model = std::collections::VecDeque::new();
        s.take_customers(&[row(CHAT)]).expect("page");
        for id in 1..=80 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match seed >> 61 {
                0..=2 => {
                    intake(&s, &[message(CHAT, id, TEXT)]);
                    if active { model.push_back(format!("m:{id}")); }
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
                    } else if op == 6 {
                        gen += u32::from(!active);
                        active = true;
                        held = false;
                    } else {
                        held = !held;
                    }
                    s.take_customers(&[b::CustomerRow {
                        gen, held_until: held.then_some(30), state: if active { C::Active } else { C::Blocked },
                        ..row(CHAT)
                    }]).expect("page");
                }
            }
            if id % 23 == 0 { drop(s); s = p.open(); }
            let batch = due(&s);
            assert_eq!(batch.dropped, dropped);
            assert_eq!(batch.events.first().map(|e| &e.provider_event), model.front().filter(|_| !held));
            assert_eq!(raw_get(&s, Table::Events).len(), model.len());
            counted(&s);
        }
    }
}

fn signed<T: Signed>(s: &Store, said: T) -> b::ByMachine<T> {
    let key = s.machine_key().expect("read").expect("identity");
    b::ByMachine { sig: said.sign(RID, &key).expect("sign"), pk: key.public(), said }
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
        cut!(s.bridge_intake(Cursor { offset: 4, received_at: 4 }, &steps, &[]));
        let r = due(&s).redemptions.remove(0);
        let op = r.op.clone();
        let pending = d.redeem(signed(&s, r)).await.expect("redeem");
        assert_eq!(pending, A::Pending);
        cut!(s.redemption_answer(TelegramId(CHAT), &op, pending, None));
        d.admit(BOT, &op);
        d.advance(600);
        let r = due(&s).redemptions.remove(0);
        let admitted = d.redeem(signed(&s, r)).await.expect("redeem again");
        assert_eq!(admitted, A::Admitted);
        let page = d.customers(BOT, "").await.expect("page");
        assert!(page[0].customer == row(CHAT).customer);
        cut!(s.redemption_answer(TelegramId(CHAT), &op, admitted, Some(row(CHAT))));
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
        macro_rules! report {
            () => {{
                let r = due(&s).reports.remove(0);
                assert_eq!(d.report(signed(&s, r)).await.expect("report"), R::Stored);
                let r = due(&s).reports.remove(0);
                let answer = d.report(signed(&s, r)).await.expect("repeat");
                assert_eq!(answer, R::Duplicate);
                let r = due(&s).reports.remove(0);
                cut!(s.report_answer(&r, answer));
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
        cut!(s.end_delivery(&id, Step::Done, 1204));
        report!();
        let v = d.action(&id).await.expect("end");
        assert_eq!(v.state, D::Done);
        assert!(matches!(v.results[&1], b::PartResult::Refused { .. }));
        assert!(!d.broken() && !v.contradicted);
        assert!(raw_get(&s, Table::Deliveries).is_empty());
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
    assert!(matches!(s.event_answers(&[answer.clone(), answer.clone()]), Err(Error::Illegal(_))));
    assert!(due(&s).events[0].id() == id);
    s.event_answers(std::slice::from_ref(&answer)).expect("head");
    assert!(matches!(s.event_answers(&[answer]), Err(Error::Illegal(_))));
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
    assert!(matches!(s.begin_bridge(RID, bot(&d).await), Err(Error::Illegal(_))));
    assert_eq!(s.inbox().expect("still queued").len(), 1);
    counted(&s);
}

#[tokio::test]
async fn ending_a_told_contact_leaves_a_verifiable_store() {
    let p = Place::new();
    let (s, _) = setup(&p).await;
    intake(&s, &[start(CODE)]);
    let op = due(&s).redemptions.remove(0).op;
    s.redemption_answer(TelegramId(CHAT), &op, A::Admitted, Some(row(CHAT))).expect("admit");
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
    (v.parts, v.next, v.state) = (Some(parts), Some(0), D::Begun);
    assert!(matches!(s.part_not_sent(RID, 0), Err(Error::Illegal(_))));
    s.send_part(&v, 0, 2).expect("first try");
    s.part_not_sent(RID, 0).expect("later");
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
