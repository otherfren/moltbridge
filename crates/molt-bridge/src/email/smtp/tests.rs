use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::AtomicUsize;

use tokio::io::{duplex, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::net::tests::Authority;
use crate::net::Dialer;
use crate::testing::mail::{Do, Host, Mail as Taken, Plan, When, PASSWORD, PASSWORD_64, PLAIN, USER, USER_64};

const TO: &str = "ada@example.net";
const MAIL: &[u8] = b"Subject: a\r\n\r\none\r\n.\r\n..two\r\nthree\r\n";

fn short() -> Limits {
    let ms = Duration::from_millis;
    Limits { connect: ms(5000), answer: ms(5000), content: ms(5000), verdict: ms(5000) }
}

fn mailer(at: SocketAddr, roots: rustls::RootCertStore) -> Mailer {
    let server = Secure::trusting(&at.to_string(), Dialer::loopback(), roots).expect("server");
    Mailer::new(server, Private::new(USER), Private::new(PASSWORD)).limits(short())
}

fn anywhere() -> Mailer {
    mailer(SocketAddr::from((Ipv4Addr::LOCALHOST, 1)), rustls::RootCertStore::empty())
}

fn post(mail: &[u8]) -> Post<'_> {
    Post::new(USER, TO, mail).expect("post")
}

/// A test that waits for good says so.
async fn soon<T>(what: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(120), what).await.expect("it never ends")
}

fn long(n: usize) -> Vec<u8> {
    [vec![b'a'; n], b"\r\n".to_vec()].concat()
}

fn never() -> std::future::Pending<()> {
    std::future::pending()
}

/// Over TCP and TLS.
async fn sent(plan: Plan, limits: Limits) -> (Sent, Host) {
    let ours = Authority::new();
    let host = Host::new(plan);
    let (at, served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let out = soon(mailer(at, ours.roots()).limits(limits).send(&post(MAIL), never())).await;
    served.abort();
    (out, host)
}

async fn answered(when: When, what: Do) -> Sent {
    sent(Plan::at(when, what), short()).await.0
}

fn answer(code: u16, detail: Option<(u16, u16, u16)>) -> Why {
    Why::Answer(Answer { code, detail })
}

#[track_caller]
fn not_sent(out: Sent, step: Step) -> Why {
    match out {
        Sent::NotSent(f) if f.step == step => f.why,
        other => panic!("expected NotSent at {step:?}, got {other:?}"),
    }
}

/// Every step before the content: what the server says there, and what follows.
const BEFORE: [(When, Step); 6] = [
    (When::Greeting, Step::Greeting),
    (When::Hello, Step::Greeting),
    (When::Login, Step::Login),
    (When::Sender, Step::Sender),
    (When::Recipient, Step::Recipient),
    (When::Data, Step::Data),
];

// --- the table of what is certain ---

#[tokio::test]
async fn a_mail_arrives_as_it_is_and_with_its_envelope() {
    let (out, host) = sent(Plan::default(), short()).await;
    assert_eq!(out, Sent::Accepted);
    let mail = Taken { sender: format!("MAIL FROM:<{USER}>"), to: format!("RCPT TO:<{TO}>"), bytes: MAIL.to_vec() };
    assert_eq!(host.seen().mails, [mail]);
    assert_eq!(host.seen().commands[0], "EHLO [127.0.0.1]");
}

#[tokio::test]
async fn the_envelope_sender_is_bounces_if_set() {
    let ours = Authority::new();
    let host = Host::default();
    let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let post = Post::new("postmaster@example.org", TO, MAIL).expect("post");
    assert_eq!(soon(mailer(at, ours.roots()).send(&post, never())).await, Sent::Accepted);
    assert_eq!(host.seen().mails[0].sender, "MAIL FROM:<postmaster@example.org>");
}

#[tokio::test]
async fn without_a_connection_nothing_is_sent() {
    let taken = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let at = taken.local_addr().expect("addr");
    drop(taken);
    let out = soon(mailer(at, rustls::RootCertStore::empty()).send(&post(MAIL), never())).await;
    assert_eq!(not_sent(out, Step::Connect), Why::Net(Kind::Connect));
}

#[tokio::test]
async fn a_certificate_that_does_not_fit_sees_no_login() {
    let (ours, other) = (Authority::new(), Authority::new());
    for (what, tls, roots) in [
        ("unknown root", other.server(&["127.0.0.1"], 2100), ours.roots()),
        ("name", ours.server(&["mail.example.org"], 2100), ours.roots()),
        ("ran out", ours.server(&["127.0.0.1"], 2020), ours.roots()),
    ] {
        let host = Host::default();
        let (at, _served) = host.clone().listen(tls).await;
        let out = soon(mailer(at, roots).send(&post(MAIL), never())).await;
        assert_eq!(not_sent(out, Step::Connect), Why::Net(Kind::Certificate), "{what}");
        assert!(host.seen().commands.is_empty(), "{what}");
    }
}

/// Port 587 by mistake: the server speaks first, in the clear, and offers STARTTLS.
#[tokio::test]
async fn a_server_without_tls_gets_a_handshake_and_nothing_else() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let at = listener.local_addr().expect("addr");
    let served = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.expect("accept");
        s.write_all(b"220 mail.example.org ESMTP\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n").await.expect("greeting");
        let mut all = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut all).await;
        all
    });
    let out = soon(mailer(at, rustls::RootCertStore::empty()).send(&post(MAIL), never())).await;
    assert_eq!(not_sent(out, Step::Connect), Why::Net(Kind::Handshake));
    let all = soon(served).await.expect("server");
    assert_eq!(all.first(), Some(&0x16), "not a TLS handshake");
    for word in ["EHLO", "STARTTLS", "AUTH", PLAIN] {
        assert!(!all.windows(word.len()).any(|w| w == word.as_bytes()), "{word}");
    }
}

#[tokio::test]
async fn a_break_before_the_content_is_surely_not_sent() {
    for (when, step) in BEFORE {
        assert_eq!(not_sent(answered(when, Do::Cut).await, step), Why::Lost, "{when:?}");
        for unreadable in ["", "hello", "25", "2500 x", "999 x", "250-a\r\n354 b"] {
            let out = answered(when, Do::say(unreadable)).await;
            assert_eq!(not_sent(out, step), Why::Lost, "{when:?} {unreadable:?}");
        }
        assert_eq!(not_sent(answered(when, Do::Say(b"250 \xff\r\n".to_vec())).await, step), Why::Lost, "{when:?}");
    }
}

#[tokio::test]
async fn a_refusal_for_now_and_one_for_good_are_told_apart() {
    for (when, step) in BEFORE.into_iter().chain([(When::End, Step::Verdict)]) {
        let now = answered(when, Do::say("451 4.3.0 later")).await;
        assert_eq!(not_sent(now, step), answer(451, Some((4, 3, 0))), "{when:?}");
        let good = Fault { step, why: answer(554, Some((5, 7, 1))) };
        let expected = match step {
            // the sender is the bridge's own address: no other mail would fare better
            Step::Greeting | Step::Sender => Sent::NotSent(good),
            Step::Login => Sent::LoginRefused(good),
            _ => Sent::Refused(good),
        };
        assert_eq!(answered(when, Do::say("554-5.7.1 no\r\n554 5.7.1 never")).await, expected, "{when:?}");
    }
}

#[tokio::test]
async fn a_good_answer_to_another_question_goes_no_further() {
    for (when, step, line) in [
        (When::Login, Step::Login, "250 ok"),
        (When::Sender, Step::Sender, "354 go on"),
        (When::Recipient, Step::Recipient, "221 bye"),
        (When::Data, Step::Data, "250 ok"),
    ] {
        let (out, host) = sent(Plan::at(when, Do::say(line)), short()).await;
        let code = line[..3].parse().expect("code");
        assert_eq!(not_sent(out, step), answer(code, None), "{when:?}");
        assert!(host.seen().mails.is_empty());
    }
    assert_eq!(answered(When::Recipient, Do::say("251 will forward")).await, Sent::Accepted);
}

#[tokio::test]
async fn only_a_missing_mailbox_is_a_missing_mailbox() {
    for (when, line, missing) in [
        (When::Recipient, "550 5.1.1 unknown", true),
        (When::Recipient, "550 5.1.10 x", false),
        (When::Recipient, "550 5.7.1 5.1.1", false),
        (When::Recipient, "550 4.1.1 x", false),
        (When::Recipient, "550 5.1.1.1 x", false),
        (When::Recipient, "550 unknown", false),
        (When::Recipient, "550 +5.1.1 x", false),
        (When::Recipient, "550 5.+1.1 x", false),
        (When::Recipient, "550 5.0001.1 x", false),
    ] {
        let Sent::Refused(fault) = answered(when, Do::say(line)).await else { panic!("{line}: not refused") };
        assert_eq!(fault.no_such_mailbox(), missing, "{when:?} {line}");
    }
}

#[tokio::test]
async fn a_wrong_password_and_a_server_without_passwords() {
    let ours = Authority::new();
    let (at, _served) = Host::default().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let server = Secure::trusting(&at.to_string(), Dialer::loopback(), ours.roots()).expect("server");
    let wrong = Mailer::new(server, Private::new(USER), Private::new("wrong"));
    let fault = Fault { step: Step::Login, why: answer(535, Some((5, 7, 8))) };
    assert_eq!(soon(wrong.send(&post(MAIL), never())).await, Sent::LoginRefused(fault));

    // refused only after the password, by a server that says no goodbye
    let refused = Do::say("535 5.7.8 no");
    let plan = Plan { at: HashMap::from([(When::Login, refused), (When::Quit, Do::Silence)]), logins: Some("LOGIN"), ..Plan::default() };
    assert_eq!(sent(plan, Limits { answer: Duration::from_millis(500), ..short() }).await.0, Sent::LoginRefused(fault));

    let (out, host) = sent(Plan { logins: Some("GSSAPI XOAUTH2"), ..Plan::default() }, short()).await;
    assert_eq!(not_sent(out, Step::Login), Why::NoLogin);
    assert_eq!(host.seen().commands.len(), 1);
    assert_eq!(sent(Plan { logins: Some("LOGIN"), ..Plan::default() }, short()).await.0, Sent::Accepted);
}

#[tokio::test]
async fn after_the_final_dot_only_a_clear_answer_is_certain() {
    for what in [Do::Cut, Do::Say(b"250 \xff\r\n".to_vec()), Do::say("hello"), Do::say("250-a\r\n251 b"), Do::say(""), Do::Flood] {
        let (out, host) = sent(Plan::at(When::End, what.clone()), short()).await;
        assert_eq!(out, Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Lost }), "{what:?}");
        assert_eq!(host.seen().mails.len(), 1);
    }
    // to lettre each of these is one line, with the first code
    for line in ["250 queued\n550 rejected", "550 rejected\n250 queued", "250 queued\r550 rejected", "250 a\n"] {
        let fault = Fault { step: Step::Verdict, why: Why::Lost };
        assert_eq!(answered(When::End, Do::say(line)).await, Sent::Uncertain(fault), "{line:?}");
    }
    for (line, code) in [("251 x", 251), ("354 x", 354), ("221 x", 221)] {
        let fault = Fault { step: Step::Verdict, why: answer(code, None) };
        assert_eq!(answered(When::End, Do::say(line)).await, Sent::Uncertain(fault));
    }
    assert_eq!(answered(When::End, Do::say("250")).await, Sent::Accepted);
    assert_eq!(answered(When::End, Do::say("250-a\r\n250-b\r\n250 c")).await, Sent::Accepted);
}

#[tokio::test]
async fn silence_after_the_final_dot_is_uncertain() {
    for what in [Do::Silence, Do::Drip] {
        let limits = Limits { verdict: Duration::from_millis(200), ..short() };
        let began = std::time::Instant::now();
        let (out, host) = sent(Plan::at(When::End, what), limits).await;
        assert_eq!(out, Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Deadline }));
        assert!(began.elapsed() < Duration::from_secs(20));
        let seen = host.seen();
        // no `QUIT` either: an answer may still be on its way
        assert_eq!((seen.mails.len(), seen.commands.last().map(String::as_str)), (1, Some("DATA")));
    }
    assert_eq!(Limits::default().verdict, Duration::from_secs(600));
}

// --- slow and endless servers ---

#[tokio::test]
async fn a_slow_server_ends_at_the_deadline_and_an_endless_one_at_the_size() {
    for (when, step) in BEFORE {
        for (what, why) in [(Do::Silence, Why::Deadline), (Do::Drip, Why::Deadline), (Do::Flood, Why::Lost)] {
            let limits = Limits { answer: Duration::from_millis(if why == Why::Lost { 10_000 } else { 300 }), ..short() };
            let (out, host) = sent(Plan::at(when, what.clone()), limits).await;
            assert_eq!(not_sent(out, step), why, "{when:?} {what:?}");
            assert!(host.seen().mails.is_empty());
        }
    }
}

/// The look that allowed the mail is too old by then. A server that has the word already may take its time.
#[tokio::test]
async fn no_mail_is_handed_over_after_its_time() {
    let ours = Authority::new();
    let start = std::time::Instant::now();
    for (when, step) in &BEFORE[..5] {
        let host = Host::new(Plan::at(*when, Do::Silence));
        let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
        let began = std::time::Instant::now();
        let mailer = mailer(at, ours.roots()).limits(Limits { answer: Duration::from_secs(60), ..short() });
        let out = soon(mailer.send(&post(MAIL).by(began + Duration::from_millis(300)), never())).await;
        assert_eq!(not_sent(out, *step), Why::Deadline, "{when:?}");
        assert!(began.elapsed() < Duration::from_secs(5), "{when:?}");
        assert!(host.seen().mails.is_empty());
    }
    let host = Host::default();
    let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let out = soon(mailer(at, ours.roots()).send(&post(MAIL).by(start), never())).await;
    assert!(matches!(out, Sent::NotSent(Fault { why: Why::Deadline, .. })), "{out:?}");
    assert!(!host.seen().commands.iter().any(|c| c == "DATA"));
    let host = Host::new(Plan::at(When::End, Do::Silence));
    let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let limits = Limits { verdict: Duration::from_millis(1500), ..short() };
    let by = std::time::Instant::now() + Duration::from_millis(1000);
    let out = soon(mailer(at, ours.roots()).limits(limits).send(&post(MAIL).by(by), never())).await;
    assert!(matches!(out, Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Deadline })), "{out:?}");
}

#[tokio::test]
async fn a_handshake_without_an_answer_ends() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let at = listener.local_addr().expect("addr");
    let limits = Limits { connect: Duration::from_millis(100), ..short() };
    let out = soon(mailer(at, rustls::RootCertStore::empty()).limits(limits).send(&post(MAIL), never())).await;
    assert_eq!(not_sent(out, Step::Connect), Why::Net(Kind::ConnectDeadline));
}

#[tokio::test]
async fn a_server_that_does_not_read_the_content_ends_it() {
    let (ours, mut theirs) = duplex(4096);
    // every answer up to `354`, then it reads no more
    let served = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(&mut theirs);
        for answer in ["220 x\r\n", "250 AUTH PLAIN\r\n", "235 x\r\n", "250 x\r\n", "250 x\r\n", "354 x\r\n"] {
            lines.write_all(answer.as_bytes()).await.expect("answer");
            if !answer.starts_with("354") {
                tokio::io::AsyncBufReadExt::read_line(&mut lines, &mut String::new()).await.expect("command");
            }
        }
        std::future::pending::<()>().await
    });
    let limits = Limits { content: Duration::from_millis(100), ..short() };
    let out = soon(anywhere().limits(limits).over(async { Ok(ours) }, &post(&long(10_000)), never())).await;
    assert_eq!(not_sent(out, Step::Content), Why::Deadline);
    served.abort();
}

// --- cuts at every byte ---

/// Passes on so many bytes in each direction, then the line is broken.
struct Cut<S> {
    wire: S,
    write: usize,
    read: usize,
    written: Arc<AtomicUsize>,
    got: Arc<AtomicUsize>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Cut<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let left = self.read - self.got.load(Ordering::SeqCst);
        let mut some = vec![0; left.min(buf.remaining())];
        if some.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let mut part = ReadBuf::new(&mut some);
        ready!(Pin::new(&mut self.wire).poll_read(cx, &mut part))?;
        self.got.fetch_add(part.filled().len(), Ordering::SeqCst);
        buf.put_slice(part.filled());
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Cut<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let n = (self.write - self.written.load(Ordering::SeqCst)).min(buf.len());
        if n == 0 {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let n = ready!(Pin::new(&mut self.wire).poll_write(cx, &buf[..n]))?;
        self.written.fetch_add(n, Ordering::SeqCst);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_shutdown(cx)
    }
}

/// The result, whether the server read the final dot, and the bytes that went each way.
async fn cut(write: usize, read: usize) -> (Sent, bool, usize, usize) {
    let (ours, theirs) = duplex(64 * 1024);
    let host = Host::default();
    let server = host.clone();
    let served = tokio::spawn(async move { server.serve(theirs).await });
    let (written, got) = (Arc::default(), Arc::default());
    let wire = Cut { wire: ours, write, read, written: Arc::clone(&written), got: Arc::clone(&got) };
    let out = soon(anywhere().over(async { Ok(wire) }, &post(MAIL), never())).await;
    let _ = soon(served).await.expect("server");
    let took = !host.seen().mails.is_empty();
    (out, took, written.load(Ordering::SeqCst), got.load(Ordering::SeqCst))
}

const ALL: usize = usize::MAX;
const QUIT: usize = "QUIT\r\n".len();

#[tokio::test]
async fn a_cut_at_any_written_byte_is_uncertain_from_the_final_dot_on() {
    let (out, took, written, _) = cut(ALL, ALL).await;
    assert_eq!((out, took), (Sent::Accepted, true));
    let dot = written - QUIT - ".\r\n".len();
    for at in 0..dot {
        let (out, took, ..) = cut(at, ALL).await;
        assert!(matches!(out, Sent::NotSent(Fault { why: Why::Lost, .. })) && !took, "{at} of {dot}: {out:?}");
    }
    // offered and not taken, the dot alone, with half its line end
    for at in dot..dot + 3 {
        let (out, took, ..) = cut(at, ALL).await;
        assert_eq!((out, took), (Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Lost }), false), "{at}");
    }
    for at in dot + 3..written {
        assert_eq!(cut(at, ALL).await.0, Sent::Accepted, "{at}");
    }
}

#[tokio::test]
async fn a_cut_at_any_read_byte_never_hides_a_mail_that_was_taken() {
    // the answer to `QUIT` may be read too, and changes nothing any more
    let (.., read) = cut(ALL, ALL).await;
    let mut ends = Vec::new();
    for at in 0..=read {
        let (out, took, ..) = cut(ALL, at).await;
        ends.push(match out {
            Sent::NotSent(Fault { why: Why::Lost, .. }) if !took => 'n',
            Sent::Uncertain(Fault { why: Why::Lost, .. }) => 'u',
            Sent::Accepted if took => 'a',
            other => panic!("{at}: {other:?}, taken: {took}"),
        });
    }
    assert!(ends.is_sorted_by_key(|e| "nua".find(*e)), "{ends:?}");
    // the end of the connection is seen before the dot is offered, or in the answer to it
    assert_eq!(ends.iter().filter(|e| **e == 'u').count(), "250 2.0.0 queued as 1\r\n".len() - 1);
    assert_eq!(ends.last(), Some(&'a'));
}

#[tokio::test]
async fn a_server_that_hangs_up_in_the_content_took_nothing() {
    for bytes in [1, MAIL.len(), MAIL.len() + 1] {
        let (out, host) = sent(Plan { content: Some(bytes), ..Plan::default() }, short()).await;
        // the dot may be on its way when the server hangs up
        assert!(matches!(out, Sent::NotSent(_) | Sent::Uncertain(_)), "{out:?}");
        assert!(host.seen().mails.is_empty());
    }
}

// --- answers nobody asked for ---

#[tokio::test]
async fn two_answers_in_one_packet_never_accept_a_mail() {
    for (when, step, line) in [
        (When::Greeting, Step::Greeting, "220 x\r\n250 x"),
        (When::Hello, Step::Login, "250 AUTH PLAIN\r\n235 x"),
        (When::Login, Step::Sender, "235 x\r\n250 x"),
        (When::Sender, Step::Recipient, "250 x\r\n250 x"),
        (When::Recipient, Step::Data, "250 x\r\n354 x"),
        (When::Data, Step::Content, "354 x\r\n250 taken"),
        (When::Data, Step::Content, "354 x\r\n2"),
    ] {
        let (out, host) = sent(Plan::at(when, Do::say(line)), short()).await;
        assert_eq!(not_sent(out, step), Why::Lost, "{when:?}");
        assert!(host.seen().mails.is_empty());
    }
}

#[tokio::test]
async fn an_answer_before_the_end_of_the_content_is_not_the_answer_to_it() {
    let (ours, theirs) = duplex(4096);
    let host = Host::new(Plan { early: Some(b"250 taken\r\n".to_vec()), ..Plan::default() });
    let server = host.clone();
    let served = tokio::spawn(async move { server.serve(theirs).await });
    let out = soon(anywhere().over(async { Ok(ours) }, &post(&long(100_000)), never())).await;
    assert_eq!(not_sent(out, Step::Content), Why::Lost);
    let _ = soon(served).await.expect("server");
    assert!(host.seen().mails.is_empty());
}

/// Takes the final dot and needs two tries to flush it. An answer can be read after so many looks.
struct Held<S> {
    wire: S,
    dot: bool,
    flushed: bool,
    looks: usize,
    said: &'static [u8],
}

impl<S: AsyncRead + Unpin> AsyncRead for Held<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if !self.dot {
            return Pin::new(&mut self.wire).poll_read(cx, buf);
        }
        if self.looks > 0 {
            self.looks -= 1;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        buf.put_slice(std::mem::take(&mut self.said));
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Held<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if buf == b".\r\n" {
            self.dot = true;
            return Poll::Ready(Ok(buf.len()));
        }
        Pin::new(&mut self.wire).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.dot && !std::mem::replace(&mut self.flushed, true) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Pin::new(&mut self.wire).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn an_answer_while_the_dot_is_still_flushed_is_not_the_answer_to_it() {
    let said = [b"250 taken\r\n".as_slice(), b"451 later\r\n", b"550 never\r\n"];
    for (said, looks) in said.into_iter().flat_map(|s| [(s, 0), (s, 1)]) {
        let (ours, theirs) = duplex(64 * 1024);
        let served = tokio::spawn(async move { Host::default().serve(theirs).await });
        let wire = Held { wire: ours, dot: false, flushed: false, looks, said };
        let out = soon(anywhere().over(async { Ok(wire) }, &post(MAIL), never())).await;
        assert_eq!(out, Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Lost }));
        served.abort();
    }
}

// --- content ---

#[tokio::test]
async fn a_large_mail_arrives_byte_for_byte() {
    // dots at line starts, also across the pieces it is written in
    let mail: Vec<u8> = (0..400_000usize).flat_map(|n| if n % 3 == 0 { *b".a\r\n.\r\n" } else { *b"..bcd\r\n" }).collect();
    for shift in 0..3 {
        let mail = &mail[shift * 7..];
        let ours = Authority::new();
        let host = Host::default();
        let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
        let limits = Limits { content: Duration::from_secs(60), verdict: Duration::from_secs(60), ..short() };
        assert_eq!(soon(mailer(at, ours.roots()).limits(limits).send(&post(mail), never())).await, Sent::Accepted);
        assert!(host.seen().mails[0].bytes == mail, "changed on the way");
    }
}

#[test]
fn what_cannot_be_an_envelope_is_refused() {
    for bad in ["", "ada", "ada@example.net>\r\nRCPT TO:<eve@example.net", "a b@example.net", "ada@example.net SIZE=1"] {
        assert_eq!(Post::new(USER, bad, MAIL).err(), Some(Broken::Address), "{bad:?}");
        assert_eq!(Post::new(bad, TO, MAIL).err(), Some(Broken::Address), "{bad:?}");
    }
    assert_eq!(Post::new(USER, TO, "ü\r\n".as_bytes()).err(), Some(Broken::Changed));
    // lettre would end the line itself, and the mail would no longer be what was signed
    for bad in ["", "abc", "abc\n", "a\nb\r\n", "a\rb\r\n", "a\r"] {
        assert_eq!(Post::new(USER, TO, bad.as_bytes()).err(), Some(Broken::Changed), "{bad:?}");
    }
}

// --- stop ---

#[tokio::test]
async fn a_stop_before_the_dot_ends_it_and_after_it_waits() {
    for (when, step) in BEFORE {
        let ours = Authority::new();
        let host = Host::new(Plan::at(when, Do::Silence));
        let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
        let out = soon(mailer(at, ours.roots()).send(&post(MAIL), host.silent())).await;
        assert_eq!(not_sent(out, step), Why::Stopped);
    }
    assert_eq!(not_sent(soon(anywhere().send(&post(MAIL), std::future::ready(()))).await, Step::Connect), Why::Stopped);

    let ours = Authority::new();
    let host = Host::new(Plan::at(When::End, Do::Silence));
    let (at, _served) = host.clone().listen(ours.server(&["127.0.0.1"], 2100)).await;
    let limits = Limits { verdict: Duration::from_millis(900), ..short() };
    let out = soon(mailer(at, ours.roots()).limits(limits).send(&post(MAIL), host.silent())).await;
    assert_eq!(out, Sent::Uncertain(Fault { step: Step::Verdict, why: Why::Deadline }));
}

#[tokio::test]
async fn the_wait_for_the_last_answer_is_seen_while_it_lasts_and_no_longer() {
    for (when, seen) in [(When::End, true), (When::Data, false)] {
        let ours = Authority::new();
        let (at, _served) = Host::new(Plan::at(when, Do::Silence)).listen(ours.server(&["127.0.0.1"], 2100)).await;
        let mailer = mailer(at, ours.roots()).limits(Limits { verdict: Duration::from_millis(900), ..short() });
        assert!(mailer.last_answer().is_none());
        let mail = post(MAIL);
        let mut send = std::pin::pin!(mailer.send(&mail, never()));
        let mut waited = false;
        while tokio::time::timeout(Duration::from_millis(50), &mut send).await.is_err() {
            waited |= mailer.last_answer().is_some();
        }
        assert_eq!((waited, mailer.last_answer()), (seen, None), "{when:?}");
    }
}

/// Both can go on at the same moment: the server says 354, and the stop comes.
#[tokio::test]
async fn a_stop_goes_before_the_content() {
    let (ours, theirs) = duplex(64 * 1024);
    let host = Host::default();
    let server = host.clone();
    let served = tokio::spawn(async move { server.serve(theirs).await });
    let asked = std::future::poll_fn(|_| if host.seen().commands.last().is_some_and(|c| c == "DATA") { Poll::Ready(()) } else { Poll::Pending });
    let out = soon(anywhere().over(async { Ok(ours) }, &post(MAIL), asked)).await;
    assert_eq!(not_sent(out, Step::Data), Why::Stopped);
    let _ = soon(served).await.expect("server");
    assert!(host.seen().mails.is_empty());
}

/// The refusal is known; what comes of the goodbye must not hide it.
#[tokio::test]
async fn a_stop_during_the_goodbye_hides_no_refusal() {
    let (ours, theirs) = duplex(64 * 1024);
    let at = HashMap::from([(When::Login, Do::say("535 5.7.8 no")), (When::Quit, Do::Silence)]);
    let host = Host::new(Plan { at, ..Plan::default() });
    let server = host.clone();
    let served = tokio::spawn(async move { server.serve(theirs).await });
    let parting = std::future::poll_fn(|cx| {
        cx.waker().wake_by_ref();
        if host.seen().commands.last().is_some_and(|c| c == "QUIT") { Poll::Ready(()) } else { Poll::Pending }
    });
    let out = soon(anywhere().over(async { Ok(ours) }, &post(MAIL), parting)).await;
    assert_eq!(out, Sent::LoginRefused(Fault { step: Step::Login, why: answer(535, Some((5, 7, 8))) }));
    served.abort();
}

// --- secrets ---

struct Listener;

impl log::Log for Listener {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        eprintln!("LOG {} {}", record.target(), record.args());
    }
    fn flush(&self) {}
}

/// A server that repeats what it was told, in every way a sending can end.
#[tokio::test]
async fn every_way_it_ends_printed() {
    // in the process of the test below only
    if std::env::var_os("LISTEN").is_some() {
        log::set_logger(&Listener).expect("the only one");
        log::set_max_level(log::LevelFilter::Trace);
        log::trace!("listening");
    }
    let echo = format!("{USER} {TO} {PASSWORD} {PASSWORD_64} {PLAIN}");
    let mut plans = Vec::new();
    for when in BEFORE.map(|b| b.0).into_iter().chain([When::End]) {
        for line in [format!("550 5.1.1 {echo}"), format!("451 {echo}"), format!("250 {echo}"), format!("334 {echo}"), echo.clone()] {
            plans.push(Plan::at(when, Do::say(&line)));
        }
    }
    plans.push(Plan { logins: Some("LOGIN"), ..Plan::default() });
    for plan in plans {
        let ours = Authority::new();
        let host = Host::new(plan);
        let (at, _served) = host.listen(ours.server(&["127.0.0.1"], 2100)).await;
        let (mailer, post) = (mailer(at, ours.roots()), post(MAIL));
        let out = soon(mailer.send(&post, never())).await;
        println!("ENDED {mailer:?} {post:?} {out:?}");
        eprintln!("ENDED {mailer:?} {post:?} {out:?}");
        if let Sent::Refused(f) | Sent::NotSent(f) | Sent::LoginRefused(f) | Sent::Uncertain(f) = out {
            println!("{f} {f:#?}");
        }
    }
}

/// All that such a process writes, also what a library would.
#[test]
fn neither_password_nor_address_is_in_any_output() {
    let out = Command::new(std::env::current_exe().expect("this program"))
        .args(["--exact", "email::smtp::tests::every_way_it_ends_printed", "--nocapture"])
        .env("LISTEN", "1")
        .env("RUST_BACKTRACE", "full")
        .output()
        .expect("run");
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LOG molt_bridge::email::smtp::tests listening"));
    for all in [out.stdout, out.stderr] {
        let all = String::from_utf8_lossy(&all);
        assert_eq!(all.matches("ENDED").count(), 36);
        for secret in [PASSWORD, "correct", PASSWORD_64, PLAIN, USER, USER_64, TO, "three"] {
            assert!(!all.contains(secret), "{secret} was printed");
        }
    }
}

#[test]
fn a_refusal_counts_for_the_password_it_was_said_of() {
    let mailer = anywhere();
    mailer.set_password(Private::new("the second"));
    mailer.refuse(1);
    assert!(!mailer.refused());
    mailer.refuse(2);
    assert!(mailer.refused());
    mailer.set_password(Private::new("the third"));
    assert!(!mailer.refused());
}
