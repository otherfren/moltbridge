//! Two bots of one DAO, each with its own bridge, machine and key.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use molt_bridge::bridge::{Api, BridgeRefusal as No, ByMachine, Contact, Dao, Error, Event, MachineKey, Redemption, Report, Signed, Step};
use molt_bridge::net::{Client, Dialer};
use molt_bridge::store::{Private, Store};
use molt_bridge::testing::telegram::{Break, FakeTelegram, Fault, Person, TOKEN};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::bridge::Bridge;
use super::email::Mail;
use super::lab::{until, Lab};
use super::members::words;

const SECOND: &str = "220302654:AAGinventedTokenOfTheSecondBot00000";
const A_MAIL: &str = "aurelia@example.org";
const B_MAIL: &str = "bruno@example.org";

fn aurelia() -> Person {
    Person::new(7_314_159_265, "Aurelia")
}

fn bruno() -> Person {
    Person::new(7_271_828_182, "Bruno-Zinnober")
}

fn id(row: &Value, of: &str) -> String {
    row[of].as_str().expect("id").to_owned()
}

/// A Telegram bot and its bridge.
struct Chat {
    telegram: FakeTelegram,
    bridge: Bridge,
    bot: String,
    key: (String, String),
    /// Chat and text of all it had to send, in this order.
    due: Vec<(i64, String)>,
}

impl Chat {
    async fn begin(lab: &Lab, token: &str, limits: Value) -> Chat {
        let account = token.split(':').next().expect("id");
        let telegram = FakeTelegram::start().await;
        telegram.set_token(token, account.parse().expect("number"));
        let key = lab.key(limits).await;
        let bridge = Bridge::new(lab.seats[0].door, &telegram.origin());
        let bot = lab.bot("telegram", account, &key.0, &bridge).await;
        bridge.setup(token, &key.1).await;
        let mut c = Chat { telegram, bridge, bot, key, due: Vec::new() };
        c.bridge.start().await;
        c
    }

    /// They send the code and are a customer.
    async fn admit(&self, lab: &Lab, who: &Person, code: &str) -> String {
        let before = lab.customers(&self.bot).await.expect("customers");
        self.telegram.message(who, &format!("/start {code}"));
        let new = until("admitted", 300, async || {
            let all = lab.customers(&self.bot).await?;
            Ok(all.into_iter().find(|c| before.iter().all(|b| b["customer"] != c["customer"])))
        }).await;
        id(&new, "customer")
    }

    /// A voted reply, not awaited.
    async fn reply(&mut self, lab: &Lab, who: &Person, customer: &str, closes: &[&str], text: &str) -> String {
        self.due.push((who.id, text.to_owned()));
        lab.reply(customer, closes, text, &[]).await
    }

    /// A question and its answer, to the end.
    async fn round(&mut self, lab: &Lab, who: &Person, customer: &str, question: &str, answer: &str) {
        self.telegram.message(who, question);
        let e = lab.asks(customer, question).await;
        let r = self.reply(lab, who, customer, &[&id(&e, "event")], answer).await;
        lab.done(customer, &r).await;
    }

    fn sent(&self) -> Vec<(i64, String)> {
        self.telegram.sent().into_iter().filter(|s| s.file.is_none()).map(|s| (s.chat_id, s.text)).collect()
    }

    fn side<'a>(&'a self, waits: &'a Waits) -> Side<'a> {
        Side { provider: "telegram", bridge: &self.bridge, bot: &self.bot, key: &self.key.1, waits }
    }
}

/// What the door says once it speaks for the DAO: right after a vote it may answer `not_synced`.
macro_rules! answer {
    ($call:expr) => {{
        let mut tries = 0;
        loop {
            match $call.await {
                Err(Error::Refused(No::NotSynced | No::Busy)) if tries < 120 => tries += 1,
                said => break said,
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }};
}

/// A reply with a file that waits for its bridge, and whom it is for.
struct Waits {
    customer: String,
    context: String,
    reply: String,
    file: Vec<u8>,
}

/// What one bridge has: its store with the machine key, and its API key.
struct Side<'a> {
    provider: &'static str,
    bridge: &'a Bridge,
    bot: &'a str,
    key: &'a str,
    waits: &'a Waits,
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("time");
    u64::try_from(now.as_millis()).expect("milliseconds")
}

fn door(lab: &Lab, key: &str) -> Api {
    let http = Client::new(&format!("http://127.0.0.1:{}", lab.seats[0].door), Dialer::loopback()).expect("client");
    Api::new(http, Private::new(key))
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

impl Side<'_> {
    fn signed<T: Signed>(&self, provider: &str, rid: &str, machine: &MachineKey, said: T) -> ByMachine<T> {
        let sig = said.sign_as(provider, rid, machine).expect("signs");
        ByMachine { said, pk: machine.public(), sig }
    }

    /// All this bridge holds, its machine key too, opens nothing of the bot of `of`. Both are stopped.
    async fn reaches_nothing(&self, lab: &Lab, of: &Side<'_>) {
        fn refused<T>(what: &str, r: Result<T, Error>, why: No) {
            assert_eq!(r.map(drop), Err(Error::Refused(why)), "{what}");
        }
        let store = Store::open(&self.bridge.path("data"), &self.bridge.path("keys/store.key")).expect("store");
        let machine = store.machine_key().expect("store").expect("machine key");
        let (own, theirs) = (door(lab, self.key), door(lab, of.key));
        let w = of.waits;

        // what the rightful bridge gets
        let bots = answer!(theirs.bots()).expect("bots");
        assert_eq!(bots.bots.iter().map(|b| b.bot.as_str()).collect::<Vec<_>>(), [of.bot]);
        let rows = answer!(theirs.customers(of.bot, "")).expect("customers");
        let context_id = rows.iter().find(|c| c.customer == w.customer).and_then(|c| c.context_id.clone()).expect("context");
        let view = until("their reply goes out", 120, async || match answer!(theirs.action(&w.reply)) {
            Ok(v) if v.stop.is_none() => Ok(Some(v)),
            Ok(v) => Err(format!("{:?}", v.stop)),
            Err(e) => Err(e.to_string()),
        }).await;
        assert_eq!(view.bot, of.bot);
        let sha256 = sha(&w.file);
        assert_eq!(answer!(theirs.file(&w.reply, &sha256, 100_000)).expect("file"), w.file);

        assert_eq!(answer!(own.bots()).expect("bots").bots.iter().map(|b| b.bot.as_str()).collect::<Vec<_>>(), [self.bot]);
        refused("customers", answer!(own.customers(of.bot, "")), No::NotYourBot);
        refused("replies", answer!(own.actions(of.bot, None)), No::NotYourBot);
        refused("reply", answer!(own.action(&w.reply)), No::NotFound);
        refused("file", answer!(own.file(&w.reply, &sha256, 100_000)), No::NotFound);
        let mine = answer!(own.actions(self.bot, None)).expect("own replies");
        assert!(mine.iter().any(|a| a.action == self.waits.reply) && mine.iter().all(|a| a.action != w.reply));

        let rid = bots.rid.as_str();
        let contact = |bot: &str, w: &Waits| Contact {
            bot: bot.into(), customer: w.customer.clone(), context: Private::new(w.context.as_str()), at_ms: now_ms(), reachable: true,
            name: Private::new("Forged"), username: None, home: None,
        };
        answer!(own.contact(self.signed(self.provider, rid, &machine, contact(self.bot, self.waits)))).expect("a good one is taken");
        // the first with the key of this bot, the second with that of the other
        for (what, api, why) in [("own key", &own, No::NotYourBot), ("their key", &theirs, No::Machine)] {
            let sign = |step| self.signed(of.provider, rid, &machine, Report { bot: of.bot.into(), action: w.reply.clone(), at: now_ms() / 1000, step });
            refused(what, answer!(api.contact(self.signed(of.provider, rid, &machine, contact(of.bot, w)))), why.clone());
            let redemption = || Redemption {
                bot: of.bot.into(), op: "ab".repeat(32), invite: "cd".repeat(8), code: Private::new("ef".repeat(32)),
                context: Private::new(w.context.as_str()), gen: 1,
            };
            refused(what, answer!(api.redeem(self.signed(of.provider, rid, &machine, redemption()))), why.clone());
            let provider_event = if of.provider == "email" { format!("m:{}", "ab".repeat(32)) } else { "m:4711".into() };
            let event = || Event {
                bot: of.bot.into(), customer: w.customer.clone(), context_id: context_id.clone(), gen: 1, provider_event: provider_event.clone(),
                at: now_ms() / 1000, edits: None, reply_to: None, text: Some(Private::new("Forged.")), omitted: None, omitted_why: None,
                files: Vec::new(),
            };
            refused(what, answer!(api.events(vec![self.signed(of.provider, rid, &machine, event())])), why.clone());
            refused(what, answer!(api.report(sign(Step::Begun { parts: vec!["ab".repeat(32)] }))), why.clone());
            refused(what, answer!(api.report(sign(Step::Cancelled))), why.clone());
        }
        let seen = lab.customer(&w.customer).await.expect("customer").to_string();
        assert!(!seen.contains("Forged"), "{seen}");
    }
}

/// A file on the seats' machine.
fn on_disk(at: &Bridge, name: &str, bytes: &[u8]) -> PathBuf {
    let path = at.path(name);
    fs::write(&path, bytes).expect("file");
    path
}

fn at(start: Instant, what: &str) {
    eprintln!("[{:>5} s] {what}", start.elapsed().as_secs());
}

/// A Telegram bot and an email bot.
pub async fn telegram_and_email(lab: Lab) {
    let start = Instant::now();
    lab.takes_bots().await;
    let mut chat = Chat::begin(&lab, TOKEN, json!({"bytes": 300_000, "polls_per_min": 240, "per_min": 100, "per_hour": 1000})).await;
    let mut mail = Mail::join(lab).await;
    let (a, b) = (aurelia(), bruno());

    at(start, "two people at both");
    let code = mail.lab.invitation(&chat.bot).await;
    let chat_a = chat.admit(&mail.lab, &a, &code).await;
    let code = mail.lab.invitation(&chat.bot).await;
    let chat_b = chat.admit(&mail.lab, &b, &code).await;
    let (mail_a, mail_b) = (mail.customer(A_MAIL).await, mail.customer(B_MAIL).await);
    for (bot, two) in [(&chat.bot, [&chat_a, &chat_b]), (&mail.bot, [&mail_a, &mail_b])] {
        let mut rows: Vec<String> = mail.lab.customers(bot).await.expect("customers").iter().map(|r| id(r, "customer")).collect();
        let mut two = two.map(String::clone);
        rows.sort();
        two.sort();
        assert_eq!(rows, two);
    }

    at(start, "one of them blocked at one bot");
    mail.lab.decide("consulate_customer_set", json!({"customer": chat_b, "state": "blocked"})).await;
    for (bot, blocked) in [(&chat.bot, Some(&chat_b)), (&mail.bot, None)] {
        let rows = mail.lab.customers(bot).await.expect("customers");
        let found: Vec<String> = rows.iter().filter(|r| r["state"] == "blocked").map(|r| id(r, "customer")).collect();
        assert_eq!(found.iter().collect::<Vec<_>>(), Vec::from_iter(blocked));
    }
    chat.telegram.message(&b, "Words of a blocked one.");
    let draft = json!({"customer": chat_b, "closes": [], "text": "To a blocked one."});
    let refused = mail.lab.tool(1, "consulate_reply", draft).await;
    assert!(refused.is_err(), "{refused:?}");
    let r = mail.reply(&mail_b, "By mail to one who is blocked in the chat.").await;
    mail.lab.done(&mail_b, &r).await;

    at(start, "replies");
    chat.telegram.message(&a, "Where is my turquoise parcel?");
    let e = id(&mail.lab.asks(&chat_a, "Where is my turquoise parcel?").await, "event");
    let draft = json!({"customer": mail_a, "closes": [{"event": e}], "text": "By the wrong bot."});
    let refused = mail.lab.tool(1, "consulate_reply", draft).await;
    assert!(refused.is_err(), "it closes a message of the other bot: {refused:?}");
    let r = mail.reply(&mail_a, "By mail: the vermilion hall is open.").await;
    let q = chat.reply(&mail.lab, &a, &chat_a, &[&e], "By chat: it waits in the vermilion hall.").await;
    mail.lab.done(&mail_a, &r).await;
    mail.lab.done(&chat_a, &q).await;
    assert_eq!(chat.sent(), chat.due);
    let mails = mail.mails();
    assert_eq!(mails.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), [format!("RCPT TO:<{B_MAIL}>"), format!("RCPT TO:<{A_MAIL}>")]);
    assert!(mails.iter().all(|m| !m.1.contains("By chat")));
    for (customer, none) in [(&mail_a, "events"), (&mail_b, "events"), (&chat_b, "replies")] {
        assert_eq!(mail.lab.customer(customer).await.expect("customer")[none], json!([]));
    }

    at(start, "a customer's file");
    chat.telegram.hold_file("InventedFileId", Some(b"turquoise bytes"));
    let document = json!({"file_id": "InventedFileId", "file_name": "parcel.txt", "mime_type": "text/plain", "file_size": 15});
    chat.telegram.post(&a, json!({"caption": "Here is the list.", "document": document}));
    let e = mail.lab.asks(&chat_a, "Here is the list.").await;
    assert!(e.to_string().contains("parcel.txt"), "{e}");
    let dest = chat.bridge.path("came.txt");
    let from = json!({"store": "bots", "id": e["event"], "sha256": sha(b"turquoise bytes"), "dest": dest.display().to_string()});
    mail.lab.insist(1, "external_file_save", from).await;
    assert_eq!(fs::read(&dest).expect("file"), b"turquoise bytes");

    at(start, "the email bridge is down");
    mail.bridge.stop().await;
    let mail_file = on_disk(&mail.bridge, "mail.txt", b"ochre bytes by mail");
    let by_mail = mail.lab.reply(&mail_a, &[], "With a file, by mail.", &[mail_file.to_str().expect("path")]).await;
    for n in 0..2 {
        chat.round(&mail.lab, &a, &chat_a, &format!("Question {n} meanwhile?"), &format!("Answer {n} meanwhile.")).await;
    }
    assert_eq!(mail.mails().len(), 2);

    at(start, "both are down, and each key asks for the other's");
    chat.bridge.stop().await;
    let chat_file = on_disk(&chat.bridge, "chat.txt", b"azure bytes by chat");
    let by_chat = mail.lab.reply(&chat_a, &[], "", &[chat_file.to_str().expect("path")]).await;
    let chat_waits = Waits { customer: chat_a.clone(), context: a.id.to_string(), reply: by_chat.clone(), file: b"azure bytes by chat".into() };
    let mail_waits = Waits { customer: mail_a.clone(), context: A_MAIL.into(), reply: by_mail.clone(), file: b"ochre bytes by mail".into() };
    let mail_side = Side { provider: "email", bridge: &mail.bridge, bot: &mail.bot, key: &mail.key, waits: &mail_waits };
    chat.side(&chat_waits).reaches_nothing(&mail.lab, &mail_side).await;
    mail_side.reaches_nothing(&mail.lab, &chat.side(&chat_waits)).await;

    at(start, "the Telegram bridge is down");
    mail.bridge.start().await;
    mail.lab.done(&mail_a, &by_mail).await;
    let r = mail.reply(&mail_a, "One more by mail.").await;
    mail.lab.done(&mail_a, &r).await;
    let mails = mail.mails();
    assert_eq!(mails.len(), 4);
    // `ochre bytes by mail` in base64
    assert!(mails[2].1.contains("b2NocmUgYnl0ZXMgYnkgbWFpbA==") && mails[2].1.contains("mail.txt") && !mails[2].1.contains("chat.txt"));
    assert_eq!(chat.sent(), chat.due);
    chat.bridge.start().await;
    mail.lab.done(&chat_a, &by_chat).await;
    let files: Vec<_> = chat.telegram.sent().into_iter().filter_map(|s| s.file.map(|f| (s.chat_id, f.0, f.2))).collect();
    assert_eq!(files, [(a.id, "chat.txt".to_owned(), b"azure bytes by chat".to_vec())]);

    at(start, "the key of the other bot, given by its operator");
    chat.bridge.keep("theirs", &mail.key);
    mail.bridge.keep("theirs", &chat.key.1);
    for bridge in [&chat.bridge, &mail.bridge] {
        let said = bridge.refused(&["new-key", "--api-key-file", "theirs"]).await;
        assert!(said.contains("does not name this machine"), "{said}");
    }

    at(start, "limits of one key");
    let (own, theirs) = (door(&mail.lab, &chat.key.1), door(&mail.lab, &mail.key));
    assert_eq!((answer!(own.files_max()), answer!(theirs.files_max())), (Ok(300_000), Ok(200_000)));
    let calls = async {
        loop {
            if let Err(e) = answer!(own.bots()) { return e; }
        }
    };
    let used_up = tokio::time::timeout(Duration::from_secs(60), calls).await.expect("a limit");
    assert_eq!(used_up, Error::Refused(No::RateLimited));
    assert!(answer!(theirs.bots()).is_ok());
    let r = mail.reply(&mail_a, "While the other key rests.").await;
    mail.lab.done(&mail_a, &r).await;
    chat.round(&mail.lab, &a, &chat_a, "And after the rest?", "It goes on.").await;

    at(start, "the end");
    assert_eq!(chat.sent(), chat.due, "in order, once");
    assert_eq!(chat.telegram.sent().len(), chat.due.len() + 1);
    let mails = mail.mails();
    assert_eq!(mails.iter().filter(|m| m.0.contains(A_MAIL)).count(), 4);
    assert_eq!(mails.len(), 5);
    let c = mail.lab.customer(&chat_b).await.expect("customer");
    assert!(c["events"].as_array().into_iter().flatten().all(|e| words(e) != Some("Words of a blocked one.")), "{c}");
    let (one, two) = (chat.bridge.public(), mail.bridge.public());
    for word in [&mail.bot, &mail.key, &chat.key.1, A_MAIL, "By mail", "By chat"] {
        assert!(!one.contains(word), "the Telegram bridge shows {} bytes it must not", word.len());
    }
    for word in [&chat.bot, &mail.key, &chat.key.1, "Aurelia", "By mail", "By chat"] {
        assert!(!two.contains(word), "the email bridge shows {} bytes it must not", word.len());
    }
    chat.bridge.stop().await;
    mail.bridge.stop().await;
}

/// Two Telegram bots: a person has the same chat id at both, and the messages have the same numbers.
pub async fn two_telegrams(lab: Lab) {
    let start = Instant::now();
    lab.takes_bots().await;
    let limits = || json!({"bytes": 200_000, "polls_per_min": 600, "per_min": 100, "per_hour": 1000});
    let mut one = Chat::begin(&lab, TOKEN, limits()).await;
    let mut two = Chat::begin(&lab, SECOND, limits()).await;
    let (a, b) = (aurelia(), bruno());

    at(start, "an invitation counts at its own bot");
    let code = lab.invitation(&one.bot).await;
    two.telegram.message(&a, &format!("/start {code}"));
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(lab.customers(&two.bot).await.expect("customers"), Vec::<Value>::new());
    let one_a = one.admit(&lab, &a, &code).await;
    assert_eq!(lab.customers(&two.bot).await.expect("customers"), Vec::<Value>::new());
    let code = lab.invitation(&two.bot).await;
    let two_a = two.admit(&lab, &a, &code).await;
    let code = lab.invitation(&one.bot).await;
    let one_b = one.admit(&lab, &b, &code).await;
    let code = lab.invitation(&two.bot).await;
    let two_b = two.admit(&lab, &b, &code).await;
    assert!(one_a != two_a && one_b != two_b, "one id at two bots");

    at(start, "the same words to both");
    let text = "Where is my turquoise parcel?";
    one.telegram.message(&a, "One more, so that the numbers are the same.");
    assert_eq!(one.telegram.message(&a, text), two.telegram.message(&a, text));
    let (e, f) = (lab.asks(&one_a, text).await, lab.asks(&two_a, text).await);
    assert_eq!(e["provider_event"], f["provider_event"]);
    assert_ne!(e["event"], f["event"]);
    let r = one.reply(&lab, &a, &one_a, &[&id(&e, "event")], "From the first desk.").await;
    let s = two.reply(&lab, &a, &two_a, &[&id(&f, "event")], "From the second desk.").await;
    lab.done(&one_a, &r).await;
    lab.done(&two_a, &s).await;
    assert_eq!((one.sent(), two.sent()), (one.due.clone(), two.due.clone()));

    at(start, "blocked at one, and a limit at one");
    lab.decide("consulate_customer_set", json!({"customer": one_b, "state": "blocked"})).await;
    one.telegram.message(&b, "Words of a blocked one.");
    two.round(&lab, &b, &two_b, "Am I still welcome?", "Here you are.").await;
    lab.decide("consulate_customer_set", json!({"customer": one_a, "limits": {"per_min": 1}})).await;
    let many = ["First of three.", "Second of three.", "Third of three."];
    for text in many {
        one.telegram.message(&a, text);
        two.telegram.message(&a, text);
    }
    for text in many {
        lab.asks(&two_a, text).await;
    }
    let c = lab.customer(&one_a).await.expect("customer");
    let there = c["events"].as_array().into_iter().flatten().filter_map(words).filter(|w| w.ends_with("of three.")).count();
    assert!(there < 3, "the limit is that of one bot");
    lab.decide("consulate_customer_set", json!({"customer": one_a, "limits": {}})).await;
    for text in many {
        lab.asks(&one_a, text).await;
    }

    at(start, "a doubt at one");
    one.telegram.fault("sendMessage", Fault::After(Break::Cut));
    let r = one.reply(&lab, &a, &one_a, &[], "Did this arrive?").await;
    lab.until_reply("in doubt", &one_a, &r, |r| r["results"]["0"]["result"] == "uncertain").await;
    two.round(&lab, &a, &two_a, "Do you answer meanwhile?", "We do.").await;
    let said = two.bridge.refused(&["resolve", &r, "1", "sent"]).await;
    eprintln!("  the other bridge about it: {}", said.trim_end());
    one.bridge.say(&["resolve", &r, "1", "sent"]).await;
    lab.done(&one_a, &r).await;

    at(start, "one is down");
    one.bridge.kill();
    one.telegram.message(&a, "Written while the first is down.");
    let r = one.reply(&lab, &a, &one_a, &[], "Voted while the first is down.").await;
    two.round(&lab, &a, &two_a, "Are you there?", "The second is.").await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(one.sent().len() + 1, one.due.len());
    one.bridge.start().await;
    lab.done(&one_a, &r).await;
    lab.asks(&one_a, "Written while the first is down.").await;

    at(start, "one is paused");
    lab.decide("consulate_bot_edit", json!({"bot": one.bot, "state": "paused"})).await;
    let r = one.reply(&lab, &a, &one_a, &[], "Voted while the first is paused.").await;
    two.round(&lab, &a, &two_a, "Are you paused?", "The second is not.").await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(one.sent().len() + 1, one.due.len());
    lab.decide("consulate_bot_edit", json!({"bot": one.bot, "state": "on"})).await;
    lab.done(&one_a, &r).await;

    at(start, "both are down, and each key asks for the other's");
    one.bridge.stop().await;
    two.bridge.stop().await;
    let mut waits = Vec::new();
    for (chat, customer, bytes) in [(&one, &one_a, "azure bytes of the first"), (&two, &two_a, "ochre bytes of the second")] {
        let path = on_disk(&chat.bridge, "list.txt", bytes.as_bytes());
        let reply = lab.reply(customer, &[], "", &[path.to_str().expect("path")]).await;
        waits.push(Waits { customer: customer.clone(), context: a.id.to_string(), reply, file: bytes.into() });
    }
    one.side(&waits[0]).reaches_nothing(&lab, &two.side(&waits[1])).await;
    two.side(&waits[1]).reaches_nothing(&lab, &one.side(&waits[0])).await;
    one.bridge.start().await;
    two.bridge.start().await;
    for (chat, w) in [(&one, &waits[0]), (&two, &waits[1])] {
        lab.done(&w.customer, &w.reply).await;
        let files: Vec<_> = chat.telegram.sent().into_iter().filter_map(|s| s.file.map(|f| (s.chat_id, f.2))).collect();
        assert_eq!(files, [(a.id, w.file.clone())]);
    }

    // The members can still inspect the blocked customer's events before the bot ends.
    let c = lab.customer(&one_b).await.expect("blocked customer");
    let events = c["events"].as_array().expect("events");
    assert!(events.iter().all(|e| words(e) != Some("Words of a blocked one.")), "{c}");

    at(start, "one bot ends");
    lab.decide("consulate_bot_edit", json!({"bot": one.bot, "state": "ended"})).await;
    lab.decide("consulate_key_revoke", json!({"key": one.key.0})).await;
    two.round(&lab, &a, &two_a, "Are you the last?", "The second goes on.").await;

    at(start, "the end");
    assert_eq!((one.sent(), two.sent()), (one.due.clone(), two.due.clone()), "in order, once, each by its own bot");
    for (chat, other) in [(&one, &two), (&two, &one)] {
        let public = chat.bridge.public();
        for word in [&other.bot, &other.key.1, &chat.key.1, "Aurelia", "desk.", "Voted while"] {
            assert!(!public.contains(word), "a bridge shows {} bytes it must not", word.len());
        }
    }
    two.bridge.stop().await;
}
