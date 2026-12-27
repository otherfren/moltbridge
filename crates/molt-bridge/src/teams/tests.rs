use std::sync::Mutex as StdMutex;

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::bridge::Dao;
use crate::net::{Client, Dialer};
use crate::store::mode::Access;
use crate::store::{Lineage, Private, Store};
use crate::testing::microsoft::*;

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_OF_DAO: &str = "mrk_0123456789abcdef_first";

struct World {
    microsoft: Microsoft,
    store: Arc<Store>,
    intake: Arc<Intake>,
    at: SocketAddr,
    stop: watch::Sender<bool>,
    said: Arc<StdMutex<Vec<Event>>>,
    run: JoinHandle<Result<(), crate::store::Error>>,
    _dir: tempfile::TempDir,
}

fn code() -> String {
    "ab".repeat(32)
}

async fn world() -> World {
    world_with(|_| {}, Pace::default()).await
}

async fn world_with(before: impl FnOnce(&Microsoft), pace: Pace) -> World {
    let dir = tempfile::tempdir().expect("folder");
    crate::store::create_key_file(&dir.path().join("key")).expect("key file");
    let mut store = Store::create(&dir.path().join("data"), &dir.path().join("key")).expect("store");
    store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    let dao = crate::testing::dao::FakeDao::new(RID, KEY_OF_DAO);
    dao.bot_of("teams", "00000000000000b4", &format!("{TENANT}/{APP}"), [3; 32], KEY_OF_DAO, &store.ensure_machine_key().expect("identity").public());
    dao.invite("00000000000000b4", "00000000000000c4", &Private::new(code()), 4_000_000_000);
    let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
    store.found_bridge(RID, row, Access { key: Private::new(KEY_OF_DAO), credential: Private::new(SECRET) }).expect("founded");
    store.customers_whole().expect("listed");
    let store = Arc::new(store);

    let microsoft = Microsoft::start().await;
    before(&microsoft);
    let client = || Client::new(&microsoft.origin(), Dialer::direct()).expect("client");
    let own = Own::of(&format!("{TENANT}/{APP}")).expect("own");
    let api = Arc::new(Api::new(own.clone(), Private::new(SECRET), client(), client()));
    let said = Arc::new(StdMutex::new(Vec::new()));
    let told = said.clone();
    let intake = Intake::new(own, store.clone(), Keys::new(client(), pace), api, || true, move |e| told.lock().expect("lock").push(e));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let at = listener.local_addr().expect("address");
    let (stop, stopped) = watch::channel(false);
    let running = intake.clone();
    let run = tokio::spawn(async move { running.run(&Listener::tcp(listener).expect("loopback"), &stopped).await });
    World { microsoft, store, intake, at, stop, said, run, _dir: dir }
}

impl World {
    async fn raw(&self, bytes: &[u8]) -> String {
        let mut s = TcpStream::connect(self.at).await.expect("connect");
        let _ = s.write_all(bytes).await;
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(30), s.read_to_end(&mut out)).await.expect("answered");
        String::from_utf8(out).expect("text")
    }

    async fn post(&self, token: &str, body: &str) -> u16 {
        status(&self.raw(&request(token, body)).await)
    }

    async fn genuine(&self, body: &Value) -> u16 {
        self.post(&token(), &body.to_string()).await
    }

    /// Waits until `done`; the time only keeps a failing test from hanging.
    async fn until(&self, done: impl Fn(&World) -> bool) {
        let begun = Instant::now();
        while !done(self) {
            assert!(begun.elapsed() < Duration::from_secs(20), "never came");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn redemptions(&self) -> usize {
        self.store.due(21, "").expect("due").redemptions.len()
    }

    fn waiting(&self) -> usize {
        self.store.unchecked(0).expect("unchecked").len()
    }
}

fn request(token: &str, body: &str) -> Vec<u8> {
    format!("POST {PATH} HTTP/1.1\r\nHost: bot.example.org\r\nContent-Type: application/json; charset=utf-8\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// Every answer is a bare status.
fn status(answer: &str) -> u16 {
    let (head, body) = answer.split_once("\r\n\r\n").expect("an answer");
    let low = head.to_ascii_lowercase();
    assert!(body.is_empty() && !low.contains("server:") && !low.contains("date:"), "{answer}");
    head.split(' ').nth(1).and_then(|s| s.parse().ok()).expect("status")
}

fn text(s: &str) -> Value {
    json!({ "text": s })
}

#[tokio::test]
async fn a_genuine_call_redeems_once_microsoft_knows_the_person() {
    let w = world().await;
    w.microsoft.members(&[(200, colleague(1))]);
    assert_eq!(w.genuine(&activity(1, 100, text(&code()))).await, 200);
    w.until(|w| w.redemptions() == 1).await;
    assert_eq!(w.microsoft.count("GET /amer/v3/conversations/a%3A1/members Bearer access-1"), 1);
    assert_eq!(w.intake.refused(), Refused::default());
    w.stop.send(true).expect("running");
    w.run.await.expect("task").expect("stopped");
}

#[tokio::test]
async fn forged_calls_are_refused_and_leave_nothing() {
    let w = world().await;
    assert_eq!(w.genuine(&activity(1, 99, text("hello"))).await, 200);
    let body = activity(1, 100, text(&code())).to_string();
    let good = &pairs()[0].private;
    let changed = |name: &str, value: Value| {
        let mut c = claims();
        if value.is_null() { c.as_object_mut().expect("claims").remove(name); } else { c[name] = value; }
        signed(&c, KEY, good)
    };
    let now = crate::store::unix_now();
    let none = |kid: &str| format!("{}.{}.", base64url(json!({"alg": "none", "typ": "JWT", "kid": kid}).to_string().as_bytes()), base64url(claims().to_string().as_bytes()));
    let head = Header { kid: Some(KEY.into()), ..Header::new(Algorithm::HS256) };
    let public_as_secret = encode(&head, &claims(), &EncodingKey::from_secret(&pairs()[0].public_der).expect("secret")).expect("token");
    let mut cut = token();
    cut.truncate(cut.rfind('.').expect("signature") + 1);
    for (what, token) in [
        ("nothing", String::new()), ("junk", "a.b.c".into()), ("alg none", none(KEY)), ("the public key as a secret", public_as_secret),
        ("no signature", cut), ("a foreign key", signed(&claims(), KEY, &pairs()[1].private)),
        ("a key not for Teams", signed(&claims(), OTHER, &pairs()[1].private)), ("an unknown key", signed(&claims(), "x", good)),
        ("issuer", changed("iss", json!("https://sts.windows.net/x/"))), ("no issuer", changed("iss", json!(null))),
        ("issuers", changed("iss", json!(["https://api.botframework.com", "x"]))),
        ("audience", changed("aud", json!(TENANT))), ("no audience", changed("aud", json!(null))), ("audiences", changed("aud", json!([APP, "x"]))),
        ("over", changed("exp", json!(now - 400))), ("no end", changed("exp", json!(null))),
        ("not yet", changed("nbf", json!(now + 400))), ("no begin", changed("nbf", json!(null))),
        ("another service", changed("serviceurl", json!("https://smba.trafficmanager.net/emea/"))), ("no service", changed("serviceurl", json!(null))),
    ] {
        assert_eq!(w.post(&token, &body).await, 403, "{what}");
    }
    let evil = "https://smba.trafficmanager.net.evil.example/";
    let vouched = changed("serviceurl", json!(evil));
    assert_eq!(w.post(&vouched, &activity(1, 100, json!({"text": code(), "serviceUrl": evil})).to_string()).await, 403);
    assert_eq!(w.genuine(&activity(1, 100, json!({"text": code(), "channelId": "emulator"}))).await, 403);
    let refused = w.intake.refused();
    assert_eq!((refused.token, refused.tenant), (22, 0));
    for more in [
        json!({"text": code(), "channelData": {"tenant": {"id": APP}}}),
        json!({"text": code(), "conversation": {"conversationType": "groupChat", "id": "19:x"}}),
        json!({"text": code(), "from": {"name": "Ada"}}),
    ] {
        assert_eq!(w.genuine(&activity(1, 100, more)).await, 200);
    }
    assert_eq!(w.intake.refused().tenant, 3);
    assert_eq!((w.waiting(), w.redemptions()), (0, 0));
    // the key list and nothing else was asked for, and once
    assert_eq!(w.microsoft.state().seen.len(), 1);
    // one line for all of them
    let said = w.said.lock().expect("lock").iter().filter(|e| matches!(e, Event::Refused(_))).count();
    assert_eq!(said, 1);
}

#[tokio::test]
async fn a_clock_may_be_five_minutes_off() {
    let w = world().await;
    let now = crate::store::unix_now();
    for (nbf, exp) in [(now + 240, now + 3600), (now - 3600, now - 240)] {
        let mut c = claims();
        (c["nbf"], c["exp"]) = (json!(nbf), json!(exp));
        // written as in Microsoft's description
        c["serviceUrl"] = c.as_object_mut().expect("claims").remove("serviceurl").expect("service");
        assert_eq!(w.post(&signed(&c, KEY, &pairs()[0].private), &activity(1, 1, text("x")).to_string()).await, 200);
    }
}

#[tokio::test]
async fn an_unknown_key_causes_one_fetch_in_a_while() {
    let rest = Duration::from_millis(400);
    let w = world_with(|_| {}, Pace { rest, ..Pace::default() }).await;
    let unknown = |n: usize| signed(&claims(), &format!("unknown-{n}"), &pairs()[1].private);
    w.until(|w| w.microsoft.count("GET /v1") == 1).await;
    tokio::time::sleep(rest + rest / 4).await;
    let begun = Instant::now();
    for n in 0..20 {
        assert_eq!(w.post(&unknown(n), "{}").await, 403);
    }
    let most = 2 + begun.elapsed().as_millis() / rest.as_millis();
    let fetched = w.microsoft.count("GET /v1") as u128;
    assert!((2..=most).contains(&fetched) && fetched < 20, "{fetched} of {most}");
}

#[tokio::test]
async fn a_wish_for_keys_is_not_lost_when_the_last_fetch_took_long() {
    let slow = |m: &Microsoft| m.state().slow = ("/keys", Duration::from_millis(600));
    let w = world_with(slow, Pace { rest: Duration::from_millis(1000), ..Pace::default() }).await;
    w.until(|w| w.microsoft.count("GET /v1") == 1).await;
    // a second after the fetch began, less than a second after it ended
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(w.post(&signed(&claims(), "new", &pairs()[1].private), "{}").await, 403);
}

#[tokio::test]
async fn callers_with_unknown_keys_do_not_fill_the_listener() {
    let rest = Duration::from_millis(100);
    let w = world_with(|_| {}, Pace { rest, ..Pace::default() }).await;
    assert_eq!(w.genuine(&activity(1, 1, text("x"))).await, 200);
    w.microsoft.state().slow = ("/keys", Duration::from_secs(5));
    tokio::time::sleep(rest * 2).await;
    let mut held = Vec::new();
    for n in 0..40 {
        let mut s = TcpStream::connect(w.at).await.expect("connect");
        let _ = s.write_all(&request(&signed(&claims(), &format!("unknown-{n}"), &pairs()[1].private), "{}")).await;
        held.push(s);
    }
    tokio::time::sleep(rest * 5).await;
    let begun = Instant::now();
    assert_eq!(w.genuine(&activity(1, 2, text("x"))).await, 200);
    assert!(begun.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn one_chat_microsoft_is_slow_with_does_not_keep_the_others_waiting() {
    let w = world().await;
    w.microsoft.members(&[(200, colleague(2))]);
    w.microsoft.state().slow = ("a%3A1/members", Duration::from_secs(40));
    for who in [1, 2] {
        assert_eq!(w.genuine(&activity(who, 100, text(&code()))).await, 200);
    }
    w.until(|w| w.redemptions() == 1).await;
}

#[tokio::test]
async fn a_failing_key_host_is_left_alone_for_a_while() {
    let failing = |m: &Microsoft| {
        m.state().keyless = true;
        m.state().slow = ("/keys", Duration::from_secs(1));
    };
    let w = world_with(failing, Pace { rest: Duration::from_secs(5), ..Pace::default() }).await;
    tokio::time::sleep(Duration::from_millis(5500)).await;
    let fetched = w.microsoft.count("GET /v1");
    assert!((2..=3).contains(&fetched), "{fetched}");
}

#[tokio::test]
async fn a_list_lost_while_a_call_is_read_lets_no_customer_look_like_a_stranger() {
    let w = world().await;
    let call = request(&token(), &activity(1, 1, text("x")).to_string());
    let mut s = TcpStream::connect(w.at).await.expect("connect");
    s.write_all(&call[..call.len() - 1]).await.expect("begun");
    // the listener is past its first look at the list
    tokio::time::sleep(Duration::from_millis(500)).await;
    w.store.unlisted("test");
    s.write_all(&call[call.len() - 1..]).await.expect("ended");
    let mut out = String::new();
    s.read_to_string(&mut out).await.expect("answer");
    assert_eq!(status(&out), 503);
}

/// Person `who` in the chat `id`, with the message number `n`.
fn from(who: u8, n: u64, id: &str, words: &str) -> Value {
    activity(who, n, json!({"text": words, "conversation": {"conversationType": "personal", "id": id}}))
}

/// Person 1 as a customer of the DAO's list, whose chat nobody knows yet: the context and the customer id.
fn listed(w: &World) -> (String, String) {
    let context = format!("{TENANT}/{}", person(1));
    let cid = crate::bridge::context_id(&[3; 32], "teams", &format!("{TENANT}/{APP}"), &context);
    let customer = crate::bridge::customer_id("00000000000000b4", &cid);
    let row = crate::bridge::CustomerRow {
        customer: customer.clone(), context_id: Some(cid), context: None, generation: 1, state: crate::bridge::CustomerState::Active, held_until: None,
    };
    assert_eq!(w.store.take_customers(&[row]).expect("listed"), 0);
    (context, customer)
}

const SOON: Duration = Duration::from_millis(500);

#[tokio::test]
async fn one_person_costs_a_few_questions_in_five_minutes_and_no_more() {
    let w = world().await;
    w.microsoft.members(&[(200, guest(1))]);
    // the same chat again, then others
    for (n, id, asked) in [(0, "a:0", 1), (1, "a:0", 1), (2, "a:2", 2), (3, "a:3", 3), (4, "a:4", 3), (5, "a:5", 3)] {
        assert_eq!(w.genuine(&from(1, 100 + n, id, &code())).await, 200);
        w.until(|w| w.microsoft.count("GET /amer") >= asked).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(w.microsoft.count("GET /amer"), asked, "{id}");
    }
    // a customer too, and nobody else has to wait
    listed(&w);
    w.microsoft.members(&[(200, colleague(2))]);
    w.genuine(&from(2, 200, "a:other", &code())).await;
    w.until(|w| w.redemptions() == 1).await;
    for n in 0..20 {
        w.genuine(&from(1, 300 + n, &format!("a:x{n}"), "words")).await;
    }
    tokio::time::sleep(SOON).await;
    assert_eq!(w.microsoft.count("GET /amer"), 4);
}

#[tokio::test]
async fn a_false_chat_does_not_hold_up_the_real_one() {
    let w = world().await;
    w.microsoft.members(&[(200, colleague(9)), (200, colleague(1))]);
    w.genuine(&from(1, 5, "a:false", &code())).await;
    w.until(|w| w.intake.refused().guest == 1).await;
    w.genuine(&from(1, 6, "a:1", &code())).await;
    w.until(|w| w.redemptions() == 1).await;
}

#[tokio::test]
async fn when_microsoft_wants_a_pause_nobody_is_asked_about() {
    let w = world().await;
    w.microsoft.members(&[(429, json!({})), (200, colleague(2))]);
    w.microsoft.state().wait = Some(2);
    w.genuine(&activity(1, 100, text(&code()))).await;
    w.until(|w| w.microsoft.count("GET /amer") == 1).await;
    let begun = Instant::now();
    for n in 0..5 {
        w.genuine(&activity(2, 101 + n, text(&code()))).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(w.microsoft.count("GET /amer"), 1);
    // and goes on when the time is over
    w.until(|w| w.redemptions() == 1).await;
    assert!((1800..5000).contains(&begun.elapsed().as_millis()), "{:?}", begun.elapsed());
}

#[tokio::test]
async fn whom_microsoft_wants_a_pause_for_does_not_stand_before_the_others() {
    // two people, in either order of the store
    for (first, second) in [(1, 2), (2, 1)] {
        let w = world().await;
        w.microsoft.members(&[(429, json!({})), (200, colleague(second))]);
        w.microsoft.state().wait = Some(1);
        w.genuine(&activity(first, 100, text(&code()))).await;
        w.until(|w| w.microsoft.count("GET /amer") == 1).await;
        w.genuine(&activity(second, 101, text(&code()))).await;
        w.until(|w| w.redemptions() == 1).await;
        assert_eq!((w.waiting(), w.microsoft.count("GET /amer")), (1, 2));
    }
    // two chats of one customer
    let w = world().await;
    let (_, customer) = listed(&w);
    w.microsoft.members(&[(429, json!({})), (200, colleague(1))]);
    w.microsoft.state().wait = Some(1);
    w.genuine(&from(1, 1, "a:x", "words")).await;
    w.until(|w| w.microsoft.count("GET /amer") == 1).await;
    w.genuine(&from(1, 2, "a:1", "words")).await;
    w.until(|w| w.store.place_of(&customer).expect("store").is_some()).await;
    assert_eq!(w.store.place_of(&customer).expect("store").expect("chat").conversation.expose(), "a:1");
}

#[tokio::test]
async fn a_chat_that_brought_a_pause_makes_room_too() {
    let w = world().await;
    listed(&w);
    w.microsoft.members(&[(429, json!({}))]);
    w.microsoft.state().wait = Some(60);
    for (n, id) in [(1, "a:x1"), (2, "a:x2"), (3, "a:x3"), (4, "a:1")] {
        w.genuine(&from(1, n, id, "words")).await;
        w.until(|w| w.said.lock().expect("lock").iter().any(|e| matches!(e, Event::Unasked(_)))).await;
    }
    let open: Vec<_> = w.store.unchecked(0).expect("open").iter().map(|u| u.place.conversation.expose().to_owned()).collect();
    assert_eq!(open, ["a:x2", "a:x3", "a:1"]);
}

#[tokio::test]
async fn chats_that_are_not_theirs_leave_room_for_the_real_one() {
    for status in [400, 403, 404, 500] {
        let w = world().await;
        let (context, customer) = listed(&w);
        w.microsoft.members(&[(status, json!({})), (status, json!({})), (200, colleague(1))]);
        for (n, id) in [(1, "a:x1"), (2, "a:x2"), (3, "a:1")] {
            w.genuine(&from(1, n, id, "words")).await;
            w.until(|w| w.microsoft.count("GET /amer") == n as usize).await;
        }
        w.until(|w| w.store.place_of(&customer).expect("store").is_some_and(|p| p.conversation.expose() == "a:1")).await;
        assert_eq!(w.store.chat_in_check(&context).expect("store"), status == 500, "{status}");
    }
}

#[tokio::test]
async fn a_chat_nobody_answered_on_makes_room_for_a_new_one() {
    let w = world().await;
    let (_, customer) = listed(&w);
    w.microsoft.members(&[(500, json!({}))]);
    for n in 1..4 {
        w.genuine(&from(1, n, &format!("a:x{n}"), "words")).await;
        w.until(|w| w.said.lock().expect("lock").iter().filter(|e| matches!(e, Event::Unasked(_))).count() == n as usize).await;
    }
    w.genuine(&from(1, 4, "a:1", "words")).await;
    let open: Vec<_> = w.store.unchecked(0).expect("open").iter().map(|u| u.place.conversation.expose().to_owned()).collect();
    assert_eq!(open, ["a:x2", "a:x3", "a:1"]);
    assert_eq!((w.store.due(21, "").expect("due").dropped, w.store.place_of(&customer).expect("store").is_none()), (1, true));
}

#[tokio::test]
async fn a_chat_of_several_is_nobodys_own() {
    let w = world().await;
    let (context, customer) = listed(&w);
    let mut both = colleague(9);
    both.as_array_mut().expect("list").extend(colleague(1).as_array().expect("list").clone());
    w.microsoft.members(&[(200, both)]);
    w.genuine(&from(1, 1, "19:group@thread.v2", "words")).await;
    w.until(|w| !w.store.chat_in_check(&context).expect("store")).await;
    assert!(w.store.place_of(&customer).expect("store").is_none());
}

#[tokio::test]
async fn a_customers_other_chat_is_asked_about() {
    let w = world().await;
    w.microsoft.members(&[(200, colleague(1)), (404, json!({})), (200, colleague(1))]);
    w.genuine(&activity(1, 100, text(&code()))).await;
    w.until(|w| w.redemptions() == 1).await;
    let r = w.store.due(21, "").expect("due").redemptions.remove(0);
    w.store.redemption_answer(r.context.expose(), &r.op, crate::bridge::AdmissionState::Admitted { generation: 1 }).expect("admitted");
    let chat = |w: &World| w.store.place_of(&w.store.due(21, "").expect("due").contacts[0].customer).expect("store").expect("chat").conversation.expose().to_owned();
    for (n, id, after) in [(101, "a:false", "a:1"), (102, "a:new", "a:new")] {
        let from = json!({"text": "words", "conversation": {"conversationType": "personal", "id": id}});
        assert_eq!(w.genuine(&activity(1, n, from)).await, 200);
        w.until(|w| !w.store.chat_in_check(r.context.expose()).expect("store")).await;
        assert_eq!(chat(&w), after);
    }
    let due = w.store.due(21, "").expect("due");
    assert_eq!((due.dropped, due.events.len()), (1, 1));
}

#[tokio::test]
async fn an_answer_about_the_first_chat_does_not_hold_up_the_second() {
    let w = world().await;
    w.microsoft.members(&[(200, json!([])), (200, colleague(1))]);
    w.microsoft.state().slow = ("a%3A1/members", Duration::from_secs(1));
    w.genuine(&activity(1, 100, text(&code()))).await;
    w.until(|w| w.microsoft.count("GET /amer") == 1).await;
    let from = json!({"text": code(), "conversation": {"conversationType": "personal", "id": "a:new"}});
    assert_eq!(w.genuine(&activity(1, 101, from)).await, 200);
    w.until(|w| w.redemptions() == 1).await;
}

#[tokio::test]
async fn without_a_key_list_the_call_is_to_come_again() {
    let w = world_with(|m| m.state().keyless = true, Pace { rest: Duration::from_millis(100), ..Pace::default() }).await;
    let call = activity(1, 100, text("x"));
    assert_eq!(w.genuine(&call).await, 503);
    w.microsoft.state().keyless = false;
    w.until(|w| w.said.lock().expect("lock").contains(&Event::Keys { fetched: true })).await;
    assert_eq!(w.genuine(&call).await, 200);
}

#[tokio::test]
async fn a_guest_stays_out_and_the_code_stays_good() {
    let w = world().await;
    w.microsoft.members(&[(200, guest(1)), (200, colleague(2))]);
    w.genuine(&activity(1, 100, text(&code()))).await;
    w.until(|w| w.intake.refused().guest == 1).await;
    assert_eq!((w.waiting(), w.redemptions()), (0, 0));
    w.genuine(&activity(2, 101, text(&code()))).await;
    w.until(|w| w.redemptions() == 1).await;
}

#[tokio::test]
async fn whom_microsoft_does_not_name_waits() {
    let w = world().await;
    w.microsoft.members(&[(503, json!({})), (200, colleague(2))]);
    w.genuine(&activity(1, 100, text(&code()))).await;
    w.until(|w| w.said.lock().expect("lock").contains(&Event::Unasked(Fault::Status(503, None)))).await;
    assert_eq!((w.waiting(), w.redemptions(), w.intake.refused().guest), (1, 0, 0));
    // another one is asked about at once, and the first not yet again
    w.genuine(&activity(2, 101, text(&code()))).await;
    w.until(|w| w.redemptions() == 1).await;
    assert_eq!((w.waiting(), w.microsoft.count("GET /amer")), (1, 2));
}

#[tokio::test]
async fn a_token_that_ran_out_early_is_replaced_once() {
    let m = Microsoft::start().await;
    let client = || Client::new(&m.origin(), Dialer::direct()).expect("client");
    let own = Own::of(&format!("{TENANT}/{APP}")).expect("own");
    let api = Api::new(own.clone(), Private::new(SECRET), client(), client());
    let place = crate::bridge::Place { conversation: Private::new("a:1"), service: Private::new(SERVICE) };
    m.members(&[(200, colleague(1))]);
    api.members(&place).await.expect("members");
    // somebody else fetched one, which ended ours
    let other = Api::new(own.clone(), Private::new(SECRET), client(), client());
    other.members(&place).await.expect("members");
    api.members(&place).await.expect("a new token");
    assert_eq!(m.count("POST"), 3);
    m.members(&[(401, json!({}))]);
    assert_eq!(api.members(&place).await, Err(Fault::Status(401, None)));
    api.renew_secret(Private::new("wrong"));
    assert_eq!(api.members(&place).await, Err(Fault::Secret));
    let elsewhere = crate::bridge::Place { service: Private::new("https://smba.trafficmanager.net.evil.example/"), ..place };
    let before = m.state().seen.len();
    assert_eq!(api.members(&elsewhere).await, Err(Fault::Net));
    assert_eq!(m.state().seen.len(), before);
}

#[tokio::test]
async fn only_microsofts_form_is_read() {
    let w = world().await;
    let (token, body) = (token(), activity(1, 1, text("x")).to_string());
    let good = String::from_utf8(request(&token, &body)).expect("text");
    assert_eq!(status(&w.raw(good.as_bytes()).await), 200);
    for (from, to) in [
        ("POST ", "PUT "), ("POST ", "GET "), (PATH, "/api/messages/"), (PATH, "//api/messages"), (PATH, "/api/%6dessages"),
        (PATH, "/API/messages"), (PATH, "/api/messages?x"), (PATH, "/"), (PATH, "http://bot.example.org/api/messages"),
        ("application/json; charset=utf-8", "text/plain"), ("Content-Type", "X-Type"), ("Authorization", "X-Authorization"),
        ("Bearer ", "Basic "), ("Host:", "Authorization: Bearer x\r\nHost:"), ("Host:", "Content-Type: application/json\r\nHost:"),
    ] {
        let bad = good.replacen(from, to, 1);
        assert_ne!(bad, good);
        assert_eq!(status(&w.raw(bad.as_bytes()).await), 403, "{from} {to}");
    }
    let sized = |n: usize| {
        let mut c = claims();
        c["more"] = json!("a".repeat(n));
        signed(&c, KEY, &pairs()[0].private)
    };
    let (short, long) = (sized(5000), sized(6000));
    assert!(short.len() <= 8 << 10 && long.len() > 8 << 10);
    assert_eq!((w.post(&short, &body).await, w.post(&long, &body).await), (200, 403));
    for lines in [format!("X-A: {}\r\n", "a".repeat(20 << 10)), "X-A: b\r\n".repeat(70)] {
        let bad = good.replacen("Host:", &format!("{lines}Host:"), 1);
        assert_eq!(status(&w.raw(bad.as_bytes()).await), 431);
    }
}

#[tokio::test]
async fn a_body_is_counted_while_it_is_read() {
    let w = world().await;
    let (token, body) = (token(), activity(1, 1, text("x")).to_string());
    let filled = |n: usize| format!("{body}{}", " ".repeat(n - body.len()));
    assert_eq!(w.post(&token, &filled(256 << 10)).await, 200);
    assert_eq!(w.post(&token, &filled((256 << 10) + 1)).await, 403);
    let head = format!("POST {PATH} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: chunked\r\n\r\n");
    let chunked = |n: usize| format!("{head}{n:x}\r\n{}\r\n0\r\n\r\n", filled(n));
    assert_eq!(status(&w.raw(chunked(256 << 10).as_bytes()).await), 200);
    // no end is ever sent
    let endless = format!("{head}{}", format!("1000\r\n{}\r\n", " ".repeat(4096)).repeat(65));
    assert_eq!(status(&w.raw(endless.as_bytes()).await), 403);
    for broken in ["{", "[]", "", &"[".repeat(200_000), &"{\"a\":".repeat(40_000)] {
        assert_eq!(w.post(&token, broken).await, 403);
    }
}

/// How long as many connections as are taken at once, which begin with `first` and fall silent, keep a genuine call waiting.
async fn kept_out(first: &[u8]) -> Duration {
    let w = world().await;
    let call = activity(1, 1, text("x")).to_string();
    assert_eq!(w.post(&token(), &call).await, 200);
    let begun = Instant::now();
    let mut slow = Vec::new();
    for _ in 0..32 {
        let mut s = TcpStream::connect(w.at).await.expect("connect");
        let _ = s.write_all(first).await;
        slow.push(s);
    }
    // it waits its turn, it is not turned away
    assert_eq!(w.post(&token(), &call).await, 200);
    begun.elapsed()
}

#[tokio::test]
async fn slow_headers_are_cut_off_after_five_seconds() {
    let took = kept_out(b"POST /api/mess").await;
    assert!((4..9).contains(&took.as_secs()), "{took:?}");
}

#[tokio::test]
async fn slow_bodies_are_cut_off_after_ten_seconds() {
    let head = format!("POST {PATH} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nAuthorization: Bearer {}\r\nContent-Length: 9\r\n\r\n{{", token());
    let took = kept_out(head.as_bytes()).await;
    assert!((9..14).contains(&took.as_secs()), "{took:?}");
}

/// 500 a second for five seconds, each with a real key id, so that each costs a check of its signature.
#[tokio::test]
async fn worthless_tokens_do_not_keep_genuine_calls_out() {
    use std::io::{Read, Write};
    let w = world().await;
    assert_eq!(w.genuine(&activity(1, 1, text("x"))).await, 200);
    let bytes = request(&signed(&claims(), KEY, &pairs()[1].private), "{}");
    let (at, begun, length) = (w.at, Instant::now(), Duration::from_secs(5));
    let senders: Vec<_> = (0..20u32).map(|n| {
        let bytes = bytes.clone();
        std::thread::spawn(move || {
            let mut refused = 0;
            for turn in 0.. {
                let due = Duration::from_millis(40) * turn + Duration::from_millis(2) * n;
                if due >= length { break; }
                std::thread::sleep(due.saturating_sub(begun.elapsed()));
                let mut s = std::net::TcpStream::connect(at).expect("connect");
                let _ = s.write_all(&bytes);
                let mut out = Vec::new();
                let _ = s.read_to_end(&mut out);
                refused += usize::from(out.starts_with(b"HTTP/1.1 403"));
            }
            refused
        })
    }).collect();
    let (mut genuine, mut slowest) = (0, Duration::ZERO);
    while begun.elapsed() < length {
        let sent = Instant::now();
        assert_eq!(w.genuine(&activity(1, 2 + genuine, text("x"))).await, 200, "call {genuine}");
        slowest = slowest.max(sent.elapsed());
        genuine += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let refused: usize = tokio::task::spawn_blocking(|| senders.into_iter().map(|t| t.join().expect("sender")).sum()).await.expect("senders");
    println!("refused {refused} in {:?}, genuine {genuine}, slowest {slowest:?}", begun.elapsed());
    // far more than the limit of genuine calls lets through
    assert!(refused > 1000 && genuine > 10 && slowest < Duration::from_secs(2), "{refused} {genuine} {slowest:?}");
}

#[tokio::test]
async fn more_calls_than_the_rate_are_to_come_again() {
    let w = world().await;
    let token = token();
    assert_eq!(w.post(&token, "{}").await, 403);
    let mut all = std::collections::BTreeMap::new();
    let begun = Instant::now();
    let mut n = 0;
    while !all.contains_key(&503) && n < 2000 {
        *all.entry(w.post(&token, "{}").await).or_insert(0) += 1;
        n += 1;
    }
    let most = 100 + (begun.elapsed().as_secs_f64() * 50.0) as usize + 1;
    assert!(all.get(&403).is_some_and(|taken| (99..=most).contains(taken)), "{all:?}");
    assert!(all.contains_key(&503), "{all:?}");
}

#[tokio::test]
async fn a_socket_file_takes_calls_too_and_an_open_address_does_not() {
    let w = world().await;
    let path = w._dir.path().join("teams.sock");
    let listener = tokio::net::UnixListener::bind(&path).expect("bind");
    let (_keep, stop) = watch::channel(false);
    let intake = w.intake.clone();
    let run = tokio::spawn(async move { intake.run(&Listener::Unix(&listener), &stop).await });
    let mut s = tokio::net::UnixStream::connect(&path).await.expect("connect");
    s.write_all(&request(&token(), &activity(1, 1, text("x")).to_string())).await.expect("write");
    let mut out = String::new();
    s.read_to_string(&mut out).await.expect("read");
    assert_eq!(status(&out), 200);
    run.abort();
    assert!(Listener::tcp(TcpListener::bind("0.0.0.0:0").await.expect("bind")).is_err());
}

#[tokio::test]
async fn before_the_dao_named_its_customers_a_call_is_to_come_again() {
    let w = world().await;
    w.store.unlisted("another machine");
    assert_eq!(w.genuine(&activity(1, 1, text("x"))).await, 503);
}

/// `CADDY` is the program; it writes only below a folder of its own.
#[tokio::test]
#[ignore = "needs Caddy 2.11 and curl"]
async fn the_example_for_caddy_passes_genuine_calls_and_nothing_else() {
    let w = world().await;
    let dir = tempfile::tempdir().expect("folder");
    let port = std::net::TcpListener::bind("127.0.0.1:0").expect("port").local_addr().expect("address").port();
    let example = include_str!("../../../../scripts/teams.Caddyfile");
    let changed = example
        .replacen("\n{\n", &format!("\n{{\n\tadmin off\n\tskip_install_trust\n\tauto_https disable_redirects\n\tstorage file_system {}\n", dir.path().join("store").display()), 1)
        .replace("bot.example.org {", &format!("https://localhost:{port} {{\n\tbind 127.0.0.1\n\ttls internal"))
        .replace("unix//run/molt-bridge/teams.sock", &w.at.to_string());
    assert!(changed.contains("tls internal") && changed.contains(&w.at.to_string()) && changed.contains("admin off"));
    let config = dir.path().join("Caddyfile");
    std::fs::write(&config, changed).expect("config");
    let mut caddy = std::process::Command::new(std::env::var("CADDY").expect("CADDY"));
    caddy.args(["run", "--adapter", "caddyfile", "--config"]).arg(&config).stderr(std::process::Stdio::null());
    for name in ["HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"] { caddy.env(name, dir.path()); }
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _running = Running(caddy.spawn().expect("caddy"));
    let body = dir.path().join("body");
    let curl = |method: &str, path: &str, token: &str, sent: &str, more: &[&str]| {
        std::fs::write(&body, sent).expect("body");
        let mut c = std::process::Command::new("curl");
        c.args(["-sk", "--max-time", "20", "--path-as-is", "-i", "-X", method, "-H", "Content-Type: application/json", "-H"])
            .arg(format!("Authorization: Bearer {token}")).arg("--data-binary").arg(format!("@{}", body.display())).args(more)
            .arg(format!("https://localhost:{port}{path}"));
        async move {
            // beside the bridge, which runs on this thread
            let out = tokio::task::spawn_blocking(move || c.output()).await.expect("thread").expect("curl");
            let text = String::from_utf8(out.stdout).expect("text");
            let Some((head, rest)) = text.split_once("\r\n\r\n") else { return 0 };
            let low = head.to_ascii_lowercase();
            assert!(rest.is_empty() && !low.contains("server:") && !low.contains("via:"), "{text}");
            head.split(' ').nth(1).expect("status").parse::<u16>().expect("number")
        }
    };
    let call = activity(1, 1, text("x")).to_string();
    // it makes its certificate first
    let begun = Instant::now();
    while curl("GET", "/", "x", "", &[]).await == 0 {
        assert!(begun.elapsed() < Duration::from_secs(20), "Caddy never answered");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let genuine = |more: &[&str]| curl("POST", PATH, &token(), &call, more);
    assert_eq!(genuine(&[]).await, 200);
    assert_eq!(genuine(&["-H", "Transfer-Encoding: chunked"]).await, 200);
    assert_eq!(genuine(&["--http1.1"]).await, 200);
    assert_eq!(curl("POST", PATH, "x", &call, &[]).await, 403);
    // the bridge's own answer: Caddy lets these pass
    for path in ["//api/messages", "/API/messages", "/api/%6dessages"] {
        assert_eq!(curl("POST", path, &token(), &call, &[]).await, 403, "{path}");
    }
    let before = w.intake.refused().token;
    for (method, path) in [("PUT", PATH), ("GET", PATH), ("POST", "/api/messages/"), ("POST", "/")] {
        assert_eq!(curl(method, path, &token(), &call, &[]).await, 404, "{method} {path}");
    }
    assert_eq!(w.intake.refused().token, before, "not passed on");
    let filled = |n: usize| format!("{call}{}", " ".repeat(n - call.len()));
    assert_eq!(curl("POST", PATH, &token(), &filled(256 << 10), &[]).await, 200);
    assert_eq!(curl("POST", PATH, &token(), &filled((256 << 10) + 1), &[]).await, 413);
    w.stop.send(true).expect("running");
    w.run.await.expect("task").expect("stopped");
    assert_eq!(curl("POST", PATH, &token(), &call, &[]).await, 502);
}
