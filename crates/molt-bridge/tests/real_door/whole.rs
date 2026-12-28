//! A bridge's whole life between the fake Telegram and a real DAO.

#[path = "checked.rs"]
mod checked;
#[path = "moved.rs"]
mod moved;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use molt_bridge::testing::telegram::{Break, Fault, FakeTelegram, Person, TOKEN};
use serde_json::{json, Value};

use super::bridge::{Between, Bridge};
use super::lab::{until, Lab};
use super::wire::{http, Call};

pub struct Whole {
    lab: Lab,
    telegram: FakeTelegram,
    bridge: Bridge,
    between: Between,
    key: (String, String),
    /// All keys there were.
    keys: Vec<String>,
    /// Texts of customers and members, none of which may show in a log.
    texts: Vec<String>,
    /// What each customer has to get, in this order.
    due: BTreeMap<i64, Vec<String>>,
    asked: Vec<String>,
    marks: usize,
}

fn aurelia() -> Person {
    Person { last_name: Some("Quarzstein".into()), username: Some("aurelia_q_77".into()), ..Person::new(7_314_159_265, "Aurelia") }
}

fn bruno() -> Person {
    Person::new(7_271_828_182, "Bruno-Zinnober")
}

const ANSWER: &str = "consulate_answer";

impl Whole {
    pub async fn begin(lab: Lab) -> Whole {
        let limits = json!({"open": 100, "per_min": 60, "per_hour": 1000, "polls_per_min": 240});
        let key = lab.key(limits).await;
        let served = lab.ready(0, &key.1, 180).await;
        eprintln!("door serves {} s after the key", served.as_secs());
        let telegram = FakeTelegram::start().await;
        let bridge = Bridge::new(lab.seats[0].door, &telegram.origin());
        let between = Between::new(lab.seats[0].door).await;
        let done = bridge.say_secret(&["setup"], &[("--token-file", TOKEN), ("--api-key-file", &key.1)]).await;
        assert!(done.contains("@bridge_bot"), "{done}");
        let keys = vec![key.1.clone()];
        let mut w = Whole {
            lab, telegram, bridge, between, key, keys, texts: Vec::new(), due: BTreeMap::new(), asked: Vec::new(), marks: 0,
        };
        w.bridge.start().await;
        for who in [aurelia(), bruno()] {
            w.admit(&who).await;
        }
        w
    }

    async fn admit(&self, who: &Person) {
        let mut args = vec!["invite", "--valid", "1h"];
        if self.bridge.status().await["node"]["protection"] != "on" {
            args.push("--unproven");
        }
        let link = self.bridge.say(&args).await;
        let link = link.lines().next().expect("link");
        let code = link.trim().split("?start=").nth(1).expect("link").to_owned();
        self.telegram.message(who, &format!("/start {code}"));
        until("admitted", 30, async || Ok(self.bridge.say(&["customers"]).await.contains(&who.first_name).then_some(()))).await;
    }

    fn write(&mut self, who: &Person, text: &str) -> i64 {
        self.asked.push(text.to_owned());
        self.texts.push(text.to_owned());
        self.telegram.message(who, text)
    }

    /// Every request at the members' side, in full.
    async fn requests(&self) -> Result<Vec<Value>, String> {
        let l = self.lab.tool(1, "consulate_list", json!({"direction": "in", "page_size": 200})).await?;
        let mut all = Vec::new();
        for r in l["rows"].as_array().ok_or("no rows")? {
            all.push(self.lab.tool(1, "consulate_read", json!({"id": r["id"]})).await?);
        }
        Ok(all)
    }

    /// Until members see the request that `fits`.
    async fn seen(&self, what: &str, within: u64, fits: impl Fn(&Value) -> bool) -> Value {
        until(what, within, async || Ok(self.requests().await?.into_iter().find(|r| fits(r)))).await
    }

    async fn asks(&self, text: &str) -> Value {
        self.seen(text, 700, |r| r["external"]["text"] == text).await
    }

    fn json_of(r: &Value) -> Value {
        let j = &r["external"]["json"];
        j.as_str().map_or_else(|| j.clone(), |t| serde_json::from_str(t).expect("json"))
    }

    async fn answer(&mut self, r: &Value, who: &Person, text: &str) {
        self.texts.push(text.to_owned());
        self.due.entry(who.id).or_default().push(text.to_owned());
        self.lab.decide(ANSWER, json!({"request": r["id"], "text": text})).await;
    }

    fn got(&self, who: &Person) -> Vec<String> {
        self.telegram.sent().iter().filter(|s| s.chat_id == who.id).map(|s| s.text.clone()).collect()
    }

    /// Until they have got it.
    async fn gets(&self, who: &Person, text: &str, within: u64) -> Duration {
        let start = Instant::now();
        until("delivered", within, async || Ok(self.got(who).iter().any(|t| t == text).then_some(()))).await;
        start.elapsed()
    }

    async fn round(&mut self, who: &Person, question: &str, answer: &str) -> Value {
        let start = Instant::now();
        self.write(who, question);
        let r = self.asks(question).await;
        let at_dao = start.elapsed();
        self.answer(&r, who, answer).await;
        let voted = start.elapsed();
        self.gets(who, answer, 200).await;
        eprintln!(
            "  at the DAO after {:.1} s, voted {:.1} s, delivered {:.1} s",
            at_dao.as_secs_f32(), voted.as_secs_f32(), start.elapsed().as_secs_f32(),
        );
        r
    }

    /// An answer, an edit, a discarded request, a message and a long answer.
    pub async fn talk(&mut self) {
        let (a, b) = (aurelia(), bruno());
        let question = "Where is my turquoise parcel?";
        let r = self.round(&a, question, "It waits in the vermilion hall.").await;
        let j = Whole::json_of(&r);
        assert_eq!((&j["kind"], &j["customer"]["username"]), (&json!("message"), &json!("aurelia_q_77")), "{j}");

        let id = self.write(&b, "Send two crates of saffron.");
        let first = self.asks("Send two crates of saffron.").await;
        self.texts.push("Send three crates of saffron.".into());
        self.asked.push("Send three crates of saffron.".into());
        self.telegram.edit(&b, id, json!({"text": "Send three crates of saffron."}));
        let edit = self.asks("Send three crates of saffron.").await;
        let j = Whole::json_of(&edit);
        assert_eq!((&j["kind"], &j["edits"]), (&json!("edit"), &first["id"]), "{j}");
        self.lab.decide("consulate_discard", json!({"request": first["id"]})).await;
        self.answer(&edit, &b, "Three crates are on their way.").await;
        self.gets(&b, "Three crates are on their way.", 200).await;
        let start = Instant::now();
        self.bridge.until_status("discard noticed", 200, |s| s["requests"]["open"] == 0).await;
        eprintln!("  discard noticed {} s later", start.elapsed().as_secs());

        let news = "The ochre warehouse is closed tomorrow.";
        self.texts.push(news.into());
        self.due.entry(a.id).or_default().push(news.into());
        self.lab.decide("consulate_send", json!({"key": self.key.0, "about": r["id"], "text": news})).await;
        self.gets(&a, news, 200).await;

        let long: String = (0..220).map(|i| format!("Line {i} of the indigo catalogue lists one more thing.\n\n")).collect();
        let long = long.trim_end().to_owned();
        self.write(&a, "What is in the indigo catalogue?");
        let r = self.asks("What is in the indigo catalogue?").await;
        self.texts.push(long.clone());
        let before = self.got(&a).len();
        self.lab.decide(ANSWER, json!({"request": r["id"], "text": long})).await;
        self.gets_parts(&a, before, &long).await;
    }

    async fn gets_parts(&mut self, who: &Person, before: usize, long: &str) {
        let words = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
        let parts = until("all parts", 200, async || {
            let parts = self.got(who).split_off(before);
            Ok((words(&parts.join("\n")) == words(long)).then_some(parts))
        })
        .await;
        eprintln!("  {} characters in {} parts", long.len(), parts.len());
        assert!(parts.len() > 2 && parts.iter().all(|p| p.encode_utf16().count() <= 4096));
        self.due.entry(who.id).or_default().extend(parts);
    }

    /// The reply to a send is lost: the DAO is told and answers, and the customer gets nothing twice.
    pub async fn doubt(&mut self) {
        let a = aurelia();
        self.write(&a, "Is the amber lamp in stock?");
        let r = self.asks("Is the amber lamp in stock?").await;
        self.telegram.fault("sendMessage", Fault::After(Break::Cut));
        self.answer(&r, &a, "Yes, the amber lamp is here.").await;
        let s = self.bridge.until_status("uncertain", 200, |s| s["answers"]["uncertain"] == 1).await;
        let answer = s["uncertain"][0]["answer"].as_str().expect("id").to_owned();
        self.report("uncertain", &r, "Thank you, we ask them.").await;
        self.bridge.say(&["resolve", &answer, "1", "sent"]).await;
        self.settled(200).await;
    }

    /// The delivery report arrives and is answered, which goes to nobody.
    async fn report(&mut self, outcome: &str, about: &Value, word: &str) {
        let report = self.seen("report", 200, |r| {
            let j = Whole::json_of(r);
            j["kind"] == "delivery" && j["request"] == about["id"] && r["external"]["text"].is_null()
        })
        .await;
        assert_eq!(Whole::json_of(&report)["outcome"], outcome);
        self.texts.push(word.to_owned());
        self.lab.decide(ANSWER, json!({"request": report["id"], "text": word})).await;
        until("report answered", 200, async || {
            Ok(self.bridge.log().contains("event=report_answered").then_some(()))
        })
        .await;
    }

    async fn settled(&self, within: u64) {
        let s = self.bridge.until_status("all settled", within, |s| {
            let zero = |of: &str, names: &[&str]| names.iter().all(|n| s[of][*n] == 0);
            zero("messages", &["new", "submitting", "undecided", "open"])
                && zero("requests", &["open", "reports_unfinished"])
                && zero("answers", &["waiting", "sending", "uncertain", "unconfirmed"])
        });
        let s = s.await;
        assert_eq!((&s["dropped"], &s["unclaimed"], &s["held"]), (&json!(0), &json!([]), &json!({})), "{s}");
        let auth = format!("Bearer {}", self.key.1);
        let call = Call { method: "GET", path: "/v1/queue", headers: &[("Authorization", &auth)], body: Vec::new() };
        let r = http(self.lab.seats[0].door, call).await.expect("queue");
        let queue: Value = serde_json::from_slice(&r.body).expect("json");
        assert_eq!(queue["entries"], json!([]), "confirmed at the door");
    }

    /// SIGKILL where it hurts.
    pub async fn kills(&mut self) {
        let (a, b) = (aurelia(), bruno());
        self.bridge.stop().await;
        self.bridge.configure(self.between.port, &self.telegram.origin());
        self.bridge.start().await;

        // the door took it, the bridge does not know
        self.between.keep(Some("/v1/requests"));
        self.write(&a, "How much is the cobalt vase?");
        self.between.kept().await;
        self.again(Some("/result")).await;
        let r = self.asks("How much is the cobalt vase?").await;
        eprintln!("  killed before the request id was stored");

        // read, and not stored
        self.answer(&r, &a, "The cobalt vase is 40 euros.").await;
        self.between.kept().await;
        self.again(Some("/confirm")).await;
        eprintln!("  killed before the answer was stored");

        // sent, and the confirmation not known
        self.between.kept().await;
        assert!(self.got(&a).iter().any(|t| t == "The cobalt vase is 40 euros."));
        self.again(None).await;
        self.settled(200).await;
        eprintln!("  killed before the confirmation was known");

        // on its way to Telegram: never repeated, the operator says it did not arrive
        self.telegram.stall(b.id, true);
        self.write(&b, "Do you repair magenta kettles?");
        let r = self.asks("Do you repair magenta kettles?").await;
        self.texts.push("We do repair magenta kettles.".into());
        self.lab.decide(ANSWER, json!({"request": r["id"], "text": "We do repair magenta kettles."})).await;
        self.bridge.until_status("sending", 200, |s| s["answers"]["sending"] == 1).await;
        self.again(None).await;
        self.telegram.stall(b.id, false);
        let s = self.bridge.until_status("uncertain", 200, |s| s["answers"]["uncertain"] == 1).await;
        let answer = s["uncertain"][0]["answer"].as_str().expect("id").to_owned();
        self.bridge.say(&["resolve", &answer, "1", "failed"]).await;
        self.report("uncertain", &r, "We write once more.").await;
        self.due.entry(b.id).or_default().push("Yes, magenta kettles too.".into());
        self.texts.push("Yes, magenta kettles too.".into());
        self.lab.decide("consulate_send", json!({"key": self.key.0, "about": r["id"], "text": "Yes, magenta kettles too."})).await;
        self.gets(&b, "Yes, magenta kettles too.", 200).await;
        self.settled(200).await;
        eprintln!("  killed during a send");

        // a message is read while the answer before it cannot be, and is not asked for again
        self.write(&b, "Which umber tiles are left?");
        let r = self.asks("Which umber tiles are left?").await;
        self.between.keep(Some("/result"));
        self.answer(&r, &b, "The small umber tiles.").await;
        self.between.kept().await;
        let stored = self.bridge.log().matches("event=stored").count();
        let news = "The large umber tiles come on Monday.";
        self.texts.push(news.into());
        self.due.entry(b.id).or_default().push(news.into());
        self.lab.decide("consulate_send", json!({"key": self.key.0, "about": r["id"], "text": news})).await;
        until("message stored", 300, async || Ok((self.bridge.log().matches("event=stored").count() > stored).then_some(()))).await;
        assert!(!self.got(&b).iter().any(|t| t.contains("umber")), "the answer comes first");
        self.again(Some("/v1/messages/")).await;
        self.gets(&b, news, 200).await;
        self.between.keep(None);
        self.settled(200).await;
        eprintln!("  killed between a message and the answer before it");
        self.shelf().await;
    }

    /// The DAO writes about a request the bridge does not know the id of yet.
    async fn shelf(&mut self) {
        let b = bruno();
        let id = b.id.to_string();
        self.between.keep(Some("/v1/requests"));
        self.write(&b, "Can you dye this maroon?");
        let r = self.asks("Can you dye this maroon?").await;
        self.between.kept().await;
        let news = "Maroon takes a week.";
        self.texts.push(news.into());
        self.due.entry(b.id).or_default().push(news.into());
        self.lab.decide("consulate_send", json!({"key": self.key.0, "about": r["id"], "text": news})).await;
        self.bridge.until_status("on the shelf", 300, |s| s["shelf"]["waiting"] == 1).await;
        assert!(self.bridge.say(&["status"]).await.contains("1 from the DAO to an unknown request"));
        eprintln!("  on the shelf, remove: {}", self.bridge.refused(&["remove", &id]).await.trim());
        self.bridge.say(&["block", &id]).await;
        self.again(None).await;
        self.bridge.until_status("off the shelf, and held", 300, |s| {
            s["shelf"]["waiting"] == 0 && s["held"]["customer_blocked"] == 1
        })
        .await;
        eprintln!("  off the shelf, remove: {}", self.bridge.refused(&["remove", &id]).await.trim());
        assert!(!self.got(&b).iter().any(|t| t == news));
        self.bridge.say(&["unblock", &id]).await;
        self.gets(&b, news, 200).await;
        self.answer(&r, &b, "Dyed, and maroon.").await;
        self.gets(&b, "Dyed, and maroon.", 200).await;
        self.settled(200).await;
        eprintln!("  killed with a message on the shelf");
    }

    /// SIGKILL and a new start. The rule holds before the new one can call.
    async fn again(&mut self, keep: Option<&'static str>) {
        self.bridge.kill();
        self.between.keep(keep);
        self.bridge.start().await;
    }

    /// Twelve questions and answers while the bridge dies every few seconds.
    pub async fn storm(&mut self) {
        let people = [aurelia(), bruno()];
        let before = self.bridge.log().matches("event=ready").count();
        let mut open = Vec::new();
        for i in 0..12 {
            let (who, question) = (people[i % 2].clone(), format!("Question {i} about the scarlet ledger?"));
            self.write(&who, &question);
            self.shake(i as u64).await;
            open.push((who, question, format!("Answer {i} about the scarlet ledger.")));
        }
        for (i, (who, question, answer)) in open.into_iter().enumerate() {
            let r = self.asks(&question).await;
            self.answer(&r, &who, &answer).await;
            self.shake(i as u64 + 5).await;
        }
        // a kill during a send leaves it to the operator, and a report to the DAO
        let start = Instant::now();
        loop {
            let s = self.bridge.status().await;
            for u in s["uncertain"].as_array().into_iter().flatten() {
                self.clear_up(u).await;
            }
            for r in self.requests().await.expect("requests") {
                if r["external"]["text"].is_null() && r["state"] == "waiting" && r["withheld"] != true {
                    self.lab.decide(ANSWER, json!({"request": r["id"], "text": "Thank you."})).await;
                }
            }
            let due: usize = self.due.values().map(Vec::len).sum();
            let sent = self.telegram.sent().len();
            if sent >= due && s["answers"]["uncertain"] == 0 {
                break;
            }
            assert!(start.elapsed().as_secs() < 900, "{sent} of {due}: {s}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        eprintln!("  {} starts", self.bridge.log().matches("event=ready").count() - before);
    }

    /// The fake knows whether it arrived. What did not is sent anew, as a message.
    async fn clear_up(&mut self, uncertain: &Value) {
        let answer = uncertain["answer"].as_str().expect("id");
        let all = self.requests().await.expect("requests");
        let (about, text) = all.iter().find_map(|r| {
            let version = r["versions"].as_array()?.iter().find(|v| v["version"] == answer)?;
            Some((r["id"].clone(), version["text"].as_str()?.to_owned()))
        })
        .expect("the answer");
        let sent = self.telegram.sent().iter().any(|s| s.text == text);
        eprintln!("  uncertain, and it {}", if sent { "arrived" } else { "did not arrive" });
        self.bridge.say(&["resolve", answer, &uncertain["part"].to_string(), if sent { "sent" } else { "failed" }]).await;
        if !sent {
            let due = self.due.values_mut().find(|d| d.contains(&text)).expect("due");
            due.retain(|t| *t != text);
            due.push(text.clone());
            self.lab.decide("consulate_send", json!({"key": self.key.0, "about": about, "text": text})).await;
        }
    }

    async fn shake(&mut self, n: u64) {
        tokio::time::sleep(Duration::from_millis(37 * (n * 7 % 23))).await;
        self.bridge.kill();
        self.bridge.start().await;
    }

    /// The node of the door dies and comes back.
    pub async fn restarts(&mut self) {
        let a = aurelia();
        for hard in [false, true] {
            if hard {
                self.lab.kill(0);
            } else {
                self.lab.stop(0).await;
            }
            let question = format!("Is the door {} open?", if hard { "crimson" } else { "ivory" });
            self.write(&a, &question);
            self.bridge.until_status("no door", 200, |s| s["waits"].to_string().contains("connection")).await;
            self.lab.start(0);
            let took = self.lab.ready(0, &self.key.1, 900).await;
            let r = self.asks(&question).await;
            eprintln!("  door serves {} s after the {}", took.as_secs(), if hard { "SIGKILL" } else { "stop" });
            let answer = format!("It is open again, {}.", if hard { "crimson" } else { "ivory" });
            self.answer(&r, &a, &answer).await;
            self.gets(&a, &answer, 200).await;
        }
        self.settled(200).await;
    }

    pub async fn renewal(&mut self) {
        let b = bruno();
        self.write(&b, "Do you sell teal paint?");
        let r = self.asks("Do you sell teal paint?").await;
        self.lab.decide("consulate_key_renew", json!({"key": self.key.0, "overlap_secs": 30})).await;
        self.key.1 = self.lab.reveal(&self.key.0).await;
        self.keys.push(self.key.1.clone());
        self.bridge.until_status("old key refused", 200, |s| s["waits"].to_string().contains("API key refused")).await;
        self.write(&b, "And teal brushes?");
        self.bridge.say_secret(&["new-key"], &[("--api-key-file", &self.key.1)]).await;
        let second = self.asks("And teal brushes?").await;
        self.answer(&r, &b, "Teal paint, yes.").await;
        self.answer(&second, &b, "Teal brushes, no.").await;
        self.gets(&b, "Teal brushes, no.", 200).await;
        self.settled(200).await;
    }

    pub async fn pause(&mut self) {
        let a = aurelia();
        self.lab.decide("consulate_mode", json!({"value": "paused"})).await;
        self.write(&a, "Are you there, violet people?");
        self.bridge.until_status("paused", 200, |s| s["waits"].to_string().contains("paused")).await;
        self.lab.decide("consulate_mode", json!({"value": "on"})).await;
        let start = Instant::now();
        let r = self.asks("Are you there, violet people?").await;
        eprintln!("  submitted {} s after the pause", start.elapsed().as_secs());
        self.answer(&r, &a, "We are, in violet.").await;
        self.gets(&a, "We are, in violet.", 200).await;
        self.settled(200).await;
    }

    /// A seat is away, so no block is final.
    pub async fn away(&mut self) {
        let a = aurelia();
        self.lab.stop(2).await;
        self.write(&a, "How late is the olive train?");
        let r = self.asks("How late is the olive train?").await;
        let start = Instant::now();
        self.answer(&r, &a, "The olive train is ten minutes late.").await;
        self.gets(&a, "The olive train is ten minutes late.", 1000).await;
        eprintln!("  delivered {} s after the vote with one seat away", start.elapsed().as_secs());
        self.settled(200).await;
        self.lab.start(2);
    }

    /// Nothing lost, nothing twice, nothing open, and nothing said that is nobody's business.
    pub async fn end(mut self) {
        self.settled(300).await;
        self.bridge.stop().await;
        for who in [aurelia(), bruno()] {
            assert_eq!(&self.got(&who), &self.due[&who.id], "in order, once");
        }
        let mut texts: Vec<String> = Vec::new();
        let mut reports = 0;
        // the other seats hear of a confirmation a moment after the door
        let all = until("all confirmed or discarded", 120, async || {
            let all = self.requests().await?;
            let open = all.iter().find(|r| !["fetched", "discarded"].contains(&r["state"].as_str().unwrap_or_default()));
            open.map_or(Ok(()), |r| Err(format!("{} {}", r["id"], r["state"])))?;
            Ok(Some(all))
        })
        .await;
        for r in all {
            match r["external"]["text"].as_str() {
                Some(t) => texts.push(t.to_owned()),
                None => reports += 1,
            }
        }
        texts.sort();
        self.asked.sort();
        assert_eq!(texts, self.asked, "one request for each message");
        eprintln!("{} messages, {reports} reports, {} sends", texts.len(), self.telegram.sent().len());

        self.no_word_in_logs();
    }

    fn no_word_in_logs(&self) {
        let (public, mut secrets) = (self.bridge.public(), self.texts.clone());
        secrets.extend(self.keys.iter().flat_map(|k| [k.clone(), k.rsplit('_').next().expect("secret").to_owned()]));
        secrets.extend([TOKEN.to_owned(), TOKEN.split(':').nth(1).expect("secret").to_owned()]);
        let nodes: Vec<String> = (0..self.lab.seats.len()).map(|i| self.lab.logs(i)).collect();
        for (i, s) in secrets.iter().enumerate() {
            assert!(!public.contains(s.as_str()), "secret {i} in the bridge's log");
            assert!(!nodes.iter().any(|n| n.contains(s.as_str())), "secret {i} in a node's log");
        }
        for name in ["Aurelia", "Quarzstein", "aurelia_q_77", "7314159265", "Bruno", "7271828182"] {
            assert!(!public.contains(name), "{name} in the bridge's log");
        }
        eprintln!("{} lines of the bridge's log checked", public.lines().count());
    }
}
