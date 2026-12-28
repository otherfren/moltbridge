//! A bot that only sends, and whose replies go whole.

use std::future::Future as _;

use super::*;

const OFFICE: &str = "office@example.org";
const ANNA: &str = "anna@example.net";

#[tokio::test]
async fn an_email_contact_is_signed_by_its_own_rules() {
    let w = World::of("email", OFFICE).await;
    let mut r = w.rounds();
    let anna = w.dao.list(BOT, ANNA);
    w.turn(&mut r).await;
    let c = w.dao.contact_of(&anna).expect("contact");
    assert_eq!((c.context.expose(), c.name.expose(), c.at_ms, c.reachable), (ANNA, "", 1, true));
    assert!(!w.dao.broken());
    w.store.check_records().expect("valid");
}

const TWO: [(&str, &str, &[u8]); 2] = [("a.pdf", "application/pdf", b"one"), ("b.txt", "text/plain", b"two")];

impl World {
    /// An email bot whose customer Anna the members have named.
    async fn office() -> (World, String) {
        let w = World::of("email", OFFICE).await;
        let anna = w.dao.list(BOT, ANNA);
        w.turn(&mut w.rounds()).await;
        (w, anna)
    }

    fn mail(&self, to: &str, text: &str, files: &[(&str, &str, &[u8])]) -> String {
        let id = self.dao.reply_files(to, text, files, self.now.get() + 50_000);
        self.pass(600);
        id
    }

    fn mails(&self) -> Vec<SentWhole> {
        self.out.mails.lock().expect("mails").clone()
    }

    async fn reason(&self, id: &str) -> String {
        match &self.dao.action(id).await.expect("action").results[&0] {
            b::PartResult::Refused { reason, .. } => reason.expose().to_owned(),
            other => panic!("{other:?}"),
        }
    }

    /// Rounds until nothing moves, through rests of a minute.
    async fn settled(&self, r: &mut R<'_>) {
        for _ in 0..4 {
            self.turn(r).await;
            self.pass(60);
        }
        assert!(!self.dao.broken());
        self.store.check_records().expect("valid");
    }
}

fn whole(text: Option<&str>, files: &[(&str, &str, &[u8])]) -> SentWhole {
    (ANNA.into(), text.map(Into::into), files.iter().map(|(name, _, bytes)| ((*name).into(), bytes.to_vec())).collect())
}

#[tokio::test]
async fn a_reply_with_text_and_files_is_one_part() {
    for (text, files) in [("On its way.", &TWO[..]), ("On its way.", &[]), ("", &TWO[..1])] {
        let (w, anna) = World::office().await;
        let id = w.mail(&anna, text, files);
        w.settled(&mut w.rounds()).await;
        let text = Some(text).filter(|t| !t.is_empty());
        assert_eq!(w.mails(), [whole(text, files)]);
        let v = w.dao.action(&id).await.expect("action");
        let digests: Vec<_> = files.iter().map(|(_, _, bytes)| sha(bytes)).collect();
        assert_eq!(v.parts, Some(vec![b::whole_part(text, &digests.iter().map(String::as_str).collect::<Vec<_>>())]));
        assert!(v.state == D::Done && v.results.len() == 1);
    }
}

#[tokio::test]
async fn after_an_old_state_was_accepted_the_operator_decides_the_mail_that_waited() {
    let (w, anna) = World::office().await;
    w.out.then(Sent::NotSent { wait: 0 });
    let id = w.mail(&anna, "On its way.", &TWO);
    w.turn(&mut w.rounds()).await;
    assert_eq!((w.mails().len(), w.state(&id).await), (1, D::Begun));
    w.restored().await.doubted(&id, 0).await;
}

#[tokio::test]
async fn files_are_collected_over_rounds_of_one_call() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let three = [TWO[0], TWO[1], ("c.txt", "text/plain", b"three")];
    let id = w.mail(&anna, "On its way.", &three);
    for _ in 0..30 {
        let mut calls = Calls { polls: 100, checks: 1, files: 1 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        w.pass(30);
    }
    assert_eq!((w.mails(), w.state(&id).await), (vec![whole(Some("On its way."), &three)], D::Done));
    // each once before the beginning, and once for the mail
    assert_eq!(w.calls(Call::File), 6);
}

#[tokio::test]
async fn a_whole_part_never_leaves_without_its_files() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let id = w.mail(&anna, "On its way.", &TWO);
    w.collected(&mut r, 1).await;
    w.dao.fault_at(Call::File, b::Error::MaybeSent);
    for _ in 0..5 {
        w.turn(&mut r).await;
        w.pass(600);
    }
    assert!(w.mails().is_empty() && r.kept.is_none());
    w.dao.no_fault();
    w.pass(3600);
    w.settled(&mut r).await;
    assert_eq!((w.mails(), w.state(&id).await), (vec![whole(Some("On its way."), &TWO)], D::Done));
}

impl World {
    /// Rounds until so many files of a reply are kept for its mail.
    async fn collected(&self, r: &mut R<'_>, n: usize) {
        for _ in 0..30 {
            if r.kept.as_ref().is_some_and(|k| k.files.len() == n) { return; }
            let mut calls = Calls { polls: 100, checks: 1, files: 1 };
            r.round(self.now.get(), &mut calls, &mut |_| {}).await.expect("round");
            self.pass(30);
        }
        panic!("no {n} files kept");
    }
}

#[tokio::test]
async fn a_file_that_does_not_come_frees_the_others() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let bert = w.dao.list(BOT, "bert@example.net");
    w.turn(&mut r).await;
    let one = w.mail(&anna, "On its way.", &TWO);
    w.collected(&mut r, 1).await;
    // the DAO does not give the second one now
    w.dao.fault_at(Call::File, b::Error::Refused(No::Stopped { stop: b::Stop::Waits }));
    w.pass(60);
    w.turn(&mut r).await;
    assert!(r.kept.is_none());
    w.dao.no_fault();
    w.dao.hold(&anna, 5000);
    let two = w.mail(&bert, "Yours too.", &TWO[..1]);
    w.settled(&mut r).await;
    assert_eq!((w.state(&two).await, w.mails().len()), (D::Done, 1));
    w.pass(6000);
    w.settled(&mut r).await;
    assert_eq!(w.state(&one).await, D::Done);
}

#[tokio::test]
async fn two_replies_that_collect_files_do_not_drop_each_others() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let bert = w.dao.list(BOT, "bert@example.net");
    w.turn(&mut r).await;
    let ids = [w.mail(&anna, "On its way.", &TWO), w.mail(&bert, "Yours too.", &TWO)];
    // both have begun, and their recipients had to rest
    for _ in 0..2 { w.out.then(Sent::Later { wait: 60 }); }
    while w.mails().len() < 2 {
        w.turn(&mut r).await;
        w.pass(5);
    }
    w.pass(120);
    for _ in 0..60 {
        let mut calls = Calls { polls: 100, checks: 100, files: 1 };
        r.round(w.now.get(), &mut calls, &mut |_| {}).await.expect("round");
        w.pass(30);
    }
    assert_eq!((w.state(&ids[0]).await, w.state(&ids[1]).await, w.mails().len()), (D::Done, D::Done, 4));
}

#[tokio::test]
async fn a_look_that_says_no_drops_all_files() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    w.mail(&anna, "On its way.", &TWO);
    w.collected(&mut r, 2).await;
    w.dao.hold(&anna, 3000);
    w.turn(&mut r).await;
    assert!(r.kept.is_none() && w.mails().is_empty());
}

#[tokio::test]
async fn one_bad_file_refuses_the_whole_reply() {
    for gone in [true, false] {
        let (w, anna) = World::office().await;
        let id = w.mail(&anna, "On its way.", &TWO);
        w.dao.file_fault(&id, 1, gone);
        w.settled(&mut w.rounds()).await;
        assert!(w.mails().is_empty());
        assert_eq!(w.reason(&id).await, if gone { "not found" } else { "not the file named" });
        assert_eq!(w.state(&id).await, D::Done);
    }
}

#[tokio::test]
async fn too_large_together_is_refused_before_a_fetch() {
    let (w, anna) = World::office().await;
    let half = vec![7; b::FILE_OUT_MAX as usize / 2];
    let fits: [(&str, &str, &[u8]); 2] = [("a.bin", "application/octet-stream", &half), ("b.bin", "application/octet-stream", &half)];
    // the text counts as well
    let id = w.mail(&anna, "x", &fits);
    w.settled(&mut w.rounds()).await;
    assert_eq!((w.reason(&id).await.as_str(), w.calls(Call::File)), ("too large", 0));
    let id = w.mail(&anna, "", &fits);
    w.settled(&mut w.rounds()).await;
    assert_eq!((w.state(&id).await, w.mails().len()), (D::Done, 1));
}

#[tokio::test]
async fn a_whole_part_in_doubt_after_a_change_of_machine_is_not_sent() {
    let (w, anna) = World::office().await;
    let id = w.mail(&anna, "On its way.", &TWO);
    w.out.then(Sent::NotSent { wait: 60 });
    w.turn(&mut w.rounds()).await;
    assert_eq!((w.mails().len(), w.state(&id).await), (1, D::Begun));
    // a new store under the machine's name cannot know whether the mail went
    let mut new = World::of("email", OFFICE).await;
    let pk = new.store.ensure_machine_key().expect("identity").public();
    w.dao.machine(BOT, KEY, &pk);
    new.dao = w.dao.node();
    new.now.set(w.now.get());
    let mut r = new.rounds();
    new.settled(&mut r).await;
    assert_eq!((new.mails().len(), new.state(&id).await), (0, D::Uncertain));
    // the operator found it in the mailbox
    new.store.resolve_delivery(&id, b::Step::Accepted { part: 0, reference: "<1@example.org>".into() }, new.now.get()).expect("resolve");
    new.settled(&mut r).await;
    assert_eq!((new.mails().len(), new.state(&id).await), (0, D::Done));
}

impl World {
    fn fault(&self, why: Option<NoSend>) {
        *self.out.fault.lock().expect("fault") = why;
    }

    /// Why nothing leaves, as `status` has it.
    fn waits(&self) -> Option<&'static str> {
        self.store.seen(self.now.get()).waits
    }
}

#[tokio::test]
async fn a_fault_of_the_bridge_begins_nothing() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    w.fault(Some(NoSend::Wait("the subkey has run out")));
    let id = w.mail(&anna, "On its way.", &TWO);
    let mut events = w.turn(&mut r).await;
    w.pass(3600);
    events.extend(w.turn(&mut r).await);
    // not begun, nothing fetched for it, and the operator is told once
    assert_eq!((w.state(&id).await, w.calls(Call::File)), (D::Waiting, 0));
    let told = |events: &[Event]| events.iter().filter_map(|e| if let Event::Waits { why } = e { Some(*why) } else { None }).collect::<Vec<_>>();
    assert_eq!((told(&events), w.waits()), (vec![Some("the subkey has run out")], Some("the subkey has run out")));
    // one that has begun waits too, and keeps no files in memory
    w.fault(None);
    w.pass(3600);
    let mut events = Vec::new();
    while w.state(&id).await == D::Waiting {
        let mut calls = Calls { polls: 100, checks: 1, files: 100 };
        r.round(w.now.get(), &mut calls, &mut |e| events.push(e)).await.expect("round");
        w.pass(5);
    }
    assert_eq!((told(&events), w.waits()), (vec![None], None));
    assert_eq!(w.state(&id).await, D::Begun);
    w.fault(Some(NoSend::Wait("the subkey has run out")));
    let files = w.calls(Call::File);
    for _ in 0..3 {
        w.pass(600);
        w.turn(&mut r).await;
    }
    assert!(w.mails().is_empty() && r.kept.is_none() && w.calls(Call::File) == files && w.waits().is_some());
    w.fault(None);
    w.settled(&mut r).await;
    w.pass(3600);
    w.settled(&mut r).await;
    assert_eq!((w.state(&id).await, w.mails().len(), w.waits()), (D::Done, 1, None));
}

#[tokio::test]
async fn a_fault_of_the_reply_is_told_to_the_members() {
    let (w, anna) = World::office().await;
    w.fault(Some(NoSend::Refuse("subject line")));
    let id = w.mail(&anna, "SUBJECT: x", &TWO);
    w.settled(&mut w.rounds()).await;
    assert_eq!((w.reason(&id).await.as_str(), w.state(&id).await), ("subject line", D::Done));
    // no file is asked for in vain
    assert!(w.mails().is_empty() && w.calls(Call::File) == 0 && w.waits().is_none());
}

#[tokio::test]
async fn one_resting_recipient_holds_up_nobody_else() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let bert = w.dao.list(BOT, "bert@example.net");
    w.turn(&mut r).await;
    let one = w.mail(&anna, "On its way.", &[]);
    w.out.then(Sent::Later { wait: 2000 });
    w.turn(&mut r).await;
    w.turn(&mut r).await;
    assert_eq!(w.mails().len(), 1);
    let two = w.dao.reply(&bert, "Yours too.", w.now.get() + 50_000);
    w.pass(600);
    w.settled(&mut r).await;
    assert_eq!((w.state(&one).await, w.state(&two).await, w.mails().len()), (D::Begun, D::Done, 2));
    w.pass(1200);
    w.settled(&mut r).await;
    assert_eq!((w.state(&one).await, w.mails().len()), (D::Done, 3));
}

#[tokio::test]
async fn a_refused_login_is_tried_once_and_reports_go_on() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    let one = w.mail(&anna, "On its way.", &[]);
    w.out.locked.set(true);
    w.settled(&mut r).await;
    let bert = w.dao.list(BOT, "bert@example.net");
    let two = w.dao.reply(&bert, "Yours too.", w.now.get() + 50_000);
    for _ in 0..5 {
        w.pass(600);
        w.settled(&mut r).await;
    }
    assert_eq!((w.mails().len(), w.waits()), (1, Some("login refused")));
    // the new customer's contact was told, and the first reply's beginning
    assert!(w.dao.contact_of(&bert).is_some());
    assert_eq!((w.state(&one).await, w.state(&two).await), (D::Begun, D::Waiting));
    // a new password: what the operator put right is no longer said, and all goes
    w.fault(None);
    w.store.renew_credential(&Private::new("another")).expect("password");
    assert_eq!(w.waits(), None);
    w.pass(3600);
    w.settled(&mut r).await;
    w.pass(3600);
    w.settled(&mut r).await;
    assert_eq!((w.state(&one).await, w.state(&two).await, w.mails().len()), (D::Done, D::Done, 3));
}

#[tokio::test]
async fn a_stop_reaches_a_send_under_way() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    w.mail(&anna, "On its way.", &[]);
    w.out.waits.set(true);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let watch = async {
        while w.mails().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        stop.send_replace(true);
    };
    let both = async { tokio::join!(r.run(stopped, quick(), || w.now.get(), |_| {}), watch).0 };
    tokio::time::timeout(std::time::Duration::from_secs(20), both).await.expect("it ends").expect("run");
    // surely not sent: no doubt is left, and the next start sends it
    assert!(w.store.due(w.now.get(), "").expect("due").uncertain.is_empty());
    w.out.waits.set(false);
    w.settled(&mut w.rounds()).await;
    assert_eq!(w.mails().len(), 2);
}

const BROKE: Sent = Sent::Broken { reason: "the mail server broke off 5 times, nothing was sent" };

#[tokio::test]
async fn five_broken_tries_take_an_hour_and_then_refuse() {
    let (w, anna) = World::office().await;
    let mut r = w.rounds();
    for _ in 0..5 { w.out.then(BROKE); }
    let id = w.mail(&anna, "On its way.", &[]);
    let (mut tried, mut at) = (0, Vec::new());
    for _ in 0..400 {
        w.turn(&mut r).await;
        if w.mails().len() > tried {
            tried = w.mails().len();
            at.push(w.now.get());
        }
        w.pass(20);
    }
    let pauses: Vec<_> = at.windows(2).map(|t| (t[1] - t[0]) / 60).collect();
    assert_eq!(pauses, [2, 6, 15, 37]);
    assert_eq!((w.reason(&id).await.as_str(), w.state(&id).await), ("the mail server broke off 5 times, nothing was sent", D::Done));
    w.store.check_records().expect("valid");
}

#[tokio::test]
async fn a_restart_keeps_the_count_and_the_pause() {
    let (w, anna) = World::office().await;
    for _ in 0..5 { w.out.then(BROKE); }
    let id = w.mail(&anna, "On its way.", &[]);
    // rounds made anew each time, as after a restart: all they know is on disk
    let (mut tried, mut at) = (0, Vec::new());
    for _ in 0..400 {
        w.turn(&mut w.rounds()).await;
        if w.mails().len() > tried {
            tried = w.mails().len();
            at.push(w.now.get());
        }
        w.pass(20);
    }
    let pauses: Vec<_> = at.windows(2).map(|t| (t[1] - t[0]) / 60).collect();
    assert_eq!((pauses, w.state(&id).await), (vec![2, 6, 15, 37], D::Done));
}

#[tokio::test]
async fn a_clock_set_back_keeps_no_reply_for_longer_than_an_hour() {
    let (w, anna) = World::office().await;
    w.out.then(Sent::Later { wait: 900 });
    w.pass(40_000);
    let id = w.mail(&anna, "On its way.", &[]);
    for _ in 0..3 { w.turn(&mut w.rounds()).await; }
    assert_eq!(w.mails().len(), 1);
    w.now.set(w.now.get() - 20_000);
    for _ in 0..3 { w.turn(&mut w.rounds()).await; }
    assert_eq!((w.mails().len(), w.state(&id).await), (2, D::Done));
}

#[tokio::test]
async fn a_mailbox_that_does_not_exist_ends_the_reply_and_is_told() {
    let (w, anna) = World::office().await;
    let id = w.mail(&anna, "On its way.", &[]);
    w.out.then(Sent::Refused { reason: "no such mailbox", left: true });
    w.settled(&mut w.rounds()).await;
    assert_eq!(w.state(&id).await, D::Done);
    let c = w.dao.contact_of(&anna).expect("contact");
    assert!(!c.reachable && c.at_ms > 1);
    // no mail comes in that could say it: the operator does
    assert!(w.store.reachable("0000000000000000", w.now.get()).is_err());
    w.store.reachable(&anna, w.now.get()).expect("reachable");
    assert!(w.store.reachable(&anna, w.now.get()).is_err());
    w.settled(&mut w.rounds()).await;
    let now = w.dao.contact_of(&anna).expect("contact");
    assert!(now.reachable && now.at_ms > c.at_ms);
    let id = w.mail(&anna, "Once more.", &[]);
    w.settled(&mut w.rounds()).await;
    assert_eq!((w.state(&id).await, w.mails().len()), (D::Done, 2));
}

#[tokio::test]
async fn an_email_bot_asks_no_file_size() {
    let (w, anna) = World::office().await;
    let id = w.mail(&anna, "On its way.", &TWO);
    w.settled(&mut w.rounds()).await;
    assert_eq!((w.state(&id).await, w.calls(Call::FilesMax)), (D::Done, 0));
}

/// A machine of the office's bot, with a store that outlives its kills.
struct Machine {
    tmp: tempfile::TempDir,
    store: Option<Store>,
    pk: String,
}

impl Machine {
    fn new() -> Machine {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_key_file(&tmp.path().join("bridge.key")).expect("key file");
        let store = Store::create(&tmp.path().join("data"), &tmp.path().join("bridge.key")).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        let pk = store.ensure_machine_key().expect("identity").public();
        Machine { tmp, store: Some(store), pk }
    }

    async fn founded(mut self, dao: &FakeDao) -> Machine {
        dao.machine(BOT, KEY, &self.pk);
        // a fault meant for a round is none of the setup's
        while dao.bots().await.is_err() {}
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        let access = Access { key: Private::new(KEY), credential: Private::new("password") };
        self.store.as_mut().expect("open").found_bridge(RID, row, access).expect("bridge");
        self
    }

    fn store(&self) -> &Store {
        self.store.as_ref().expect("open")
    }

    /// Rounds until they are done, or the program dies at a commit. Whether it died.
    async fn works(&mut self, dao: &FakeDao, out: &Out, now: u64, rounds: u64, budget: u32) -> bool {
        let store = self.store.as_ref().expect("open");
        let killed = {
            let work = async {
                let mut r = Rounds::new(dao, out, store).expect("rounds");
                for n in 0..rounds {
                    let mut calls = Calls { polls: 100, checks: budget, files: budget };
                    for halt in [r.sync(&mut calls, &mut |_| {}).await.err(), r.round(now + n * 40, &mut calls, &mut |_| {}).await.err()] {
                        assert!(!matches!(halt, Some(Halt::Store(_))), "{halt:?}");
                    }
                }
            };
            let mut work = std::pin::pin!(work);
            std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.as_mut().poll(cx))) {
                    Ok(polled) => polled.map(|()| false),
                    Err(e) if e.is::<crate::store::Killed>() => std::task::Poll::Ready(true),
                    Err(e) => std::panic::resume_unwind(e),
                }
            }).await
        };
        store.spare();
        if killed {
            drop(self.store.take());
            self.store = Some(Store::open(&self.tmp.path().join("data"), &self.tmp.path().join("bridge.key")).expect("open"));
            self.store().check_records().expect("after a kill");
        }
        killed
    }
}

/// Kills at any commit, changes of machine, lost stores, a mail server and a DAO that fail: a mail that arrived, or
/// may have, never leaves again.
#[tokio::test]
async fn in_any_order_of_machines_and_kills_no_mail_leaves_twice() {
    let (mut in_flight, mut killed, mut doubts, mut broke, mut changed_with_mail, mut done) = (0, 0, 0, 0, 0, 0);
    for mut seed in 1..=20u64 {
        let mut dice = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed >> 33
        };
        let (dao, out, mut now) = (FakeDao::new(RID, KEY), Out::default(), 0);
        let mut machines = [Machine::new(), Machine::new()];
        dao.bot_of("email", BOT, OFFICE, [3; 32], KEY, &machines[1].pk);
        for m in [1, 0] {
            let new = std::mem::replace(&mut machines[m], Machine::new());
            machines[m] = new.founded(&dao).await;
        }
        let (mut named, mut ids) = (0, Vec::new());
        let customers = [ANNA, "bert@example.net"].map(|address| dao.list(BOT, address));
        for step in 0..60 {
            let (op, pick) = (dice() % 16, dice());
            match op {
                0 | 1 if ids.len() < 6 => {
                    let files = &TWO[..(pick % 3) as usize];
                    ids.push(dao.reply_files(&customers[(pick / 3 % 2) as usize], &format!("Mail {step}."), files, now + 200_000));
                }
                2 => {
                    named = 1 - named;
                    if pick % 3 == 0 { machines[named] = Machine::new().founded(&dao).await; }
                    dao.machine(BOT, KEY, &machines[named].pk);
                    changed_with_mail += usize::from(!out.went.lock().expect("went").is_empty());
                }
                3 => {
                    let s = machines[named].store();
                    if let Some((id, part)) = s.due(now, "").expect("due").uncertain.into_iter().next() {
                        let step = if pick % 2 == 0 {
                            b::Step::Accepted { part, reference: "operator".into() }
                        } else {
                            b::Step::Refused { part, reason: Private::new("operator") }
                        };
                        let _ = s.resolve_delivery(&id, step, now);
                    }
                }
                4 => dao.fault(if pick % 2 == 0 { b::Error::MaybeSent } else { b::Error::NotSent }),
                _ => {
                    if pick % 3 == 0 {
                        let sent = match pick / 3 % 5 {
                            0 => Sent::Uncertain { reason: "no answer" },
                            1 => Sent::Later { wait: 600 },
                            2 => Sent::NotSent { wait: 60 },
                            _ => BROKE,
                        };
                        doubts += usize::from(matches!(sent, Sent::Uncertain { .. }));
                        broke += usize::from(sent == BROKE);
                        out.then(sent);
                    }
                    // at times the other machine is still running
                    let m = &mut machines[if pick % 5 == 0 { 1 - named } else { named }];
                    if pick % 2 == 0 { m.store().kill_at(1 + pick / 7 % 9, pick % 4 == 0); }
                    // or right after the server took a mail, before anybody noted it
                    let aimed = pick / 11 % 3 == 0;
                    out.dies.set(aimed);
                    killed += usize::from(m.works(&dao, &out, now, 1 + pick % 6, 1 + (pick % 4) as u32).await);
                    in_flight += usize::from(aimed && !out.dies.replace(false));
                }
            }
            let secs = dice() % 1500;
            dao.advance(secs);
            now += secs;
            let mut went = out.went.lock().expect("went").clone();
            went.sort();
            assert!(went.windows(2).all(|two| two[0] != two[1]), "seed {seed}, step {step}: {went:?}");
        }
        // left alone but for the operator, who settles what is in doubt, every reply comes to its end
        while dao.bots().await.is_err() {}
        out.next.lock().expect("next").clear();
        for _ in 0..40 {
            assert!(!machines[named].works(&dao, &out, now, 3, 100).await);
            let s = machines[named].store();
            let due = s.due(now, "").expect("due");
            for (id, _) in due.stopped {
                let _ = s.drop_delivery(&id);
            }
            for (id, part) in due.uncertain {
                let _ = s.resolve_delivery(&id, b::Step::Accepted { part, reference: "operator".into() }, now);
            }
            dao.advance(1000);
            now += 1000;
        }
        for id in ids {
            let v = dao.action(&id).await.expect("action");
            // one that two machines began ends by the operator's word
            assert!(matches!(v.state, D::Done | D::Cancelled), "seed {seed}: {:?} {:?} {:?}", v.state, v.stop, v.results);
            done += usize::from(v.state == D::Done);
        }
        let mut went = out.went.lock().expect("went").clone();
        went.sort();
        assert!(went.windows(2).all(|two| two[0] != two[1]), "seed {seed}, at the end: {went:?}");
    }
    let all = (in_flight, killed, doubts, broke, changed_with_mail, done);
    assert!(killed >= 100 && in_flight >= 10 && doubts >= 20 && broke >= 40 && changed_with_mail >= 20 && done >= 50, "{all:?}");
}
