//! A Teams bot's life between a Microsoft on this machine and a real DAO.

use std::time::{Duration, Instant};

use molt_bridge::testing::microsoft::{self as ms, Microsoft, APP, SECRET, TENANT};
use serde_json::{json, Value};

use super::bridge::{Between, Bridge};
use super::lab::{until, Lab};
use super::wire::{http, Call};

pub struct Teams {
    lab: Lab,
    microsoft: Microsoft,
    bridge: Bridge,
    between: Between,
    port: u16,
    bot: String,
    /// What may show in no log and no `status`.
    hidden: Vec<String>,
    /// The number of the last message, which Teams makes from the time.
    last: u64,
}

const LONG: usize = 20_000;

impl Teams {
    /// The members vote for the bots, a key and the bot; the bridge is set up and runs.
    pub async fn begin(lab: Lab) -> Teams {
        for seat in 0..lab.seats.len() {
            // the texts are read here as the members do, not as an agent
            lab.insist(seat, "patch_settings", json!({"consulate_check": false})).await;
        }
        let features = json!({"op": "set_features", "value": "memory block-v2 consulate consulate-bots"});
        lab.decide("propose", json!({"surface": "organization", "payload": features})).await;
        let (key, secret) = lab.key(json!({"bytes": 200_000, "polls_per_min": 600, "per_min": 100, "per_hour": 1000})).await;
        let (microsoft, between) = (Microsoft::start().await, Between::new(lab.seats[0].door).await);
        let bridge = Bridge::new(between.port, "http://127.0.0.1:1");
        let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("port").port();
        bridge.configure_teams(between.port, port, &microsoft.origin());
        let pk = bridge.say(&["identity"]).await.trim().to_owned();
        lab.decide("consulate_bot_create", json!({
            "provider": "teams", "account": format!("{TENANT}/{APP}"), "name": "Desk", "machine": {"key": key, "pk": pk},
        })).await;
        let bot = until("bot", 120, async || {
            Ok(lab.tool(1, "consulate_bots", json!({})).await?["bots"][0]["bot"].as_str().map(str::to_owned))
        }).await;
        bridge.keep("secret", SECRET);
        bridge.keep("apikey", &secret);
        let (token, api) = (bridge.path("secret").display().to_string(), bridge.path("apikey").display().to_string());
        let args = ["setup", "--bridge", "--token-file", &token, "--api-key-file", &api];
        until("setup", 240, async || match bridge.ask(&args).await {
            (true, said) => Ok(Some(said)),
            (false, said) => Err(said),
        }).await;
        let hidden = [SECRET, &secret, "Ada", "ada@example.org", "access-"].map(str::to_owned).to_vec();
        let last = unix_ms();
        let mut t = Teams { lab, microsoft, bridge, between, port, bot, hidden, last };
        t.bridge.start().await;
        t
    }

    fn at(&mut self) -> u64 {
        self.last = unix_ms().max(self.last + 1);
        self.last
    }

    /// Microsoft calls the bridge for person `who`; `more` replaces whole fields.
    async fn call(&mut self, who: u8, more: Value) {
        let id = self.at();
        let mut activity = ms::activity(who, id, more);
        let time = json!(rfc3339(id));
        activity["timestamp"] = time;
        let auth = format!("Bearer {}", ms::token());
        let headers = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
        until("call taken", 60, async || {
            let call = Call { method: "POST", path: "/api/messages", headers: &headers, body: activity.to_string().into_bytes() };
            let r = http(self.port, call).await?;
            if r.status == 200 { Ok(Some(())) } else { Err(r.status.to_string()) }
        }).await;
    }

    async fn write(&mut self, who: u8, text: &str) {
        self.hidden.push(text.to_owned());
        self.call(who, json!({"text": text})).await;
    }

    async fn invitation(&mut self) -> String {
        self.lab.decide("consulate_invite_create", json!({"bot": self.bot})).await;
        let invite = until("invitation", 60, async || {
            let b = self.lab.tool(1, "consulate_bots", json!({})).await?;
            let open = b["invites"].as_array().into_iter().flatten().find(|i| i["to_reveal"] == true);
            Ok(open.and_then(|i| i["invite"].as_str()).map(str::to_owned))
        }).await;
        let r = self.lab.insist(1, "consulate_invite_reveal", json!({"invitation": invite})).await;
        let code = r["secret"].as_str().expect("code").to_owned();
        self.hidden.push(code.clone());
        code
    }

    async fn customers(&self) -> Result<Vec<String>, String> {
        let l = self.lab.tool(1, "consulate_customers", json!({"bot": self.bot})).await?;
        let rows = l["rows"].as_array().ok_or("no rows")?;
        Ok(rows.iter().filter(|r| r["pending"] != true).filter_map(|r| r["customer"].as_str()).map(str::to_owned).collect())
    }

    /// Person `who` sends the code and is a customer, after so long.
    async fn admitted(&mut self, who: u8, code: &str) -> (String, Duration) {
        let before = self.customers().await.expect("customers");
        let start = Instant::now();
        self.microsoft.members(&[(200, ms::colleague(who))]);
        self.call(who, json!({"text": code})).await;
        let new = until("admitted", 1200, async || Ok(self.customers().await?.into_iter().find(|c| !before.contains(c)))).await;
        let took = start.elapsed();
        eprintln!("  person {who} admitted after {} s", took.as_secs());
        (new, took)
    }

    async fn customer(&self, id: &str) -> Result<Value, String> {
        self.lab.tool(1, "consulate_customer", json!({"customer": id})).await
    }

    /// The event with this text at the members, once it is there.
    async fn asks(&self, customer: &str, text: &str) -> String {
        until(text, 300, async || {
            let c = self.customer(customer).await?;
            let found = c["events"].as_array().into_iter().flatten().find(|e| words(e) == Some(text));
            Ok(found.and_then(|e| e["event"].as_str()).map(str::to_owned))
        }).await
    }

    async fn reply(&mut self, customer: &str, closes: &[String], text: &str) -> String {
        self.hidden.push(text.to_owned());
        let old = self.replies(customer).await.expect("replies").len();
        let closes: Vec<Value> = closes.iter().map(|e| json!({"event": e})).collect();
        self.lab.decide("consulate_reply", json!({"customer": customer, "closes": closes, "text": text})).await;
        until("reply listed", 60, async || Ok(self.replies(customer).await?.get(old).and_then(|r| r["reply"].as_str()).map(str::to_owned))).await
    }

    async fn replies(&self, customer: &str) -> Result<Vec<Value>, String> {
        Ok(self.customer(customer).await?["replies"].as_array().cloned().unwrap_or_default())
    }

    /// Until the members see what `fits` of the reply.
    async fn until_reply(&self, what: &str, customer: &str, reply: &str, fits: impl Fn(&Value) -> bool) {
        until(what, 900, async || {
            let r = self.replies(customer).await?.into_iter().find(|r| r["reply"] == reply).ok_or("no such reply")?;
            if fits(&r) { Ok(Some(())) } else { Err(r.to_string()) }
        }).await;
    }

    async fn done(&self, customer: &str, reply: &str) {
        self.until_reply("done", customer, reply, |r| r["state"] == "done").await;
    }

    /// Chat and text of all that came.
    fn posted(&self) -> Vec<(String, String)> {
        let posted = self.microsoft.state().posted.clone();
        posted.into_iter().map(|(chat, m)| (chat, m["text"].as_str().expect("text").to_owned())).collect()
    }

    fn count(&self, chat: &str, text: &str) -> usize {
        self.posted().iter().filter(|(c, t)| c == chat && t == text).count()
    }

    /// How many messages the bridge has begun to send.
    fn sends(&self) -> usize {
        self.microsoft.state().seen.iter().filter(|s| s.starts_with("POST ") && s.contains("/activities ")).count()
    }

    async fn sending(&self, before: usize) {
        until("on its way", 900, async || Ok((self.sends() > before).then_some(()))).await;
    }

    /// Colleagues named in one vote need no code.
    pub async fn listed(mut self) {
        until("every seat reads lists", 900, async || {
            let old = &self.lab.tool(1, "consulate_bots", json!({})).await?["bots"][0]["too_old_for_lists"];
            if old.as_array().is_none_or(Vec::is_empty) { Ok(Some(())) } else { Err(old.to_string()) }
        }).await;
        let start = Instant::now();
        let people = [format!("{} Ada Example", ms::person(1)), format!("{TENANT}/{} Bea Example", ms::person(2))];
        self.hidden.push("Bea".into());
        self.lab.decide("consulate_customers_add", json!({"bot": self.bot, "people": people})).await;
        let both = until("both are customers", 1200, async || Ok(Some(self.customers().await?).filter(|c| c.len() == 2))).await;
        eprintln!("  both admitted after {} s", start.elapsed().as_secs());
        for c in &both {
            let early = self.lab.tool(1, "consulate_reply", json!({"customer": c, "closes": [], "text": "Too early."})).await;
            assert!(early.as_ref().is_err_and(|e| e.contains("not written yet")), "{early:?}");
        }

        // somebody else of the organization, without a code
        self.write(3, "I am on no list.").await;
        self.microsoft.members(&[(200, ms::colleague(1))]);
        self.write(1, "May I ask without a code?").await;
        let (ada, e) = until("the question", 600, async || {
            for c in &both {
                let seen = self.customer(c).await?;
                let found = seen["events"].as_array().into_iter().flatten().find(|e| words(e) == Some("May I ask without a code?"));
                if let Some(e) = found.and_then(|e| e["event"].as_str()) { return Ok(Some((c.clone(), e.to_owned()))); }
            }
            Ok(None)
        }).await;
        eprintln!("  the question is there after {} s", start.elapsed().as_secs());
        let r = self.reply(&ada, &[e], "You may.").await;
        self.done(&ada, &r).await;
        assert_eq!(self.posted(), [("a%3A1".to_owned(), "You may.".to_owned())]);
        assert_eq!(self.customers().await.expect("customers").len(), 2, "nobody else came in");
        self.end().await;
    }

    pub async fn live(mut self) {
        let start = Instant::now();
        let at = |what: &str| eprintln!("[{:>5} s] {what}", start.elapsed().as_secs());

        at("a colleague");
        let code = self.invitation().await;
        let (_, took) = self.admitted(2, &code).await;
        assert!(took < Duration::from_secs(240), "nobody refused them, they need not rest");

        at("a guest with a good code, then a colleague with the same");
        let code = self.invitation().await;
        self.microsoft.members(&[(200, ms::guest(1))]);
        self.call(1, json!({"text": code})).await;
        self.bridge.until_status("the guest is refused", 200, |s| s["refused_calls"]["guest"] == 1).await;
        let all = self.lab.tool(1, "consulate_customers", json!({"bot": self.bot})).await.expect("customers");
        assert_eq!(all["rows"].as_array().map(Vec::len), Some(1), "the DAO heard of a guest");
        // who was refused rests for five minutes
        let (ada, _) = self.admitted(1, &code).await;

        at("question and voted answer");
        self.write(1, "Where is my turquoise parcel?").await;
        let e = self.asks(&ada, "Where is my turquoise parcel?").await;
        let r = self.reply(&ada, &[e], "It waits in the vermilion hall.").await;
        self.done(&ada, &r).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(self.posted(), [("a%3A1".to_owned(), "It waits in the vermilion hall.".to_owned())], "once");

        at("killed between two parts");
        let (a, b) = ("x".repeat(LONG), "y".repeat(10));
        let sends = self.sends();
        self.microsoft.state().slow = ("/activities", Duration::from_secs(4));
        let r = self.reply(&ada, &[], &format!("{a}{b}")).await;
        self.sending(sends).await;
        // the look before the second part gets no reply
        self.between.keep(Some("/v1/bridge/actions/"));
        until("the first part", 60, async || Ok((self.count("a%3A1", &a) == 1).then_some(()))).await;
        self.between.kept().await;
        assert_eq!(self.count("a%3A1", &b), 0);
        self.bridge.kill();
        self.between.keep(None);
        self.microsoft.state().slow = ("/activities", Duration::ZERO);
        self.bridge.start().await;
        self.done(&ada, &r).await;
        assert_eq!((self.count("a%3A1", &a), self.count("a%3A1", &b), self.posted().len()), (1, 1, 3));

        at("killed while a part is on its way");
        let sends = self.sends();
        self.microsoft.state().slow = ("/activities", Duration::from_secs(30));
        let r = self.reply(&ada, &[], "The ochre warehouse is closed.").await;
        self.sending(sends).await;
        self.bridge.kill();
        self.microsoft.state().slow = ("/activities", Duration::ZERO);
        self.bridge.start().await;
        self.until_reply("in doubt", &ada, &r, |r| r["results"]["0"]["result"] == "uncertain").await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(self.sends() == sends + 1, "sent again while in doubt");
        self.bridge.say(&["resolve", &r, "1", "failed"]).await;
        self.done(&ada, &r).await;

        at("a chat that changed");
        let new = json!({"conversationType": "personal", "id": "a:new"});
        self.hidden.push("Is the amber lamp in stock?".into());
        // Microsoft cannot say yet whose chat it is
        self.microsoft.members(&[(503, json!({}))]);
        self.call(1, json!({"text": "Is the amber lamp in stock?", "conversation": new})).await;
        let r = self.reply(&ada, &[], "We count the lamps.").await;
        self.done(&ada, &r).await;
        assert_eq!(self.count("a%3A1", "We count the lamps."), 1, "the old chat counts until then");
        let c = self.customer(&ada).await.expect("customer");
        assert!(c["events"].as_array().into_iter().flatten().all(|e| words(e) != Some("Is the amber lamp in stock?")));
        self.microsoft.members(&[(200, ms::colleague(1))]);
        let e = self.asks(&ada, "Is the amber lamp in stock?").await;
        let r = self.reply(&ada, &[e], "Yes, the amber lamp is here.").await;
        self.done(&ada, &r).await;
        assert_eq!(self.count("a%3Anew", "Yes, the amber lamp is here."), 1);
        assert_eq!(self.count("a%3A1", "Yes, the amber lamp is here."), 0);

        at("a blocked customer");
        let set = |state: &str| json!({"customer": ada, "state": state});
        self.lab.decide("consulate_customer_set", set("blocked")).await;
        self.hidden.push("Words of a blocked one.".into());
        self.call(1, json!({"text": "Words of a blocked one.", "conversation": new})).await;
        let before = self.posted().len();
        let refused = self.lab.tool(1, "consulate_reply", json!({"customer": ada, "closes": [], "text": "To a blocked one."})).await;
        eprintln!("  a reply to a blocked one: {refused:?}");
        assert!(refused.is_err());
        // the DAO refuses it, or the bridge itself once it has read of the block
        let gone = |s: &Value| s["dropped"].as_u64().zip(s["blocked"]["dropped"].as_u64()).map(|(dao, own)| dao + own);
        self.bridge.until_status("the message is dropped", 300, |s| gone(s) == Some(1)).await;
        self.hidden.push("More of a blocked one.".into());
        self.call(1, json!({"text": "More of a blocked one.", "conversation": new})).await;
        self.bridge.until_status("the next one too", 300, |s| gone(s) == Some(2) && s["blocked"]["waiting"] == 0).await;
        let c = self.customer(&ada).await.expect("customer");
        assert!(c["events"].as_array().into_iter().flatten().all(|e| !words(e).is_some_and(|w| w.ends_with("of a blocked one."))), "{c}");
        assert_eq!(self.posted().len(), before);
        self.lab.decide("consulate_customer_set", set("active")).await;
        self.hidden.push("Here again.".into());
        self.call(1, json!({"text": "Here again.", "conversation": new})).await;
        self.asks(&ada, "Here again.").await;
        let c = self.customer(&ada).await.expect("customer");
        assert!(c["events"].as_array().into_iter().flatten().all(|e| !words(e).is_some_and(|w| w.ends_with("of a blocked one."))), "{c}");

        at("the end");
        self.end().await;
    }

    async fn end(mut self) {
        let s = self.bridge.status().await;
        assert_eq!((&s["provider"], &s["trial"]), (&json!("teams"), &json!("never tried with Microsoft")), "{s}");
        let public = self.bridge.public();
        for word in &self.hidden {
            assert!(!public.contains(word.as_str()), "a log or `status` shows {} bytes it must not", word.len());
        }
        self.bridge.stop().await;
    }
}

fn words(event: &Value) -> Option<&str> {
    event["contents"][0]["external"]["text"].as_str()
}

fn unix_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("time");
    u64::try_from(now.as_millis()).expect("milliseconds")
}

/// As Teams writes the time of a message.
fn rfc3339(ms: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp((ms / 1000) as i64).expect("time");
    let (date, clock) = (t.date(), t.time());
    format!("{date}T{:02}:{:02}:{:02}.{:03}Z", clock.hour(), clock.minute(), clock.second(), ms % 1000)
}
