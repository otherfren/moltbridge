//! An email bot's life between a mail server on this machine and a real DAO.

use std::fs;
use std::time::{Duration, Instant, SystemTime};

use molt_bridge::email::{self, Request};
use molt_bridge::testing::mail::{Do, Host, Plan, When, PASSWORD, USER};
use rustls::version::TLS13;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::authority::certified;
use super::bridge::Bridge;
use super::lab::{until, Lab};

const ADA: &str = "ada@example.org";
const BEA: &str = "bea@example.org";
const CLOSING: &str = "This address is not read. To reply: https://example.org/contact";

pub struct Mail {
    lab: Lab,
    host: Host,
    bridge: Bridge,
    bot: String,
    /// What may show in no log and no `status`.
    hidden: Vec<String>,
}

impl Mail {
    /// The members vote for the bots, a key and the bot; the bridge is set up, gets its signing key and runs.
    pub async fn begin(lab: Lab) -> Mail {
        for seat in 0..lab.seats.len() {
            lab.insist(seat, "patch_settings", json!({"consulate_check": false})).await;
        }
        let features = json!({"op": "set_features", "value": "memory block-v2 consulate consulate-bots"});
        lab.decide("propose", json!({"surface": "organization", "payload": features})).await;
        let (key, secret) = lab.key(json!({"bytes": 200_000, "polls_per_min": 600, "per_min": 100, "per_hour": 1000})).await;
        let door = lab.seats[0].door;
        let bridge = Bridge::new(door, "http://127.0.0.1:1");
        let (root, tls) = certified(1, &TLS13, "127.0.0.1", 2100);
        fs::write(bridge.path("root.der"), &root).expect("root");
        let host = Host::default();
        let (at, _) = host.clone().listen(tls).await;
        bridge.configure_email(door, &at.to_string(), CLOSING);
        let pk = bridge.say(&["identity"]).await.trim().to_owned();
        lab.decide("consulate_bot_create", json!({
            "provider": "email", "account": USER, "name": "Desk", "machine": {"key": key, "pk": pk},
        })).await;
        let bot = until("bot", 120, async || {
            Ok(lab.tool(1, "consulate_bots", json!({})).await?["bots"][0]["bot"].as_str().map(str::to_owned))
        }).await;
        bridge.keep("password", PASSWORD);
        bridge.keep("apikey", &secret);
        until("setup", 240, async || match bridge.ask(&["setup", "--bridge", "--token-file", "password", "--api-key-file", "apikey"]).await {
            (true, said) => Ok(Some(said)),
            (false, said) => Err(said),
        }).await;
        assert!(host.seen().mails.is_empty(), "the setup sent a mail");

        let main = email::main("Example", USER, SystemTime::now(), &Zeroizing::new([1; 32])).expect("main");
        fs::write(bridge.path("main.pub"), main.cert().armored().expect("armored")).expect("write");
        bridge.say(&["pgp", "request", "main.pub"]).await;
        let asked = Request::from_armored(&fs::read_to_string(bridge.path("request.pub")).expect("request")).expect("request");
        let cert = email::certify(&main, &asked, SystemTime::now()).expect("certify");
        fs::write(bridge.path("key.pub"), cert.armored().expect("armored")).expect("write");
        bridge.say(&["pgp", "accept", "key.pub"]).await;
        until("doctor", 120, async || match bridge.ask(&["doctor"]).await {
            (true, said) => Ok(Some(said)),
            (false, said) => Err(said),
        }).await;
        let hidden = [PASSWORD, &secret, ADA, BEA].map(str::to_owned).to_vec();
        let mut m = Mail { lab, host, bridge, bot, hidden };
        m.bridge.start().await;
        m
    }

    async fn customer(&self, address: &str) -> String {
        self.lab.decide("consulate_customers_add", json!({"bot": self.bot, "addresses": [address]})).await;
        until("customer", 300, async || {
            let l = self.lab.tool(1, "consulate_customers", json!({"bot": self.bot})).await?;
            let rows = l["rows"].as_array().ok_or("no rows")?.iter().filter(|r| r["pending"] != true && r.to_string().contains(address));
            Ok(rows.filter_map(|r| r["customer"].as_str()).map(str::to_owned).next())
        }).await
    }

    async fn replies(&self, customer: &str) -> Result<Vec<Value>, String> {
        let c = self.lab.tool(1, "consulate_customer", json!({"customer": customer})).await?;
        Ok(c["replies"].as_array().cloned().unwrap_or_default())
    }

    async fn reply(&mut self, customer: &str, text: &str) -> String {
        self.hidden.push(text.to_owned());
        let old = self.replies(customer).await.expect("replies").len();
        self.lab.decide("consulate_reply", json!({"customer": customer, "closes": [], "text": text})).await;
        until("reply listed", 60, async || Ok(self.replies(customer).await?.get(old).and_then(|r| r["reply"].as_str()).map(str::to_owned))).await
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

    /// Recipient and content of all the server took or got whole.
    fn mails(&self) -> Vec<(String, String)> {
        self.host.seen().mails.iter().map(|m| (m.to.clone(), String::from_utf8(m.bytes.clone()).expect("ascii"))).collect()
    }

    pub async fn live(mut self) {
        let start = Instant::now();
        let at = |what: &str| eprintln!("[{:>5} s] {what}", start.elapsed().as_secs());

        at("two voted addresses");
        let ada = self.customer(ADA).await;
        let bea = self.customer(BEA).await;

        at("a voted mail");
        let r = self.reply(&ada, "Subject: Your turquoise parcel\n\nIt waits in the vermilion hall.").await;
        self.done(&ada, &r).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mails = self.mails();
        assert_eq!((mails.len(), mails[0].0.as_str()), (1, "RCPT TO:<ada@example.org>"));
        for word in ["Subject: Your turquoise parcel\r\n", "It waits in the vermilion hall.", CLOSING, "BEGIN PGP SIGNATURE"] {
            assert!(mails[0].1.contains(word), "{word}");
        }

        at("killed while the server's last answer is out");
        self.host.plan(Plan::at(When::End, Do::Silence));
        let r = self.reply(&ada, "The ochre warehouse is closed.").await;
        until("the mail", 900, async || Ok((self.mails().len() == 2).then_some(()))).await;
        self.bridge.kill();
        self.host.plan(Plan::default());
        self.bridge.start().await;
        self.until_reply("in doubt", &ada, &r, |r| r["results"]["0"]["result"] == "uncertain").await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(self.mails().len(), 2, "sent again while in doubt");
        let s = self.bridge.status().await;
        assert!(self.mails()[1].1.contains(s["uncertain"][0]["message_id"].as_str().expect("Message-ID")));
        self.bridge.say(&["resolve", &r, "1", "sent"]).await;
        self.done(&ada, &r).await;

        at("another password at the server");
        self.host.plan(Plan::at(When::Login, Do::say("535 5.7.8 no")));
        let r = self.reply(&ada, "We count the amber lamps.").await;
        self.bridge.until_status("login refused", 900, |s| s["sending"]["waits"].as_str().is_some_and(|w| w.contains("new-token"))).await;
        self.host.plan(Plan::default());
        self.bridge.say(&["new-token", "--token-file", "password"]).await;
        self.done(&ada, &r).await;
        assert_eq!(self.mails().len(), 3);

        at("a mailbox that does not exist");
        self.host.plan(Plan::at(When::Recipient, Do::say("550 5.1.1 who?")));
        let r = self.reply(&bea, "Welcome, whoever reads this.").await;
        self.until_reply("told to the members", &bea, &r, |r| r.to_string().contains("no such mailbox")).await;
        self.host.plan(Plan::default());

        at("a blocked customer");
        self.lab.decide("consulate_customer_set", json!({"customer": ada, "state": "blocked"})).await;
        let refused = self.lab.tool(1, "consulate_reply", json!({"customer": ada, "closes": [], "text": "To a blocked one."})).await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(self.mails().len(), 3);

        at("the end");
        let public = self.bridge.public();
        for word in &self.hidden {
            assert!(!public.contains(word.as_str()), "a log or `status` shows {} bytes it must not", word.len());
        }
        self.bridge.stop().await;
    }
}
