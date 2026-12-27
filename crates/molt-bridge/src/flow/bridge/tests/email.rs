//! A bot that only sends, and whose replies go whole.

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
