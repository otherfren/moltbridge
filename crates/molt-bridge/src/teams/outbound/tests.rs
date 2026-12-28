use std::cell::Cell;
use std::future::Future as _;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::task::Poll;

use serde_json::{json, Value};

use super::*;
use crate::bridge::{self as b, Dao as _, DeliveryState as D, Mark};
use crate::flow::bridge::{Calls, Connector as _, Halt, Piece, Rounds, Sent, LEAVE};
use crate::net::{Client, Dialer};
use crate::store::mode::Access;
use crate::store::{create_key_file, Killed, Lineage};
use crate::teams::{read, Own, Read};
use crate::testing::dao::{Call, FakeDao};
use crate::testing::microsoft::{self as ms, Microsoft, Post, APP, SERVICE, TENANT};

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOT: &str = "00000000000000b4";
const API: &str = "mrk_0123456789abcdef_first";

/// A Teams bot's machine with one customer, its DAO and Microsoft.
struct Desk {
    tmp: tempfile::TempDir,
    store: Option<Arc<Store>>,
    dao: FakeDao,
    microsoft: Microsoft,
    ada: String,
    now: Cell<u64>,
    secret: &'static str,
}

fn context() -> String {
    format!("{TENANT}/{}", ms::person(1))
}

fn say(status: u16, code: &str) -> Post {
    Post::Say(status, None, json!({"error": {"code": code, "message": "in words"}}).to_string())
}

impl Desk {
    async fn new() -> Desk {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        let mut store = Store::create(&data, &key).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let (dao, account, code) = (FakeDao::new(RID, API), format!("{TENANT}/{APP}"), "ab".repeat(32));
        dao.bot_of("teams", BOT, &account, [3; 32], API, &store.ensure_machine_key().expect("identity").public());
        dao.invite(BOT, "00000000000000c4", &Private::new(&code), 4_000_000_000);
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        store.found_bridge(RID, row, Access { key: Private::new(API), credential: Private::new(ms::SECRET) }).expect("bridge");
        let desk = Desk {
            tmp, store: Some(Arc::new(store)), dao, microsoft: Microsoft::start().await, ada: String::new(), now: Cell::new(0), secret: ms::SECRET,
        };
        // the call below is of the first day of 2023
        desk.pass(1_672_600_000);
        let connector = desk.connector();
        desk.rounds(&connector, 1, 60).await;
        let call = ms::activity(1, 1, json!({ "text": code })).to_string();
        let Read::Step(step) = read(call.as_bytes(), SERVICE, &Own::of(&account).expect("own")) else { panic!("a step") };
        desk.store().bridge_intake(Mark::Teams, &[step]).expect("intake");
        desk.rounds(&connector, 2, 60).await;
        let guests = desk.store().unchecked(desk.now.get()).expect("unchecked");
        assert_eq!(guests.len(), 1, "the code fitted");
        for who in guests {
            let colleague = Some((Private::new("Ada Example"), Private::new("ada@example.org")));
            assert!(desk.store().checked(&who, colleague, desk.now.get()).expect("checked"));
        }
        desk.rounds(&connector, 2, 60).await;
        assert_eq!(desk.dao.pending(BOT).len(), 1, "the DAO heard of it");
        desk.dao.pending(BOT).iter().for_each(|op| desk.dao.admit(BOT, op));
        desk.rounds(&connector, 4, 700).await;
        drop(connector);
        let row = desk.store().bridge().expect("bridge");
        let ada = b::customer_id(&row.row.bot, &b::context_id(&[3; 32], "teams", &account, &context()));
        assert!(desk.store().place_of(&ada).expect("place").is_some());
        Desk { ada, ..desk }
    }

    fn store(&self) -> &Arc<Store> {
        self.store.as_ref().expect("open")
    }

    fn at(&self, origin: &str) -> Connector {
        let client = |origin: &str| Client::new(origin, Dialer::direct()).expect("client");
        let own = Own::of(&format!("{TENANT}/{APP}")).expect("own");
        let api = Api::new(own, Private::new(self.secret), client(&self.microsoft.origin()), client(origin));
        Connector::new(self.store().clone(), Arc::new(api))
    }

    fn connector(&self) -> Connector {
        self.at(&self.microsoft.origin())
    }

    fn pass(&self, secs: u64) {
        self.dao.advance(secs);
        self.now.set(self.now.get() + secs);
    }

    fn reply(&self, text: &str, files: &[(&str, &str, &[u8])]) -> String {
        let id = self.dao.reply_files(&self.ada, text, files, self.now.get() + 100_000);
        self.pass(700);
        id
    }

    async fn rounds(&self, connector: &Connector, n: usize, secs: u64) {
        let mut r = Rounds::new(&self.dao, connector, self.store()).expect("rounds");
        for _ in 0..n {
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            for halt in [
                r.sync(&mut calls, &mut |_| {}).await.err(),
                r.round(self.now.get(), &mut calls, &mut |_| {}).await.err(),
            ] {
                assert!(!matches!(halt, Some(Halt::Store(_))), "{halt:?}");
            }
            self.pass(secs);
        }
    }

    async fn state(&self, id: &str) -> D {
        self.dao.action(id).await.expect("action").state
    }

    async fn reasons(&self, id: &str) -> Vec<Option<String>> {
        self.dao.action(id).await.expect("action").results.values().map(|r| match r {
            b::PartResult::Refused { reason, .. } => Some(reason.expose().to_owned()),
            _ => None,
        }).collect()
    }

    fn waits(&self) -> Option<&'static str> {
        self.store().seen(self.now.get()).waits
    }

    fn then(&self, posts: impl IntoIterator<Item = Post>) {
        self.microsoft.state().posts.extend(posts);
    }

    fn posted(&self) -> Vec<(String, Value)> {
        self.microsoft.state().posted.clone()
    }

    fn tokens(&self) -> usize {
        self.microsoft.count("POST /1111")
    }

    fn piece(&self, piece: Piece) -> Attempt {
        Attempt { action: "a".into(), part: 0, context: Private::new(context()), answers: None, piece, by: std::time::Instant::now() + LEAVE }
    }

    /// One message, without a DAO.
    async fn send(&self, connector: &Connector) -> Sent {
        let ready = connector.ready(self.piece(Piece::Text(Private::new("On its way.")))).unwrap_or_else(|no| panic!("{no:?}"));
        connector.send(ready, &Stopping::default()).await
    }
}

#[tokio::test]
async fn a_voted_reply_reaches_the_chat_in_parts_and_the_first_one_answers() {
    let d = Desk::new().await;
    // a rocket is two units
    let id = d.reply(&"\u{1f680}".repeat(10_001), &[]);
    d.dao.answers(&id, &["m:1600000000001", "e:1600000000002:1600000000003"]);
    d.rounds(&d.connector(), 4, 60).await;
    assert_eq!(d.state(&id).await, D::Done);
    let message = |n: usize| json!({"type": "message", "textFormat": "plain", "text": "\u{1f680}".repeat(n)});
    let mut first = message(10_000);
    first["replyToId"] = "1600000000002".into();
    assert_eq!(d.posted(), [("a%3A1".to_owned(), first), ("a%3A1".to_owned(), message(1))]);
    let told = d.dao.action(&id).await.expect("action");
    assert!(matches!(&told.results[&1], b::PartResult::Accepted { reference } if reference == "1600000000002"));
    assert_eq!(d.tokens(), 1, "one token for both");
    assert!(!d.dao.broken());
}

#[tokio::test]
async fn every_answer_has_its_meaning() {
    let d = Desk::new().await;
    let refused = |reason, left| Sent::Refused { reason, left };
    let uncertain = Sent::Uncertain { reason: UNSURE };
    let id = |id: &str| json!({ "id": id }).to_string();
    let table = [
        (Post::Say(200, None, id("16")), Sent::Accepted { reference: "16".into() }),
        (Post::Say(201, None, id("1:x-y")), Sent::Accepted { reference: "1:x-y".into() }),
        (Post::Say(201, None, "{}".into()), uncertain.clone()),
        (Post::Say(201, None, id("")), uncertain.clone()),
        (Post::Say(201, None, id("a b")), uncertain.clone()),
        (Post::Say(202, None, id("16")), uncertain.clone()),
        (Post::Say(204, None, String::new()), uncertain.clone()),
        (Post::Say(302, None, String::new()), uncertain.clone()),
        (Post::Say(429, Some(7), String::new()), Sent::NotSent { wait: 7 }),
        (Post::Say(429, None, String::new()), Sent::NotSent { wait: 60 }),
        (Post::Say(429, Some(99_999), String::new()), Sent::NotSent { wait: 3600 }),
        (say(403, "ConversationBlockedByUser"), refused("blocked", true)),
        (say(403, "BotNotInConversationRoster"), refused("the app was removed", true)),
        (say(403, "ForbiddenOperationException"), refused("the app was removed", true)),
        (say(403, "MessageWritesBlocked"), refused("blocked", true)),
        (say(403, "Else"), refused("Teams refused it", false)),
        (Post::Say(403, None, "<html>".into()), refused("Teams refused it", false)),
        (say(400, "BadSyntax"), refused("Teams refused it", false)),
        (say(404, "ConversationNotFound"), refused("Teams refused it", false)),
        (say(413, "MessageSizeTooBig"), refused("Teams refused it", false)),
        (Post::Cut, uncertain.clone()),
    ];
    let connector = d.connector();
    for (n, (post, meaning)) in table.into_iter().enumerate() {
        d.then([post]);
        assert_eq!(d.send(&connector).await, meaning, "row {n}");
        assert_eq!(d.posted().len(), n + 1, "row {n}: once");
    }
    for status in [408, 409, 412, 500, 502, 503, 504] {
        d.then([Post::Say(status, Some(5), id("16"))]);
        assert_eq!(d.send(&connector).await, uncertain, "{status}");
    }
}

#[tokio::test]
async fn a_token_not_taken_is_renewed_once_and_then_nothing_leaves_until_the_operator_acts() {
    let d = Desk::new().await;
    let mut connector = d.connector();
    d.then([say(401, "Unauthorized")]);
    assert!(matches!(d.send(&connector).await, Sent::Accepted { .. }));
    assert_eq!((d.tokens(), d.posted().len(), connector.trouble()), (2, 2, None));
    // not taken a second time
    d.then([say(401, "Unauthorized"), say(401, "Unauthorized")]);
    let id = d.reply("On its way.", &[]);
    d.rounds(&connector, 6, 900).await;
    assert_eq!((d.tokens(), d.posted().len(), d.state(&id).await), (3, 4, D::Begun));
    assert_eq!(connector.trouble().map(|(_, why)| why), Some(TOKEN));
    // another secret counts at once
    connector.renew_secret(Private::new(ms::SECRET));
    d.rounds(&connector, 6, 900).await;
    assert_eq!((d.state(&id).await, connector.trouble()), (D::Done, None));
    // and without one it is tried again after a while
    d.then([say(401, "Unauthorized"), say(401, "Unauthorized")]);
    connector.pause = Duration::ZERO;
    assert_eq!(d.send(&connector).await, Sent::NotSent { wait: 60 });
    assert!(matches!(d.send(&connector).await, Sent::Accepted { .. }));
}

#[tokio::test]
async fn without_a_token_nothing_is_sent() {
    let mut d = Desk::new().await;
    d.secret = "an old one";
    let connector = d.connector();
    assert_eq!(d.send(&connector).await, Sent::NotSent { wait: 60 });
    assert_eq!((connector.trouble().map(|(_, why)| why), d.tokens()), (Some(SECRET), 1));
    assert_eq!(connector.ready(d.piece(Piece::Text(Private::new("x")))).err(), Some(NoSend::Wait(SECRET)));
    // nothing begins, and `status` says why
    let id = d.reply("On its way.", &[]);
    d.rounds(&connector, 2, 900).await;
    assert_eq!((d.state(&id).await, d.waits(), d.tokens(), d.posted().len()), (D::Waiting, Some(SECRET), 1, 0));
    connector.renew_secret(Private::new(ms::SECRET));
    d.rounds(&connector, 4, 900).await;
    assert_eq!((d.state(&id).await, d.waits(), d.posted().len()), (D::Done, None, 1));
}

#[tokio::test]
async fn an_answer_about_the_old_secret_does_not_count_for_the_new_one() {
    let mut d = Desk::new().await;
    d.secret = "an old one";
    let connector = d.connector();
    d.microsoft.state().slow = ("/token", Duration::from_millis(500));
    let renew = async {
        while d.tokens() == 0 { tokio::time::sleep(Duration::from_millis(5)).await; }
        connector.renew_secret(Private::new(ms::SECRET));
    };
    let (sent, ()) = tokio::join!(d.send(&connector), renew);
    assert!(matches!(sent, Sent::Accepted { .. }), "{sent:?}");
    assert_eq!((connector.trouble(), d.tokens()), (None, 2));
}

#[tokio::test]
async fn a_host_that_is_not_there_gets_it_later() {
    let d = Desk::new().await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("port");
    let id = d.reply("On its way.", &[]);
    let away = d.at(&format!("http://{closed}"));
    d.rounds(&away, 4, 900).await;
    assert_eq!((d.state(&id).await, away.trouble().map(|(_, why)| why)), (D::Begun, Some(AWAY)));
    drop(away);
    d.rounds(&d.connector(), 4, 900).await;
    assert_eq!((d.state(&id).await, d.posted().len()), (D::Done, 1));
}

#[tokio::test]
async fn an_answer_lost_leaves_a_doubt_and_no_second_message() {
    let d = Desk::new().await;
    for post in [Post::Cut, say(500, "ServiceError"), say(412, "PreconditionFailed")] {
        d.then([post]);
        let before = d.posted().len();
        let id = d.reply("On its way.", &[]);
        d.rounds(&d.connector(), 12, 900).await;
        assert_eq!((d.state(&id).await, d.posted().len()), (D::Uncertain, before + 1));
        d.store().resolve_delivery(&id, b::Step::Refused { part: 0, reason: Private::new("operator") }, d.now.get()).expect("resolve");
        d.rounds(&d.connector(), 4, 900).await;
    }
}

#[tokio::test]
async fn while_an_administrator_has_the_bot_turned_off_replies_wait() {
    let d = Desk::new().await;
    let connector = d.connector();
    d.then([say(403, "BotDisabledByAdmin")]);
    let id = d.reply(&"x".repeat(PART_MAX + 1), &[]);
    d.rounds(&connector, 6, 900).await;
    assert_eq!((d.state(&id).await, d.posted().len()), (D::Begun, 1), "asked once, nothing ended");
    assert_eq!(connector.trouble().map(|(_, why)| why), Some(BANNED));
    // the next one waits behind it
    let next = d.reply("On its way.", &[]);
    d.rounds(&connector, 6, 900).await;
    assert_eq!((d.state(&next).await, d.posted().len()), (D::Waiting, 1));
    // turned on again: found out by trying after a while
    let mut connector = d.connector();
    connector.pause = Duration::ZERO;
    d.then([say(403, "BotDisabledByAdmin")]);
    assert_eq!(d.send(&connector).await, Sent::NotSent { wait: 60 });
    d.rounds(&connector, 12, 900).await;
    assert_eq!((d.state(&id).await, d.state(&next).await, connector.trouble()), (D::Done, D::Done, None));
    assert_eq!(d.posted().len(), 5, "two refused, then every part once");
}

#[tokio::test]
async fn a_notice_that_the_app_was_removed_stops_no_reply_and_microsofts_word_ends_it_once() {
    for gone in [false, true] {
        let d = Desk::new().await;
        let connector = d.connector();
        let call = ms::activity(1, 20, json!({"type": "installationUpdate", "action": "remove"})).to_string();
        let Read::Step(step) = read(call.as_bytes(), SERVICE, &Own::of(&format!("{TENANT}/{APP}")).expect("own")) else { panic!("a step") };
        d.store().bridge_intake(Mark::Teams, &[step]).expect("intake");
        assert!(d.store().due(d.now.get(), "").expect("due").contacts.iter().any(|c| !c.reachable), "the DAO is told");
        if gone { d.then([say(403, "BotNotInConversationRoster")]); }
        let id = d.reply(&"x".repeat(PART_MAX + 1), &[]);
        d.rounds(&connector, 12, 900).await;
        let (state, posts) = if gone { (D::CustomerLeft, 1) } else { (D::Done, 2) };
        assert_eq!((d.state(&id).await, d.posted().len()), (state, posts));
        // the next voted one is tried as well
        let next = d.reply("On its way.", &[]);
        d.rounds(&connector, 6, 900).await;
        assert_eq!((d.state(&next).await, d.posted().len()), (D::Done, posts + 1));
    }
}

#[tokio::test]
async fn a_file_does_not_go_and_the_text_beside_it_does() {
    let d = Desk::new().await;
    let id = d.reply("On its way.", &[("a.txt", "text/plain", b"one")]);
    d.rounds(&d.connector(), 6, 60).await;
    assert_eq!((d.state(&id).await, d.reasons(&id).await), (D::Done, vec![None, Some(NO_FILES.to_owned())]));
    assert_eq!((d.posted().len(), d.dao.calls().iter().filter(|c| **c == Call::File).count()), (1, 0));
}

#[tokio::test]
async fn a_customer_whose_chat_is_not_known_here_is_refused_by_word() {
    let d = Desk::new().await;
    let connector = d.connector();
    let mut stranger = d.piece(Piece::Text(Private::new("x")));
    stranger.context = Private::new(format!("{TENANT}/{}", ms::person(2)));
    assert_eq!(connector.ready(stranger).err(), Some(NoSend::Refuse(NO_CHAT)));
}

/// Somebody a list of the DAO named: this bridge has never checked a chat of theirs.
#[tokio::test]
async fn a_reply_waits_while_the_chat_is_checked_and_leaves_or_is_refused_after() {
    for theirs in [true, false] {
        let mut d = Desk::new().await;
        let context = format!("{TENANT}/{}", ms::person(2));
        d.ada = d.dao.list(BOT, &context);
        let connector = d.connector();
        d.rounds(&connector, 2, 60).await;
        let call = ms::activity(2, 7, json!({"text": "Where is my parcel?"})).to_string();
        let Read::Step(step) = read(call.as_bytes(), SERVICE, &Own::of(&format!("{TENANT}/{APP}")).expect("own")) else { panic!("a step") };
        d.store().bridge_intake(Mark::Teams, &[step]).expect("intake");
        let id = d.reply("On its way.", &[]);
        d.rounds(&connector, 4, 60).await;
        assert_eq!((d.state(&id).await, d.waits(), d.posted().len()), (D::Waiting, None, 0));
        let open = d.store().unchecked(d.now.get()).expect("open").remove(0);
        let who = theirs.then(|| (Private::new("Bert Example"), Private::new("bert@example.org")));
        assert!(d.store().checked(&open, who, d.now.get()).expect("checked"));
        d.rounds(&connector, 4, 60).await;
        let refused = [Some(NO_CHAT.to_owned())];
        assert_eq!((d.state(&id).await, d.posted().len(), d.reasons(&id).await == refused), (D::Done, usize::from(theirs), !theirs));
    }
}

#[tokio::test]
async fn a_stop_before_the_message_left_sends_none() {
    let d = Desk::new().await;
    let connector = d.connector();
    let ready = connector.ready(d.piece(Piece::Text(Private::new("x")))).unwrap_or_else(|no| panic!("{no:?}"));
    let stop = Stopping::default();
    stop.set(true);
    assert_eq!(connector.send(ready, &stop).await, Sent::NotSent { wait: 0 });
    assert_eq!((d.posted().len(), connector.trouble()), (0, None));
}

/// The program dies before or after the `n`th commit of a reply in two parts, and is started anew.
async fn killed_at(n: u64, after: bool, fault: Option<Post>) -> (bool, D, usize) {
    let mut d = Desk::new().await;
    let id = d.reply(&"x".repeat(PART_MAX + 1), &[]);
    d.then(fault);
    d.store().kill_at(n, after);
    let connector = d.connector();
    let killed = {
        let mut work = std::pin::pin!(d.rounds(&connector, 6, 60));
        std::future::poll_fn(|cx| match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx))) {
            Ok(polled) => polled.map(|()| false),
            Err(e) if e.is::<Killed>() => Poll::Ready(true),
            Err(e) => resume_unwind(e),
        }).await
    };
    drop(connector);
    d.store().spare();
    drop(d.store.take());
    d.store = Some(Arc::new(Store::open(&d.tmp.path().join("data"), &d.tmp.path().join("bridge.key")).expect("open")));
    d.store().check_records().expect("after a kill");
    d.rounds(&d.connector(), 10, 900).await;
    let shown = d.microsoft.state().shown;
    let parts: Vec<_> = d.posted().into_iter().map(|(_, m)| m["text"].as_str().expect("text").len()).collect();
    assert!(parts.is_sorted_by(|a, b| a > b), "each part once and in order: {parts:?}");
    (killed, d.state(&id).await, shown)
}

#[tokio::test]
async fn no_part_reaches_the_chat_twice_however_the_program_dies() {
    let (mut last, mut doubts) = (0, 0);
    let mut judge = |what: String, state: D, shown: usize| {
        let fits = match state {
            D::Done => shown == 2,
            // the part in doubt is there or not; none follows it
            D::Uncertain => shown <= 2,
            _ => false,
        };
        assert!(fits, "{what}: {state:?}, {shown} messages");
        doubts += usize::from(state == D::Uncertain);
    };
    for n in 1.. {
        let mut killed = false;
        for after in [false, true] {
            let (died, state, shown) = killed_at(n, after, None).await;
            judge(format!("commit {n}, after {after}"), state, shown);
            // a reply cut off with the connection has its doubt in any case
            let (_, state, shown) = killed_at(n, after, Some(Post::Cut)).await;
            judge(format!("cut, commit {n}, after {after}"), state, shown);
            killed |= died;
        }
        if !killed { break; }
        last = n;
    }
    assert!(last >= 8 && doubts >= 10, "{last} {doubts}");
}

impl Desk {
    fn receive(&self, id: u64, attachments: Value) {
        let call = ms::activity(1, id, json!({"text": "See this.", "attachments": attachments})).to_string();
        let own = Own::of(&format!("{TENANT}/{APP}")).expect("own");
        let Read::Step(step) = read(call.as_bytes(), SERVICE, &own) else { panic!("a step") };
        self.store().bridge_intake(Mark::Teams, &[step]).expect("intake");
    }
}

#[tokio::test]
async fn teams_file_waits_sealed_survives_restart_and_arrives_once() {
    let mut d = Desk::new().await;
    let url = format!("{}{}", ms::DOWNLOAD, "a".repeat(600));
    let attachments = json!([ms::document(&url), {"contentType": "application/vnd.microsoft.card.adaptive"}]);
    d.receive(2, attachments.clone());
    assert_eq!(d.microsoft.count("GET /file/"), 0);
    drop(d.store.take());
    d.store = Some(Arc::new(Store::open(&d.tmp.path().join("data"), &d.tmp.path().join("bridge.key")).expect("open")));
    d.store().check_records().expect("waiting");
    d.receive(2, attachments);
    d.rounds(&d.connector(), 4, 60).await;
    assert_eq!(d.dao.files_of(&d.ada), [("parcel.txt".into(), ms::FILE.to_vec())]);
    assert_eq!(d.dao.told(&d.ada), [(Some("See this.".into()), Some("card".into()), 1)]);
    assert_eq!(d.microsoft.count("GET /file/"), 1);
    d.store().check_records().expect("done");
}

#[tokio::test]
async fn teams_file_download_has_one_address_and_no_bearer() {
    use crate::flow::bridge::Got;
    let d = Desk::new().await;
    let c = d.connector();
    let max = ms::FILE.len() as u64;
    assert_eq!(c.fetch(ms::DOWNLOAD, max, &|| false).await, Got::Bytes(ms::FILE.to_vec()));
    assert_eq!(d.microsoft.state().seen, ["GET /file/200?tempauth=ochre-marker "]);
    assert_eq!(c.fetch(ms::DOWNLOAD, max - 1, &|| false).await, Got::Never("too large"));
    for (status, want) in [(302, "refused"), (401, "gone"), (403, "gone"), (404, "gone"), (410, "gone")] {
        assert_eq!(c.fetch(&ms::DOWNLOAD.replace("200", &status.to_string()), max, &|| false).await, Got::Never(want));
    }
    assert!(matches!(c.fetch(&ms::DOWNLOAD.replace("200", "503"), max, &|| false).await, Got::NotNow { .. }));
    assert_eq!(d.microsoft.count("GET /file/"), 8);
    assert_eq!(d.tokens(), 0);
}

#[tokio::test]
async fn teams_file_only_one_sharepoint_label_and_an_https_path() {
    use crate::flow::bridge::Got;
    let d = Desk::new().await;
    let c = d.connector();
    for bad in [
        "http://x.sharepoint.com/a", "https://sharepoint.com/a", "https://notsharepoint.com/a",
        "https://x.sharepoint.com.example/a", "https://a.b.sharepoint.com/a", "https://x.sharepoint.com./a",
        "https://-x.sharepoint.com/a", "https://x-.sharepoint.com/a", "https://x%2ey.sharepoint.com/a",
        "https://me@x.sharepoint.com/a", "https://x.sharepoint.com@localhost/a", "https://x.sharepoint.com:8080/a",
        "https://127.0.0.1/a", "https://[::1]/a", "https://10.1.2.3/a", "https://x.sharepoint.com/a#b",
        "https://x.sharepoint.com//example.org/a", "https://x.sharepoint.com/a\r\nb", "https://x.sharepoint.com/a\\b",
    ] {
        assert_eq!(c.fetch(bad, 100, &|| false).await, Got::Never("refused"));
    }
    assert!(d.microsoft.state().seen.is_empty());
}

#[tokio::test]
async fn teams_file_refusal_keeps_the_caption_and_never_uses_the_display_link() {
    let d = Desk::new().await;
    d.dao.set_files_max(ms::FILE.len() as u64);
    let mut large = ms::document(ms::DOWNLOAD);
    large["content"]["size"] = json!(ms::FILE.len() + 1);
    d.receive(2, json!([large]));
    d.receive(3, json!([ms::document(&ms::DOWNLOAD.replace("200", "410"))]));
    d.receive(4, json!([ms::document("https://elsewhere.example/a")]));
    d.rounds(&d.connector(), 6, 60).await;
    let left = |why: &str| (Some("See this.".into()), Some(format!("document: {why}")), 0);
    assert_eq!(d.dao.told(&d.ada), [left("too_large"), left("gone"), left("refused")]);
    assert_eq!(d.microsoft.count("GET /file/"), 1);
    assert_eq!(d.microsoft.count("GET /file/410"), 1);
    assert!(d.dao.files_of(&d.ada).is_empty());
}

#[tokio::test]
async fn teams_secret_needs_a_real_tempauth_parameter() {
    let d = Desk::new().await;
    let c = d.connector();
    for suffix in ["", "?ticket=tempauth=x", "?nottempauth=x", "?tempauth=", "?tempauth", "/tempauth=x"] {
        let url = format!("https://a.sharepoint.com/file/200{suffix}");
        assert_eq!(c.fetch(&url, 100, &|| false).await, Got::Never("refused - certificate missing"));
    }
    assert!(d.microsoft.state().seen.is_empty());
    let url = "https://a.sharepoint.com/file/200?a=b&tempauth=x%3D&c=d";
    assert_eq!(c.fetch(url, 100, &|| false).await, Got::Bytes(ms::FILE.to_vec()));
    assert_eq!(d.tokens(), 0);
}

#[tokio::test]
async fn teams_foreign_file_tenant_is_refused_even_with_tempauth() {
    let d = Desk::new().await;
    let mut doc = ms::document(ms::DOWNLOAD);
    doc["content"]["tenantId"] = json!(APP);
    d.receive(2, json!([doc]));
    d.receive(3, json!([ms::document("https://a.sharepoint.com/file/200")]));
    d.rounds(&d.connector(), 5, 60).await;
    assert_eq!(d.dao.told(&d.ada), vec![(Some("See this.".into()), Some("document: refused".into()), 0); 2]);
    assert!(d.microsoft.state().seen.is_empty());
}

#[tokio::test]
async fn teams_file_missing_keeps_the_other_attachment_across_restart() {
    let mut d = Desk::new().await;
    d.receive(2, json!([ms::document(ms::DOWNLOAD), {"contentType": "image/png"}]));
    d.rounds(&d.connector(), 1, 3600).await;
    assert_eq!(d.microsoft.count("GET /file/"), 1);
    // The DAO has discarded the upload before the event arrives.
    d.rounds(&d.connector(), 1, 60).await;
    assert!(d.dao.told(&d.ada).is_empty());
    drop(d.store.take());
    d.store = Some(Arc::new(Store::open(&d.tmp.path().join("data"), &d.tmp.path().join("bridge.key")).expect("reopen")));
    d.store().check_records().expect("waiting");
    d.rounds(&d.connector(), 4, 60).await;
    assert_eq!(d.microsoft.count("GET /file/"), 2);
    assert_eq!(d.dao.files_of(&d.ada), [("parcel.txt".into(), ms::FILE.to_vec())]);
    assert_eq!(d.dao.told(&d.ada), [(Some("See this.".into()), Some("photo".into()), 1)]);
    d.store().check_records().expect("delivered");
}
