//! The real client against a served `FakeDao` says what the same `FakeDao` says itself.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use molt_bridge::bridge::*;
use molt_bridge::net::{Client, Dialer, Limits as Bounds, Outcome, Request};
use molt_bridge::store::Private;
use molt_bridge::testing::dao::{FakeDao, Limits};
use molt_bridge::testing::dao_http::FakeDaoServer;
use serde_json::{json, Value};
use BridgeRefusal as No;

const KEY: &str = "molt_ext_invented";
const BOT: &str = "00000000000000aa";
const OTHER_BOT: &str = "00000000000000bb";
const SECRET: [u8; 32] = [3; 32];

struct Twins {
    server: FakeDaoServer,
    served: Arc<FakeDao>,
    api: Api,
    twin: FakeDao,
}

fn api(origin: &str, key: &str) -> Api {
    Api::new(Client::new(origin, Dialer::loopback()).expect("client"), Private::new(key))
}

impl Twins {
    async fn of(dao: FakeDao) -> Twins {
        let (twin, served) = (dao.node(), Arc::new(dao));
        let server = FakeDaoServer::start(served.clone()).await;
        let api = api(&server.origin(), KEY);
        Twins { server, served, api, twin }
    }

    fn both(&self, act: impl Fn(&FakeDao)) {
        act(&self.served);
        act(&self.twin);
    }
}

/// What a result says, with its secrets.
trait Told {
    fn told(&self) -> Value;
}

fn debug(v: &impl Debug) -> Value {
    json!(format!("{v:?}"))
}

fn open(p: &Option<Private>) -> Value {
    json!(p.as_ref().map(Private::expose))
}

impl Told for Bots {
    fn told(&self) -> Value {
        let bots = self.bots.iter().map(|b| {
            let invites: Vec<_> = b.invites.iter().map(|i| json!([i.invite, i.code.expose(), i.until])).collect();
            json!([b.bot, b.provider, b.account, b.pk, debug(&b.state), open(&b.secret), invites])
        });
        json!([self.rid, self.polls_per_min, self.checks_per_min, bots.collect::<Vec<_>>()])
    }
}

impl Told for Page<CustomerRow> {
    fn told(&self) -> Value {
        let rows = self.iter().map(|c| {
            json!([c.customer, c.context_id, open(&c.context), c.generation, debug(&c.state), c.held_until])
        });
        json!([rows.collect::<Vec<_>>(), self.next])
    }
}

impl Told for Page<ActionRow> {
    fn told(&self) -> Value {
        let rows = self.iter().map(|a| json!([a.action, a.customer, debug(&a.state), debug(&a.stop), a.answers]));
        json!([rows.collect::<Vec<_>>(), self.next])
    }
}

impl Told for ActionView {
    fn told(&self) -> Value {
        let results = self.results.iter().map(|(part, r)| match r {
            PartResult::Accepted { reference } => json!([part, "accepted", reference]),
            PartResult::Refused { reason } => json!([part, "refused", reason.expose()]),
            PartResult::Uncertain { reason } => json!([part, "uncertain", reason.expose()]),
        });
        json!([self.action, self.bot, self.customer, self.gen, debug(&self.state), self.until, debug(&self.stop), self.next,
            self.parts, results.collect::<Vec<_>>(), self.contradicted, open(&self.text), self.files.len(), self.answers,
            debug(&self.begun), self.machine])
    }
}

macro_rules! told_by_debug {
    ($($t:ty),*) => { $(impl Told for $t {
        fn told(&self) -> Value { debug(self) }
    })* };
}
told_by_debug!(ContactResult, AdmissionState, Vec<EventResult>, ReportTold);

/// The same call over HTTP and on the twin; gives what both said.
macro_rules! same {
    ($t:expr, $dao:ident => $call:expr) => {{
        let over_http = { let $dao = &$t.api; $call.await.map(|r| r.told()) };
        let itself = { let $dao = &$t.twin; $call.await.map(|r| r.told()) };
        assert_eq!(over_http, itself, "{}", stringify!($call));
        itself
    }};
}

fn refused(no: No) -> Result<Value, Error> {
    Err(Error::Refused(no))
}

fn rid() -> String {
    "a".repeat(64)
}

fn key(n: u8) -> MachineKey {
    MachineKey::from_seed(&[n; 32])
}

fn signed<T: Signed>(said: T, n: u8) -> ByMachine<T> {
    let sig = said.sign_as("telegram", &rid(), &key(n)).expect("sign fixture");
    ByMachine { said, sig, pk: key(n).public() }
}

fn dao() -> FakeDao {
    let d = FakeDao::new(&rid(), KEY);
    d.bot(BOT, "42", SECRET, KEY, &key(1).public());
    d
}

fn context(n: u32) -> String {
    context_id(&SECRET, "telegram", "42", &n.to_string())
}

fn person(n: u32) -> String {
    customer_id(BOT, &context(n))
}

fn redemption(n: u32, i: u32) -> Redemption {
    Redemption {
        gen: 1, bot: BOT.into(), op: format!("{n:032x}{i:032x}"), invite: format!("{i:016x}"),
        code: Private::new(format!("{i:064x}")), context: Private::new(n.to_string()),
    }
}

fn invite(d: &FakeDao, i: u32, until: u64) {
    let r = redemption(1, i);
    d.invite(BOT, &r.invite, &r.code, until);
}

/// Customers 1 to `count`, each by an invitation of their own.
async fn admitted(count: u32) -> FakeDao {
    let d = dao();
    for n in 1..=count {
        invite(&d, n, 900);
        let r = redemption(n, n);
        let op = r.op.clone();
        assert_eq!(d.redeem(signed(r, 1)).await, Ok(AdmissionState::Pending));
        d.admit(BOT, &op);
    }
    d.advance(600);
    d
}

fn event(n: u32, id: u32) -> Event {
    Event {
        bot: BOT.into(), customer: person(n), context_id: context(n), gen: 1, provider_event: format!("m:{id}"),
        at: 1, edits: None, reply_to: None, text: Some(Private::new("Grüße \"one\"\n")), omitted: None, omitted_why: None,
        files: vec![],
    }
}

fn contact(n: u32, at_ms: u64) -> Contact {
    Contact {
        bot: BOT.into(), customer: person(n), context: Private::new(n.to_string()), at_ms, reachable: true,
        name: Private::new("Zoë"), username: Some(Private::new("zoe")), home: None,
    }
}

fn begun(n: usize) -> Step {
    Step::Begun { parts: vec!["b".repeat(64); n] }
}

fn accepted(part: u32) -> Step {
    Step::Accepted { part, reference: format!("47{part}") }
}

fn report(id: &str, step: Step) -> ByMachine<Report> {
    signed(Report { bot: BOT.into(), action: id.into(), step, at: 1 }, 1)
}

#[tokio::test]
async fn it_speaks_the_protocol() {
    let t = Twins::of(dao()).await;
    assert_eq!(t.api.speaks().await, Ok(true));
}

#[tokio::test]
async fn bots() {
    let t = Twins::of(dao()).await;
    t.both(|d| {
        d.bot(OTHER_BOT, "43", [4; 32], "another key", &key(2).public());
        invite(d, 1, 900);
        invite(d, 2, 901);
    });
    let all = same!(t, d => d.bots()).expect("bots");
    assert_eq!((all[3].as_array().map(Vec::len), all[3][0][6].as_array().map(Vec::len)), (Some(1), Some(2)));
    t.both(|d| d.pause(BOT, true));
    assert_eq!(same!(t, d => d.bots()).expect("bots")[3][0][4], "Paused");
    t.both(|d| d.end_bot(BOT));
    assert_eq!(same!(t, d => d.bots()).expect("bots")[3][0][4], "Ended");
    t.both(|d| d.machine(BOT, "another key", &key(2).public()));
    assert_eq!(same!(t, d => d.bots()), refused(No::NoBridge));
}

#[tokio::test]
async fn customers_over_two_pages() {
    let t = Twins::of(admitted(3).await).await;
    assert_eq!(same!(t, d => d.contact(signed(contact(1, 5), 1))), Ok(json!("Stored")));
    t.both(|d| {
        d.hold(&person(1), 60);
        d.block(&person(2));
        d.end(&person(3));
        for chat in 100..200 {
            d.import(BOT, chat, CustomerState::Active);
        }
    });
    let first = same!(t, d => d.customers(BOT, "")).expect("page");
    let next = first[1].as_str().expect("a page follows").to_owned();
    assert_eq!(first[0].as_array().map(Vec::len), Some(100));
    let last = same!(t, d => d.customers(BOT, &next)).expect("page");
    assert_eq!((last[0].as_array().map(Vec::len), &last[1]), (Some(3), &Value::Null));
    let all = [first[0].as_array().expect("rows").clone(), last[0].as_array().expect("rows").clone()].concat();
    for state in ["Active", "Blocked", "Ended"] {
        assert!(all.iter().any(|c| c[4] == state), "{state}");
    }
    assert!(all.iter().any(|c| c[2] == "1" && c[5] == 660), "a chat id and a hold");
    assert_eq!(same!(t, d => d.customers(OTHER_BOT, "")), refused(No::NotYourBot));
    t.both(FakeDao::repeat_page);
    same!(t, d => d.customers(BOT, &next)).expect("page");
}

#[tokio::test]
async fn contacts() {
    let t = Twins::of(admitted(2).await).await;
    assert_eq!(same!(t, d => d.contact(signed(contact(1, 5), 1))), Ok(json!("Stored")));
    assert_eq!(same!(t, d => d.contact(signed(contact(1, 4), 1))), Ok(json!("Outdated { at_ms: 5 }")));
    let nameless = || Contact { username: None, reachable: false, ..contact(1, 6) };
    assert_eq!(same!(t, d => d.contact(signed(nameless(), 1))), Ok(json!("Stored")));
    assert_eq!(same!(t, d => d.contact(signed(contact(1, 600_000 + AHEAD_MS + 1), 1))), refused(No::Ahead));
    assert_eq!(same!(t, d => d.contact(signed(contact(9, 5), 1))), refused(No::UnknownCustomer));
    assert_eq!(same!(t, d => d.contact(signed(contact(1, 7), 2))), refused(No::Machine));
    let wrong = || Contact { context: Private::new("2"), ..contact(1, 7) };
    assert_eq!(same!(t, d => d.contact(signed(wrong(), 1))), refused(No::Malformed { why: Private::new("wrong context") }));
    let other = || Contact { bot: OTHER_BOT.into(), ..contact(1, 7) };
    assert_eq!(same!(t, d => d.contact(signed(other(), 1))), refused(No::NotYourBot));
}

#[tokio::test]
async fn redemptions() {
    let t = Twins::of(admitted(3).await).await;
    // people 1 to 3 came in by invitations 1 to 3
    t.both(|d| {
        d.block(&person(2));
        d.end(&person(3));
        for i in [11, 12, 13] {
            invite(d, i, 5_000);
        }
        invite(d, 14, 700);
    });
    let redeem = |n, i| signed(redemption(n, i), 1);
    assert_eq!(same!(t, d => d.redeem(redeem(1, 11))), Ok(json!("Admitted { generation: 1 }")));
    assert_eq!(same!(t, d => d.redeem(redeem(2, 11))), Ok(json!("Blocked")));
    assert_eq!(same!(t, d => d.redeem(redeem(3, 11))), refused(No::WrongGen { gen: 2 }));
    assert_eq!(same!(t, d => d.redeem(redeem(4, 1))), Ok(json!("Used")));
    assert_eq!(same!(t, d => d.redeem(redeem(4, 99))), Ok(json!("WrongCode")));
    assert_eq!(same!(t, d => d.redeem(redeem(4, 11))), Ok(json!("Pending")));
    let reused = || Redemption { context: Private::new("5"), ..redemption(4, 11) };
    assert_eq!(same!(t, d => d.redeem(signed(reused(), 1))), refused(No::OpReused));
    assert_eq!(same!(t, d => d.redeem(redeem(6, 12))), Ok(json!("Pending")));
    t.both(|d| {
        d.decline(BOT, &redemption(6, 12).op);
        d.end_invite(&redemption(1, 13).invite);
        d.advance(600);
    });
    assert_eq!(same!(t, d => d.redeem(redeem(6, 12))), Ok(json!("Declined")));
    assert_eq!(same!(t, d => d.redeem(redeem(7, 13))), Ok(json!("Ended")));
    assert_eq!(same!(t, d => d.redeem(redeem(7, 14))), Ok(json!("Expired")));
    assert_eq!(same!(t, d => d.redeem(signed(redemption(8, 11), 2))), refused(No::Machine));
}

#[tokio::test]
async fn events_with_every_result() {
    let t = Twins::of(admitted(9).await).await;
    let small = Limits { open: 1, bytes: 40, per_min: 5, per_hour: 20 };
    t.both(|d| {
        d.limits(&person(2), small);
        d.end(&person(4));
        d.block(&person(5));
        d.bring_back(&person(5));
        d.advance(600);
        d.hold(&person(3), 60);
    });
    let batch = || {
        let file = File { name: Private::new("a.pdf"), mime: Private::new("application/pdf"), size: 7, sha256: "6".repeat(64) };
        let first = event(1, 17).id();
        let all = vec![
            event(1, 17),
            event(1, 17),
            Event { text: Some(Private::new("another")), ..event(1, 17) },
            Event {
                provider_event: "e:17:5:6".into(), edits: Some(event_id(BOT, &context(1), 1, "m:17")),
                reply_to: Some(Target::Event { event: first }), ..event(1, 17)
            },
            Event { text: None, omitted: Some("photo".into()), reply_to: Some(Target::Message { reference: "9".into() }), ..event(6, 1) },
            Event { text: Some(Private::new("x".repeat(41))), ..event(2, 1) },
            event(2, 2),
            event(2, 3),
            event(2, 4),
            event(3, 1),
            event(4, 1),
            event(5, 1),
            Event { files: vec![file], ..event(7, 1) },
        ];
        all.into_iter().map(|e| signed(e, 1)).collect::<Vec<_>>()
    };
    let told = same!(t, d => d.events(batch())).expect("results");
    assert_eq!(told, "[Stored, Duplicate, Conflict, Stored, Stored, TooLarge, Stored, Limit { retry_after: 60 }, AfterEarlier, \
        Held { until: 1260 }, UnknownCustomer, StaleGeneration, FileMissing]");
    t.both(|d| d.pause(BOT, true));
    assert_eq!(same!(t, d => d.events(vec![signed(event(8, 1), 1)])), Ok(json!("[Paused]")));
    assert_eq!(same!(t, d => d.events(vec![signed(event(8, 1), 2)])), refused(No::Machine));
    t.both(|d| {
        d.bot(OTHER_BOT, "43", [4; 32], KEY, &key(1).public());
        d.machine(BOT, "another key", &key(1).public());
    });
    assert_eq!(same!(t, d => d.events(vec![signed(event(8, 1), 1)])), refused(No::NotYourBot));
}

/// The same reply on both, by the id both give it.
fn reply(t: &Twins, n: u32, text: &str) -> String {
    let id = t.served.reply(&person(n), text, 90_000);
    assert_eq!(t.twin.reply(&person(n), text, 90_000), id);
    id
}

#[tokio::test]
async fn actions_over_two_pages() {
    let t = Twins::of(admitted(2).await).await;
    assert_eq!(same!(t, d => d.actions(BOT, None)), Ok(json!([[], null])));
    let mut ids = Vec::new();
    for _ in 0..101 {
        ids.push(reply(&t, 1, "Hello"));
    }
    ids.push(reply(&t, 2, "Hello"));
    t.both(|d| d.advance(600));
    let first = same!(t, d => d.actions(BOT, None)).expect("page");
    let next = first[1].as_str().expect("a page follows").to_owned();
    assert_eq!(first[0].as_array().map(Vec::len), Some(100));
    let last = same!(t, d => d.actions(BOT, Some(&next))).expect("page");
    assert_eq!((last[0].as_array().map(Vec::len), &last[1]), (Some(2), &Value::Null));
    let mut stops = BTreeSet::new();
    let mut look = |page: Value| stops.extend(page[0].as_array().expect("rows").iter().map(|r| r[3].to_string()));
    look(first);
    look(last);
    assert_eq!(same!(t, d => d.report(report(&ids[101], begun(2)))).expect("begun"), debug(&ReportTold { result: ReportResult::Stored, stop: None }));
    t.both(|d| d.seats(1, 2));
    look(same!(t, d => d.actions(BOT, Some(&next))).expect("page"));
    t.both(|d| d.seats(2, 2));
    t.both(|d| d.hold(&person(2), 60));
    look(same!(t, d => d.actions(BOT, Some(&next))).expect("page"));
    let wanted = ["None", "Some(Earlier)", "Some(Held { until: 1260 })", "Some(Seats { have: 1, need: 2 })"];
    assert_eq!(stops, wanted.map(|s| json!(s).to_string()).into());
    // one that is gone starts anew
    same!(t, d => d.actions(BOT, Some(&"9".repeat(64)))).expect("page");
    assert_eq!(same!(t, d => d.actions(OTHER_BOT, None)), refused(No::NotYourBot));
}

#[tokio::test]
async fn a_view_from_the_start_to_the_end() {
    let t = Twins::of(admitted(4).await).await;
    let id = reply(&t, 1, "Grüße");
    assert_eq!(same!(t, d => d.action(&id)), refused(No::NotFound));
    t.both(|d| d.advance(600));
    let mut stops = Vec::new();
    let mut look = |v: Value| { stops.push(v[6].as_str().expect("stop").to_owned()); v };
    let v = look(same!(t, d => d.action(&id)).expect("view"));
    assert_eq!((&v[8], &v[11], &v[14]), (&Value::Null, &json!("Grüße"), &json!("None")));

    t.both(|d| d.seats(1, 2));
    same!(t, d => d.report(report(&id, begun(4)))).expect("begun");
    let v = look(same!(t, d => d.action(&id)).expect("view"));
    assert_eq!((&v[7], v[8].as_array().map(Vec::len), &v[11]), (&json!(0), Some(4), &Value::Null));
    assert_eq!(v[14], debug(&Some(BegunBy { machine: key(1).public(), at: 1 })));
    t.both(|d| d.seats(2, 2));
    assert_eq!(look(same!(t, d => d.action(&id)).expect("view"))[11], "Grüße");

    same!(t, d => d.report(report(&id, accepted(0)))).expect("result");
    same!(t, d => d.report(report(&id, Step::Refused { part: 1, reason: Private::new("too \"long\"") }))).expect("result");
    t.both(|d| d.hold(&person(1), 60));
    assert_eq!(look(same!(t, d => d.action(&id)).expect("view"))[7], 2);
    t.both(|d| d.release(&person(1)));
    t.both(|d| d.pause(BOT, true));
    look(same!(t, d => d.action(&id)).expect("view"));
    t.both(|d| d.pause(BOT, false));
    same!(t, d => d.report(report(&id, Step::Uncertain { part: 2, reason: Private::new("cut") }))).expect("result");
    let v = look(same!(t, d => d.action(&id)).expect("view"));
    assert_eq!(v[9], json!([[0, "accepted", "470"], [1, "refused", "too \"long\""], [2, "uncertain", "cut"]]));
    same!(t, d => d.report(report(&id, accepted(2)))).expect("result");
    same!(t, d => d.report(report(&id, accepted(3)))).expect("result");
    assert_eq!(look(same!(t, d => d.action(&id)).expect("view"))[4], "Done");

    let (two, gone, left) = (reply(&t, 2, "x"), reply(&t, 3, "x"), reply(&t, 4, "x"));
    t.both(|d| d.advance(600));
    for id in [&two, &gone, &left] {
        same!(t, d => d.report(report(id, begun(2)))).expect("begun");
    }
    same!(t, d => d.report(report(&two, begun(3)))).expect("another begun");
    let v = look(same!(t, d => d.action(&two)).expect("view"));
    assert_eq!((&v[7], &v[10]), (&Value::Null, &json!(true)));
    t.both(|d| d.displace(&gone));
    look(same!(t, d => d.action(&gone)).expect("view"));
    t.both(|d| d.block(&person(4)));
    look(same!(t, d => d.action(&left)).expect("view"));
    assert_eq!(stops, ["None", "Some(Seats { have: 1, need: 2 })", "None", "Some(Held { until: 1260 })", "Some(Paused)",
        "Some(Uncertain)", "Some(Ended)", "Some(Contradicts)", "Some(Displaced)", "Some(GenerationOver)"]);
}

#[tokio::test]
async fn reports_and_their_refusals() {
    let t = Twins::of(admitted(2).await).await;
    let (one, two, other) = (reply(&t, 1, "x"), reply(&t, 1, "y"), reply(&t, 2, "z"));
    t.both(|d| d.advance(600));
    let told = |result, stop| Ok(debug(&ReportTold { result, stop }));
    use ReportResult as R;
    assert_eq!(same!(t, d => d.report(report(&one, accepted(0)))), refused(No::NotBegun));
    assert_eq!(same!(t, d => d.report(report(&two, begun(1)))), refused(No::Stopped { stop: Stop::Earlier }));
    t.both(|d| d.seats(1, 2));
    assert_eq!(same!(t, d => d.report(report(&one, begun(2)))), told(R::Stored, Some(Stop::Seats { have: 1, need: 2 })));
    t.both(|d| d.seats(2, 2));
    assert_eq!(same!(t, d => d.report(report(&one, begun(2)))), told(R::Duplicate, None));
    assert_eq!(same!(t, d => d.report(report(&one, accepted(1)))), refused(No::PartBefore { part: 0 }));
    assert_eq!(same!(t, d => d.report(report(&one, accepted(7)))), refused(No::Malformed { why: Private::new("undeclared part") }));
    assert_eq!(same!(t, d => d.report(report(&one, Step::Expired))), refused(No::Conflict));
    assert_eq!(same!(t, d => d.report(report(&one, begun(3)))), told(R::Contradicts, Some(Stop::Contradicts)));
    assert_eq!(same!(t, d => d.report(report(&"9".repeat(64), begun(1)))), refused(No::NotFound));
    let late = |at| signed(Report { bot: BOT.into(), action: other.clone(), step: begun(1), at }, 1);
    assert_eq!(same!(t, d => d.report(late(5_000))), refused(No::Ahead));
    for step in [Step::Cancelled, Step::Done, Step::CustomerLeft] {
        let _ = same!(t, d => d.report(report(&other, step.clone())));
    }
    let foreign = || signed(Report { bot: BOT.into(), action: one.clone(), step: Step::Done, at: 1 }, 2);
    assert_eq!(same!(t, d => d.report(foreign())), refused(No::Machine));
    t.both(|d| d.end_bot(BOT));
    assert_eq!(same!(t, d => d.report(report(&one, Step::Done))), refused(No::NotYourBot));
    assert_eq!(t.served.calls(), t.twin.calls());
}

#[tokio::test]
async fn every_refusal_comes_through_with_the_wait_of_its_example() {
    let examples: Value = serde_json::from_str(include_str!("bridge_calls_v1.json")).expect("examples");
    let wait = |no: &No| examples["refusals"].as_array().expect("refusals").iter()
        .find(|r| r["body"]["error"] == no.to_string()).and_then(|r| r["retry_after"].as_u64());
    let stops = [Stop::Waits, Stop::Displaced, Stop::Held { until: 9 }, Stop::Paused, Stop::GenerationOver, Stop::Earlier,
        Stop::Uncertain, Stop::Contradicts, Stop::Ended, Stop::Unknown, Stop::Seats { have: 1, need: 2 }];
    let mut all = vec![
        No::InvalidKey, No::Forbidden, No::RateLimited, No::TooLarge, No::BadRequest, No::Other { status: 418 }, No::NoBridge,
        No::NotSynced, No::Busy, No::NotYourBot, No::Machine, No::Malformed { why: Private::new("a \"reason\"") }, No::NotFound,
        No::Conflict, No::WrongGen { gen: 4 }, No::OpReused, No::Ahead, No::UnknownCustomer, No::NotBegun, No::PartBefore { part: 3 },
    ];
    all.extend(stops.map(|stop| No::Stopped { stop }));
    for no in all {
        let t = Twins::of(dao()).await;
        t.both(|d| d.fault(Error::Refused(no.clone())));
        assert_eq!(same!(t, d => d.bots()), refused(no.clone()));
        let rest = t.api.rest().map(|d| d.as_secs());
        let wait = wait(&no);
        assert!(rest.is_some() == wait.is_some() && rest.unwrap_or_default().abs_diff(wait.unwrap_or_default()) < 3, "{no}: {rest:?}");
        same!(t, d => d.bots()).expect("one fault, one call");
    }
}

#[tokio::test]
async fn a_cut_call_has_run_or_not_and_the_client_cannot_know() {
    let t = Twins::of(admitted(1).await).await;
    for (id, fault, then) in [(17, Error::NotSent, EventResult::Stored), (18, Error::MaybeSent, EventResult::Duplicate)] {
        t.served.fault(fault);
        assert_eq!(t.api.events(vec![signed(event(1, id), 1)]).await, Err(Error::MaybeSent));
        assert_eq!(t.api.events(vec![signed(event(1, id), 1)]).await, Ok(vec![then]));
    }
}

fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn a_file_of_a_reply_comes_whole_or_with_the_word_why_not() {
    let t = Twins::of(admitted(1).await).await;
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    let files: [(&str, &str, &[u8]); 2] = [("a.bin", "application/octet-stream", &bytes), ("b.txt", "text/plain", b"two")];
    let id = t.served.reply_files(&person(1), "", &files, 90_000);
    t.served.advance(600);
    assert_eq!(t.api.file(&id, &sha(&bytes), 300_000).await, Ok(bytes.clone()));
    // cut off at the size asked for, whatever the DAO sends
    assert_eq!(t.api.file(&id, &sha(&bytes), 299_999).await, Err(Error::Refused(No::TooLarge)));
    assert_eq!(t.api.file(&id, &sha(b"none"), 9).await, Err(Error::Refused(No::NotFound)));
    assert_eq!(t.api.file(&id, "../bots", 9).await, Err(Error::Refused(No::NotFound)));
    assert_eq!(t.api.file("0", &sha(b"two"), 9).await, Err(Error::Refused(No::NotFound)));
    t.served.fault(Error::MaybeSent);
    assert_eq!(t.api.file(&id, &sha(b"two"), 9).await, Err(Error::MaybeSent));
    t.served.hold(&person(1), 600);
    assert!(matches!(t.api.file(&id, &sha(b"two"), 9).await, Err(Error::Refused(No::Stopped { stop: Stop::Held { .. } }))));
    let stranger = api(&t.server.origin(), "another key");
    assert_eq!(stranger.file(&id, &sha(b"two"), 9).await, Err(Error::Refused(No::InvalidKey)));
}

#[tokio::test]
async fn an_upload_is_held_for_its_event_up_to_the_size_the_dao_says() {
    let t = Twins::of(admitted(1).await).await;
    assert_eq!(t.api.files_max().await, Ok(65_536));
    assert_eq!(t.api.upload(vec![7; 65_537]).await, Err(Error::Refused(No::TooLarge)));
    assert!(matches!(t.api.upload(Vec::new()).await, Err(Error::Refused(No::Malformed { .. }))));
    t.served.set_files_max(5_000_000);
    assert_eq!(t.api.files_max().await, Ok(5_000_000));
    let bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    let file = File { name: Private::new("a.bin"), mime: Private::new("application/octet-stream"), size: 70_000, sha256: sha(&bytes) };
    let with = |id| {
        let mut e = event(1, id);
        e.files = vec![File { name: file.name.clone(), mime: file.mime.clone(), size: file.size, sha256: file.sha256.clone() }];
        signed(e, 1)
    };
    t.served.limits(&person(1), Limits { open: 5, bytes: 100_000, per_min: 5, per_hour: 20 });
    assert_eq!(t.api.events(vec![with(30)]).await, Ok(vec![EventResult::FileMissing]));
    assert_eq!(t.api.upload(bytes.clone()).await, Ok(()));
    assert_eq!(t.api.events(vec![with(30)]).await, Ok(vec![EventResult::Stored]));
    assert_eq!(t.served.files_of(&person(1)), [("a.bin".to_owned(), bytes.clone())]);
    // after its hour the upload is gone
    t.served.advance(3600);
    assert_eq!(t.api.events(vec![with(31)]).await, Ok(vec![EventResult::FileMissing]));
    // an answer that was lost leaves it unknown
    t.served.fault(Error::MaybeSent);
    assert_eq!(t.api.upload(bytes).await, Err(Error::MaybeSent));
    let stranger = api(&t.server.origin(), "another key");
    assert_eq!(stranger.upload(vec![1]).await, Err(Error::Refused(No::InvalidKey)));
}

#[tokio::test]
async fn another_key_reaches_nothing_and_a_stopped_server_nobody() {
    let t = Twins::of(dao()).await;
    let stranger = api(&t.server.origin(), "another key");
    assert_eq!(stranger.bots().await.map(|_| ()), Err(Error::Refused(No::InvalidKey)));
    assert_eq!(stranger.speaks().await, Err(Error::Refused(No::InvalidKey)));
    assert!(t.served.calls().is_empty());
    let Twins { server, api, .. } = t;
    drop(server);
    // the task ends once this one waits
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(api.bots().await.map(|_| ()), Err(Error::NotSent));
}

fn names(v: &Value) -> BTreeSet<&str> {
    v.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default()
}

/// The client forgives a field that is missing; the bytes have to have them all, and no other.
#[tokio::test]
async fn the_bytes_have_the_fields_of_the_examples() {
    let t = Twins::of(admitted(1).await).await;
    t.both(|d| invite(d, 5, 9_000));
    let id = reply(&t, 1, "x");
    t.both(|d| d.advance(600));
    t.api.report(report(&id, begun(1))).await.expect("begun");
    let examples: Value = serde_json::from_str(include_str!("bridge_calls_v1.json")).expect("examples");
    let calls = examples["calls"].as_array().expect("calls");
    let client = Client::new(&t.server.origin(), Dialer::loopback()).expect("client");
    let bounds = Bounds { connect: Duration::from_secs(5), total: Duration::from_secs(5), reply: 1 << 20 };
    let ask = async |request: Request| match client.exchange(&request.bearer(KEY), bounds).await {
        Outcome::Reply(r) => (r.status, serde_json::from_slice::<Value>(&r.body).expect("json")),
        other => panic!("{other:?}"),
    };
    for (path, row, inner) in [
        ("/v1/bridge/bots".to_owned(), "bots", "invites"),
        (format!("/v1/bridge/customers?bot={BOT}"), "customers", ""),
        (format!("/v1/bridge/actions?bot={BOT}"), "actions", ""),
        (format!("/v1/bridge/actions/{id}"), "", "begun"),
    ] {
        let plain = path.split('?').next().expect("path").replace(&id, &"5".repeat(64));
        let example = &calls.iter().find(|c| c["path"] == plain && c["method"] == "GET").expect("call")["answers"];
        let (status, body) = ask(Request::get(path)).await;
        assert_eq!((status, names(&body)), (200, names(&example[0]["body"])), "{plain}");
        let (told, shown) = if row.is_empty() { (&body, &example[1]["body"]) } else { (&body[row][0], &example[0]["body"][row][0]) };
        assert_eq!(names(told), names(shown), "{plain}");
        let first = |v: &Value| if v[inner].is_array() { v[inner][0].clone() } else { v[inner].clone() };
        assert_eq!(names(&first(told)), names(&first(shown)), "{plain} {inner}");
    }
    for (request, status, word) in [
        (Request::get("/v1/bridge/customers"), 400, "bad_request"),
        (Request::get(format!("/v1/bridge/customers?bot={BOT}&after=x")), 400, "bad_request"),
        (Request::get(format!("/v1/bridge/bots?bot={BOT}")), 400, "bad_request"),
        (Request::post("/v1/bridge/contacts", "{}"), 400, "bad_request"),
        (Request::post("/v1/bridge/events", "no json"), 400, "bad_request"),
        (Request::post("/v1/bridge/contacts", vec![b' '; (256 << 10) + 1]), 413, "too_large"),
        (Request::get("/v1/bridge/none"), 404, "not_found"),
    ] {
        let (told, body) = ask(request).await;
        assert_eq!((told, body["error"].as_str()), (status, Some(word)));
    }
}
