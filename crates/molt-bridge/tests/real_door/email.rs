//! An email bot's life between a mail server on this machine and a real DAO.

use std::fs;
use std::time::{Duration, Instant, SystemTime};

use molt_bridge::email::{self, Request};
use molt_bridge::testing::mail::{Do, Host, Plan, When, PASSWORD, USER};
use rustls::version::TLS13;
use serde_json::json;
use zeroize::Zeroizing;

use super::authority::certified;
use super::bridge::Bridge;
use super::lab::{until, Lab};

const ADA: &str = "ada@example.org";
const BEA: &str = "bea@example.org";
const CLOSING: &str = "This address is not read. To reply: https://example.org/contact";

pub struct Mail {
    pub lab: Lab,
    host: Host,
    pub bridge: Bridge,
    pub bot: String,
    pub key: String,
    /// What may show in no log and no `status`.
    hidden: Vec<String>,
}

impl Mail {
    /// The members vote for the bots, a key and the bot; the bridge is set up, gets its signing key and runs.
    pub async fn begin(lab: Lab) -> Mail {
        lab.takes_bots().await;
        Mail::join(lab).await
    }

    /// The same in a DAO that has the bots already.
    pub async fn join(lab: Lab) -> Mail {
        let (key, secret) = lab.key(json!({"bytes": 200_000, "polls_per_min": 600, "per_min": 100, "per_hour": 1000})).await;
        let door = lab.seats[0].door;
        let bridge = Bridge::new(door, "http://127.0.0.1:1");
        let (root, tls) = certified(1, &TLS13, "127.0.0.1", 2100);
        fs::write(bridge.path("root.der"), &root).expect("root");
        let host = Host::default();
        let (at, _) = host.clone().listen(tls).await;
        bridge.configure_email(door, &at.to_string(), CLOSING);
        let bot = lab.bot("email", USER, &key, &bridge).await;
        bridge.setup(PASSWORD, &secret).await;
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
        let mut m = Mail { lab, host, bridge, bot, key: secret, hidden };
        m.bridge.start().await;
        m
    }

    pub async fn customer(&self, address: &str) -> String {
        self.lab.decide("consulate_customers_add", json!({"bot": self.bot, "addresses": [address]})).await;
        until("customer", 300, async || {
            let rows = self.lab.customers(&self.bot).await?;
            Ok(rows.iter().find(|r| r.to_string().contains(address)).and_then(|r| r["customer"].as_str()).map(str::to_owned))
        }).await
    }

    pub async fn reply(&mut self, customer: &str, text: &str) -> String {
        self.hidden.push(text.to_owned());
        self.lab.reply(customer, &[], text, &[]).await
    }

    /// Recipient and content of all the server took or got whole.
    pub fn mails(&self) -> Vec<(String, String)> {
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
        self.lab.done(&ada, &r).await;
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
        self.lab.until_reply("in doubt", &ada, &r, |r| r["results"]["0"]["result"] == "uncertain").await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(self.mails().len(), 2, "sent again while in doubt");
        let s = self.bridge.status().await;
        assert!(self.mails()[1].1.contains(s["uncertain"][0]["message_id"].as_str().expect("Message-ID")));
        self.bridge.say(&["resolve", &r, "1", "sent"]).await;
        self.lab.done(&ada, &r).await;

        at("another password at the server");
        self.host.plan(Plan::at(When::Login, Do::say("535 5.7.8 no")));
        let r = self.reply(&ada, "We count the amber lamps.").await;
        self.bridge.until_status("login refused", 900, |s| s["sending"]["waits"].as_str().is_some_and(|w| w.contains("new-token"))).await;
        self.host.plan(Plan::default());
        self.bridge.say(&["new-token", "--token-file", "credential"]).await;
        self.lab.done(&ada, &r).await;
        assert_eq!(self.mails().len(), 3);

        at("a mailbox that does not exist");
        self.host.plan(Plan::at(When::Recipient, Do::say("550 5.1.1 who?")));
        let r = self.reply(&bea, "Welcome, whoever reads this.").await;
        self.lab.until_reply("told to the members", &bea, &r, |r| r.to_string().contains("no such mailbox")).await;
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
