use molt_bridge::bridge::*;
use molt_bridge::store::Private;
use molt_bridge::testing::dao::{Call, FakeDao, Limits};
use AdmissionState as A;
use BridgeRefusal as No;
use Error::Refused;
use EventResult as E;
use ReportResult as R;

const BOT: &str = "00000000000000aa";
const SECRET: [u8; 32] = [3; 32];

fn key(n: u8) -> MachineKey {
    MachineKey::from_seed(&[n; 32])
}

fn signed<T: Signed>(said: T, n: u8) -> ByMachine<T> {
    let key = key(n);
    let sig = said.sign_as("telegram", &"a".repeat(64), &key).expect("sign fixture");
    ByMachine { said, sig, pk: key.public() }
}

fn door() -> FakeDao {
    let d = FakeDao::new(&"a".repeat(64), "mine");
    d.bot(BOT, "42", SECRET, "mine", &key(1).public());
    d
}

fn context(n: u32) -> String {
    context_id(&SECRET, "telegram", "42", &n.to_string())
}

fn person(n: u32) -> String {
    customer_id(BOT, &context(n))
}

fn redemption(n: u32, i: u32) -> Redemption {
    Redemption { gen: 1, bot: BOT.into(), op: format!("{n:032x}{i:032x}"), invite: format!("{i:016x}"),
        code: Private::new(format!("{i:064x}")), context: Private::new(n.to_string()) }
}

async fn admitted(count: u32) -> FakeDao {
    let d = door();
    for n in 1..=count {
        let r = redemption(n, n);
        d.invite(BOT, &r.invite, &r.code, 900);
        let op = r.op.clone();
        assert_eq!(d.redeem(signed(r, 1)).await, Ok(A::Pending));
        d.admit(BOT, &op);
    }
    d.advance(600);
    d
}

fn event(n: u32, id: u32) -> Event {
    Event { bot: BOT.into(), customer: person(n), context_id: context(n), gen: 1, provider_event: format!("m:{id}"),
        at: 1, edits: None, reply_to: None, text: Some(Private::new("one")), omitted: None, omitted_why: None, files: vec![] }
}

async fn send(d: &impl Dao, events: Vec<Event>) -> Vec<E> {
    d.events(events.into_iter().map(|e| signed(e, 1)).collect()).await.expect("event answers")
}

fn contact(at_ms: u64) -> Contact {
    Contact { bot: BOT.into(), customer: person(1), context: Private::new("1"), at_ms, reachable: true,
        name: Private::new("River"), username: None, home: None }
}

fn begun(n: usize) -> Step {
    Step::Begun { parts: vec!["a".repeat(64); n] }
}

fn accepted(part: u32) -> Step {
    Step::Accepted { part, reference: "42".into() }
}

fn report(id: &str, step: Step, at: u64) -> Report {
    Report { bot: BOT.into(), action: id.into(), step, at }
}

async fn tell(d: &impl Dao, id: &str, step: Step) -> Result<R, Error> {
    told(d, signed(report(id, step, 1), 1)).await
}

async fn told(d: &impl Dao, r: ByMachine<Report>) -> Result<R, Error> {
    d.report(r).await.map(|t| t.result)
}

async fn view(d: &impl Dao, id: &str) -> ActionView {
    let v = d.action(id).await.expect("released reply");
    assert_eq!(v.text.is_none(), v.stop.is_some());
    v
}

#[test]
fn answer_words_match_the_door() {
    fn words(values: &[impl std::fmt::Debug], expected: &str) {
        let names = values.iter().map(|v| {
            let mut word = String::new();
            for c in format!("{v:?}").chars().take_while(char::is_ascii_alphabetic) {
                if c.is_uppercase() && !word.is_empty() {
                    word.push('_');
                }
                word.push(c.to_ascii_lowercase());
            }
            word
        }).collect::<Vec<_>>();
        assert_eq!(names.join(" "), expected);
    }
    use DeliveryState as D;
    use PartResult as P;
    use Stop as S;
    let refusals = [No::NoBridge, No::NotSynced, No::Busy, No::NotYourBot, No::Machine, No::Malformed { why: Private::new("") },
        No::NotFound, No::Conflict, No::Ahead, No::UnknownCustomer, No::NotBegun, No::PartBefore { part: 0 },
        No::Stopped { stop: S::Ended }, No::WrongGen { gen: 1 }, No::OpReused];
    assert_eq!(refusals.map(|r| r.to_string()), ["no_bridge", "not_synced", "busy", "not_your_bot", "machine",
        "malformed", "not_found", "conflict", "ahead", "unknown_customer", "not_begun", "part_before", "stopped",
        "wrong_gen", "op_reused"]);
    words(&[A::Pending, A::Admitted { generation: 1 }, A::Used, A::Ended, A::Expired, A::WrongCode, A::Blocked, A::Declined],
        "pending admitted used ended expired wrong_code blocked declined");
    words(&[E::Stored, E::Duplicate, E::Conflict, E::Limit { retry_after: 1 }, E::TooLarge, E::Held { until: 1 },
        E::Paused, E::UnknownCustomer, E::StaleGeneration, E::FileMissing, E::AfterEarlier],
        "stored duplicate conflict limit too_large held paused unknown_customer stale_generation file_missing after_earlier");
    words(&[ContactResult::Stored, ContactResult::Outdated { at_ms: 0 }], "stored outdated");
    words(&[R::Stored, R::Duplicate, R::Contradicts], "stored duplicate contradicts");
    words(&[S::Waits, S::Displaced, S::Held { until: 1 }, S::Paused, S::GenerationOver, S::Earlier, S::Uncertain,
        S::Contradicts, S::Ended], "waits displaced held paused generation_over earlier uncertain contradicts ended");
    words(&[BotState::On, BotState::Paused, BotState::Ended], "on paused ended");
    words(&[CustomerState::Active, CustomerState::Blocked, CustomerState::Ended], "active blocked ended");
    words(&[D::Waiting, D::Begun, D::Uncertain, D::Done, D::Cancelled, D::Expired, D::CustomerLeft],
        "waiting begun uncertain done cancelled expired customer_left");
    words(&[P::Accepted { reference: "1".into() }, P::Refused { reason: Private::new("") },
        P::Uncertain { reason: Private::new("") }], "accepted refused uncertain");
    assert_ne!(CustomerState::Unknown, CustomerState::Active);
    assert_ne!(E::Unknown, E::Stored);
    assert_ne!(Some(S::Unknown), None);
}

#[tokio::test]
async fn only_the_named_bridge_and_machine() {
    let d = FakeDao::new(&"a".repeat(64), "mine");
    d.bot(BOT, "42", SECRET, "other", &key(1).public());
    assert!(matches!(d.bots().await, Err(Refused(No::NoBridge))));
    let second = "00000000000000bb";
    d.bot(second, "43", SECRET, "mine", &key(2).public());
    let Bots { rid, bots, .. } = d.bots().await.expect("own bots");
    assert_eq!(rid, "a".repeat(64));
    assert_eq!(bots.len(), 1);
    assert!(bots[0].bot == second && bots[0].pk == key(2).public() && bots[0].secret.is_some());
    assert!(matches!(d.customers(BOT, "").await, Err(Refused(No::NotYourBot))));
    assert!(matches!(d.actions(BOT, None).await, Err(Refused(No::NotYourBot))));
    assert_eq!(d.events(vec![signed(event(1, 1), 1)]).await, Err(Refused(No::NotYourBot)));
    assert_eq!(door().events(vec![signed(event(1, 1), 2)]).await, Err(Refused(No::Machine)));
}

#[tokio::test]
async fn signatures_and_bounds_are_checked_before_writes() {
    let d = admitted(1).await;
    let mut e = signed(event(1, 2), 1);
    e.said.at += 1;
    assert_eq!(d.events(vec![signed(event(1, 1), 1), e]).await, Err(Refused(No::Machine)));
    assert_eq!(send(&d, vec![event(1, 1)]).await, [E::Stored]);
    let mut c = signed(contact(1), 1);
    c.sig = "0".repeat(128);
    assert_eq!(d.contact(c).await, Err(Refused(No::Machine)));
    let mut r = signed(redemption(1, 1), 1);
    r.said.context = Private::new("2");
    assert_eq!(d.redeem(r).await, Err(Refused(No::Machine)));
    let mut p = signed(report(&"a".repeat(64), begun(1), 1), 1);
    p.said.at += 1;
    assert_eq!(told(&d, p).await, Err(Refused(No::Machine)));
    macro_rules! malformed {
        ($call:expr) => { assert!(matches!($call.await, Err(Refused(No::Malformed { .. })))) };
    }
    malformed!(d.events(vec![]));
    malformed!(d.events((1..=33).map(|id| signed(event(1, id), 1)).collect()));
    let mut e = signed(event(1, 2), 1);
    e.said.text = Some(Private::new("x".repeat(65_537)));
    malformed!(d.events(vec![e]));
    let mut c = signed(contact(1), 1);
    c.said.name = Private::new("x".repeat(1025));
    malformed!(d.contact(c));
    let mut r = signed(redemption(1, 1), 1);
    r.said.code = Private::new("a".repeat(65));
    malformed!(d.redeem(r));
    let mut p = signed(report(&"a".repeat(64), begun(1), 1), 1);
    p.said.step = begun(1025);
    malformed!(d.report(p));
}

#[tokio::test]
async fn events_keep_both_contents_and_wait_only_within_the_call() {
    let d = admitted(2).await;
    let other = || Event { text: Some(Private::new("two")), ..event(1, 1) };
    assert_eq!(send(&d, vec![event(1, 1), other(), other()]).await, [E::Stored, E::Conflict, E::Duplicate]);
    let file = File { name: Private::new("a"), mime: Private::new("text/plain"), size: 1, sha256: "a".repeat(64) };
    let with = Event { files: vec![file], ..event(1, 2) };
    assert_eq!(send(&d, vec![with, event(2, 1), event(1, 3)]).await, [E::FileMissing, E::Stored, E::AfterEarlier]);
    assert_eq!(send(&d, vec![event(1, 3), event(3, 1), Event { gen: 2, ..event(1, 4) }]).await,
        [E::Stored, E::UnknownCustomer, E::UnknownCustomer]);
    d.hold(&person(1), 20);
    assert_eq!(d.customers(BOT, "").await.expect("customers").iter().find(|c| c.customer == person(1))
        .expect("held").held_until, Some(620));
    assert_eq!(send(&d, vec![event(1, 1), event(1, 4), event(1, 5)]).await,
        [E::Duplicate, E::Held { until: 620 }, E::AfterEarlier]);
    d.pause(BOT, true);
    assert_eq!(d.bots().await.expect("bots").bots[0].state, BotState::Paused);
    assert_eq!(send(&d, vec![event(1, 4), event(1, 5)]).await, [E::Paused, E::AfterEarlier]);
    d.advance(20);
    d.pause(BOT, false);
    assert_eq!(send(&d, vec![event(1, 4)]).await, [E::Stored]);
}

#[tokio::test]
async fn limits_are_per_customer_and_too_large_does_not_hold_later_events() {
    let d = admitted(2).await;
    d.limits(&person(1), Limits { open: 4, bytes: 1024, per_min: 2, per_hour: 3 });
    let big = Event { text: Some(Private::new("x".repeat(1025))), ..event(1, 1) };
    assert_eq!(send(&d, vec![big, event(1, 2), event(1, 3)]).await, [E::TooLarge, E::Stored, E::Stored]);
    assert_eq!(send(&d, vec![event(1, 4), event(1, 5), event(2, 1)]).await,
        [E::Limit { retry_after: 60 }, E::AfterEarlier, E::Stored]);
    d.advance(60);
    assert_eq!(send(&d, vec![event(1, 4), event(1, 5)]).await, [E::Stored, E::Limit { retry_after: 3540 }]);
    d.advance(3540);
    assert_eq!(send(&d, vec![event(1, 5), event(1, 6)]).await, [E::Stored, E::Limit { retry_after: 60 }]);
}

#[tokio::test]
async fn contacts_rise_and_allow_ten_minutes_ahead() {
    let d = admitted(1).await;
    let put = |c| d.contact(signed(c, 1));
    assert_eq!(d.customers(BOT, "").await.expect("customers")[0].context, None);
    assert_eq!(put(contact(1_200_001)).await, Err(Refused(No::Ahead)));
    assert_eq!(put(Contact { customer: person(2), ..contact(1) }).await, Err(Refused(No::UnknownCustomer)));
    assert!(matches!(put(Contact { context: Private::new("2"), ..contact(1) }).await, Err(Refused(No::Malformed { .. }))));
    for _ in 0..2 {
        assert_eq!(put(contact(1_200_000)).await, Ok(ContactResult::Stored));
    }
    let row = &d.customers(BOT, "").await.expect("customers")[0];
    assert_eq!(row.context, Some(Private::new("1")));
    for at in [1, 1_200_000] {
        assert_eq!(put(Contact { reachable: false, ..contact(at) }).await, Ok(ContactResult::Outdated { at_ms: 1_200_000 }));
    }
}

#[tokio::test]
async fn one_code_admits_one_person_only_after_release() {
    let d = door();
    let r = redemption(1, 1);
    d.invite(BOT, &r.invite, &r.code, 900);
    let redeem = |n| d.redeem(signed(redemption(n, 1), 1));
    let bots = d.bots().await.expect("bots").bots;
    let mut raw = [0; 32];
    raw[31] = 1;
    assert!(bots[0].invites[0].code.expose() == code_hash(&raw));
    for n in [1, 2] {
        assert_eq!(redeem(n).await, Ok(A::Pending));
    }
    d.admit(BOT, &r.op);
    assert!(d.bots().await.expect("bots").bots[0].invites.is_empty());
    d.advance(599);
    for n in [1, 2] {
        assert_eq!(redeem(n).await, Ok(A::Pending));
    }
    assert!(d.customers(BOT, "").await.expect("customers").is_empty());
    assert_eq!(send(&d, vec![event(1, 1)]).await, [E::UnknownCustomer]);
    d.advance(1);
    assert_eq!(redeem(1).await, Ok(A::Admitted { generation: 1 }));
    assert_eq!(redeem(2).await, Ok(A::Used));
    assert_eq!(redeem(3).await, Ok(A::Used));
    let changed = Redemption { context: Private::new("3"), ..r };
    assert_eq!(d.redeem(signed(changed, 1)).await, Err(Refused(No::OpReused)));
    let rows = d.customers(BOT, "").await.expect("customers");
    assert!(rows.len() == 1 && rows[0].context_id == Some(context(1)));
}

#[tokio::test]
async fn redemptions_follow_the_current_decision_without_using_a_second_invite() {
    let d = admitted(1).await;
    let redeem = |n, i| d.redeem(signed(redemption(n, i), 1));
    assert_eq!(redeem(2, 2).await, Ok(A::WrongCode));
    for i in 2..=4 {
        let r = redemption(2, i);
        d.invite(BOT, &r.invite, &r.code, 1000);
    }
    let wrong = Redemption { code: redemption(2, 3).code, ..redemption(2, 2) };
    assert_eq!(d.redeem(signed(wrong, 1)).await, Ok(A::WrongCode));
    assert_eq!(redeem(1, 2).await, Ok(A::Admitted { generation: 1 }));
    assert_eq!(redeem(2, 2).await, Ok(A::Pending));
    d.decline(BOT, &redemption(2, 2).op);
    assert_eq!(redeem(2, 2).await, Ok(A::Declined));
    d.end_invite(&redemption(2, 3).invite);
    assert_eq!(redeem(2, 3).await, Ok(A::Pending));
    d.block(&person(1));
    assert_eq!(redeem(1, 2).await, Ok(A::Blocked));
    d.advance(600);
    assert_eq!(redeem(2, 3).await, Ok(A::Ended));
    assert_eq!(redeem(2, 4).await, Ok(A::Expired));
}

#[tokio::test]
async fn block_and_return_change_generation_and_end_allows_a_new_invitation() {
    let d = admitted(1).await;
    d.block(&person(1));
    assert_eq!(send(&d, vec![event(1, 1)]).await, [E::StaleGeneration]);
    d.bring_back(&person(1));
    assert!(d.customers(BOT, "").await.expect("customers").is_empty());
    d.advance(600);
    assert_eq!(send(&d, vec![event(1, 1), Event { gen: 2, ..event(1, 1) }]).await, [E::StaleGeneration, E::Stored]);
    d.end(&person(1));
    assert_eq!(send(&d, vec![event(1, 2)]).await, [E::UnknownCustomer]);
    let r = Redemption { gen: 3, ..redemption(1, 2) };
    d.invite(BOT, &r.invite, &r.code, 2000);
    let op = r.op.clone();
    assert_eq!(d.redeem(signed(r, 1)).await, Ok(A::Pending));
    d.admit(BOT, &op);
    d.advance(600);
    assert_eq!(d.customers(BOT, "").await.expect("customers")[0].generation, 3);
}

#[tokio::test]
async fn customers_page_by_id_and_actions_by_customer_then_block() {
    let d = admitted(101).await;
    let rows = d.customers(BOT, "").await.expect("first page");
    assert_eq!(rows.len(), 100);
    assert!(rows.windows(2).all(|p| p[0].customer < p[1].customer));
    let last = d.customers(BOT, &rows[99].customer).await.expect("second page");
    assert!(last.len() == 1 && last[0].customer > rows[99].customer);
    let mut ids = Vec::new();
    for row in rows.iter().chain(last.iter()).rev() {
        ids.push(d.reply(&row.customer, "answer", 2000));
    }
    d.advance(600);
    let first = d.actions(BOT, Some("gone")).await.expect("first page");
    assert_eq!(first.len(), 100);
    assert!(first.iter().map(|r| &r.action).eq(ids.iter().rev().take(100)));
    assert_eq!(tell(&d, &first[99].action, Step::CustomerLeft).await, Ok(R::Stored));
    let next = d.actions(BOT, Some(&first[99].action)).await.expect("second page");
    assert!(next.len() == 1 && next[0].action == ids[0]);
}

#[tokio::test]
async fn replies_wait_for_release_and_for_earlier_replies() {
    let d = admitted(1).await;
    let first = d.reply(&person(1), "first", 3000);
    let second = d.reply(&person(1), "second", 3000);
    d.rest(true);
    d.advance(600);
    d.rest(false);
    assert!(d.actions(BOT, None).await.expect("actions").is_empty());
    assert!(matches!(d.action(&first).await, Err(Refused(No::NotFound))));
    assert_eq!(tell(&d, &first, begun(1)).await, Err(Refused(No::NotFound)));
    d.advance(600);
    let rows = d.actions(BOT, None).await.expect("actions");
    assert!(rows.iter().map(|r| &r.action).eq([&first, &second]));
    assert_eq!(view(&d, &first).await.text, Some(Private::new("first")));
    assert_eq!(view(&d, &second).await.stop, Some(Stop::Earlier));
    assert_eq!(tell(&d, &second, begun(1)).await, Err(Refused(No::Stopped { stop: Stop::Earlier })));
    assert_eq!(tell(&d, &first, begun(1)).await, Ok(R::Stored));
    assert_eq!(tell(&d, &first, Step::Uncertain { part: 0, reason: Private::new("") }).await, Ok(R::Stored));
    assert_eq!(view(&d, &second).await.stop, Some(Stop::Earlier));
    assert_eq!(tell(&d, &first, accepted(0)).await, Ok(R::Stored));
    assert_eq!(view(&d, &second).await.stop, None);
    assert_eq!(tell(&d, &second, Step::CustomerLeft).await, Ok(R::Stored));
    assert_eq!(view(&d, &second).await.state, DeliveryState::CustomerLeft);
    assert!(d.actions(BOT, None).await.expect("actions").is_empty());
}

#[tokio::test]
async fn stops_apply_between_parts_and_late_results_still_count() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "answer", 1300);
    d.advance(600);
    d.hold(&person(1), 60);
    assert_eq!(view(&d, &id).await.stop, Some(Stop::Held { until: 1260 }));
    d.release(&person(1));
    assert_eq!(tell(&d, &id, begun(2)).await, Ok(R::Stored));
    d.advance(100);
    d.pause(BOT, true);
    assert_eq!(view(&d, &id).await.stop, Some(Stop::Paused));
    d.pause(BOT, false);
    d.block(&person(1));
    assert_eq!(tell(&d, &id, accepted(0)).await, Ok(R::Stored));
    let v = view(&d, &id).await;
    assert_eq!((v.stop, v.next), (Some(Stop::GenerationOver), Some(1)));
    assert_eq!(tell(&d, &id, Step::Cancelled).await, Ok(R::Stored));
    assert_eq!(view(&d, &id).await.stop, Some(Stop::Ended));
    assert!(!d.broken());
}

#[tokio::test]
async fn expired_and_displaced_replies_cannot_begin() {
    let d = admitted(1).await;
    let expired = d.reply(&person(1), "old", 1200);
    let gone = d.reply(&person(1), "gone", 1500);
    let id = d.reply(&person(1), "answer", 1500);
    d.advance(600);
    assert_eq!(view(&d, &expired).await.state, DeliveryState::Expired);
    assert_eq!(told(&d, signed(report(&expired, begun(1), 1200), 1)).await, Err(Refused(No::Stopped { stop: Stop::Ended })));
    d.displace(&gone);
    assert!(matches!(d.action(&gone).await, Err(Refused(No::NotFound))));
    assert_eq!(tell(&d, &id, begun(2)).await, Ok(R::Stored));
    d.displace(&id);
    let v = view(&d, &id).await;
    assert_eq!((v.stop, v.until), (Some(Stop::Displaced), None));
    assert_eq!(tell(&d, &id, accepted(0)).await, Ok(R::Stored));
    assert_eq!(tell(&d, &id, Step::Cancelled).await, Ok(R::Stored));
}

#[tokio::test]
async fn begun_is_fixed_parts_follow_in_order_and_done_needs_firm_results() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "answer", 2000);
    d.advance(600);
    let put = |step| tell(&d, &id, step);
    assert!(!d.broken());
    assert_eq!(put(accepted(0)).await, Err(Refused(No::NotBegun)));
    assert!(d.broken());
    assert_eq!(put(begun(3)).await, Ok(R::Stored));
    assert_eq!(told(&d, signed(report(&id, begun(3), 9), 1)).await, Ok(R::Duplicate));
    assert_eq!(put(accepted(1)).await, Err(Refused(No::PartBefore { part: 0 })));
    assert!(matches!(put(accepted(3)).await, Err(Refused(No::Malformed { .. }))));
    assert_eq!(put(accepted(0)).await, Ok(R::Stored));
    let refusal = || Step::Refused { part: 0, reason: Private::new("no") };
    assert_eq!(put(refusal()).await, Ok(R::Contradicts));
    assert_eq!(put(refusal()).await, Ok(R::Duplicate));
    assert_eq!(put(Step::Uncertain { part: 1, reason: Private::new("") }).await, Ok(R::Stored));
    let v = view(&d, &id).await;
    assert!(v.contradicted && matches!(v.results[&0], PartResult::Accepted { .. }));
    // no part is next while one is in doubt
    assert_eq!((v.stop, v.next), (Some(Stop::Uncertain), None));
    assert_eq!(put(Step::Done).await, Err(Refused(No::PartBefore { part: 2 })));
    assert_eq!(put(Step::Expired).await, Err(Refused(No::Conflict)));
    assert_eq!(put(accepted(2)).await, Ok(R::Stored));
    assert_eq!(put(Step::Done).await, Err(Refused(No::PartBefore { part: 1 })));
    assert_eq!(put(accepted(1)).await, Ok(R::Stored));
    assert_eq!(put(Step::Done).await, Ok(R::Stored));
    assert_eq!(view(&d, &id).await.state, DeliveryState::Done);
}

#[tokio::test]
async fn the_earlier_machine_can_only_report_what_it_began() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "answer", 2000);
    let next = d.reply(&person(1), "next", 2000);
    d.advance(600);
    assert_eq!(tell(&d, &id, begun(2)).await, Ok(R::Stored));
    d.machine(BOT, "mine", &key(2).public());
    assert_eq!(view(&d, &id).await.next, None);
    assert_eq!(tell(&d, &id, accepted(0)).await, Ok(R::Stored));
    assert_eq!(tell(&d, &next, begun(1)).await, Err(Refused(No::Machine)));
    assert_eq!(d.events(vec![signed(event(1, 1), 1)]).await, Err(Refused(No::Machine)));
    assert_eq!(told(&d, signed(report(&id, accepted(1), 2), 2)).await, Ok(R::Stored));
    assert_eq!(view(&d, &next).await.stop, None);
    assert_eq!(told(&d, signed(report(&next, begun(1), 3), 2)).await, Ok(R::Stored));
    d.machine(BOT, "other", &key(3).public());
    assert!(matches!(d.bots().await, Err(Refused(No::NoBridge))));
    assert_eq!(told(&d, signed(report(&next, accepted(0), 4), 2)).await, Ok(R::Stored));
    assert_eq!(tell(&d, &next, accepted(0)).await, Err(Refused(No::NotYourBot)));
}

#[tokio::test]
async fn faults_distinguish_not_sent_from_a_lost_answer_and_record_every_call() {
    let d = door();
    let call = || d.events(vec![signed(event(1, 1), 1)]);
    d.fault(Refused(No::NotSynced));
    assert_eq!(call().await, Err(Refused(No::NotSynced)));
    d.fault(Error::NotSent);
    assert_eq!(call().await, Err(Error::NotSent));
    assert_eq!(d.calls(), [Call::Events, Call::Events]);
    let d = admitted(1).await;
    let call = || d.events(vec![signed(event(1, 1), 1)]);
    d.fault(Error::NotSent);
    assert_eq!(call().await, Err(Error::NotSent));
    assert_eq!(call().await, Ok(vec![E::Stored]));
    let call = || d.events(vec![signed(event(1, 2), 1)]);
    d.fault(Error::MaybeSent);
    assert_eq!(call().await, Err(Error::MaybeSent));
    assert_eq!(call().await, Ok(vec![E::Duplicate]));
    assert!(!d.broken());
}

#[tokio::test]
async fn block_closes_unbegun_replies_without_holding_the_new_generation() {
    let d = admitted(1).await;
    let old = d.reply(&person(1), "old", 3000);
    d.advance(600);
    d.block(&person(1));
    assert!(d.actions(BOT, None).await.expect("after block").is_empty());
    assert_eq!(view(&d, &old).await.stop, Some(Stop::Ended));
    d.bring_back(&person(1));
    d.advance(600);
    let new = d.reply(&person(1), "new", 3000);
    d.advance(600);
    assert_eq!(view(&d, &new).await.stop, None);
}

#[tokio::test]
async fn a_discard_frees_an_open_place_but_preserves_the_receipt() {
    let d = admitted(1).await;
    d.limits(&person(1), Limits { open: 1, bytes: 1024, per_min: 2, per_hour: 3 });
    assert_eq!(send(&d, vec![event(1, 1)]).await, [E::Stored]);
    d.discard(&event(1, 1).id());
    assert_eq!(send(&d, vec![event(1, 1), event(1, 2)]).await, [E::Duplicate, E::Stored]);
}

#[tokio::test]
async fn a_bad_signature_breaks_the_rules_even_if_the_answer_is_lost() {
    let d = door();
    let mut m = signed(event(1, 1), 1);
    m.sig = "f".repeat(128);
    d.fault(Error::MaybeSent);
    assert_eq!(d.events(vec![m]).await, Err(Error::MaybeSent));
    assert!(d.broken());
}

#[test]
fn refusal_messages_use_only_the_contract_word() {
    let bad = Refused(No::Malformed { why: Private::new("test detail") });
    assert_eq!(bad.to_string(), "DAO refused the call - malformed");
    assert_eq!(Refused(No::NoBridge).to_string(), "DAO refused the call - no_bridge");
    assert!(!format!("{bad:?}").contains("test detail"));
}

#[tokio::test]
async fn machine_change_hides_text_until_the_first_missing_result() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "reply", 3000);
    d.advance(600);
    tell(&d, &id, begun(3)).await.expect("begin");
    tell(&d, &id, accepted(0)).await.expect("first");
    d.machine(BOT, "mine", &key(2).public());
    let v = view(&d, &id).await;
    assert_eq!((v.state, v.stop, v.next), (DeliveryState::Uncertain, Some(Stop::Uncertain), None));
    assert!(v.text.is_none() && matches!(v.results[&1], PartResult::Uncertain { .. }));
    let current = d.node();
    current.report(signed(report(&id, accepted(1), 2), 2)).await.expect("operator");
    assert_eq!(view(&current, &id).await.next, Some(2));
    tell(&d, &id, accepted(1)).await.expect("late");
    let v = view(&d, &id).await;
    assert_eq!((v.stop, v.next), (Some(Stop::Uncertain), None));
    assert!(matches!(v.results[&2], PartResult::Uncertain { .. }));
    assert!(!d.broken());
}

#[tokio::test]
async fn accepted_beats_the_operators_refusal_in_either_order() {
    for late in [true, false] {
        let d = admitted(1).await;
        let id = d.reply(&person(1), "reply", 3000);
        d.advance(600);
        tell(&d, &id, begun(1)).await.expect("begin");
        d.machine(BOT, "mine", &key(2).public());
        assert_eq!(view(&d, &id).await.stop, Some(Stop::Uncertain));
        let mut reports = [signed(report(&id, accepted(0), 2), 1),
            signed(report(&id, Step::Refused { part: 0, reason: Private::new("not sent") }, 3), 2)];
        if late { reports.reverse(); }
        for r in reports { d.report(r).await.expect("result"); }
        let v = view(&d, &id).await;
        assert_eq!(v.state, DeliveryState::Done);
        assert!(v.contradicted && matches!(v.results[&0], PartResult::Accepted { .. }));
        assert!(!d.broken());
    }
}

#[tokio::test]
async fn different_begun_waits_for_a_reported_end() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "reply", 3000);
    d.advance(600);
    tell(&d, &id, begun(1)).await.expect("begin");
    assert_eq!(tell(&d, &id, begun(2)).await, Ok(R::Contradicts));
    assert_eq!(tell(&d, &id, begun(2)).await, Ok(R::Duplicate));
    let v = view(&d, &id).await;
    assert_eq!(v.stop, Some(Stop::Contradicts));
    assert!(v.contradicted && v.next.is_none() && v.text.is_none());
    assert_eq!(v.state, DeliveryState::Uncertain);
    assert_eq!(tell(&d, &id, accepted(0)).await, Ok(R::Stored));
    assert_eq!(view(&d, &id).await.state, DeliveryState::Uncertain);
    assert_eq!(tell(&d, &id, Step::Cancelled).await, Ok(R::Stored));
    assert_eq!(view(&d, &id).await.stop, Some(Stop::Ended));
}

#[tokio::test]
async fn a_begun_waits_for_an_earlier_reply() {
    let d = admitted(1).await;
    d.reply(&person(1), "first", 3000);
    let id = d.reply(&person(1), "second", 3000);
    d.advance(600);
    assert_eq!(tell(&d, &id, begun(1)).await, Err(Refused(No::Stopped { stop: Stop::Earlier })));
    assert!(!d.broken());
}

#[tokio::test]
async fn later_begun_expires_an_unbegun_reply_of_the_same_customer() {
    let d = admitted(2).await;
    let old = d.reply(&person(1), "first", 4000);
    let other = d.reply(&person(2), "other", 4000);
    d.block(&person(1));
    d.bring_back(&person(1));
    d.advance(600);
    let id = d.reply(&person(1), "second", 4000);
    d.advance(600);
    tell(&d, &id, begun(1)).await.expect("begin");
    assert_eq!(view(&d, &old).await.state, DeliveryState::Expired);
    assert_eq!(view(&d, &other).await.state, DeliveryState::Waiting);
    assert_eq!(tell(&d, &old, begun(1)).await, Err(Refused(No::Stopped { stop: Stop::Ended })));
}

#[tokio::test]
async fn wrong_gen_keeps_the_invite_and_stores_nothing() {
    let d = admitted(1).await;
    d.end(&person(1));
    let row = &d.customers(BOT, "").await.expect("ended")[0];
    assert_eq!((row.state, row.generation), (CustomerState::Ended, 1));
    let r = redemption(1, 2);
    d.invite(BOT, &r.invite, &r.code, 3000);
    let op = r.op.clone();
    assert_eq!(d.redeem(signed(r, 1)).await, Err(Refused(No::WrongGen { gen: 2 })));
    assert_eq!(d.bots().await.expect("bots").bots[0].invites.len(), 1);
    let corrected = Redemption { gen: 2, ..redemption(1, 2) };
    assert_eq!(d.redeem(signed(corrected, 1)).await, Ok(A::Pending));
    assert_eq!(d.redeem(signed(redemption(1, 2), 1)).await, Err(Refused(No::OpReused)));
    d.admit(BOT, &op);
    d.advance(600);
    assert_eq!(d.customers(BOT, "").await.expect("returned")[0].generation, 2);
}

#[tokio::test]
async fn generation_matters_only_for_an_open_invitation() {
    let d = admitted(1).await;
    let ask = |n, i| d.redeem(signed(Redemption { gen: 9, op: "f".repeat(64), ..redemption(n, i) }, 1));
    assert_eq!(ask(1, 1).await, Ok(A::Admitted { generation: 1 }));
    d.block(&person(1));
    assert_eq!(ask(1, 1).await, Ok(A::Blocked));
    assert_eq!(ask(2, 1).await, Ok(A::Used));
    for i in [2, 3] {
        let r = redemption(2, i);
        d.invite(BOT, &r.invite, &r.code, 900);
    }
    d.end_invite(&redemption(2, 2).invite);
    assert_eq!(ask(2, 3).await, Err(Refused(No::WrongGen { gen: 1 })));
    d.advance(600);
    assert_eq!(ask(2, 2).await, Ok(A::Ended));
    assert_eq!(ask(2, 3).await, Ok(A::Expired));
    assert_eq!(ask(2, 4).await, Ok(A::WrongCode));
}

#[tokio::test]
async fn reused_operation_keeps_both_pending_contents() {
    let d = door();
    let r = redemption(1, 1);
    d.invite(BOT, &r.invite, &r.code, 900);
    assert_eq!(d.redeem(signed(r.clone(), 1)).await, Ok(A::Pending));
    for n in [2, 1] {
        let other = Redemption { context: Private::new(n.to_string()), ..r.clone() };
        assert_eq!(d.redeem(signed(other, 1)).await, Err(Refused(No::OpReused)));
    }
}

#[tokio::test]
async fn late_begun_uses_the_report_time() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "reply", 1300);
    d.advance(900);
    let begin = |at| told(&d, signed(report(&id, begun(1), at), 1));
    assert_eq!(begin(1300).await, Err(Refused(No::Stopped { stop: Stop::Ended })));
    assert_eq!(begin(1299).await, Ok(R::Stored));
    assert_eq!(told(&d, signed(report(&id, accepted(0), 1500), 1)).await, Ok(R::Stored));
}

#[tokio::test]
async fn a_begun_in_time_counts_after_a_hold_or_block_and_none_from_ahead() {
    for block in [false, true] {
        let d = admitted(1).await;
        let id = d.reply(&person(1), "reply", 1300);
        d.advance(600);
        if block { d.block(&person(1)) } else { d.hold(&person(1), 86_400) }
        d.advance(300);
        let begin = |at| told(&d, signed(report(&id, begun(1), at), 1));
        assert_eq!(begin(10_000).await, Err(Refused(No::Ahead)));
        assert_eq!(begin(1299).await, Ok(R::Stored));
    }
}

#[tokio::test]
async fn a_stop_of_now_never_refuses_a_begun_in_time() {
    for stop in 0..3 {
        let d = admitted(1).await;
        let id = d.reply(&person(1), "reply", 1300);
        d.advance(600);
        match stop {
            0 => d.block(&person(1)),
            1 => d.hold(&person(1), 86_400),
            _ => d.pause(BOT, true),
        }
        assert!(tell(&d, &id, begun(1)).await.is_ok(), "stop {stop}");
        assert!(tell(&d, &id, accepted(0)).await.is_ok(), "stop {stop}");
    }
}

#[tokio::test]
async fn event_supplies_an_imported_context_id() {
    let d = door();
    d.import(BOT, 1, CustomerState::Active);
    assert_eq!(send(&d, vec![event(1, 1)]).await, [E::Stored]);
    assert!(d.customers(BOT, "").await.expect("page")[0].context_id == Some(context(1)));
}

#[tokio::test]
async fn ended_bot_takes_no_reports() {
    let d = admitted(1).await;
    let id = d.reply(&person(1), "reply", 3000);
    d.advance(600);
    d.end_bot(BOT);
    assert_eq!(tell(&d, &id, begun(1)).await, Err(Refused(No::NotYourBot)));
}

#[tokio::test]
async fn reused_operation_on_two_nodes_is_still_reused_after_sync() {
    let a = door();
    let r = redemption(1, 1);
    a.invite(BOT, &r.invite, &r.code, 900);
    let b = a.node();
    let other = Redemption { context: Private::new("2"), ..r.clone() };
    assert_eq!(a.redeem(signed(r.clone(), 1)).await, Ok(A::Pending));
    assert_eq!(b.redeem(signed(other.clone(), 1)).await, Ok(A::Pending));
    a.catch_up(&b);
    b.catch_up(&a);
    for d in [&a, &b] {
        for request in [&other, &r] {
            assert_eq!(d.redeem(signed(request.clone(), 1)).await, Err(Refused(No::OpReused)));
        }
    }
}

#[tokio::test]
async fn admission_needs_the_current_machine() {
    let d = door();
    let r = redemption(1, 1);
    d.invite(BOT, &r.invite, &r.code, 3000);
    assert_eq!(d.redeem(signed(r.clone(), 1)).await, Ok(A::Pending));
    d.machine(BOT, "mine", &key(2).public());
    d.admit(BOT, &r.op);
    d.advance(600);
    assert!(d.customers(BOT, "").await.expect("page").is_empty());
    assert_eq!(d.redeem(signed(r.clone(), 2)).await, Ok(A::Pending));
    d.admit(BOT, &r.op);
    d.advance(600);
    assert_eq!(d.redeem(signed(r, 2)).await, Ok(A::Admitted { generation: 1 }));
}
