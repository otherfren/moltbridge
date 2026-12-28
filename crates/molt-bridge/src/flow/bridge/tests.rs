use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;
use crate::bridge::{DeliveryState as D, Inbound, InboundOp, Incoming, Mark};
use crate::store::mode::Access;
use crate::store::{create_key_file, Lineage, Private};
use crate::testing::dao::{Call, FakeDao, Limits};

const BOT: &str = "0123456789abcdef";
const RID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY: &str = "mrk_0123456789abcdef_first";
const CHATS: [&str; 4] = ["7314159265", "7314159266", "7314159267", "7314159268"];

/// Context, name, type, bytes, and the message answered.
type SentFile = (String, String, String, Vec<u8>, Option<String>);

/// Context, text, and each file's name and bytes.
type SentWhole = (String, Option<String>, Vec<(String, Vec<u8>)>);

/// A messenger that takes what it is told to, and everything else.
#[derive(Default)]
struct Out {
    sent: Mutex<Vec<(String, String, Option<String>)>>,
    files: Mutex<Vec<SentFile>>,
    mails: Mutex<Vec<SentWhole>>,
    /// The texts of those that arrived, or may have.
    went: Mutex<Vec<String>>,
    /// The program dies right after the next of them, before anything of it is on disk.
    dies: Cell<bool>,
    /// Why nothing can go, or not this reply.
    fault: Mutex<Option<NoSend>>,
    /// The one whose chat is not checked yet.
    unchecked: Mutex<Option<&'static str>>,
    /// The next login is refused, and from then on nothing is tried.
    locked: Cell<bool>,
    /// A send ends only when the bridge is to stop.
    waits: Cell<bool>,
    /// What the messenger holds for customers, by its reference; and each reference asked for.
    holds: Mutex<std::collections::HashMap<String, Got>>,
    fetched: Mutex<Vec<String>>,
    next: Mutex<VecDeque<Sent>>,
    /// The store's commits, and their count at each send.
    commits: Mutex<Option<tokio::sync::watch::Receiver<u64>>>,
    at_send: Mutex<Vec<u64>>,
    slow: Cell<bool>,
    /// Gives a file whole, whatever size was asked for.
    uncut: Cell<bool>,
    /// By when each was to leave.
    by: Mutex<Vec<std::time::Instant>>,
    /// Done once, while the next file of a customer is on its way.
    at_fetch: Mutex<Option<Box<dyn FnOnce()>>>,
}

impl Connector for Out {
    type Ready = Attempt;

    fn check(&self, context: &str, _: &b::ActionView) -> Result<(), NoSend> {
        if *self.unchecked.lock().expect("unchecked") == Some(context) { return Err(NoSend::Soon); }
        self.fault.lock().expect("fault").map_or(Ok(()), Err)
    }

    fn ready(&self, attempt: Attempt) -> Result<Attempt, NoSend> {
        if *self.unchecked.lock().expect("unchecked") == Some(attempt.context.expose()) { return Err(NoSend::Soon); }
        self.fault.lock().expect("fault").map_or(Ok(attempt), Err)
    }

    async fn send(&self, a: Attempt, stop: &Stopping) -> Sent {
        self.by.lock().expect("by").push(a.by);
        let (context, answers) = (a.context.expose().to_owned(), a.answers);
        let whole = if let Piece::Whole { text, .. } = &a.piece { text.as_ref().map(|t| t.expose().to_owned()) } else { None };
        let reference = match a.piece {
            Piece::Text(text) => {
                if let Some(commits) = &*self.commits.lock().expect("commits") {
                    self.at_send.lock().expect("at").push(*commits.borrow());
                }
                let reference = {
                    let mut sent = self.sent.lock().expect("sent");
                    sent.push((context, text.expose().into(), answers));
                    sent.len().to_string()
                };
                if self.slow.get() {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                reference
            }
            Piece::File { file, bytes } => {
                let mut files = self.files.lock().expect("files");
                files.push((context, file.name.expose().into(), file.mime.expose().into(), bytes, answers));
                format!("f{}", files.len())
            }
            Piece::Whole { text, files } => {
                let files = files.into_iter().map(|(f, bytes)| (f.name.expose().to_owned(), bytes)).collect();
                let mut mails = self.mails.lock().expect("mails");
                mails.push((context, text.map(|t| t.expose().to_owned()), files));
                format!("<{}@example.org>", mails.len())
            }
        };
        if self.waits.get() {
            stop.asked().await;
            return Sent::NotSent { wait: 0 };
        }
        if self.locked.replace(false) {
            *self.fault.lock().expect("fault") = Some(NoSend::Wait("login refused"));
            return Sent::NotSent { wait: 0 };
        }
        let sent = self.next.lock().expect("next").pop_front().unwrap_or(Sent::Accepted { reference });
        if let (Some(text), Sent::Accepted { .. } | Sent::Uncertain { .. }) = (whole, &sent) {
            self.went.lock().expect("went").push(text);
            if self.dies.replace(false) { std::panic::resume_unwind(Box::new(crate::store::Killed)); }
        }
        sent
    }

    async fn fetch(&self, reference: &str, max: u64, _: &dyn Fn() -> bool) -> Got {
        self.fetched.lock().expect("fetched").push(reference.into());
        if let Some(then) = self.at_fetch.lock().expect("at fetch").take() { then(); }
        match self.holds.lock().expect("holds").get(reference).cloned() {
            Some(Got::Bytes(bytes)) if bytes.len() as u64 > max && !self.uncut.get() => Got::Never("too large"),
            Some(got) => got,
            None => Got::Never("gone"),
        }
    }
}

impl Out {
    fn count(&self) -> usize {
        self.sent.lock().expect("sent").len()
    }

    fn then(&self, sent: Sent) {
        self.next.lock().expect("next").push_back(sent);
    }
}

struct World {
    _tmp: tempfile::TempDir,
    store: Store,
    dao: FakeDao,
    out: Out,
    now: Cell<u64>,
    step: Cell<u64>,
}

type R<'a> = Rounds<'a, FakeDao, Out>;

fn code(n: usize) -> String {
    format!("{:064x}", 0xb0 + n)
}

fn customer(n: usize) -> String {
    b::customer_id(BOT, &b::context_id(&[3; 32], "telegram", "42", CHATS[n]))
}

impl World {
    async fn new() -> World {
        World::of("telegram", "42").await
    }

    async fn of(provider: &str, account: &str) -> World {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
        create_key_file(&key).expect("key file");
        let mut store = Store::create(&data, &key).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let dao = FakeDao::new(RID, KEY);
        dao.bot_of(provider, BOT, account, [3; 32], KEY, &store.ensure_machine_key().expect("identity").public());
        for n in 0..CHATS.len() {
            dao.invite(BOT, &format!("{:016x}", n + 1), &Private::new(code(n)), 90_000);
        }
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        let access = Access { key: Private::new(KEY), credential: Private::new("credential") };
        store.found_bridge(RID, row, access).expect("bridge");
        let out = Out::default();
        *out.commits.lock().expect("commits") = Some(store.commits());
        World { _tmp: tmp, store, dao, out, now: Cell::new(0), step: Cell::new(0) }
    }

    fn rounds(&self) -> R<'_> {
        Rounds::new(&self.dao, &self.out, &self.store).expect("rounds")
    }

    fn pass(&self, secs: u64) {
        self.dao.advance(secs);
        self.now.set(self.now.get() + secs);
    }

    fn intake(&self, n: usize, op: InboundOp) {
        let id = self.step.get() + 1;
        self.step.set(id);
        let step = Inbound { id: id.to_string(), context: Private::new(CHATS[n]), at: id, contact_ms: id * 1000, ops: vec![op] };
        self.store.bridge_intake(Mark::Telegram { offset: id as i64 + 1, received_at: 0 }, &[step]).expect("intake");
    }

    fn says(&self, n: usize, text: &str) {
        let id = self.step.get() + 1;
        self.intake(n, InboundOp::Message(Incoming {
            event: format!("m:{id}"), edits: None, reply_to: None, at: id, text: Some(Private::new(text)), omitted: None,
            file: None,
        }));
    }

    /// Rounds until one moves nothing.
    async fn turn(&self, r: &mut R<'_>) -> Vec<Event> {
        let mut events = Vec::new();
        for _ in 0..40 {
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            let mut report = |e| events.push(e);
            r.sync(&mut calls, &mut report).await.expect("sync");
            if !r.round(self.now.get(), &mut calls, &mut report).await.expect("round") { return events; }
        }
        panic!("rounds without end");
    }

    /// Rounds until a part went to the messenger; the round ends with it.
    async fn until_sent(&self, r: &mut R<'_>) {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        while self.out.count() == 0 {
            r.round(self.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        }
    }

    /// Customer `n` comes in by their invitation.
    async fn admitted(&self, r: &mut R<'_>, n: usize) {
        self.intake(n, InboundOp::Redeem { code: Private::new(code(n)), name: Private::new("Aurelia"), username: None });
        self.turn(r).await;
        let op = self.store.due(self.now.get(), "").expect("due").redemptions.remove(0).op;
        self.dao.admit(BOT, &op);
        self.pass(600);
        self.turn(r).await;
    }

    fn unchecked(&self, chat: Option<&'static str>) {
        *self.out.unchecked.lock().expect("unchecked") = chat;
    }

    async fn reply(&self, r: &mut R<'_>, n: usize, text: &str) -> String {
        self.says(n, "Where is my parcel?");
        self.turn(r).await;
        let id = self.dao.reply(&customer(n), text, self.now.get() + 5000);
        self.pass(600);
        id
    }

    async fn state(&self, id: &str) -> D {
        self.dao.action(id).await.expect("action").state
    }

    fn calls(&self, call: Call) -> usize {
        self.dao.calls().iter().filter(|c| **c == call).count()
    }
}

mod email;

#[tokio::test]
async fn a_reply_leaves_part_by_part_and_ends_done() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    let events = w.turn(&mut r).await;
    let sent = w.out.sent.lock().expect("sent").clone();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|(chat, _, _)| chat == CHATS[0]));
    assert_eq!(sent.iter().map(|(_, text, _)| text.len()).sum::<usize>(), 8193);
    assert!(sent.iter().all(|(_, _, answers)| answers.is_none()));
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Part { result: "accepted", .. })).count(), 3);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn under_seats_nothing_leaves_and_the_looks_thin_out() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.seats(1, 2);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 0);
    assert_eq!(w.store.due(w.now.get(), "").expect("due").seats, [(id.clone(), 1, 2)]);
    let mut looks = Vec::new();
    for _ in 0..40 {
        let before = w.calls(Call::Action);
        w.pass(1);
        w.turn(&mut r).await;
        looks.push(w.calls(Call::Action) - before);
    }
    // after 2, 4, 8, 16 and then every 30 seconds
    let at: Vec<_> = looks.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, _)| i + 1).collect();
    assert_eq!(at, [2, 6, 14, 30]);
    assert_eq!(w.out.count(), 0);
    w.dao.seats(2, 2);
    w.pass(30);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_view_without_the_beginning_ends_no_reply() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.until_sent(&mut r).await;
    w.dao.unheard(true);
    w.turn(&mut r).await;
    w.pass(30);
    w.turn(&mut r).await;
    let rows = w.store.deliveries().expect("rows");
    assert!(rows.len() == 1 && rows[0].complete && !rows[0].owes);
    w.dao.unheard(false);
    w.pass(30);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
}

#[tokio::test]
async fn a_reply_an_earlier_machine_called_ended_waits_for_a_person() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.until_sent(&mut r).await;
    w.dao.said_ended(&id);
    for _ in 0..3 {
        w.pass(600);
        w.turn(&mut r).await;
    }
    // nothing more is sent and nothing is ended from here
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Uncertain);
    let due = w.store.due(w.now.get(), "").expect("due");
    assert!(due.reports.is_empty() && due.stopped == [(id.clone(), "said_ended".to_string())]);
    w.store.check_records().expect("valid");
    // the operator's word ends it
    w.store.drop_delivery(&id).expect("settled");
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Cancelled);
    assert!(w.out.count() == 1 && w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
}

#[tokio::test]
async fn a_reply_not_begun_that_an_earlier_machine_called_ended_is_shown_and_never_ended_from_here() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.said_ended(&id);
    let reports = w.calls(Call::Report);
    for _ in 0..3 {
        w.turn(&mut r).await;
        w.pass(600);
    }
    assert!(w.out.count() == 0 && w.store.deliveries().expect("rows").is_empty() && w.calls(Call::Report) == reports);
    let due = w.store.due(w.now.get(), "").expect("due");
    assert!(due.reports.is_empty() && due.stopped == [(id.clone(), "said_ended".to_string())]);
    assert_eq!(due.doubts, [(id.clone(), customer(0))]);
    // one look, not one a round
    let looks = w.calls(Call::Action);
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.calls(Call::Action), looks);
    // the operator's word, told by hand, ends it; the next whole list forgets it
    let report = w.store.said_ended_report(&id).expect("report").expect("shown");
    let key = w.store.ensure_machine_key().expect("key");
    let sig = b::Signed::sign_as(&report, "telegram", &w.store.bridge().expect("bridge").rid, &key).expect("sign");
    w.dao.report(ByMachine { sig, pk: key.public(), said: report }).await.expect("stored");
    assert_eq!(w.state(&id).await, D::Cancelled);
    w.pass(600);
    w.turn(&mut r).await;
    assert!(w.store.due(w.now.get(), "").expect("due").stopped.is_empty() && !w.dao.broken());
}

#[tokio::test]
async fn a_reply_shown_goes_only_with_a_whole_list_that_does_not_name_it() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "Where is my parcel?");
    w.says(1, "And mine?");
    w.turn(&mut r).await;
    // the list goes by customer: one stands on its first page, one on its third
    let (many, last) = if customer(0) < customer(1) { (0, 1) } else { (1, 0) };
    let early = w.dao.reply(&customer(many), "Yours.", w.now.get() + 50_000);
    w.dao.said_ended(&early);
    for _ in 1..2 * b::PAGE_MAX {
        w.dao.reply(&customer(many), "On its way.", w.now.get() + 50_000);
    }
    let late = w.dao.reply(&customer(last), "Yours too.", w.now.get() + 50_000);
    w.dao.said_ended(&late);
    w.pass(600);
    let kept = || {
        let known = w.store.said_ended_known();
        known.contains(&early) && known.contains(&late)
    };
    for _ in 0..400 {
        if kept() { break; }
        let mut calls = Calls { polls: 100, checks: 1000, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(kept());
    // every page of a whole list, and a list that breaks off, leave it
    for broken in [false, true] {
        w.pass(600);
        let pages = w.calls(Call::Actions);
        for page in 0..3 {
            if broken && page == 2 { w.dao.fault_at(Call::Actions, b::Error::MaybeSent); }
            let mut calls = Calls { polls: 1, checks: 0, files: 100 };
            let _ = r.round(w.now.get(), &mut calls, &mut |_| {}).await;
            assert!(kept());
        }
        w.dao.no_fault();
        assert_eq!(w.calls(Call::Actions) - pages, 3);
    }
}

#[tokio::test]
async fn a_reply_shown_that_the_dao_ended_itself_is_forgotten() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.said_ended(&id);
    w.turn(&mut r).await;
    assert_eq!(w.store.due(w.now.get(), "").expect("due").stopped.len(), 1);
    // its time passes
    w.pass(6000);
    w.turn(&mut r).await;
    w.pass(600);
    w.turn(&mut r).await;
    assert!(w.store.due(w.now.get(), "").expect("due").stopped.is_empty());
    assert!(w.store.said_ended_report(&id).expect("unknown").is_none());
}

#[tokio::test]
async fn a_former_machine_ends_no_reply_it_was_shown() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.said_ended(&id);
    w.turn(&mut r).await;
    assert!(w.store.said_ended_report(&id).expect("shown").is_some());
    w.dao.machine(BOT, "mrk_0123456789abcdef_second", &"c".repeat(64));
    w.pass(600);
    w.turn(&mut r).await;
    assert!(w.store.said_ended_report(&id).expect("gone").is_none());
    assert!(w.store.due(w.now.get(), "").expect("due").stopped.is_empty());
}

type Files<'a> = [(&'a str, &'a str, &'a [u8]); 2];
const FILES: Files = [("a.pdf", "application/pdf", b"one"), ("b.txt", "text/plain", b"two")];

fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    crate::store::hex(&sha2::Sha256::digest(bytes))
}

impl World {
    /// A customer who wrote, and a reply to them with `files`.
    async fn with_files(&self, r: &mut R<'_>, text: &str, files: &[(&str, &str, &[u8])]) -> String {
        self.admitted(r, 0).await;
        self.says(0, "Where is my parcel?");
        self.turn(r).await;
        let id = self.dao.reply_files(&customer(0), text, files, self.now.get() + 5000);
        self.pass(600);
        id
    }

    /// Rounds of one look each, until `done`.
    async fn one_look_a_round(&self, r: &mut R<'_>, done: impl Fn(&R<'_>) -> bool) {
        for _ in 0..12 {
            if done(r) { return; }
            let mut calls = Calls { polls: 100, checks: 1, files: 100 };
            r.round(self.now.get(), &mut calls, &mut |_| {}).await.expect("round");
            self.pass(60);
        }
        panic!("rounds without end");
    }

    fn names(&self) -> Vec<String> {
        self.out.files.lock().expect("files").iter().map(|f| f.1.clone()).collect()
    }
}

#[tokio::test]
async fn the_files_of_a_reply_reach_the_customer_after_its_text_in_their_order() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    w.dao.answers(&id, &["m:7"]);
    // files alone
    let alone = w.dao.reply_files(&customer(0), "", &FILES[..1], w.now.get() + 5000);
    let later = w.dao.reply(&customer(0), "Anything else?", w.now.get() + 5000);
    for _ in 0..8 {
        w.pass(600);
        w.turn(&mut r).await;
    }
    let v = w.dao.action(&id).await.expect("action");
    // the text's parts first, then one a file in their order
    assert_eq!(v.parts, Some(vec![sha(b"On its way."), sha(b"one"), sha(b"two")]));
    assert!(v.results.values().all(|x| matches!(x, b::PartResult::Accepted { .. })) && v.results.len() == 3);
    assert_eq!(v.state, D::Done);
    let files = w.out.files.lock().expect("files").clone();
    let told: Vec<_> = files.iter().map(|f| (f.0.as_str(), f.1.as_str(), f.2.as_str(), f.3.as_slice())).collect();
    assert_eq!(told, [
        (CHATS[0], "a.pdf", "application/pdf", &b"one"[..]), (CHATS[0], "b.txt", "text/plain", b"two"),
        (CHATS[0], "a.pdf", "application/pdf", b"one"),
    ]);
    // only a delivery's first part answers the customer's message
    assert!(files[0].4.is_none() && files[1].4.is_none());
    assert_eq!(w.out.sent.lock().expect("sent")[0].2.as_deref(), Some("m:7"));
    let v = w.dao.action(&alone).await.expect("action");
    assert_eq!(v.parts, Some(vec![sha(b"one")]));
    assert_eq!(v.state, D::Done);
    assert_eq!(w.state(&later).await, D::Done);
    // each file was fetched before the beginning and again at its turn
    assert_eq!(w.calls(Call::File), 6);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
    w.store.check_records().expect("valid");
}

impl World {
    /// The store closed, and the one in the folder `from` names opened in its place.
    fn reopened(self, from: impl FnOnce(&std::path::Path, &std::path::Path) -> std::path::PathBuf) -> World {
        let World { _tmp, store, dao, out, now, step } = self;
        drop(store);
        let key = _tmp.path().join("bridge.key");
        let store = Store::open(&from(_tmp.path(), &key), &key).expect("open");
        World { _tmp, store, dao, out, now, step }
    }

    fn all_sent(&self) -> usize {
        self.out.count() + self.out.files.lock().expect("files").len() + self.out.mails.lock().expect("mails").len()
    }

    /// A backup is made while the next part of a reply waits, that part leaves, and its result is lost with the host.
    async fn restored(self) -> World {
        use crate::store::backup;
        let w = self.reopened(|tmp, key| {
            backup::make(&tmp.join("data"), key, &tmp.join("backup")).expect("backup");
            tmp.join("data")
        });
        let (mut r, sent) = (w.rounds(), w.all_sent());
        w.pass(60);
        for _ in 0..20 {
            if w.all_sent() > sent { break; }
            r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
        }
        assert_eq!(w.all_sent(), sent + 1);
        drop(r);
        let w = w.reopened(|tmp, key| {
            backup::restore(&tmp.join("restored"), key, &tmp.join("backup"), false).expect("restore");
            tmp.join("restored")
        });
        w.store.accept_old_state().expect("accepted");
        w
    }

    /// The part waits for the operator, whose word is all that carries the reply on.
    async fn doubted(&self, id: &str, part: u32) {
        let sent = self.all_sent();
        let mut r = self.rounds();
        for _ in 0..4 {
            self.turn(&mut r).await;
            self.pass(60);
        }
        assert_eq!((self.all_sent(), self.state(id).await), (sent, D::Uncertain));
        let v = self.dao.action(id).await.expect("action");
        let b::PartResult::Uncertain { reason } = &v.results[&part] else { panic!("no doubt on part {part}") };
        assert_eq!(reason.expose(), "restored state");
        self.store.check_records().expect("valid");
        self.store.resolve_delivery(id, b::Step::Accepted { part, reference: "operator".into() }, self.now.get()).expect("resolve");
        for _ in 0..4 {
            self.turn(&mut r).await;
            self.pass(60);
        }
        // the parts behind it go by themselves
        let parts = v.parts.expect("parts").len();
        assert_eq!((self.all_sent(), self.state(id).await), (sent + parts - part as usize - 1, D::Done));
        assert!(!self.dao.broken() && self.store.deliveries().expect("rows").is_empty());
        self.store.check_records().expect("valid");
    }
}

#[tokio::test]
async fn a_part_leaves_within_two_minutes_of_the_last_look() {
    let w = World::new().await;
    let mut r = w.rounds();
    let looks = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let at = looks.clone();
    crate::testing::dao::at_look(Some(Box::new(move || {
        at.borrow_mut().push(std::time::Instant::now());
        std::thread::sleep(std::time::Duration::from_millis(20));
    })));
    w.with_files(&mut r, "On its way.", &FILES[..1]).await;
    for n in 1..=2 {
        for _ in 0..20 {
            if w.all_sent() == n { break; }
            looks.borrow_mut().clear();
            r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
        }
        assert_eq!(w.all_sent(), n);
        let looked = w.out.by.lock().expect("by")[n - 1] - LEAVE;
        let looks = looks.borrow();
        // the text on one look, the file on the second of two
        let (last, before) = (looks[looks.len() - 1], looks.len().checked_sub(2).map(|i| looks[i]));
        assert!(looked <= last && before.is_none_or(|before| looked > before), "part {n} of {} looks", looks.len());
    }
    crate::testing::dao::at_look(None);
}

#[tokio::test]
async fn after_an_old_state_was_accepted_the_operator_decides_the_part_that_waited() {
    for part in 0..3 {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        for _ in 0..part { w.out.then(Sent::Accepted { reference: "1".into() }); }
        w.out.then(Sent::NotSent { wait: 0 });
        let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
        w.turn(&mut r).await;
        assert_eq!((w.out.count(), w.state(&id).await), (part + 1, D::Begun));
        drop(r);
        w.restored().await.doubted(&id, part as u32).await;
    }
}

#[tokio::test]
async fn after_an_old_state_was_accepted_the_operator_decides_a_file_that_waited() {
    for part in 1..3 {
        let w = World::new().await;
        let mut r = w.rounds();
        let id = w.with_files(&mut r, "On its way.", &FILES).await;
        for _ in 0..part { w.out.then(Sent::Accepted { reference: "1".into() }); }
        w.out.then(Sent::NotSent { wait: 0 });
        w.turn(&mut r).await;
        assert_eq!((w.all_sent(), w.state(&id).await), (part + 1, D::Begun));
        drop(r);
        w.restored().await.doubted(&id, part as u32).await;
    }
}

#[tokio::test]
async fn a_file_that_cannot_be_had_is_refused_by_word_and_the_next_part_goes() {
    let w = World::new().await;
    let mut r = w.rounds();
    let big = vec![7u8; b::FILE_OUT_MAX as usize + 1];
    let files: [(&str, &str, &[u8]); 4] = [("gone", "a/b", b"one"), ("other", "a/b", b"two"), ("big", "a/b", &big), ("fine", "a/b", b"four")];
    let id = w.with_files(&mut r, "", &files).await;
    w.dao.file_fault(&id, 0, true);
    w.dao.file_fault(&id, 1, false);
    w.turn(&mut r).await;
    let v = w.dao.action(&id).await.expect("action");
    let reason = |part: u32| match &v.results[&part] {
        b::PartResult::Refused { reason } => reason.expose().to_owned(),
        _ => "not refused".into(),
    };
    assert_eq!([reason(0), reason(1), reason(2)], ["not found", "not the file named", "too large"]);
    assert!(matches!(v.results[&3], b::PartResult::Accepted { .. }));
    assert_eq!(v.state, D::Done);
    assert_eq!(w.names(), ["fine"]);
    // the one over the bridge's size is not asked for
    assert_eq!(w.calls(Call::File), 6);
    assert!(!w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn nothing_begins_before_every_file_was_had_once() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    w.dao.fault_at(Call::File, b::Error::NotSent);
    for _ in 0..3 {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        r.sync(&mut calls, &mut |_| {}).await.expect("sync");
        assert!(matches!(r.round(w.now.get(), &mut calls, &mut |_| {}).await, Err(Halt::Dao(b::Error::NotSent))));
        w.pass(60);
    }
    let v = w.dao.action(&id).await.expect("action");
    assert!(v.parts.is_none() && v.state == D::Waiting);
    assert!(w.out.count() == 0 && w.store.deliveries().expect("rows").is_empty());
    w.dao.no_fault();
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    assert_eq!(w.names(), ["a.pdf", "b.txt"]);
}

#[tokio::test]
async fn files_are_fetched_on_a_budget_of_their_own() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    let text = w.dao.reply(&customer(0), "Anything else?", w.now.get() + 5000);
    // without it nothing of the reply begins, and nothing else waits for it
    let round = |files: u32| Calls { polls: 100, checks: 100, files };
    for _ in 0..4 {
        let mut calls = round(0);
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        assert_eq!((calls.polls > 90, calls.checks > 90), (true, true));
        w.pass(60);
    }
    assert!(w.dao.action(&id).await.expect("action").parts.is_none());
    assert_eq!(w.calls(Call::File), 0);
    // one file a round: two before the beginning, then one at each turn
    for had in 1..=4 {
        let mut calls = round(1);
        for _ in 0..4 {
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
            w.pass(60);
        }
        assert_eq!((w.calls(Call::File), calls.files), (had, 0));
        assert_eq!(w.dao.action(&id).await.expect("action").parts.is_some(), had >= 2);
        assert_eq!(w.names().len(), had.saturating_sub(2));
    }
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    assert_eq!(w.state(&text).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_file_in_doubt_is_never_sent_again_and_one_not_sent_is() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "", &FILES).await;
    w.out.then(Sent::NotSent { wait: 5 });
    w.out.then(Sent::Uncertain { reason: "no answer" });
    w.turn(&mut r).await;
    assert_eq!(w.names(), ["a.pdf"]);
    assert!(w.dao.action(&id).await.expect("action").results.is_empty());
    w.pass(60);
    w.turn(&mut r).await;
    // sent again after a certain failure, and then in doubt
    assert_eq!(w.names(), ["a.pdf", "a.pdf"]);
    for _ in 0..4 {
        w.pass(600);
        w.turn(&mut r).await;
    }
    assert_eq!(w.names(), ["a.pdf", "a.pdf"]);
    let v = w.dao.action(&id).await.expect("action");
    assert!(matches!(v.results[&0], b::PartResult::Uncertain { .. }) && v.state == D::Uncertain);
    assert!(!w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_customer_blocked_while_a_file_is_fetched_gets_nothing_of_it() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.out.count() == 1 && w.names().is_empty() && w.calls(Call::File) == 2);
    w.dao.block_at_file(&customer(0));
    for _ in 0..3 {
        w.turn(&mut r).await;
        w.pass(600);
    }
    // the file came, the look after it said no, and nothing is marked as on its way
    assert_eq!(w.calls(Call::File), 3);
    assert!(w.names().is_empty());
    let v = w.dao.action(&id).await.expect("action");
    assert!(v.results.len() == 1 && !w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_file_fetched_without_a_look_left_goes_with_the_next_look_and_is_fetched_once() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "", &FILES[..1]).await;
    // one look a round: the one that fetches has none left for after it
    w.one_look_a_round(&mut r, |r| r.kept.is_some()).await;
    assert!(w.names().is_empty() && w.calls(Call::File) == 2);
    w.one_look_a_round(&mut r, |r| r.kept.is_none()).await;
    assert_eq!(w.names(), ["a.pdf"]);
    // once before the beginning and once at its turn
    assert_eq!(w.calls(Call::File), 2);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    assert!(r.kept.is_none() && !w.dao.broken());
}

#[tokio::test]
async fn a_file_kept_for_its_look_is_dropped_when_that_look_says_no() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "", &FILES[..1]).await;
    w.one_look_a_round(&mut r, |r| r.kept.is_some()).await;
    assert!(w.names().is_empty());
    // while it is kept no other file is fetched: one file in memory
    let other = b::File { name: Private::new("b.txt"), mime: Private::new("text/plain"), size: 3, sha256: sha(b"two") };
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let files = w.calls(Call::File);
    assert!(matches!(r.fetch(&id, &other, w.now.get(), &mut calls, &mut |_| {}).await, Ok(deliver::Fetched::NoCall)));
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    let mut none = Calls { polls: 100, checks: 0, files: 100 };
    r.round(w.now.get(), &mut none, &mut |_| {}).await.expect("round");
    assert!(w.calls(Call::File) == files && w.fetched().is_empty() && r.kept.is_some());
    // the reply stays in the list, held: the look that says so drops the file
    w.dao.hold(&customer(0), 3000);
    let looks = w.calls(Call::Action);
    w.one_look_a_round(&mut r, |r| r.kept.is_none()).await;
    assert_eq!(w.calls(Call::Action), looks + 1);
    assert!(w.names().is_empty() && !w.dao.broken());
    // and the customer's file comes now
    w.turn(&mut r).await;
    assert_eq!(w.fetched(), ["f1"]);
}

#[tokio::test]
async fn two_replies_with_a_file_each_both_leave_on_one_look_a_round() {
    let w = World::new().await;
    let mut r = w.rounds();
    let mut ids = Vec::new();
    for n in 0..3 {
        w.admitted(&mut r, n).await;
        w.says(n, "Where is my parcel?");
        w.turn(&mut r).await;
        ids.push(w.dao.reply_files(&customer(n), "", &FILES[..1], w.now.get() + 50_000));
    }
    w.pass(600);
    for _ in 0..40 {
        if w.names().len() == 3 { break; }
        let mut calls = Calls { polls: 100, checks: 1, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        w.pass(60);
    }
    assert_eq!(w.names(), ["a.pdf", "a.pdf", "a.pdf"]);
    // each file once before the beginning and once at its turn: none was fetched for nothing
    assert_eq!(w.calls(Call::File), 6);
    w.turn(&mut r).await;
    for id in &ids {
        assert_eq!(w.state(id).await, D::Done);
    }
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_node_that_does_not_say_how_large_a_file_may_be_gets_none_and_all_else_goes_on() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    let mut r = w.rounds();
    w.store.set_files_max(u64::MAX);
    w.dao.fault_at(Call::FilesMax, b::Error::Refused(No::NotFound));
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    w.says(1, "Mine goes.");
    w.turn(&mut r).await;
    assert!(w.fetched().is_empty());
    assert_eq!((w.dao.told(&customer(0)).len(), w.dao.told(&customer(1)).len()), (0, 1));
}

#[tokio::test]
async fn a_file_brought_once_is_taken_again_only_as_the_same_source_and_bytes() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f0", Some(1)), ("f1", Some(3))]);
    let event = w.store.due(w.now.get(), "").expect("due").bring.remove(0).event;
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(w.calls(Call::Upload), 1);
    w.store.event_answers(&[(customer(0), event.clone(), crate::bridge::EventResult::FileMissing)]).expect("missing");
    let again = w.store.due(w.now.get(), "").expect("due").bring.remove(0);
    assert_eq!(again.was, Some((1, sha(b"one"))));
    let file = |bytes: &[u8]| b::File { name: Private::new("a.pdf"), mime: Private::new("application/pdf"), size: 3, sha256: sha(bytes) };
    assert!(w.store.event_file(&customer(0), &event, file(b"two"), 1).is_err());
    assert!(w.store.event_file(&customer(0), &event, file(b"one"), 0).is_err());
    w.store.event_file(&customer(0), &event, file(b"one"), 1).expect("the same");
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn another_machine_named_while_a_file_is_fetched_gets_nothing_sent() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.out.count() == 1 && w.names().is_empty() && w.calls(Call::File) == 2);
    w.dao.machine_at_file(&"c".repeat(64));
    w.pass(600);
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let looks = w.calls(Call::Action);
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    // noticed by the look after the fetch, not by a later one
    assert_eq!((w.calls(Call::File), w.calls(Call::Action) - looks), (3, 2));
    assert!(w.names().is_empty() && r.former);
    assert!(w.store.deliveries().expect("rows").iter().all(|d| d.next == Some(1)));
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_stop_during_the_look_after_a_fetch_sends_no_part() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.out.count() == 1 && w.names().is_empty() && w.calls(Call::File) == 2);
    w.pass(600);
    // the round's first look finds the file part, the second comes after its fetch
    let (stopping, mut looks) = (r.stopping.clone(), 0);
    crate::testing::dao::at_look(Some(Box::new(move || {
        looks += 1;
        if looks == 2 { stopping.set(true); }
    })));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    crate::testing::dao::at_look(None);
    assert!(r.stopping.get() && w.calls(Call::File) == 3);
    assert!(w.names().is_empty());
    // nothing is marked as on its way: a bridge that starts again sends the files, and nothing is in doubt
    assert!(w.store.due(w.now.get(), "").expect("due").uncertain.is_empty());
    let mut r = w.rounds();
    for _ in 0..4 {
        w.turn(&mut r).await;
        w.pass(600);
    }
    assert_eq!(w.names(), ["a.pdf", "b.txt"]);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_stop_while_a_file_is_on_its_way_sends_it_no_more() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.out.count() == 1 && w.names().is_empty() && w.calls(Call::File) == 2);
    w.dao.slow_file(true);
    // the reply rests after looks that moved nothing, and the run's clock stands
    w.pass(600);
    let looks = w.calls(Call::Action);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let run = r.run(stopped, quick(), || w.now.get(), |_| {});
    let watch = async {
        for _ in 0..5000 {
            if w.calls(Call::File) > 2 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let looks = w.calls(Call::Action);
        stop.send_replace(true);
        looks
    };
    let (ended, at_fetch) = tokio::join!(run, watch);
    ended.expect("run");
    // the fetch under way ended, and no look and no part came after it
    assert_eq!((w.calls(Call::File), w.calls(Call::Action)), (3, at_fetch));
    assert!(w.names().is_empty() && at_fetch > looks);
    w.store.check_records().expect("valid");

    // a customer's file likewise: fetched, and not brought
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    let stopping = r.stopping.clone();
    *w.out.at_fetch.lock().expect("at fetch") = Some(Box::new(move || stopping.set(true)));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!((w.fetched().len(), w.calls(Call::Upload)), (1, 0));
    assert_eq!(w.store.due(w.now.get(), "").expect("due").bring.len(), 1);
}

#[tokio::test]
async fn a_file_waits_under_a_stop_and_is_refused_by_no_stop() {
    let w = World::new().await;
    let mut r = w.rounds();
    let id = w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.out.count() == 1 && w.names().is_empty());
    w.dao.hold(&customer(0), 3000);
    w.turn(&mut r).await;
    w.pass(600);
    w.turn(&mut r).await;
    let v = w.dao.action(&id).await.expect("action");
    assert!(w.names().is_empty() && v.results.len() == 1 && v.state == D::Begun);
    w.dao.release(&customer(0));
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    assert_eq!(w.names(), ["a.pdf", "b.txt"]);
}

impl World {
    /// Customer `n` sends a document the messenger holds under each of `sources`, with a caption or without.
    fn sends(&self, n: usize, caption: Option<&str>, sources: &[(&str, Option<u64>)]) {
        let id = self.step.get() + 1;
        self.intake(n, InboundOp::Message(Incoming {
            event: format!("m:{id}"), edits: None, reply_to: None, at: id, text: caption.map(Private::new),
            omitted: Some("document".into()),
            file: Some(b::Carried {
                sources: sources.iter().map(|(reference, size)| (Private::new(*reference), *size)).collect(),
                name: Private::new("a.pdf"), mime: Private::new("application/pdf"),
            }),
        }));
    }

    fn holds(&self, reference: &str, got: Got) {
        self.out.holds.lock().expect("holds").insert(reference.into(), got);
    }

    fn fetched(&self) -> Vec<String> {
        self.out.fetched.lock().expect("fetched").clone()
    }
}

type Told = (Option<String>, Option<String>, usize);

fn told(text: Option<&str>, omitted: Option<&str>, files: usize) -> Told {
    (text.map(Into::into), omitted.map(Into::into), files)
}

#[tokio::test]
async fn a_customers_file_is_brought_before_its_event_and_the_event_names_it() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.holds("f2", Got::Bytes(b"two".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.says(0, "And then?");
    w.sends(0, None, &[("f2", None)]);
    w.turn(&mut r).await;
    // in the customer's order, the caption with its file and no word for it
    assert_eq!(w.dao.told(&customer(0)), [told(Some("See this."), None, 1), told(Some("And then?"), None, 0), told(None, None, 1)]);
    assert_eq!(w.dao.files_of(&customer(0)), [("a.pdf".to_owned(), b"one".to_vec()), ("a.pdf".to_owned(), b"two".to_vec())]);
    assert_eq!((w.calls(Call::Upload), w.fetched().len()), (2, 2));
    assert!(w.store.due(w.now.get(), "").expect("due").bring.is_empty() && !w.dao.broken());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_file_that_cannot_be_brought_leaves_its_word_beside_the_caption() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 65_536, per_min: 9, per_hour: 20 });
    w.holds("grown", Got::Bytes(vec![1; 65_537]));
    w.holds("empty", Got::Bytes(Vec::new()));
    // larger than the DAO takes by what the messenger said, gone, larger than it said, and nothing at all
    w.sends(0, Some("One."), &[("large", Some(65_537))]);
    w.sends(0, Some("Two."), &[("gone", Some(3))]);
    w.sends(0, None, &[("grown", Some(3))]);
    w.sends(0, Some("Four."), &[("empty", None)]);
    let events = w.turn(&mut r).await;
    let (large, gone, refused) = (Some("document: too_large"), Some("document: gone"), Some("document: refused"));
    assert_eq!(w.dao.told(&customer(0)), [told(Some("One."), large, 0), told(Some("Two."), gone, 0), told(None, large, 0), told(Some("Four."), refused, 0)]);
    // what is too large by its own word is not asked for, and nothing went to the DAO
    assert_eq!(w.fetched(), ["gone", "grown", "empty"]);
    assert_eq!(w.calls(Call::Upload), 0);
    let why: Vec<_> = events.iter().filter_map(|e| match e {
        Event::Odd { what: "file", why } => Some(*why),
        _ => None,
    }).collect();
    assert_eq!(why, ["too large", "gone", "too large", "refused"]);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn of_several_sizes_the_largest_the_dao_takes_is_brought() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    for (reference, size) in [("s", 1000), ("m", 60_000), ("l", 200_000)] {
        w.holds(reference, Got::Bytes(vec![7; size]));
    }
    let sizes = [("s", Some(1000)), ("m", Some(60_000)), ("l", Some(200_000))];
    w.sends(0, None, &sizes);
    w.turn(&mut r).await;
    assert_eq!(w.fetched(), ["m"]);
    // the DAO voted more for this key: heard when it is asked again
    w.dao.set_files_max(6_000_000);
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 300_000, per_min: 9, per_hour: 20 });
    let mut later = w.rounds();
    w.sends(0, None, &sizes);
    w.turn(&mut later).await;
    assert_eq!(w.fetched(), ["m", "l"]);
    assert_eq!(w.store.files_max(), Some(b::FILE_IN_MAX));
    assert_eq!(w.dao.files_of(&customer(0)).iter().map(|f| f.1.len()).collect::<Vec<_>>(), [60_000, 200_000]);
}

#[tokio::test]
async fn a_file_the_dao_kept_its_hour_is_brought_again_with_the_same_bytes() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.dao.fault_at(Call::Events, b::Error::NotSent);
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    // the file is brought in one round, and its event would go in the next
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err());
    assert_eq!(w.calls(Call::Upload), 1);
    w.store.check_records().expect("valid");
    w.dao.no_fault();
    w.pass(3600);
    w.turn(&mut r).await;
    w.pass(60);
    w.turn(&mut r).await;
    assert_eq!(w.calls(Call::Upload), 2);
    assert_eq!(w.dao.told(&customer(0)), [told(Some("See this."), None, 1)]);
    assert_eq!(w.dao.files_of(&customer(0)), [("a.pdf".to_owned(), b"one".to_vec())]);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_former_machine_brings_no_file() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.dao.machine(BOT, "mrk_0123456789abcdef_second", &"c".repeat(64));
    w.turn(&mut r).await;
    assert!(w.fetched().is_empty() && w.calls(Call::Upload) == 0 && w.dao.told(&customer(0)).is_empty());
    // it stays the event's, for the day this machine is named again
    assert_eq!(w.store.due(w.now.get(), "").expect("due").bring.len(), 1);
}

#[tokio::test]
async fn a_machine_replaced_in_the_middle_of_a_round_brings_no_file() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.says(0, "Where is my parcel?");
    w.turn(&mut r).await;
    w.dao.reply(&customer(0), "On its way.", w.now.get() + 5000);
    w.pass(600);
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    // the list names the reply; no look yet, and no file
    let mut calls = Calls { polls: 100, checks: 0, files: 0 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(!r.fresh.is_empty() && w.fetched().is_empty());
    w.dao.machine(BOT, KEY, &"c".repeat(64));
    // the look at the reply says so, in the round that would bring the file
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(r.former && w.fetched().is_empty() && w.calls(Call::Upload) == 0);
}

#[tokio::test]
async fn a_key_refused_when_the_size_of_files_is_asked_ends_the_round() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.dao.fault_at(Call::FilesMax, b::Error::Refused(No::InvalidKey));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let ended = r.sync(&mut calls, &mut |_| {}).await;
    assert!(matches!(ended, Err(Halt::Dao(b::Error::Refused(No::InvalidKey)))), "{ended:?}");
    // a call that only failed is no word of the DAO
    w.dao.fault_at(Call::FilesMax, b::Error::NotSent);
    r.sync(&mut calls, &mut |_| {}).await.expect("sync");
}

#[tokio::test]
async fn a_file_brought_again_comes_from_the_same_source_with_the_same_bytes() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    for n in 0..2 {
        w.holds(&format!("m{n}"), Got::Bytes(vec![7; 60_000]));
        w.holds(&format!("l{n}"), Got::Bytes(vec![7; 200_000]));
    }
    w.sends(0, None, &[("m0", Some(60_000)), ("l0", Some(200_000))]);
    w.sends(1, None, &[("m1", Some(60_000)), ("l1", Some(200_000))]);
    w.dao.fault_at(Call::Events, b::Error::NotSent);
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    // a round brings one: the second comes with no poll left for the event of the first
    r.round(w.now.get(), &mut Calls { polls: 0, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err());
    let mut first = w.fetched();
    first.sort();
    assert_eq!(first, ["m0", "m1"]);
    // the hour passes, the DAO takes larger files by now, and one customer's file is another at the messenger
    w.dao.no_fault();
    w.dao.set_files_max(6_000_000);
    for n in 0..2 {
        w.dao.limits(&customer(n), Limits { open: 9, bytes: 300_000, per_min: 9, per_hour: 20 });
    }
    w.holds("m1", Got::Bytes(vec![8; 60_000]));
    w.pass(3600);
    let mut r = w.rounds();
    for _ in 0..8 {
        w.turn(&mut r).await;
        w.pass(60);
    }
    assert!(w.fetched().iter().all(|f| f.starts_with('m')), "{:?}", w.fetched());
    assert_eq!(w.dao.told(&customer(0)), [told(None, None, 1)]);
    assert_eq!(w.dao.told(&customer(1)), [told(None, Some("document: gone"), 0)]);
    assert_eq!(w.dao.files_of(&customer(0)), [("a.pdf".to_owned(), vec![7; 60_000])]);
    assert!(w.dao.files_of(&customer(1)).is_empty());
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_file_the_dao_does_not_take_goes_as_refused_and_one_too_large_asks_the_size_anew() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.dao.fault_at(Call::Upload, b::Error::Refused(No::Malformed { why: Private::new("no") }));
    w.turn(&mut r).await;
    assert_eq!(w.dao.told(&customer(0)), [told(Some("See this."), Some("document: refused"), 0)]);
    w.dao.no_fault();
    // the DAO takes less than it said: one upload for nothing, and the next file is not even fetched
    w.dao.set_files_max(1000);
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 65_536, per_min: 9, per_hour: 20 });
    w.holds("f2", Got::Bytes(vec![7; 2000]));
    w.sends(0, None, &[("f2", Some(2000))]);
    w.sends(0, None, &[("f2", Some(2000))]);
    let uploads = w.calls(Call::Upload);
    w.turn(&mut r).await;
    assert_eq!((w.calls(Call::Upload) - uploads, w.fetched()), (1, vec!["f1".to_owned(), "f2".to_owned()]));
    assert_eq!(w.dao.told(&customer(0))[1..], [told(None, Some("document: too_large"), 0), told(None, Some("document: too_large"), 0)]);

    // a messenger that gives more than it was asked for: nothing of it goes to the DAO
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.out.uncut.set(true);
    w.holds("f1", Got::Bytes(vec![7; 65_537]));
    w.sends(0, None, &[("f1", None)]);
    w.turn(&mut r).await;
    assert_eq!(w.calls(Call::Upload), 0);
    assert_eq!(w.dao.told(&customer(0)), [told(None, Some("document: too_large"), 0)]);
}

#[tokio::test]
async fn a_new_key_asks_anew_how_large_a_file_may_be() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.dao.set_files_max(6_000_000);
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 900_000, per_min: 9, per_hour: 20 });
    for (reference, size) in [("m", 60_000), ("l", 200_000)] {
        w.holds(reference, Got::Bytes(vec![7; size]));
    }
    let sizes = [("m", Some(60_000)), ("l", Some(200_000))];
    let mut r = w.rounds();
    w.sends(0, None, &sizes);
    w.turn(&mut r).await;
    assert_eq!(w.fetched(), ["l"]);
    w.dao.set_files_max(65_536);
    w.store.renew_key(&Private::new(KEY)).expect("key");
    assert_eq!(w.store.files_max(), None);
    w.sends(0, None, &sizes);
    // noticed by a round, without a look at the bot's row before it
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(w.fetched(), ["l", "m"]);
    assert_eq!(w.store.files_max(), Some(65_536));
}

#[tokio::test]
async fn the_size_of_files_is_asked_again_after_ten_minutes() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let old = |r: &mut R<'_>, secs| {
        let (max, _) = r.files_max.expect("asked");
        r.files_max = Some((max, std::time::Instant::now().checked_sub(std::time::Duration::from_secs(secs)).expect("time")));
    };
    let calls = || Calls { polls: 100, checks: 100, files: 100 };
    let asked = w.calls(Call::FilesMax);
    w.dao.set_files_max(1000);
    old(&mut r, 590);
    r.sync(&mut calls(), &mut |_| {}).await.expect("sync");
    assert_eq!((w.calls(Call::FilesMax), w.store.files_max()), (asked, Some(65_536)));
    old(&mut r, 600);
    r.sync(&mut calls(), &mut |_| {}).await.expect("sync");
    assert_eq!((w.calls(Call::FilesMax), w.store.files_max()), (asked + 1, Some(1000)));

    // a round that brings a file asks by itself, without a look at the bot before it
    w.dao.set_files_max(2);
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    old(&mut r, 600);
    r.round(w.now.get(), &mut calls(), &mut |_| {}).await.expect("round");
    assert_eq!((w.calls(Call::FilesMax), w.store.files_max(), w.fetched().len()), (asked + 2, Some(2), 0));
}

#[tokio::test]
async fn an_answer_about_the_size_for_a_key_replaced_meanwhile_is_not_taken() {
    for by_round in [false, true] {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.dao.set_files_max(1000);
        let mut r = w.rounds();
        w.store.set_files_max(u64::MAX);
        w.holds("f1", Got::Bytes(b"one".to_vec()));
        w.sends(0, None, &[("f1", Some(3))]);
        w.dao.slow_size(true);
        let mut calls = Calls { polls: 100, checks: 100, files: 0 };
        // the old key's answer is on its way
        let replaced = async {
            assert_eq!(w.calls(Call::FilesMax), 2);
            w.store.renew_key(&Private::new(KEY)).expect("key");
            w.dao.set_files_max(2);
            w.dao.slow_size(false);
        };
        if by_round {
            calls.polls = 1;
            tokio::join!(async { r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round") }, replaced);
        } else {
            tokio::join!(async { r.sync(&mut calls, &mut |_| {}).await.expect("sync") }, replaced);
        }
        assert!(w.store.files_max().is_none() && r.files_max.is_none(), "by a round: {by_round}");
        w.turn(&mut r).await;
        assert_eq!((w.store.files_max(), w.fetched().len()), (Some(2), 0));
        assert_eq!(w.dao.told(&customer(0)), [told(None, Some("document: too_large"), 0)]);
    }
}

#[tokio::test]
async fn a_customer_over_their_limit_rests_from_the_answer_on() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.dao.limits(&customer(1), Limits { open: 9, bytes: 65_536, per_min: 1, per_hour: 20 });
    w.says(1, "First.");
    w.turn(&mut r).await;
    w.says(1, "Second.");
    // the file before it takes its time
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    *w.out.at_fetch.lock().expect("at fetch") = Some(Box::new(|| std::thread::sleep(std::time::Duration::from_millis(2100))));
    r.turns.1 = 0;
    r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
    assert_eq!(w.fetched().len(), 1);
    let (until, why) = r.resting[&customer(1)];
    assert!(why == "limit" && (w.now.get() + 62..w.now.get() + 90).contains(&until), "{until}");
}

#[tokio::test]
async fn one_poll_a_round_still_brings_a_file() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    // a run that never heard how large a file may be
    let mut r = w.rounds();
    w.store.set_files_max(u64::MAX);
    for _ in 0..3 {
        let mut calls = Calls { polls: 1, checks: 100, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert_eq!(w.calls(Call::Upload), 1);
}

#[tokio::test]
async fn the_fifth_failure_is_the_files_end_by_the_same_commit() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    let event = w.store.due(w.now.get(), "").expect("due").bring.remove(0).event;
    for _ in 1..5 {
        assert!(!w.store.event_file_failed(&customer(0), &event).expect("failed"));
    }
    // killed before the fifth is stored: the file is still to bring, and the fifth comes again
    let World { _tmp: tmp, store, .. } = w;
    store.kill_at(1, false);
    let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.event_file_failed(&customer(0), &event)));
    assert!(crash.is_err());
    drop(store);
    let mut store = Store::open(&tmp.path().join("data"), &tmp.path().join("bridge.key")).expect("open");
    assert_eq!(store.due(0, "").expect("due").bring.len(), 1);
    // killed after it: stored with the event's end, never the one without the other
    store.kill_at(1, true);
    let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.event_file_failed(&customer(0), &event)));
    assert!(crash.is_err());
    drop(store);
    store = Store::open(&tmp.path().join("data"), &tmp.path().join("bridge.key")).expect("open");
    let due = store.due(0, "").expect("due");
    assert!(due.bring.is_empty());
    assert_eq!((due.events[0].omitted.as_deref(), due.events[0].omitted_why.as_deref()), (Some("document"), Some("gone")));
    store.check_records().expect("valid");
}

#[test]
fn of_a_files_sizes_the_largest_known_to_fit_is_chosen() {
    let sources = |sizes: &[Option<u64>]| sizes.iter().map(|s| (Private::new("f"), *s)).collect::<Vec<_>>();
    let chosen = |sizes: &[Option<u64>]| round::choose(&sources(sizes), 100).map(|(i, _)| i);
    assert_eq!(chosen(&[Some(10), Some(100), Some(101)]), Some(1));
    // one that names no size does not push aside one that fits
    assert_eq!(chosen(&[Some(10), Some(60), None]), Some(1));
    assert_eq!(chosen(&[Some(101), None, None]), Some(2));
    assert_eq!(chosen(&[Some(101), Some(200)]), None);
}

#[tokio::test]
async fn what_is_over_is_forgotten() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 65_536, per_min: 1, per_hour: 20 });
    w.says(0, "One.");
    w.says(0, "Two.");
    w.turn(&mut r).await;
    assert_eq!(w.store.seen(0).resting.len(), 1);
    w.pass(120);
    w.turn(&mut r).await;
    // read at a time before every rest: nothing is kept that the round let go
    assert!(w.store.seen(0).resting.is_empty() && r.resting.is_empty());
    assert_eq!(w.dao.told(&customer(0)).len(), 2);

    // a reply whose files were had in part, and which the list names no more
    let id = w.dao.reply_files(&customer(0), "", &FILES, w.now.get() + 5000);
    w.pass(600);
    let mut calls = Calls { polls: 100, checks: 100, files: 1 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(r.had.get(&id), Some(&1));
    w.pass(6000);
    let mut calls = Calls { polls: 100, checks: 0, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(r.had.is_empty() && r.fresh.is_empty());
}

#[tokio::test]
async fn text_and_file_over_the_customers_limit_go_again_without_the_file() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.dao.limits(&customer(0), Limits { open: 3, bytes: 10, per_min: 5, per_hour: 20 });
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.turn(&mut r).await;
    assert_eq!(w.dao.told(&customer(0)), [told(Some("See this."), Some("document: too_large"), 0)]);
    assert_eq!(w.store.due(w.now.get(), "").expect("due").dropped, 0);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_messenger_that_does_not_give_the_file_is_asked_five_times() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.holds("f1", Got::NotNow { wait: 40 });
    w.sends(0, Some("See this."), &[("f1", Some(3))]);
    w.says(0, "And then?");
    w.says(1, "Mine goes.");
    w.turn(&mut r).await;
    // the customer's later message waits behind the file, nobody else does
    assert_eq!((w.dao.told(&customer(0)).len(), w.dao.told(&customer(1)).len()), (0, 1));
    w.pass(39);
    w.turn(&mut r).await;
    assert_eq!(w.fetched().len(), 1);
    for _ in 0..6 {
        w.pass(41);
        w.turn(&mut r).await;
    }
    assert_eq!(w.fetched().len(), 5);
    assert_eq!(w.dao.told(&customer(0)), [told(Some("See this."), Some("document: gone"), 0), told(Some("And then?"), None, 0)]);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_customers_file_takes_a_call_of_the_files_and_an_upload_cut_off_is_made_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(0, None, &[("f1", Some(3))]);
    for _ in 0..3 {
        let mut calls = Calls { polls: 100, checks: 100, files: 0 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.fetched().is_empty() && w.dao.told(&customer(0)).is_empty());
    w.dao.fault_at(Call::Upload, b::Error::MaybeSent);
    let mut calls = Calls { polls: 100, checks: 100, files: 1 };
    assert!(!r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("the file rests, the round goes on"));
    assert_eq!(calls.files, 0);
    w.dao.no_fault();
    w.pass(60);
    w.turn(&mut r).await;
    assert_eq!((w.calls(Call::Upload), w.dao.told(&customer(0))), (2, vec![told(None, None, 1)]));
}

#[tokio::test]
async fn one_customer_on_hold_keeps_nobody_else_waiting() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "Where is my parcel?");
    w.says(1, "And mine?");
    w.turn(&mut r).await;
    let held = w.dao.reply(&customer(0), "Later.", w.now.get() + 5000);
    let free = w.dao.reply(&customer(1), "Now.", w.now.get() + 5000);
    w.dao.hold(&customer(0), 3000);
    w.pass(600);
    w.turn(&mut r).await;
    let sent = w.out.sent.lock().expect("sent").clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0 == CHATS[1] && sent[0].1 == "Now.");
    assert_eq!(w.state(&free).await, D::Done);
    assert_eq!(w.state(&held).await, D::Waiting);
    w.dao.release(&customer(0));
    w.turn(&mut r).await;
    assert_eq!(w.state(&held).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_part_in_doubt_is_never_sent_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    let events = w.turn(&mut r).await;
    assert!(events.contains(&Event::Part { action: id.clone(), part: 0, result: "uncertain" }));
    for _ in 0..5 {
        w.pass(60);
        // its own doubt is nothing odd: the operator's word is awaited
        assert_eq!(w.turn(&mut r).await, []);
    }
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Uncertain);
    assert_eq!(w.store.due(w.now.get(), "").expect("due").uncertain, [(id, 0)]);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_reply_that_cannot_move_is_looked_at_ever_more_rarely() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    w.turn(&mut r).await;
    let before = w.calls(Call::Action);
    for _ in 0..60 {
        w.pass(1);
        w.turn(&mut r).await;
    }
    // after 2, 4, 8, 16 and then every 30 seconds
    assert!((4..=6).contains(&(w.calls(Call::Action) - before)));
}

#[tokio::test]
async fn a_part_surely_not_sent_waits_and_goes_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::NotSent { wait: 5 });
    w.turn(&mut r).await;
    w.pass(5);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::Begun);
    w.pass(1);
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 2);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_customer_who_left_ends_the_reply() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Refused { reason: "blocked", left: true });
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 1);
    assert_eq!(w.state(&id).await, D::CustomerLeft);
    assert!(w.store.deliveries().expect("rows").is_empty() && !w.dao.broken());
}

#[tokio::test]
async fn a_refused_part_does_not_keep_the_others_back() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Refused { reason: "rejected", left: false });
    w.turn(&mut r).await;
    assert_eq!(w.out.count(), 3);
    assert_eq!(w.state(&id).await, D::Done);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_round_makes_no_call_beyond_its_allowance() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    let before = w.dao.calls().len();
    let mut calls = Calls { polls: 1, checks: 0, files: 100 };
    let mut none = |_| {};
    // the customers are read on in the next round
    assert!(r.sync(&mut calls, &mut none).await.expect("sync").is_none());
    calls.polls = 1;
    assert!(r.sync(&mut calls, &mut none).await.expect("sync").is_some());
    assert!(!r.round(w.now.get(), &mut calls, &mut none).await.expect("round"));
    assert_eq!(w.dao.calls()[before..], [Call::Bots, Call::Customers]);
    assert_eq!(calls, Calls { polls: 0, checks: 0, files: 100 });
    let mut calls = Calls { polls: 1, checks: 1, files: 100 };
    assert!(r.round(w.now.get(), &mut calls, &mut none).await.expect("round"));
    assert_eq!(w.dao.calls()[before + 2..], [Call::Actions, Call::Action]);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
}

#[tokio::test]
async fn a_dao_out_of_reach_halts_the_round_and_loses_nothing() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.says(0, "Where is my parcel?");
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    for fault in [b::Error::NotSent, b::Error::MaybeSent, b::Error::Refused(No::NotSynced)] {
        w.dao.fault(fault.clone());
        let halt = r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect_err("halt");
        assert!(matches!(halt, Halt::Dao(e) if e == fault));
    }
    assert_eq!(w.store.due(w.now.get(), "").expect("due").events.len(), 1);
    assert!(w.turn(&mut r).await.is_empty());
    assert!(w.store.due(w.now.get(), "").expect("due").events.is_empty());
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn a_refused_batch_goes_again_one_by_one() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "one");
    w.says(1, "two");
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let mut events = Vec::new();
    w.dao.fault(b::Error::Refused(No::BadRequest));
    // the messages have the turn
    r.turns.1 = 3;
    assert!(!r.round(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("round"));
    assert_eq!(events, [Event::Stuck { what: "event", id: String::new(), refusal: No::BadRequest }]);
    let before = w.calls(Call::Events);
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round"));
    assert_eq!(w.calls(Call::Events) - before, 2);
    assert!(w.store.due(w.now.get(), "").expect("due").events.is_empty());
    w.says(0, "three");
    w.says(1, "four");
    let before = w.calls(Call::Events);
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round"));
    assert_eq!(w.calls(Call::Events) - before, 1);
}

#[tokio::test]
async fn another_dao_is_not_talked_to() {
    let w = World::new().await;
    let other = FakeDao::new(&"b".repeat(64), KEY);
    other.bot(BOT, "42", [3; 32], KEY, &w.store.machine_key().expect("read").expect("identity").public());
    let mut r = Rounds::new(&other, &w.out, &w.store).expect("rounds");
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    assert!(matches!(r.sync(&mut calls, &mut |_| {}).await, Err(Halt::OtherDao)));
    // and the loop ends: it is no fault that passes
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let run = r.run(stopped, quick(), || 0, |_| {});
    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), run).await.expect("ends");
    assert!(matches!(ended, Err(Halt::OtherDao)));
}

/// A minute of 60 ms.
fn quick() -> Pace {
    let ms = std::time::Duration::from_millis;
    Pace { idle: ms(5), sync: ms(1000), first: ms(5), longest: ms(20), minute: ms(60) }
}

#[tokio::test]
async fn the_loop_waits_for_the_dao_carries_a_reply_out_and_ends_when_told() {
    use std::time::Duration;
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.dao.fault(b::Error::NotSent);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let ms = Duration::from_millis;
    let events = Mutex::new(Vec::new());
    let run = r.run(stopped, quick(), || w.now.get(), |e| events.lock().expect("events").push(e));
    let watch = async {
        for _ in 0..500 {
            if w.out.count() == 1 && w.store.deliveries().expect("rows").is_empty() { break; }
            tokio::time::sleep(ms(10)).await;
        }
        stop.send_replace(true);
    };
    let (ended, ()) = tokio::join!(run, watch);
    ended.expect("run");
    assert_eq!(w.state(&id).await, D::Done);
    let events = events.into_inner().expect("events");
    let halted = events.iter().position(|e| matches!(e, Event::Halted { .. })).expect("halted");
    let resumed = events.iter().position(|e| *e == Event::Resumed).expect("resumed");
    assert!(halted < resumed);
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn the_first_part_is_tied_to_the_message_it_answers() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.dao.answers(&id, &["m:7", "m:9"]);
    w.turn(&mut r).await;
    let sent = w.out.sent.lock().expect("sent").clone();
    let tied: Vec<_> = sent.iter().map(|(_, _, answers)| answers.as_deref()).collect();
    assert_eq!(tied, [Some("m:9"), None, None]);
}

#[tokio::test]
async fn a_customer_who_left_ends_the_reply_in_the_commit_of_the_refusal() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Refused { reason: "blocked", left: true });
    w.until_sent(&mut r).await;
    // a bridge that dies here must not go on to the next part
    assert_eq!(*w.store.commits().borrow() - w.out.at_send.lock().expect("at")[0], 1);
    let row = w.store.deliveries().expect("rows").into_iter().find(|d| d.action == id).expect("row");
    assert!(row.idle && row.owes);
}

#[tokio::test]
async fn an_imported_customer_is_known_once_it_writes_and_the_list_is_read_on() {
    let w = World::new().await;
    let mut r = w.rounds();
    // three pages, none of them with a chat
    w.dao.import(BOT, CHATS[0].parse().expect("chat"), b::CustomerState::Active);
    for chat in 1..=2 * b::PAGE_MAX as i64 {
        w.dao.import(BOT, chat, b::CustomerState::Active);
    }
    w.pass(600);
    let mut none = |_| {};
    let mut calls = Calls { polls: 2, checks: 0, files: 100 };
    // as after a start: the messenger waits for the list's end
    w.store.unlisted("");
    assert!(r.sync(&mut calls, &mut none).await.expect("sync").is_none());
    assert!(!w.store.bridge().expect("bridge").synced && !w.store.listed());
    for whole in [false, true] {
        calls.polls = 1;
        assert_eq!(r.sync(&mut calls, &mut none).await.expect("sync").is_some(), whole);
        assert_eq!(w.store.bridge().expect("bridge").synced, whole);
        assert_eq!(w.store.listed(), whole);
    }
    // one look at the bot's row beside the one that made this world
    assert_eq!((w.calls(Call::Bots), w.calls(Call::Customers)), (2, 3));
    w.says(0, "Where is my parcel?");
    let due = w.store.due(w.now.get(), "").expect("due");
    assert_eq!(due.events.len(), 1);
    assert_eq!(due.events[0].customer, customer(0));
    assert!(w.turn(&mut r).await.is_empty());
    let id = w.dao.reply(&customer(0), "On its way.", w.now.get() + 5000);
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    w.store.check_records().expect("valid");
    assert!(!w.dao.broken());
}

#[tokio::test]
async fn the_replies_are_read_page_by_page_whatever_their_order() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "Where is my parcel?");
    w.says(1, "And mine?");
    w.turn(&mut r).await;
    // the list goes by customer: the one reply of the later customer stands on its third page
    let (many, one) = if customer(0) < customer(1) { (0, 1) } else { (1, 0) };
    for _ in 0..2 * b::PAGE_MAX {
        w.dao.reply(&customer(many), "On its way.", w.now.get() + 5000);
    }
    let last = w.dao.reply(&customer(one), "Yours too.", w.now.get() + 5000);
    w.pass(600);
    let mut events = Vec::new();
    let pages = w.calls(Call::Actions);
    // one page a round: the list is read on, not begun anew
    for _ in 0..3 {
        let mut calls = Calls { polls: 1, checks: 1000, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("round");
    }
    assert!(!events.iter().any(|e| matches!(e, Event::Odd { what: "actions", .. })), "{events:?}");
    assert_eq!(w.calls(Call::Actions) - pages, 3);
    assert!(w.store.deliveries().expect("rows").iter().any(|d| d.action == last));
}

#[tokio::test]
async fn a_reply_the_list_named_is_begun_when_a_look_is_free() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    // one reply in doubt, which is looked at again and again
    let doubt = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    w.turn(&mut r).await;
    assert_eq!(w.state(&doubt).await, D::Uncertain);
    let new = w.reply(&mut r, 1, "Yours too.").await;
    let mut none = |_| {};
    // the list is read while no look is there, and not read again
    let mut calls = Calls { polls: 1, checks: 0, files: 100 };
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert!(!w.store.deliveries().expect("rows").iter().any(|d| d.action == new));
    for _ in 0..4 {
        w.pass(30);
        calls.checks = 1;
        r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    }
    assert_eq!(calls.polls, 0);
    assert!(w.store.deliveries().expect("rows").iter().any(|d| d.action == new));
}

#[tokio::test]
async fn admissions_nobody_decided_leave_room_for_the_replies() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    for n in 1..4 {
        w.intake(n, InboundOp::Redeem { code: Private::new(code(n)), name: Private::new("Aurelia"), username: None });
    }
    let mut none = |_| {};
    let mut calls = Calls { polls: 5, checks: 100, files: 100 };
    let before = (w.calls(Call::Redeem), w.calls(Call::Actions));
    r.sync(&mut calls, &mut none).await.expect("sync");
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    // of the three polls left the list has its turn among the admissions
    assert_eq!((w.calls(Call::Redeem) - before.0, w.calls(Call::Actions) - before.1), (2, 1));
    assert_eq!(calls.polls, 0);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    // an admission nobody decides is asked about ever more rarely
    let before = w.calls(Call::Redeem);
    for _ in 0..60 {
        w.pass(1);
        w.turn(&mut r).await;
    }
    assert!((9..=18).contains(&(w.calls(Call::Redeem) - before)), "{}", w.calls(Call::Redeem) - before);
}

#[tokio::test]
async fn a_report_goes_even_when_no_other_call_is_left() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, "On its way.").await;
    let mut none = |_| {};
    w.until_sent(&mut r).await;
    w.says(0, "Thanks.");
    assert!(!w.store.due(w.now.get(), "").expect("due").reports.is_empty());
    let mut calls = Calls { polls: 0, checks: 1, files: 100 };
    assert!(r.round(w.now.get(), &mut calls, &mut none).await.expect("round"));
    let due = w.store.due(w.now.get(), "").expect("due");
    assert!(due.reports.is_empty() && due.events.len() == 1);
}

#[tokio::test]
async fn a_stop_lets_the_part_on_its_way_end_and_sends_no_other() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.slow.set(true);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let run = r.run(stopped, quick(), || w.now.get(), |_| {});
    let watch = async {
        while w.out.count() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        stop.send_replace(true);
    };
    let (ended, ()) = tokio::join!(run, watch);
    ended.expect("run");
    assert_eq!(w.out.count(), 1);
    let row = w.store.deliveries().expect("rows").into_iter().find(|d| d.action == id).expect("row");
    assert_eq!(row.next, Some(1));
}

#[tokio::test]
async fn a_stranger_with_the_name_of_an_imported_customer_is_nobody() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.dao.import(BOT, CHATS[0].parse().expect("chat"), b::CustomerState::Active);
    w.turn(&mut r).await;
    let named = || InboundOp::Contact { name: Private::new("Aurelia"), username: Some(Private::new("aurelia_q")) };
    // the stranger writes first, under the name the customer has
    w.intake(1, named());
    w.says(1, "Where is my parcel?");
    assert_eq!(w.store.backlog().expect("backlog"), (0, 0, 0));
    let before = w.dao.calls().len();
    w.turn(&mut r).await;
    assert!(!w.dao.calls()[before..].iter().any(|c| matches!(c, Call::Contact | Call::Events)));
    // only the chat whose context id makes the customer's id is the customer
    w.intake(0, named());
    w.says(0, "And mine?");
    let due = w.store.due(w.now.get(), "").expect("due");
    assert_eq!(due.events.len(), 1);
    assert!(due.events[0].customer == customer(0) && due.contacts[0].context.expose() == CHATS[0]);
    w.turn(&mut r).await;
    let id = w.dao.reply(&customer(0), "On its way.", w.now.get() + 5000);
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Done);
    let sent = w.out.sent.lock().expect("sent").clone();
    assert!(sent.len() == 1 && sent[0].0 == CHATS[0]);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_machine_the_dao_no_longer_names_sends_no_part_and_still_reports() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    // the first part leaves, and its result is not told yet
    w.until_sent(&mut r).await;
    assert!(!w.store.due(w.now.get(), "").expect("due").reports.is_empty());
    w.dao.machine(BOT, KEY, &"c".repeat(64));
    w.says(0, "Thanks.");
    let events = w.turn(&mut r).await;
    assert!(events.contains(&Event::Odd { what: "bot", why: "another machine is named" }));
    assert!(!w.store.listed());
    for _ in 0..3 {
        w.pass(60);
        w.turn(&mut r).await;
    }
    // what it did is reported, nothing else is told and no part follows
    assert_eq!(w.out.count(), 1);
    let due = w.store.due(w.now.get(), "").expect("due");
    assert!(due.reports.is_empty() && due.events.len() == 1);
    let row = w.store.deliveries().expect("rows").into_iter().find(|d| d.action == id).expect("row");
    assert_eq!(row.next, Some(1));
}

#[tokio::test]
async fn a_machine_that_changes_between_two_parts_stops_the_old_one_at_the_look() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.until_sent(&mut r).await;
    // the bot's row was looked at before; only the look at the reply can tell now
    w.dao.machine(BOT, KEY, &"c".repeat(64));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let mut events = Vec::new();
    for _ in 0..3 {
        r.round(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("round");
    }
    assert!(events.contains(&Event::Odd { what: "bot", why: "another machine is named" }));
    assert!(!w.store.listed());
    assert_eq!(w.out.count(), 1);
    let row = w.store.deliveries().expect("rows").into_iter().find(|d| d.action == id).expect("row");
    assert_eq!(row.next, Some(1));
}

#[tokio::test]
async fn a_former_machine_whose_key_changed_too_still_reports() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.until_sent(&mut r).await;
    assert!(!w.store.due(w.now.get(), "").expect("due").reports.is_empty());
    // the new machine has a key of its own, so this one is no longer shown the bot
    w.dao.machine(BOT, "mrk_0123456789abcdef_second", &"c".repeat(64));
    let events = w.turn(&mut r).await;
    assert!(events.contains(&Event::Odd { what: "bot", why: "not named to this key" }));
    assert!(w.store.due(w.now.get(), "").expect("due").reports.is_empty());
    assert_eq!(w.out.count(), 1);
}

#[tokio::test]
async fn a_former_machine_stops_what_the_dao_hears_no_more() {
    for no in [No::NotYourBot, No::Machine] {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.reply(&mut r, 0, &"x".repeat(8193)).await;
        w.until_sent(&mut r).await;
        let mut none = |_| {};
        // while it is the bot's machine such a word is waited out
        w.dao.fault(b::Error::Refused(no.clone()));
        let mut calls = Calls { polls: 0, checks: 1, files: 100 };
        assert!(matches!(r.round(w.now.get(), &mut calls, &mut none).await, Err(Halt::Dao(_))));
        assert!(w.store.listed());
        w.dao.machine(BOT, "mrk_0123456789abcdef_second", &"c".repeat(64));
        let mut calls = Calls { polls: 100, checks: 0, files: 100 };
        r.sync(&mut calls, &mut none).await.expect("sync");
        // the messenger is the new machine's to read
        assert!(!w.store.listed());
        assert!(!w.store.due(w.now.get(), "").expect("due").reports.is_empty());
        // its key was revoked: no call is heard
        w.dao.fault(b::Error::Refused(No::InvalidKey));
        calls.checks = 1;
        assert!(matches!(r.round(w.now.get(), &mut calls, &mut none).await, Err(Halt::Former)));
        assert!(!w.store.due(w.now.get(), "").expect("due").reports.is_empty());
        // this reply is not its own any more: it waits for the operator, and the rest goes on
        w.dao.fault(b::Error::Refused(no));
        calls.checks = 1;
        r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
        let due = w.store.due(w.now.get(), "").expect("due");
        assert!(due.reports.is_empty() && due.stopped.len() == 1 && due.stopped[0].1 == "not_heard");
        w.store.check_records().expect("valid");
        // the operator's end of it is told to nobody
        w.store.drop_delivery(&due.stopped[0].0).expect("settled");
        assert!(w.store.deliveries().expect("rows").is_empty() && w.store.due(w.now.get(), "").expect("due").reports.is_empty());
    }
}

#[tokio::test]
async fn a_key_refused_at_any_call_ends_the_reading_and_a_budget_of_none_still_asks() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, "On its way.").await;
    assert!(w.store.listed());
    // the look at the bot's row still goes through, the look at the reply does not
    w.dao.fault_at(Call::Action, b::Error::Refused(No::InvalidKey));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let run = r.run(stopped, quick(), || w.now.get(), |_| {});
    let watch = async {
        for _ in 0..500 {
            if !w.store.listed() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        stop.send_replace(true);
    };
    let (ended, ()) = tokio::join!(run, watch);
    ended.expect("the bot's own machine waits");
    assert!(!w.store.listed());

    let mut saved = run::Saved::new(std::time::Instant::now(), std::time::Duration::from_secs(60));
    let mut calls = Calls { polls: 0, checks: 0, files: 100 };
    let later = std::time::Instant::now() + std::time::Duration::from_secs(120);
    saved.fill(&mut calls, Some(Budgets { polls_per_min: 0, checks_per_min: 0 }), later);
    assert!(calls.polls == 1 && calls.checks == 0);
}

#[tokio::test]
async fn a_former_machine_whose_key_was_revoked_ends_its_run() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.until_sent(&mut r).await;
    w.dao.machine(BOT, "mrk_0123456789abcdef_second", &"c".repeat(64));
    let mut calls = Calls { polls: 100, checks: 0, files: 100 };
    r.sync(&mut calls, &mut |_| {}).await.expect("sync");
    // the look at the bot's row is refused already
    w.dao.fault(b::Error::Refused(No::InvalidKey));
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let run = r.run(stopped, quick(), || w.now.get(), |_| {});
    let ended = tokio::time::timeout(std::time::Duration::from_secs(20), run).await.expect("ended");
    assert!(matches!(ended, Err(Halt::Former)));
    assert!(!w.store.listed());
}

#[tokio::test]
async fn a_reply_waiting_for_its_first_look_outlasts_a_look_that_fails() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let new = w.reply(&mut r, 0, "On its way.").await;
    let mut none = |_| {};
    let begun = || w.store.deliveries().expect("rows").iter().any(|d| d.action == new);
    let pages = w.calls(Call::Actions);
    // the list names it and no look is there
    let mut calls = Calls { polls: 1, checks: 0, files: 100 };
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert!(!begun() && w.calls(Call::Actions) == pages + 1);
    // the look fails
    w.dao.fault(b::Error::NotSent);
    calls.checks = 1;
    assert!(r.round(w.now.get(), &mut calls, &mut none).await.is_err());
    assert!(!begun());
    calls.checks = 1;
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert!(begun());
    assert_eq!(w.calls(Call::Actions), pages + 1);
}

#[tokio::test]
async fn a_single_look_goes_to_each_side_in_turn_however_rarely_it_comes() {
    // wherever the turn stands, and with a look every second round only
    for first in 0..3 {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.admitted(&mut r, 1).await;
        let doubt = w.reply(&mut r, 0, "On its way.").await;
        w.out.then(Sent::Uncertain { reason: "no answer" });
        w.turn(&mut r).await;
        assert_eq!(w.state(&doubt).await, D::Uncertain);
        let new = w.reply(&mut r, 1, "Yours too.").await;
        let mut none = |_| {};
        // the list names the new one: from here on both wait for a look
        r.round(w.now.get(), &mut Calls { polls: 1, checks: 0, files: 100 }, &mut none).await.expect("round");
        assert_eq!(r.fresh, std::slice::from_ref(&new));
        r.turns.0 = first;
        let before = w.dao.looks(&doubt);
        // five looks at most: the new one's first, its report, its part, that report, and the one in doubt
        for round in 0..10 {
            w.pass(40);
            let mut calls = Calls { polls: 1, checks: u32::from(round % 2 == 1), files: 0 };
            r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
        }
        assert!(w.dao.looks(&new) > 0 && w.dao.looks(&doubt) > before, "turn {first}");
    }
}

#[tokio::test]
async fn a_contact_is_told_beside_admissions_nobody_decides() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    for n in 1..3 {
        w.intake(n, InboundOp::Redeem { code: Private::new(code(n)), name: Private::new("Aurelia"), username: None });
    }
    w.turn(&mut r).await;
    w.intake(0, InboundOp::Contact { name: Private::new("Aurelia Q"), username: None });
    assert_eq!(w.store.backlog().expect("backlog"), (2, 1, 0));
    let mut none = |_| {};
    // one poll a round beside the one for the list, and both admissions are due in each
    for _ in 0..4 {
        w.pass(30);
        let mut calls = Calls { polls: 2, checks: 0, files: 100 };
        r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    }
    assert_eq!(w.store.backlog().expect("backlog"), (2, 0, 0));
}

#[tokio::test]
async fn messages_in_every_round_keep_neither_contacts_nor_the_list_back() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.turn(&mut r).await;
    w.intake(0, InboundOp::Contact { name: Private::new("Aurelia Q"), username: None });
    w.dao.limits(&customer(0), Limits { open: 100, bytes: 65_536, per_min: 100, per_hour: 100 });
    let mut none = |_| {};
    let before = w.calls(Call::Actions);
    for _ in 0..6 {
        w.says(0, "Hello?");
        w.pass(30);
        let mut calls = Calls { polls: 2, checks: 0, files: 100 };
        r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    }
    let (_, contacts, waiting) = w.store.backlog().expect("backlog");
    assert_eq!(contacts, 0);
    // of six rounds with two polls each, every side had its turns
    assert!(w.calls(Call::Actions) - before >= 3 && w.dao.heard(&customer(0)) >= 4, "{waiting}");
}

#[tokio::test]
async fn a_bridge_that_starts_again_knows_the_budgets_it_was_told() {
    let w = World::new().await;
    assert!(w.rounds().told.is_none());
    let mut r = w.rounds();
    w.turn(&mut r).await;
    let told = |r: &R<'_>| r.told.map(|b| (b.polls_per_min, b.checks_per_min));
    assert_eq!(told(&r), Some((60, 600)));
    assert_eq!(told(&w.rounds()), Some((60, 600)));
    // and what it says later replaces it
    w.dao.budgets(30, 90);
    w.pass(60);
    w.turn(&mut r).await;
    assert_eq!(told(&w.rounds()), Some((30, 90)));
}

#[tokio::test]
async fn a_message_the_dao_refuses_alone_gives_way_to_the_next_customer() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "one");
    w.says(1, "two");
    let mut stuck = Vec::new();
    // the batch, then one alone, and after its rest one alone again
    for _ in 0..3 {
        w.dao.fault(b::Error::Refused(No::BadRequest));
        r.turns.1 = 3;
        let mut calls = Calls { polls: 1, checks: 0, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |e| stuck.push(e)).await.expect("round");
        w.pass(40);
    }
    let ids: Vec<_> = stuck.iter().map(|e| match e {
        Event::Stuck { what: "event", id, .. } => id.as_str(),
        e => panic!("{e:?}"),
    }).collect();
    assert!(ids[0].is_empty() && !ids[1].is_empty() && !ids[2].is_empty() && ids[1] != ids[2], "{ids:?}");
    // and the one refused last rests
    assert_eq!(r.resting.len(), 1);
}

#[tokio::test]
async fn a_reply_taken_over_in_doubt_is_looked_at_once_in_a_round() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    w.turn(&mut r).await;
    assert_eq!(w.state(&id).await, D::Uncertain);
    // another machine with a store of its own takes the bot over
    let tmp = tempfile::tempdir().expect("tempdir");
    let (data, key) = (tmp.path().join("data"), tmp.path().join("bridge.key"));
    create_key_file(&key).expect("key file");
    let mut store = Store::create(&data, &key).expect("create");
    store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
    w.dao.machine(BOT, KEY, &store.ensure_machine_key().expect("identity").public());
    let row = w.dao.bots().await.expect("bots").bots.pop().expect("bot");
    let access = Access { key: Private::new(KEY), credential: Private::new("credential") };
    store.found_bridge(RID, row, access).expect("bridge");
    let mut r = Rounds::new(&w.dao, &w.out, &store).expect("rounds");
    let mut none = |_| {};
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.sync(&mut calls, &mut none).await.expect("sync");
    let before = w.calls(Call::Action);
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert!(store.deliveries().expect("rows").iter().any(|d| d.action == id));
    assert_eq!(w.calls(Call::Action) - before, 1);
}

#[tokio::test]
async fn a_reply_the_list_no_longer_names_waits_for_no_look() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    let mut none = |_| {};
    let mut calls = Calls { polls: 1, checks: 0, files: 100 };
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert_eq!(r.fresh, [id]);
    // its time runs out
    w.pass(6000);
    calls.polls = 1;
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert!(r.fresh.is_empty());
}

#[tokio::test]
async fn at_the_smallest_budget_every_kind_of_call_moves_on_within_eight_rounds() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(1, "And mine?");
    // a reply under way whose first part is not reported yet, and one the list has not named
    w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.until_sent(&mut r).await;
    let new = w.dao.reply(&customer(1), "Yours too.", w.now.get() + 5000);
    w.pass(600);
    // two admissions nobody decides, a contact and a message
    for n in 2..4 {
        w.intake(n, InboundOp::Redeem { code: Private::new(code(n)), name: Private::new("Aurelia"), username: None });
    }
    w.intake(0, InboundOp::Contact { name: Private::new("Aurelia Q"), username: None });
    w.says(1, "Hello?");
    let before = (w.calls(Call::Report), w.calls(Call::Redeem), w.calls(Call::Actions), w.dao.heard(&customer(1)));
    let asked = w.dao.pending(BOT).len();
    let moved = |w: &World| [
        w.calls(Call::Report) > before.0,
        w.out.count() >= 2,
        w.store.deliveries().expect("rows").iter().any(|d| d.action == new),
        w.calls(Call::Actions) > before.2,
        w.calls(Call::Redeem) >= before.1 + 2 && w.dao.pending(BOT).len() == asked + 2,
        w.store.backlog().expect("backlog").1 == 0,
        w.dao.heard(&customer(1)) > before.3,
    ];
    assert_eq!(moved(&w), [false; 7]);
    let mut events = Vec::new();
    for _ in 0..8 {
        w.pass(1);
        let mut calls = Calls { polls: 1, checks: 1, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("round");
    }
    // reports, the reply under way, the new reply, the list, admissions, contacts, messages
    assert_eq!(moved(&w), [true; 7], "{events:?}");
}

#[tokio::test]
async fn a_report_the_dao_refuses_does_not_keep_the_next_one_back() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.says(0, "Where is my parcel?");
    w.says(1, "And mine?");
    w.turn(&mut r).await;
    w.dao.reply(&customer(0), "On its way.", w.now.get() + 5000);
    w.dao.reply(&customer(1), "Yours too.", w.now.get() + 5000);
    w.pass(600);
    let mut none = |_| {};
    while w.out.count() < 2 {
        r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut none).await.expect("round");
    }
    assert_eq!(w.store.due(w.now.get(), "").expect("due").reports.len(), 2);
    // one report a round; the first one asked is refused
    let mut events = Vec::new();
    w.dao.fault(b::Error::Refused(No::BadRequest));
    for _ in 0..2 {
        r.round(w.now.get(), &mut Calls { polls: 0, checks: 1, files: 100 }, &mut |e| events.push(e)).await.expect("round");
    }
    let [Event::Stuck { what: "report", id, .. }] = &events[..] else { panic!("{events:?}") };
    let due = w.store.due(w.now.get(), "").expect("due").reports;
    assert!(due.len() == 1 && due[0].action == *id);
}

#[tokio::test]
async fn what_keeps_a_run_from_its_work_is_there_for_status() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    let seen = w.store.seen(w.now.get());
    assert!(seen.unnamed.is_none() && seen.held.is_empty() && seen.resting.is_empty());
    // a customer over the DAO's limit, and one under a hold with a reply that waits for its end
    let id = w.reply(&mut r, 1, "Later.").await;
    w.dao.limits(&customer(0), Limits { open: 9, bytes: 65_536, per_min: 1, per_hour: 20 });
    w.says(0, "One.");
    w.says(0, "Two.");
    w.dao.hold(&customer(1), 900);
    w.says(1, "Still there?");
    w.turn(&mut r).await;
    let seen = w.store.seen(w.now.get());
    assert_eq!(seen.resting.get(&customer(0)).map(|rest| rest.1), Some("limit"));
    assert_eq!(seen.held.get(&id), Some(&(customer(1), "held", Some(w.now.get() + 900))));
    // each ends with its time or with the DAO's word
    w.dao.release(&customer(1));
    w.pass(60);
    w.turn(&mut r).await;
    let seen = w.store.seen(w.now.get());
    assert!(seen.held.is_empty() && seen.resting.is_empty(), "{:?} {:?}", seen.held, seen.resting);
    // the bot paused
    let id = w.reply(&mut r, 0, "Paused.").await;
    w.dao.pause(BOT, true);
    w.turn(&mut r).await;
    assert_eq!(w.store.seen(w.now.get()).held.get(&id), Some(&(customer(0), "paused", None)));
    w.dao.pause(BOT, false);
    // another machine is named: said until this one is named again
    let own = w.store.bridge().expect("bridge").row.pk;
    w.dao.machine(BOT, KEY, &"c".repeat(64));
    w.turn(&mut r).await;
    assert_eq!(w.store.seen(w.now.get()).unnamed, Some("another machine is named"));
    w.dao.machine(BOT, KEY, &own);
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.store.seen(w.now.get()).unnamed, None);
}

#[tokio::test]
async fn a_hold_lifted_early_lets_the_messages_through() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let before = w.dao.heard(&customer(0));
    // the message comes before the bridge has read the hold
    w.dao.hold(&customer(0), 3600);
    w.says(0, "Hello?");
    r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
    assert_eq!((w.dao.heard(&customer(0)), w.calls(Call::Events) > 0), (before, true));
    assert!(r.resting.contains_key(&customer(0)));
    w.dao.release(&customer(0));
    w.pass(1);
    w.turn(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), before + 1);
}

#[tokio::test]
async fn a_reply_the_list_still_names_keeps_its_place_while_its_customer_is_held() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, "On its way.").await;
    let mut none = |_| {};
    let mut calls = Calls { polls: 1, checks: 0, files: 100 };
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    w.dao.hold(&customer(0), 600);
    calls.polls = 1;
    r.round(w.now.get(), &mut calls, &mut none).await.expect("round");
    assert_eq!(r.fresh, [id]);
}

#[tokio::test]
async fn a_hold_made_shorter_lets_the_messages_through_at_its_new_end() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let before = w.dao.heard(&customer(0));
    w.dao.hold(&customer(0), 3600);
    w.says(0, "Hello?");
    r.round(w.now.get(), &mut Calls { polls: 100, checks: 100, files: 100 }, &mut |_| {}).await.expect("round");
    assert!(r.resting.contains_key(&customer(0)));
    let end = w.now.get() + 60;
    w.dao.hold(&customer(0), 60);
    // the next look at the customers
    w.pass(31);
    w.turn(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), before);
    assert_eq!(r.resting.get(&customer(0)), Some(&(end, "held")));
    w.pass(29);
    w.turn(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), before + 1);
}

#[tokio::test]
async fn a_part_in_doubt_with_parts_behind_it_is_nothing_odd() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let id = w.reply(&mut r, 0, &"x".repeat(8193)).await;
    w.out.then(Sent::Uncertain { reason: "no answer" });
    let events = w.turn(&mut r).await;
    assert!(events.contains(&Event::Part { action: id.clone(), part: 0, result: "uncertain" }));
    // the DAO names no next part while one is in doubt
    assert_eq!(w.dao.action(&id).await.expect("action").next, None);
    for _ in 0..3 {
        w.pass(60);
        assert_eq!(w.turn(&mut r).await, []);
    }
    assert_eq!(w.out.count(), 1);
}

#[tokio::test]
async fn the_intake_counts_what_it_kept_and_what_came_from_strangers() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    let step = |n: usize, id: u64| Inbound {
        id: id.to_string(), context: Private::new(CHATS[n]), at: id, contact_ms: id * 1000,
        ops: vec![InboundOp::Message(Incoming {
            event: format!("m:{id}"), edits: None, reply_to: None, at: id, text: Some(Private::new("Hello?")), omitted: None, file: None,
        })],
    };
    let steps = [step(0, 901), step(1, 902), step(0, 903)];
    let counted = w.store.bridge_intake(Mark::Telegram { offset: 904, received_at: 0 }, &steps).expect("intake");
    assert_eq!(counted, (2, 1));
    // a step seen before counts as nothing
    assert_eq!(w.store.bridge_intake(Mark::Telegram { offset: 904, received_at: 0 }, &steps).expect("again"), (0, 0));
}

/// A code no list of the bridge names yet, as the members just voted it.
fn fresh(w: &World, n: usize) -> String {
    let code = format!("{:064x}", 0xf0 + n);
    w.dao.invite(BOT, &format!("{:016x}", 0xa0 + n), &Private::new(code.clone()), 90_000);
    code
}

fn start(w: &World, n: usize, code: &str) {
    w.intake(n, InboundOp::Redeem { code: Private::new(code), name: Private::new("Aurelia"), username: None });
}

#[tokio::test]
async fn a_start_with_a_code_voted_a_moment_ago_is_judged_by_the_next_list() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.turn(&mut r).await;
    let code = fresh(&w, 0);
    start(&w, 0, &code);
    assert!(w.store.due(w.now.get(), "").expect("due").redemptions.is_empty());
    // a round alone fetches the list, without the look at the customers
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let customers = w.calls(Call::Customers);
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(w.calls(Call::Customers), customers);
    let op = w.dao.pending(BOT).remove(0);
    w.dao.admit(BOT, &op);
    w.pass(600);
    w.turn(&mut r).await;
    w.says(0, "Where is my parcel?");
    w.turn(&mut r).await;
    assert_eq!(w.dao.told(&customer(0)), [told(Some("Where is my parcel?"), None, 0)]);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_start_that_comes_while_the_dao_is_away_is_judged_when_it_is_back() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.turn(&mut r).await;
    let code = fresh(&w, 0);
    w.dao.fault_at(Call::Bots, b::Error::NotSent);
    start(&w, 0, &code);
    for _ in 0..5 {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err());
        w.pass(3600);
    }
    w.dao.no_fault();
    w.turn(&mut r).await;
    assert_eq!(w.dao.pending(BOT).len(), 1);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_start_that_waits_is_still_there_after_a_restart() {
    let w = World::new().await;
    w.turn(&mut w.rounds()).await;
    let code = fresh(&w, 0);
    start(&w, 0, &code);
    let World { _tmp, store, dao, out, now, step } = w;
    drop(store);
    let store = Store::open(&_tmp.path().join("data"), &_tmp.path().join("bridge.key")).expect("open");
    let w = World { _tmp, store, dao, out, now, step };
    assert_eq!(w.store.bridge().expect("bridge").starts(), (1, 0));
    w.turn(&mut w.rounds()).await;
    assert_eq!(w.dao.pending(BOT).len(), 1);
    assert_eq!(w.store.bridge().expect("bridge").starts(), (0, 0));
}

/// Starts of `from..to` strangers in one step of the messenger, each with a code of its own that no one voted.
fn garbage(w: &World, from: u64, to: u64, real: Option<(usize, &str)>) {
    let id = w.step.get() + 1;
    w.step.set(id + to);
    let stranger = |n: u64| Inbound {
        id: (id + n).to_string(), context: Private::new(format!("81{n:08}")), at: id, contact_ms: id * 1000,
        ops: vec![InboundOp::Redeem { code: Private::new(format!("{:064x}", 0xdead_0000 + n)), name: Private::new("x"), username: None }],
    };
    let mut steps: Vec<_> = (from..to).map(stranger).collect();
    if let Some((n, code)) = real {
        let op = InboundOp::Redeem { code: Private::new(code), name: Private::new("Aurelia"), username: None };
        steps.insert(steps.len() / 2, Inbound { id: id.to_string(), context: Private::new(CHATS[n]), at: id, contact_ms: id * 1000, ops: vec![op] });
    }
    w.store.bridge_intake(Mark::Telegram { offset: (id + to) as i64 + 1, received_at: 0 }, &steps).expect("intake");
}

#[tokio::test]
async fn a_thousand_codes_no_one_voted_cost_few_looks_and_keep_no_one_out() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 1).await;
    w.pass(600);
    w.turn(&mut r).await;
    let code = fresh(&w, 0);
    let (looks, asked) = (w.calls(Call::Bots), w.dao.pending(BOT).len());
    for batch in 0..20 {
        garbage(&w, batch * 50, batch * 50 + 50, (batch == 7).then_some((0, code.as_str())));
        if batch == 12 { w.says(1, "Where is my parcel?"); }
        for _ in 0..3 {
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        }
        w.pass(1);
    }
    // twenty seconds of them: a look at the start and one every ten seconds
    assert!(w.calls(Call::Bots) - looks <= 3, "{}", w.calls(Call::Bots) - looks);
    assert_eq!(w.dao.pending(BOT).len(), asked + 1);
    assert_eq!(w.dao.told(&customer(1)), [told(Some("Where is my parcel?"), None, 0)]);
    w.pass(60);
    w.turn(&mut r).await;
    // fifty a second are more than wait between two looks: the oldest went, and are counted
    let (waiting, dropped) = w.store.bridge().expect("bridge").starts();
    assert!(waiting == 0 && dropped > 0 && dropped < 1000, "{waiting} {dropped}");
    assert_eq!(w.dao.pending(BOT).len(), asked + 1);
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn starts_that_wait_are_bounded_and_one_a_sender() {
    let w = World::new().await;
    w.turn(&mut w.rounds()).await;
    garbage(&w, 0, 300, None);
    assert_eq!(w.store.bridge().expect("bridge").starts(), (256, 44));
    // the same senders again: each replaces its own
    garbage(&w, 200, 300, None);
    assert_eq!(w.store.bridge().expect("bridge").starts(), (256, 44));
    // a message beside a start that waits is no one's
    let before = w.store.backlog().expect("backlog");
    start(&w, 0, &format!("{:064x}", 0xbeef));
    w.says(0, "hello");
    assert_eq!(w.store.backlog().expect("backlog"), before);
    w.store.check_records().expect("valid");
}

/// Customer 1, blocked, and the bridge knows it.
async fn blocked<'a>(w: &'a World) -> R<'a> {
    let mut r = w.rounds();
    w.admitted(&mut r, 1).await;
    w.dao.block(&customer(1));
    w.pass(600);
    w.turn(&mut r).await;
    r
}

#[tokio::test]
async fn what_a_customer_writes_right_after_the_block_was_lifted_is_not_lost() {
    let w = World::new().await;
    let mut r = blocked(&w).await;
    w.dao.bring_back(&customer(1));
    w.says(1, "Where is my parcel?");
    assert_eq!(w.store.bridge().expect("bridge").blocked(), (1, 0));
    // no look of its own: the list comes when it is due
    let looks = w.calls(Call::Bots) + w.calls(Call::Customers);
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(w.calls(Call::Bots) + w.calls(Call::Customers), looks);
    w.pass(600);
    w.turn(&mut r).await;
    assert_eq!(w.dao.told(&customer(1)), [told(Some("Where is my parcel?"), None, 0)]);
    assert_eq!(w.store.bridge().expect("bridge").blocked(), (0, 0));
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn what_a_blocked_customer_writes_while_the_dao_is_away_is_judged_when_it_is_back() {
    let w = World::new().await;
    let mut r = blocked(&w).await;
    w.dao.bring_back(&customer(1));
    w.dao.fault_at(Call::Customers, b::Error::NotSent);
    w.says(1, "Where is my parcel?");
    for _ in 0..5 {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        assert!(r.sync(&mut calls, &mut |_| {}).await.is_err());
        w.pass(3600);
    }
    w.dao.no_fault();
    w.turn(&mut r).await;
    assert_eq!(w.dao.told(&customer(1)), [told(Some("Where is my parcel?"), None, 0)]);
}

#[tokio::test]
async fn a_message_that_comes_before_the_first_page_is_asked_for_is_judged_by_that_list() {
    let w = World::new().await;
    let mut r = blocked(&w).await;
    // the bot's row is asked for, then the budget is out: no page of customers is asked for yet
    let mut calls = Calls { polls: 1, checks: 0, files: 0 };
    assert!(r.sync(&mut calls, &mut |_| {}).await.expect("sync").is_none());
    w.says(1, "Where is my parcel?");
    assert_eq!(w.store.bridge().expect("bridge").blocked(), (1, 0));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    r.sync(&mut calls, &mut |_| {}).await.expect("sync");
    assert_eq!(w.store.bridge().expect("bridge").blocked(), (0, 1));
    assert!(w.dao.told(&customer(1)).is_empty());
}

#[tokio::test]
async fn of_two_starts_of_one_sender_the_newer_counts() {
    let w = World::new().await;
    w.turn(&mut w.rounds()).await;
    start(&w, 0, &format!("{:064x}", 0xf0));
    start(&w, 0, &format!("{:064x}", 0xf1));
    fresh(&w, 0);
    fresh(&w, 1);
    let b = w.store.bridge().expect("bridge");
    assert_eq!(b.starts(), (1, 0));
    let row = w.dao.bots().await.expect("bots").bots.pop().expect("bot");
    w.store.set_bridge_after(RID, row, b.starts_mark()).expect("list");
    let due = w.store.due(w.now.get(), "").expect("due").redemptions;
    assert_eq!(due.iter().map(|r| r.invite.clone()).collect::<Vec<_>>(), [format!("{:016x}", 0xa1)]);
}

#[tokio::test]
async fn starts_bring_one_look_at_the_list_in_ten_seconds() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.turn(&mut r).await;
    let mut n = 0;
    for (wait, looks) in [(0, 1), (9, 0), (1, 1), (9, 0), (1, 1)] {
        n += 1;
        garbage(&w, n, n + 1, None);
        w.pass(wait);
        let before = w.calls(Call::Bots);
        for _ in 0..2 {
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        }
        assert_eq!(w.calls(Call::Bots) - before, looks, "after {wait}");
    }
}

#[test]
fn a_kept_file_is_handed_out_for_its_reply_part_and_digest_only() {
    let kept = || deliver::Kept { action: "a".into(), part: 1, files: vec![(sha(b"one"), b"one".to_vec())] };
    let one = |bytes: &[u8]| [sha(bytes)];
    assert_eq!(kept().of("a", 1, one(b"one").iter().map(String::as_str)), Some(vec![(sha(b"one"), b"one".to_vec())]));
    assert!(kept().of("b", 1, one(b"one").iter().map(String::as_str)).is_none());
    assert!(kept().of("a", 2, one(b"one").iter().map(String::as_str)).is_none());
    assert!(kept().of("a", 1, one(b"two").iter().map(String::as_str)).is_none());
}

#[tokio::test]
async fn a_start_that_cannot_be_judged_goes_and_keeps_no_list_from_being_stored() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.turn(&mut r).await;
    let code = fresh(&w, 0);
    // a step whose id is no number has no operation id
    let op = InboundOp::Redeem { code: Private::new(code), name: Private::new("Aurelia"), username: None };
    let step = Inbound { id: "x".into(), context: Private::new(CHATS[0]), at: 1, contact_ms: 1000, ops: vec![op] };
    w.store.bridge_intake(Mark::Telegram { offset: 2, received_at: 0 }, &[step]).expect("intake");
    assert_eq!(w.store.bridge().expect("bridge").starts(), (1, 0));
    w.turn(&mut r).await;
    assert_eq!(w.store.bridge().expect("bridge").starts(), (0, 1));
    assert!(w.dao.pending(BOT).is_empty());
    // and the list was stored: the same code, sent again, is known at once
    start(&w, 0, &format!("{:064x}", 0xf0));
    assert_eq!(w.store.bridge().expect("bridge").starts(), (0, 1));
    w.turn(&mut r).await;
    assert_eq!(w.dao.pending(BOT).len(), 1);
}

#[tokio::test]
async fn a_kill_between_release_and_report_keeps_the_order_and_tells_each_once() {
    let w = World::new().await;
    drop(blocked(&w).await);
    w.dao.bring_back(&customer(1));
    w.says(1, "one");
    w.pass(600);
    let mark = w.store.bridge().expect("bridge").starts_mark();
    let page = w.dao.customers(BOT, "").await.expect("page");
    assert_eq!(w.store.take_customers_after(&page.rows, mark).expect("released"), 0);
    assert_eq!(w.store.bridge().expect("bridge").blocked(), (0, 0));
    w.says(1, "two");
    w.says(1, "three");
    // killed before anything was told
    let World { _tmp, store, dao, out, now, step } = w;
    drop(store);
    let store = Store::open(&_tmp.path().join("data"), &_tmp.path().join("bridge.key")).expect("open");
    let w = World { _tmp, store, dao, out, now, step };
    w.turn(&mut w.rounds()).await;
    assert_eq!(w.dao.told(&customer(1)), ["one", "two", "three"].map(|text| told(Some(text), None, 0)));
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn starts_with_unknown_codes_leave_a_small_budget_to_all_else() {
    let w = World::new().await;
    w.dao.budgets(1, 1);
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.says(0, "Where is my parcel?");
    w.turn(&mut r).await;
    w.pass(600);
    start(&w, 2, &code(2));
    w.intake(0, InboundOp::Contact { name: Private::new("Aurelia Q"), username: None });
    w.says(0, "Hello?");
    let new = w.dao.reply(&customer(0), "On its way.", w.now.get() + 5000);
    w.dao.advance(600);
    let (looks, heard) = (w.calls(Call::Bots), w.dao.heard(&customer(0)));
    // a minute's count of one lets a poll in every 80 seconds
    for n in 0..12 {
        garbage(&w, n, n + 1, None);
        w.pass(80);
        let mut calls = Calls { polls: 1, checks: 1, files: 0 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert_eq!(w.calls(Call::Bots) - looks, 3);
    assert_eq!(w.dao.pending(BOT).len(), 2);
    assert_eq!(w.store.backlog().expect("backlog").1, 0);
    assert_eq!(w.dao.heard(&customer(0)), heard + 1);
    assert_eq!(w.state(&new).await, D::Done);
}

#[tokio::test]
async fn a_round_brings_one_file_and_the_next_round_the_next() {
    let w = World::new().await;
    let mut r = w.rounds();
    for n in 0..3 {
        w.admitted(&mut r, n).await;
    }
    for n in 0..3 {
        w.holds(&format!("f{n}"), Got::Bytes(b"one".to_vec()));
        w.sends(n, None, &[(&format!("f{n}"), Some(3))]);
    }
    for brought in 1..=3 {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round"));
        assert_eq!((w.fetched().len(), w.calls(Call::Upload)), (brought, brought));
    }
    w.turn(&mut r).await;
    assert!((0..3).all(|n| w.dao.files_of(&customer(n)).len() == 1));
}

#[tokio::test]
async fn a_reply_that_cannot_be_read_rests_and_the_others_go_on() {
    for begun in [false, true] {
        let w = World::new().await;
        let mut r = w.rounds();
        for n in 0..2 {
            w.admitted(&mut r, n).await;
            w.says(n, "Where is my parcel?");
        }
        w.turn(&mut r).await;
        // the list goes by customer: the one that cannot be read comes first
        let (one, two) = if customer(0) < customer(1) { (0, 1) } else { (1, 0) };
        let bad = w.dao.reply(&customer(one), "Yours.", w.now.get() + 50_000);
        w.pass(600);
        if begun {
            w.dao.seats(1, 2);
            w.turn(&mut r).await;
            w.dao.seats(2, 2);
        }
        w.dao.unreadable(&bad);
        let good = w.dao.reply(&customer(two), "Yours too.", w.now.get() + 50_000);
        w.pass(600);
        let looks = w.dao.looks(&bad);
        for _ in 0..30 {
            w.pass(2);
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("the others go on");
        }
        assert_eq!(w.state(&good).await, D::Done, "begun {begun}");
        // at once and after 30 seconds, not in every round
        let looks = w.dao.looks(&bad) - looks;
        assert_eq!(looks, 2, "begun {begun}");
    }
}

#[tokio::test]
async fn a_batch_refused_with_an_unknown_word_goes_again_one_by_one_and_then_rests() {
    for error in [b::Error::Refused(No::Other { status: 418 }), b::Error::MaybeSent] {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.admitted(&mut r, 1).await;
        w.says(0, "one");
        w.says(1, "two");
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        w.dao.fault_at(Call::Events, error);
        let before = w.calls(Call::Events);
        // the batch; then each alone, and every one rests after it
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("one answer not understood ends no round");
        assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err(), "the second does");
        assert_eq!(w.calls(Call::Events) - before, 3);
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("nothing left to send now");
        assert_eq!(w.calls(Call::Events) - before, 3);
        w.dao.no_fault();
        w.pass(30);
        w.turn(&mut r).await;
        assert_eq!((w.dao.heard(&customer(0)), w.dao.heard(&customer(1))), (1, 1));
    }
}

#[tokio::test]
async fn a_customer_rests_an_hour_at_most_before_the_dao_is_asked_again() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.dao.hold(&customer(0), 200_000);
    w.says(0, "Still there?");
    let round = async |r: &mut R<'_>| {
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    };
    round(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), 0);
    w.dao.release(&customer(0));
    w.pass(3599);
    round(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), 0);
    w.pass(1);
    round(&mut r).await;
    assert_eq!(w.dao.heard(&customer(0)), 1);
}

#[tokio::test]
async fn a_replaced_machine_drops_what_waits_for_a_list_and_one_with_an_old_key_keeps_it() {
    // another machine; the same one, whose key is not the bot's any more; a name that is no key
    for (key, pk, dropped) in [(KEY, Some("c".repeat(64)), true), ("mrk_0123456789abcdef_other", None, false), (KEY, Some("".into()), false)] {
        let w = World::new().await;
        let mut r = blocked(&w).await;
        w.says(1, "Let me in.");
        garbage(&w, 0, 3, None);
        let b = w.store.bridge().expect("bridge");
        assert_eq!((b.starts(), b.blocked()), ((3, 0), (1, 0)));
        w.dao.machine(BOT, key, &pk.unwrap_or(b.row.pk));
        w.pass(600);
        w.turn(&mut r).await;
        let b = w.store.bridge().expect("bridge");
        assert_eq!((b.starts(), b.blocked()), if dropped { ((0, 3), (0, 1)) } else { ((3, 0), (1, 0)) });
        w.store.check_records().expect("valid");
    }
}

#[tokio::test]
async fn what_waits_for_a_list_goes_with_the_look_that_names_another_machine() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.reply(&mut r, 0, "On its way.").await;
    let mut calls = Calls { polls: 100, checks: 0, files: 0 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(!r.fresh.is_empty());
    garbage(&w, 0, 3, None);
    w.dao.machine(BOT, KEY, &"c".repeat(64));
    // no round may come after it
    let mut calls = Calls { polls: 0, checks: 1, files: 0 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!(w.store.bridge().expect("bridge").starts(), (0, 3));
}

#[tokio::test]
async fn an_answer_that_does_not_read_leaves_the_round_to_the_others_also_with_one_call_each() {
    for report in [false, true] {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.admitted(&mut r, 1).await;
        let bad = w.reply(&mut r, 0, "On its way.").await;
        if report {
            w.dao.fault_at(Call::Report, b::Error::MaybeSent);
        } else {
            w.dao.seats(1, 2);
            w.turn(&mut r).await;
            w.dao.seats(2, 2);
            w.dao.unreadable(&bad);
        }
        w.pass(600);
        w.says(1, "Hello?");
        let before = w.calls(Call::Report);
        for _ in 0..8 {
            let mut calls = Calls { polls: 1, checks: 1, files: 0 };
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        }
        assert_eq!(w.dao.heard(&customer(1)), 1, "report {report}");
        if report {
            assert_eq!(w.calls(Call::Report) - before, 1, "it rests");
            w.dao.no_fault();
            w.pass(30);
            w.turn(&mut r).await;
            assert_eq!(w.state(&bad).await, D::Done);
        }
    }
}

#[tokio::test]
async fn a_customer_with_one_file_has_a_turn_among_those_who_send_without_end() {
    let w = World::new().await;
    let mut r = w.rounds();
    for n in 0..4 {
        w.admitted(&mut r, n).await;
        w.dao.limits(&customer(n), Limits { open: 99, bytes: 300_000, per_min: 99, per_hour: 99 });
    }
    let mut by_id: Vec<_> = (0..4).collect();
    by_id.sort_by_key(|n| customer(*n));
    w.holds("f", Got::Bytes(b"one".to_vec()));
    w.holds("one", Got::Bytes(b"one".to_vec()));
    w.sends(by_id[2], None, &[("one", Some(3))]);
    for _ in 0..8 {
        w.sends(by_id[0], None, &[("f", Some(3))]);
        w.sends(by_id[1], None, &[("f", Some(3))]);
        w.says(by_id[3], "And?");
        let mut calls = Calls { polls: 100, checks: 100, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    assert!(w.fetched().contains(&"one".into()), "{:?}", w.fetched());
}

#[tokio::test]
async fn an_answer_that_does_not_read_but_names_a_wait_ends_the_round() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    let bad = w.reply(&mut r, 0, "On its way.").await;
    w.dao.unreadable(&bad);
    w.dao.asks_to_wait(60);
    w.says(1, "Hello?");
    let mut calls = Calls { polls: 100, checks: 100, files: 0 };
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err());
}

#[tokio::test]
async fn what_does_not_read_rests_twice_as_long_each_time_until_it_does() {
    for report in [false, true] {
        let w = World::new().await;
        let mut r = w.rounds();
        w.admitted(&mut r, 0).await;
        w.says(0, "Where is my parcel?");
        w.turn(&mut r).await;
        let id = w.dao.reply(&customer(0), "On its way.", w.now.get() + 50_000);
        w.pass(600);
        let fails = |on: bool| match (report, on) {
            (true, true) => w.dao.fault_at(Call::Report, b::Error::MaybeSent),
            (true, false) => w.dao.no_fault(),
            (false, true) => w.dao.unreadable(&id),
            (false, false) => w.dao.readable(&id),
        };
        if !report {
            w.dao.seats(1, 2);
            w.turn(&mut r).await;
            w.pass(30);
        }
        let asked = || if report { w.calls(Call::Report) } else { w.dao.looks(&id) };
        let round = async |r: &mut R<'_>| {
            let mut calls = Calls { polls: 100, checks: 100, files: 100 };
            r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        };
        // it begins, and the next round tells so
        if report { round(&mut r).await; }
        fails(true);
        let (start, mut before, mut at) = (w.now.get(), asked(), Vec::new());
        for _ in 0..1440 {
            round(&mut r).await;
            if asked() > before { at.push(w.now.get() - start); }
            before = asked();
            w.pass(10);
        }
        assert_eq!(at, [0, 30, 90, 210, 450, 930, 1890, 3810, 7410, 11010], "report {report}");
        // it reads again, and the next failure begins with the short rest
        w.pass(3600);
        fails(false);
        round(&mut r).await;
        if report { return; }
        fails(true);
        w.pass(30);
        round(&mut r).await;
        let before = asked();
        w.pass(29);
        round(&mut r).await;
        assert_eq!(asked(), before);
        w.pass(1);
        round(&mut r).await;
        assert_eq!(asked(), before + 1);
    }
}

#[tokio::test]
async fn a_customers_file_has_its_turn_beside_the_files_of_a_reply() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    let files: [(&str, &str, &[u8]); 4] = [
        ("a.txt", "text/plain", b"a"), ("b.txt", "text/plain", b"b"), ("c.txt", "text/plain", b"c"), ("d.txt", "text/plain", b"d"),
    ];
    w.says(0, "Where is my parcel?");
    w.turn(&mut r).await;
    let id = w.dao.reply_files(&customer(0), "On its way.", &files, w.now.get() + 50_000);
    w.pass(600);
    // the reply is known first
    let mut calls = Calls { polls: 100, checks: 0, files: 0 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(!r.fresh.is_empty());
    w.holds("f1", Got::Bytes(b"one".to_vec()));
    w.sends(1, None, &[("f1", Some(3))]);
    let round = async |r: &mut R<'_>| {
        let mut calls = Calls { polls: 100, checks: 100, files: 1 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        w.pass(40);
    };
    for _ in 0..3 { round(&mut r).await; }
    assert_eq!(w.fetched(), ["f1"]);
    // nor do customers who send without end hold up the reply
    for n in 2..42 {
        w.holds(&format!("f{n}"), Got::Bytes(b"one".to_vec()));
        w.sends(1, None, &[(&format!("f{n}"), Some(3))]);
        round(&mut r).await;
    }
    assert_eq!(w.state(&id).await, D::Done);
}

#[tokio::test]
async fn a_fault_of_the_door_ends_the_round_and_what_was_asked_about_rests() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.admitted(&mut r, 0).await;
    w.admitted(&mut r, 1).await;
    w.reply(&mut r, 0, "On its way.").await;
    w.dao.fault_at(Call::Report, b::Error::Refused(No::Other { status: 502 }));
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    let before = w.calls(Call::Report);
    // it begins, and the next round tells so
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert!(r.round(w.now.get(), &mut calls, &mut |_| {}).await.is_err());
    w.says(1, "Hello?");
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    assert_eq!((w.calls(Call::Report) - before, w.dao.heard(&customer(1))), (1, 1));
}

#[tokio::test]
async fn a_stop_during_the_look_that_names_another_machine_drops_what_waits() {
    let w = World::new().await;
    let mut r = w.rounds();
    w.with_files(&mut r, "On its way.", &FILES).await;
    let mut calls = Calls { polls: 100, checks: 100, files: 2 };
    for _ in 0..6 {
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    }
    w.pass(600);
    garbage(&w, 0, 3, None);
    w.dao.machine_at_file(&"c".repeat(64));
    let (stopping, mut looks) = (r.stopping.clone(), 0);
    crate::testing::dao::at_look(Some(Box::new(move || {
        looks += 1;
        if looks == 2 { stopping.set(true); }
    })));
    let mut calls = Calls { polls: 0, checks: 100, files: 100 };
    r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
    crate::testing::dao::at_look(None);
    assert!(r.stopping.get() && w.names().is_empty());
    assert_eq!(w.store.bridge().expect("bridge").starts(), (0, 3));
}

#[tokio::test]
async fn a_chat_that_is_not_checked_yet_holds_up_its_own_reply_only() {
    let w = World::new().await;
    let mut r = w.rounds();
    for n in [0, 1] { w.admitted(&mut r, n).await; }
    w.unchecked(Some(CHATS[0]));
    let (one, two) = (w.reply(&mut r, 0, &"x".repeat(6000)).await, w.reply(&mut r, 1, "On its way.").await);
    let to = |n: usize| w.out.sent.lock().expect("sent").iter().filter(|s| s.0 == CHATS[n]).count();
    w.turn(&mut r).await;
    // not begun, and no fault of the bridge
    assert_eq!((w.state(&one).await, w.state(&two).await, to(0), to(1)), (D::Waiting, D::Done, 0, 1));
    assert_eq!(w.store.seen(w.now.get()).waits, None);
    // the same between two parts
    w.unchecked(None);
    let mut calls = Calls { polls: 100, checks: 100, files: 100 };
    for _ in 0..40 {
        if to(0) > 0 { break; }
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        w.pass(5);
    }
    assert_eq!(to(0), 1);
    w.unchecked(Some(CHATS[0]));
    let three = w.reply(&mut r, 1, "It arrived.").await;
    w.turn(&mut r).await;
    assert_eq!((to(0), w.state(&three).await), (1, D::Done));
    w.unchecked(None);
    w.pass(120);
    w.turn(&mut r).await;
    assert_eq!((w.state(&one).await, to(0)), (D::Done, 2));
}
