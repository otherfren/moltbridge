use std::cell::Cell;
use std::future::Future as _;
use std::net::SocketAddr;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::task::Poll;

use zeroize::Zeroizing;

use super::*;
use crate::bridge::{self as b, Dao as _, DeliveryState as D};
use crate::email::{certify, main, request, Limits};
use crate::flow::bridge::{Calls, Halt, Rounds};
use crate::net::tests::Authority;
use crate::net::{Dialer, Secure};
use crate::store::mode::{Access, MailKey};
use crate::store::{create_key_file, Killed, Lineage};
use crate::testing::dao::FakeDao;
use crate::testing::mail::{Do, Host, Plan, When, PASSWORD, USER};

const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOT: &str = "00000000000000b3";
const API: &str = "mrk_0123456789abcdef_first";
const ANNA: &str = "anna@example.net";
const CLOSING_LINE: &str = "This address is not read. To reply: https://example.org/contact";
const FILES: [(&str, &str, &[u8]); 1] = [("a.txt", "text/plain", b"one")];

/// An email bot's machine, its DAO and its mail server.
struct Office {
    tmp: tempfile::TempDir,
    store: Option<Arc<Store>>,
    dao: FakeDao,
    anna: String,
    ours: Authority,
    now: Cell<u64>,
    settings: Settings,
    password: &'static str,
    clock: fn() -> SystemTime,
}

/// The server's side of one plan.
struct Server {
    host: Host,
    at: SocketAddr,
    served: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.served.abort();
    }
}

impl Office {
    async fn new() -> Office {
        let office = Office::without_key().await;
        let now = SystemTime::now();
        let main = main("Example", USER, now, &Zeroizing::new([1; 32])).expect("main");
        let (subkey, request) = request(&main.cert(), now, &Zeroizing::new([2; 32])).expect("request");
        let cert = certify(&main, &request, now).expect("certify").armored().expect("armored");
        let subkey = subkey.stored().expect("stored");
        office.store().ask_mail_key(&subkey).expect("asked");
        office.store().take_mail_key(&MailKey { subkey, cert }).expect("taken");
        office
    }

    async fn without_key() -> Office {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        let mut store = Store::create(&data, &key).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let dao = FakeDao::new(RID, API);
        dao.bot_of("email", BOT, USER, [3; 32], API, &store.ensure_machine_key().expect("identity").public());
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        store.found_bridge(RID, row, Access { key: Private::new(API), credential: Private::new(PASSWORD) }).expect("bridge");
        let anna = dao.list(BOT, ANNA);
        let settings = Settings {
            address: USER.into(),
            display_name: "Example".into(), subject: "Message from Example".into(), closing: CLOSING_LINE.into(),
            reply_to: None, bounces: None,
        };
        Office {
            tmp, store: Some(Arc::new(store)), dao, anna, ours: Authority::new(), now: Cell::new(0), settings, password: PASSWORD,
            clock: SystemTime::now,
        }
    }

    fn store(&self) -> &Arc<Store> {
        self.store.as_ref().expect("open")
    }

    async fn server(&self, plan: Plan) -> Server {
        let host = Host::new(plan);
        let (at, served) = host.clone().listen(self.ours.server(&["127.0.0.1"], 2100)).await;
        Server { host, at, served }
    }

    fn connector(&self, server: &Server) -> Connector {
        let ms = Duration::from_millis;
        let limits = Limits { connect: ms(5000), answer: ms(5000), content: ms(5000), verdict: ms(5000) };
        let secure = Secure::trusting(&server.at.to_string(), Dialer::loopback(), self.ours.roots()).expect("server");
        let mailer = Mailer::new(secure, Private::new(USER), Private::new(self.password)).limits(limits);
        Connector { clock: self.clock, ..Connector::new(self.store().clone(), self.settings.clone(), mailer) }
    }

    fn reply(&self, text: &str, files: &[(&str, &str, &[u8])]) -> String {
        let id = self.dao.reply_files(&self.anna, text, files, self.now.get() + 100_000);
        self.pass(600);
        id
    }

    fn pass(&self, secs: u64) {
        self.dao.advance(secs);
        self.now.set(self.now.get() + secs);
    }

    /// Rounds with one connector, `secs` apart.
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

    async fn reason(&self, id: &str) -> String {
        match self.dao.action(id).await.expect("action").results.get(&0) {
            Some(b::PartResult::Refused { reason, .. }) => reason.expose().to_owned(),
            other => panic!("{other:?}"),
        }
    }

    fn waits(&self) -> Option<&'static str> {
        self.store().seen(self.now.get()).waits
    }

    /// The program is started anew over the same store.
    fn restart(&mut self) {
        let store = self.store.take().expect("open");
        assert_eq!(Arc::strong_count(&store), 1);
        drop(store);
        self.store = Some(Arc::new(Store::open(&self.tmp.path().join("data"), &self.tmp.path().join("bridge.key")).expect("open")));
        self.store().check_records().expect("after a kill");
    }

    /// Rounds until they are done, the store kills the program, or `end` comes while they run. Whether they were cut off.
    async fn cut_off(&self, server: &Server, rounds: usize, end: impl std::future::Future<Output = ()>) -> bool {
        let connector = self.connector(server);
        let mut work = std::pin::pin!(self.rounds(&connector, rounds, 40));
        let mut end = std::pin::pin!(end);
        std::future::poll_fn(|cx| {
            if end.as_mut().poll(cx).is_ready() { return Poll::Ready(true); }
            match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx))) {
                Ok(polled) => polled.map(|()| false),
                Err(e) if e.is::<Killed>() => Poll::Ready(true),
                Err(e) => resume_unwind(e),
            }
        }).await
    }
}

#[tokio::test]
async fn a_voted_reply_is_one_signed_mail_from_the_office() {
    let mut o = Office::new().await;
    o.settings.bounces = Some("postmaster@example.org".into());
    o.settings.reply_to = Some("office@example.org".into());
    let server = o.server(Plan::default()).await;
    let id = o.reply("Subject: Your parcel\n\nOn its way.", &FILES);
    o.rounds(&o.connector(&server), 4, 60).await;
    assert_eq!(o.state(&id).await, D::Done);
    let mail = server.host.seen().mails.pop().expect("a mail");
    assert_eq!((mail.sender.as_str(), mail.to.as_str()), ("MAIL FROM:<postmaster@example.org>", "RCPT TO:<anna@example.net>"));
    let read = mail_parser::MessageParser::new().parse(&mail.bytes).expect("a mail");
    assert_eq!(read.subject(), Some("Your parcel"));
    assert_eq!(read.body_text(0).expect("text").replace("\r\n", "\n"), format!("On its way.\n\n{CLOSING_LINE}"));
    assert_eq!(read.attachments().next().map(|a| a.contents().to_vec()), Some(b"one".to_vec()));
    // what the DAO is told is the id the mail carries
    let told = o.dao.action(&id).await.expect("action");
    let Some(b::PartResult::Accepted { reference }) = told.results.get(&0) else { panic!("accepted") };
    assert_eq!(reference.trim_matches(['<', '>']), read.message_id().expect("id"));
    assert!(!o.dao.broken());
}

/// The program dies before or after the `n`th commit, with a server that fails at one step; then both are well again.
/// Whether it died, and what became of the reply: its state, and the mails the servers took.
async fn killed_at(n: u64, after: bool, fault: Option<(When, Do)>) -> (bool, D, usize) {
    let mut o = Office::new().await;
    let id = o.reply("On its way.", &FILES);
    // a server that says no after the content did not take the mail
    let declined = matches!(fault, Some((When::End, Do::Say(_))));
    let first = o.server(fault.map_or_else(Plan::default, |(when, what)| Plan::at(when, what))).await;
    o.store().kill_at(n, after);
    let killed = o.cut_off(&first, 6, std::future::pending()).await;
    o.store().spare();
    o.restart();
    let second = o.server(Plan::default()).await;
    o.rounds(&o.connector(&second), 14, 900).await;
    let first = if declined { 0 } else { first.host.seen().mails.len() };
    (killed, o.state(&id).await, first + second.host.seen().mails.len())
}

#[tokio::test]
async fn never_two_mails() {
    let (mut doubts, mut arrived) = (0, 0);
    let mut judge = |what: &str, state: D, mails: usize| {
        assert!(mails <= 1, "{what}: {mails} mails");
        assert!(state == D::Uncertain || (state == D::Done && mails == 1), "{what}: {state:?}, {mails} mails");
        doubts += usize::from(state == D::Uncertain);
        arrived += mails;
    };
    // every commit of a reply's whole life
    let mut last = 0;
    for n in 1.. {
        let mut killed = false;
        for after in [false, true] {
            let (died, state, mails) = killed_at(n, after, None).await;
            judge(&format!("commit {n}, after {after}"), state, mails);
            killed |= died;
        }
        if !killed { break; }
        last = n;
    }
    // a try that fails moves the commits behind it
    let faults = [When::Greeting, When::Hello, When::Login, When::Sender, When::Recipient, When::Data, When::End].map(|w| (w, Do::Cut));
    for fault in faults.into_iter().chain([(When::End, Do::say("451 4.3.0 later"))]) {
        for n in last.saturating_sub(5).max(1)..=last + 1 {
            for after in [false, true] {
                let (_, state, mails) = killed_at(n, after, Some(fault.clone())).await;
                judge(&format!("{fault:?}, commit {n}, after {after}"), state, mails);
            }
        }
    }
    assert!(last >= 8 && doubts >= 10 && arrived >= 50, "{last} {doubts} {arrived}");
}

#[tokio::test]
async fn a_program_that_dies_during_the_conversation_leaves_a_doubt_and_no_second_mail() {
    for when in [When::Greeting, When::Login, When::Recipient, When::Data, When::End] {
        let mut o = Office::new().await;
        let id = o.reply("On its way.", &[]);
        let first = o.server(Plan::at(when, Do::Silence)).await;
        let host = first.host.clone();
        assert!(o.cut_off(&first, 4, async move { host.silent().await }).await);
        o.restart();
        let second = o.server(Plan::default()).await;
        o.rounds(&o.connector(&second), 6, 900).await;
        assert_eq!((o.state(&id).await, second.host.seen().mails.len()), (D::Uncertain, 0), "{when:?}");
    }
}

#[tokio::test]
async fn a_doubt_waits_for_resolve() {
    let o = Office::new().await;
    let server = o.server(Plan::at(When::End, Do::Cut)).await;
    let id = o.reply("On its way.", &[]);
    o.rounds(&o.connector(&server), 12, 900).await;
    assert_eq!((o.state(&id).await, server.host.seen().mails.len()), (D::Uncertain, 1));
    o.store().resolve_delivery(&id, b::Step::Refused { part: 0, reason: Private::new("operator") }, o.now.get()).expect("resolve");
    o.rounds(&o.connector(&server), 4, 900).await;
    assert_eq!((o.state(&id).await, server.host.seen().mails.len()), (D::Done, 1));
}

#[tokio::test]
async fn without_a_signature_or_a_closing_line_nothing_begins() {
    let none = Office::without_key().await;
    let mut late = Office::new().await;
    late.clock = || SystemTime::now() + Duration::from_secs(3 * 365 * 86_400);
    let mut unsaid = Office::new().await;
    unsaid.settings.closing = String::new();
    let mut unnamed = Office::new().await;
    unnamed.settings.display_name = "Exa\nmple".into();
    for (o, why) in [(none, NO_KEY), (late, RUN_OUT), (unsaid, CLOSING), (unnamed, SETTINGS)] {
        let server = o.server(Plan::default()).await;
        let id = o.reply("On its way.", &FILES);
        o.rounds(&o.connector(&server), 4, 900).await;
        assert_eq!((o.state(&id).await, o.waits()), (D::Waiting, Some(why)));
        assert!(server.host.seen().commands.is_empty());
    }
}

#[tokio::test]
async fn a_key_that_runs_out_between_the_beginning_and_the_sending_sends_nothing() {
    let mut o = Office::new().await;
    let server = o.server(Plan::at(When::Greeting, Do::Cut)).await;
    let id = o.reply("On its way.", &[]);
    o.rounds(&o.connector(&server), 4, 60).await;
    assert_eq!(o.state(&id).await, D::Begun);
    o.clock = || SystemTime::now() + Duration::from_secs(3 * 365 * 86_400);
    let server = o.server(Plan::default()).await;
    o.rounds(&o.connector(&server), 4, 900).await;
    assert_eq!((o.state(&id).await, o.waits()), (D::Begun, Some(RUN_OUT)));
    assert!(server.host.seen().commands.is_empty());
}

#[tokio::test]
async fn a_text_that_makes_no_mail_is_refused_by_word() {
    let o = Office::new().await;
    let server = o.server(Plan::default()).await;
    let connector = o.connector(&server);
    for (text, files, why) in [
        ("subject: Your parcel\n\nOn its way.", &FILES[..0], "subject line"),
        ("Subject: Your parcel\n\n", &FILES[..0], "neither text nor file"),
        ("On its way.", &[("a\u{202e}txt.exe", "text/plain", &b"one"[..])][..], "file name"),
    ] {
        let id = o.reply(text, files);
        o.rounds(&connector, 4, 60).await;
        assert_eq!((o.state(&id).await, o.reason(&id).await.as_str(), o.waits()), (D::Done, why, None));
    }
    assert!(server.host.seen().commands.is_empty());
}

#[tokio::test]
async fn a_refused_login_is_tried_once_until_there_is_another_password() {
    let mut o = Office::new().await;
    o.password = "an old one";
    let server = o.server(Plan::default()).await;
    let connector = o.connector(&server);
    let id = o.reply("On its way.", &[]);
    o.rounds(&connector, 8, 900).await;
    let logins = || server.host.seen().commands.iter().filter(|c| c.starts_with("AUTH")).count();
    assert_eq!((logins(), o.waits(), o.state(&id).await), (1, Some(LOGIN), D::Begun));
    assert!(matches!(connector.mailer.login().await, Err(Fault { step: Step::Login, .. })));
    connector.set_password(Private::new(PASSWORD));
    connector.mailer.login().await.expect("login");
    o.rounds(&connector, 4, 900).await;
    assert_eq!((o.state(&id).await, o.waits(), server.host.seen().mails.len()), (D::Done, None, 1));
    // the store keeps the refusal for the next start, and only of the password it holds
    let refused = || o.store().bridge().expect("bridge").credential_refused();
    o.store().credential_refused(&Private::new("another one")).expect("not in use");
    assert!(!refused());
    o.store().credential_refused(&Private::new(PASSWORD)).expect("in use");
    assert!(refused() && o.connector(&server).mailer.refused());
    o.store().renew_credential(&Private::new(PASSWORD)).expect("renewed");
    assert!(!refused() && !o.connector(&server).mailer.refused());
}

#[tokio::test]
async fn what_the_server_says_decides_who_waits_and_who_is_told() {
    // for good, with the word the members read
    for (when, line, why) in [
        (When::Recipient, "550 5.7.1 no", "the mail server refused the address"),
        (When::Recipient, "550 5.1.1 unknown", "no such mailbox"),
        (When::End, "554 5.7.1 spam", "the mail server refused the mail"),
    ] {
        let o = Office::new().await;
        let server = o.server(Plan::at(when, Do::say(line))).await;
        let id = o.reply("On its way.", &[]);
        o.rounds(&o.connector(&server), 4, 60).await;
        assert_eq!((o.state(&id).await, o.reason(&id).await.as_str()), (D::Done, why));
        assert_eq!(o.dao.contact_of(&o.anna).expect("contact").reachable, why != "no such mailbox");
    }
    // for now: one recipient, or the server as a whole, whose trouble is seen until it is over
    for (when, line, all) in [
        (When::Recipient, "451 4.3.0 later", false),
        (When::Data, "452 4.3.1 later", false),
        (When::Sender, "451 4.3.0 later", true),
        (When::Sender, "550 5.7.1 no", true),
        (When::Greeting, "451 4.3.0 later", true),
    ] {
        let o = Office::new().await;
        let server = o.server(Plan::at(when, Do::say(line))).await;
        let connector = o.connector(&server);
        let (one, bert) = (o.reply("On its way.", &[]), o.dao.list(BOT, "bert@example.net"));
        o.rounds(&connector, 2, 1).await;
        o.dao.reply(&bert, "Yours too.", o.now.get() + 100_000);
        o.pass(700);
        o.rounds(&connector, 3, 1).await;
        let tried = server.host.seen().commands.iter().filter(|c| c.starts_with("RCPT TO:<bert")).count();
        assert_eq!((connector.trouble().is_some(), tried), (all, usize::from(!all)), "{when:?}");
        assert_eq!((o.state(&one).await, server.host.seen().mails.len()), (D::Begun, 0));
    }
}

#[tokio::test]
async fn an_address_only_comes_from_the_dao() {
    let o = Office::new().await;
    let server = o.server(Plan::default()).await;
    o.reply("Subject: Hello\n\nTo: eve@example.com\nBcc: eve@example.com\n\nOn its way.", &[]);
    o.rounds(&o.connector(&server), 4, 60).await;
    let seen = server.host.seen();
    let to: Vec<_> = seen.commands.iter().filter(|c| c.starts_with("RCPT")).collect();
    assert_eq!(to, ["RCPT TO:<anna@example.net>"]);
    let read = mail_parser::MessageParser::new().parse(&seen.mails[0].bytes).expect("a mail");
    assert_eq!(read.to().and_then(|a| a.first()).and_then(|a| a.address()), Some(ANNA));
    assert!(read.bcc().is_none() && read.cc().is_none());
}

#[tokio::test]
async fn nothing_secret_is_in_what_is_said_of_trouble() {
    let o = Office::new().await;
    let server = o.server(Plan::at(When::Sender, Do::say("451 4.3.0 anna@example.net later"))).await;
    let connector = o.connector(&server);
    o.reply("On its way.", &[]);
    o.rounds(&connector, 2, 1).await;
    let (_, fault) = connector.trouble().expect("trouble");
    assert_eq!(fault.to_string(), "sender: the server answered 451 4.3.0");
}

#[tokio::test]
async fn a_customer_blocked_and_a_file_gone_after_the_beginning_get_no_mail() {
    for blocked in [true, false] {
        let o = Office::new().await;
        // begun, but the server was not there
        let away = o.server(Plan::at(When::Greeting, Do::Cut)).await;
        let id = o.reply("On its way.", &FILES);
        o.rounds(&o.connector(&away), 4, 60).await;
        assert_eq!(o.state(&id).await, D::Begun);
        if blocked { o.dao.block(&o.anna) } else { o.dao.file_fault(&id, 0, true) }
        let server = o.server(Plan::default()).await;
        o.rounds(&o.connector(&server), 6, 900).await;
        assert!(server.host.seen().commands.is_empty(), "blocked {blocked}");
        if !blocked { assert_eq!((o.state(&id).await, o.reason(&id).await.as_str()), (D::Done, "not found")); }
    }
}

/// Servers that fail anywhere, kills at any commit and in any silence, an operator who settles doubts by a guess:
/// no reply is taken twice by a server, and each comes to its end.
#[tokio::test]
async fn in_any_order_of_faults_and_kills_no_mail_is_taken_twice() {
    let (mut killed, mut cut, mut doubts, mut taken) = (0, 0, 0, 0);
    for mut seed in 1..=8u64 {
        let mut dice = move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            seed >> 33
        };
        let mut o = Office::new().await;
        let customers = [o.anna.clone(), o.dao.list(BOT, "bert@example.net")];
        let (mut ids, mut mails) = (Vec::new(), Vec::new());
        let whens = [When::Greeting, When::Hello, When::Login, When::Sender, When::Recipient, When::Data, When::End, When::End];
        for step in 0..40 {
            let (op, pick) = (dice() % 8, dice());
            if op < 2 && ids.len() < 6 {
                let files = &FILES[..(pick % 2) as usize];
                ids.push(o.dao.reply_files(&customers[(pick / 2 % 2) as usize], &format!("Mail {step}."), files, o.now.get() + 200_000));
            } else if op == 2 {
                if let Some((id, part)) = o.store().due(o.now.get(), "").expect("due").uncertain.into_iter().next() {
                    let word = if pick % 2 == 0 {
                        b::Step::Accepted { part, reference: "operator".into() }
                    } else {
                        b::Step::Refused { part, reason: Private::new("operator") }
                    };
                    o.store().resolve_delivery(&id, word, o.now.get()).expect("resolve");
                    doubts += 1;
                }
            } else {
                let when = whens[(pick % 8) as usize];
                let what = [Do::Cut, Do::say("451 4.3.0 later"), Do::Silence][(pick / 8 % 3) as usize].clone();
                let (silent, declined) = (matches!(what, Do::Silence), when == When::End && matches!(what, Do::Say(_)));
                let faulty = pick / 24 % 3 > 0;
                let server = o.server(if faulty { Plan::at(when, what) } else { Plan::default() }).await;
                if pick / 72 % 2 == 0 { o.store().kill_at(1 + pick / 144 % 9, pick / 1296 % 2 == 0); }
                let host = server.host.clone();
                let end = async move { host.silent().await };
                // in a silence the program is killed: its deadlines have tests of their own
                let died = if faulty && silent {
                    let died = o.cut_off(&server, 3, end).await;
                    cut += usize::from(died);
                    died
                } else {
                    let died = o.cut_off(&server, 3, std::future::pending()).await;
                    killed += usize::from(died);
                    died
                };
                o.store().spare();
                if died { o.restart(); }
                if !(faulty && declined) { mails.extend(server.host.seen().mails); }
            }
            o.pass(dice() % 1500);
        }
        let server = o.server(Plan::default()).await;
        let connector = o.connector(&server);
        for _ in 0..30 {
            o.rounds(&connector, 2, 600).await;
            for (id, part) in o.store().due(o.now.get(), "").expect("due").uncertain {
                o.store().resolve_delivery(&id, b::Step::Accepted { part, reference: "operator".into() }, o.now.get()).expect("resolve");
            }
        }
        for id in &ids { assert_eq!(o.state(id).await, D::Done, "seed {seed}"); }
        mails.extend(server.host.seen().mails);
        let mut named: Vec<_> = mails.iter().map(|m| {
            mail_parser::MessageParser::new().parse(&m.bytes).expect("a mail").message_id().expect("id").to_owned()
        }).collect();
        taken += named.len();
        named.sort();
        assert!(named.windows(2).all(|two| two[0] != two[1]), "seed {seed}: {named:?}");
    }
    assert!(killed >= 30 && cut >= 10 && doubts >= 5 && taken >= 20, "{killed} {cut} {doubts} {taken}");
}

#[tokio::test]
async fn trouble_with_the_server_is_over_once_it_talks_about_a_recipient() {
    let o = Office::new().await;
    let server = o.server(Plan::at(When::Recipient, Do::say("451 4.3.0 later"))).await;
    let connector = o.connector(&server);
    let lost = |step| crate::email::Sent::NotSent(Fault { step, why: Why::Lost });
    connector.judge(lost(Step::Connect), String::new());
    assert!(connector.trouble().is_some());
    connector.judge(lost(Step::Content), String::new());
    assert!(connector.trouble().is_none());
    connector.judge(lost(Step::Recipient), String::new());
    assert!(connector.trouble().is_some());
    o.reply("On its way.", &[]);
    o.rounds(&connector, 4, 60).await;
    assert!(server.host.seen().mails.is_empty() && connector.trouble().is_none());
}

/// An hour of a full disk over there is no broken line.
#[tokio::test]
async fn a_server_that_takes_no_content_now_costs_no_try() {
    let o = Office::new().await;
    let full = o.server(Plan::at(When::Data, Do::say("452 4.3.1 full"))).await;
    let id = o.reply("On its way.", &[]);
    o.rounds(&o.connector(&full), 12, 900).await;
    assert!(full.host.seen().commands.iter().filter(|c| *c == "DATA").count() > 6);
    assert_eq!(o.state(&id).await, D::Begun);
    let server = o.server(Plan::default()).await;
    o.rounds(&o.connector(&server), 4, 900).await;
    assert_eq!((o.state(&id).await, server.host.seen().mails.len()), (D::Done, 1));
}
