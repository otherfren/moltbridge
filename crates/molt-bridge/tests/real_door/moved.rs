//! A bot with an API key becomes a bot of the DAO, the way the guide says it.

use std::process::Stdio;

use super::super::members::words;
use super::*;

fn carla() -> Person {
    Person::new(7_141_421_356, "Carla")
}

fn step(start: Instant, what: &str) {
    eprintln!("[{:>4} s] {what}", start.elapsed().as_secs());
}

impl Whole {
    async fn told(&self, args: &[&str]) -> (bool, String) {
        let (done, said) = self.bridge.ask(args).await;
        eprintln!("$ molt-bridge {}\n{}\n  -> {done}", args.join(" "), said.trim_end());
        (done, said)
    }

    async fn customers(&self) -> Result<Vec<Value>, String> {
        let l = self.lab.tool(1, "consulate_customers", json!({})).await?;
        Ok(l["rows"].as_array().ok_or("no rows")?.clone())
    }

    /// The customer and the event with this text, once the members have it.
    async fn event(&self, text: &str, within: u64) -> (String, String) {
        until(text, within, async || {
            for c in self.customers().await? {
                let id = c["customer"].as_str().ok_or("no id")?;
                let seen = self.lab.tool(1, "consulate_customer", json!({"customer": id})).await?;
                let found = seen["events"].as_array().into_iter().flatten().find(|e| words(e) == Some(text));
                if let Some(e) = found.and_then(|e| e["event"].as_str()) {
                    return Ok(Some((id.to_owned(), e.to_owned())));
                }
            }
            Ok(None)
        })
        .await
    }

    async fn reply(&mut self, who: &Person, (customer, event): (String, String), text: &str) {
        self.texts.push(text.to_owned());
        self.due.entry(who.id).or_default().push(text.to_owned());
        self.lab.decide("consulate_reply", json!({"customer": customer, "closes": [{"event": event}], "text": text})).await;
        self.gets(who, text, 300).await;
    }

    /// The members make the bot with this machine and take the list over.
    async fn takes_over(&mut self, list: &str) -> String {
        let features = json!({"op": "set_features", "value": "memory block-v2 consulate consulate-bots"});
        self.lab.decide("propose", json!({"surface": "organization", "payload": features})).await;
        let limits = json!({"bytes": 5_000_000, "polls_per_min": 240, "per_min": 60, "per_hour": 1000, "open": 100});
        let (key, secret) = self.lab.key(limits).await;
        self.keys.push(secret.clone());
        let account = TOKEN.split(':').next().expect("id");
        let bot = self.lab.bot("telegram", account, &key, &self.bridge).await;
        self.lab.decide("consulate_customers_import", json!({"bot": bot, "path": list})).await;
        let all = until("three customers", 600, async || {
            let all = self.customers().await?;
            if all.len() == 3 && all.iter().all(|c| c["pending"] != true) { Ok(Some(all)) } else { Err(json!(all).to_string()) }
        }).await;
        eprintln!("{}", serde_json::to_string_pretty(&all).expect("json"));

        self.bridge.keep("botkey", &secret);
        self.bridge.path("botkey").display().to_string()
    }

    async fn ready(&self, new: &str) {
        until("ready to switch", 300, async || {
            let (done, said) = self.told(&["switch", "--check", "--api-key-file", new]).await;
            if done { Ok(Some(())) } else { Err(said) }
        }).await;
    }

    pub async fn moves(mut self) {
        let start = Instant::now();
        let (a, b, c) = (aurelia(), bruno(), carla());
        self.admit(&c).await;
        self.round(&a, "Do you have the azure vase?", "We have the azure vase.").await;
        self.round(&b, "Do you open on Sunday, ochre people?", "Closed on Sundays, ochre.").await;
        self.round(&c, "Buy my puce followers.", "No puce, thank you.").await;
        self.settled(200).await;
        let carla_id = c.id.to_string();
        self.told(&["block", &carla_id]).await;
        step(start, "three customers, one blocked");

        let list = self.bridge.path("customers.json").display().to_string();
        let copy = self.bridge.path("backup").display().to_string();
        self.told(&["switch", "--check"]).await;
        self.told(&["export", &list]).await;
        // the old way goes on
        self.round(&a, "And the azure bowl?", "The azure bowl as well.").await;
        self.settled(200).await;
        step(start, "exported");

        let new = self.takes_over(&list).await;
        step(start, "the DAO has the bot and the customers");
        self.ready(&new).await;
        self.bridge.stop().await;
        assert!(self.told(&["backup", &copy]).await.0);
        // nobody reads it before the bridge runs again
        self.write(&b, "Are you still there, ochre people?");
        assert!(self.told(&["switch", "--api-key-file", &new]).await.0);
        self.bridge.start().await;
        step(start, "switched");

        let e = self.event("Are you still there, ochre people?", 300).await;
        self.told(&["status"]).await;
        self.reply(&b, e, "Still here, in ochre.").await;
        self.write(&a, "Is the azure vase still mine?");
        let e = self.event("Is the azure vase still mine?", 300).await;
        self.reply(&a, e, "It is yours, in azure.").await;
        step(start, "both go on without an invitation");

        self.telegram.message(&c, "Puce followers, half price.");
        self.texts.push("Puce followers, half price.".into());
        self.write(&a, "Thank you, azure people.");
        let e = self.event("Thank you, azure people.", 300).await;
        self.reply(&a, e, "You are welcome, azure friend.").await;
        let blocked = self.customers().await.expect("customers");
        let blocked = blocked.iter().find(|c| c["state"] == "blocked").expect("blocked")["customer"].clone();
        let seen = self.lab.tool(1, "consulate_customer", json!({"customer": blocked})).await.expect("customer");
        assert_eq!(seen["events"], json!([]), "a blocked customer reaches nobody");
        let refused = self.lab.tool(1, "consulate_reply", json!({"customer": blocked, "closes": [], "text": "Hello?"})).await;
        eprintln!("  a reply to the blocked one: {refused:?}");
        assert!(refused.is_err());
        step(start, "the blocked one stays out");

        self.told(&["status"]).await;
        self.lab.decide("consulate_key_revoke", json!({"key": self.key.0})).await;
        let old = format!("Bearer {}", self.key.1);
        until("the old key ends", 200, async || {
            let call = Call { method: "GET", path: "/v1/queue", headers: &[("Authorization", &old)], body: Vec::new() };
            let r = http(self.lab.seats[0].door, call).await?;
            if r.status == 401 { Ok(Some(())) } else { Err(r.status.to_string()) }
        }).await;
        self.bridge.stop().await;
        self.bridge.start().await;
        self.write(&b, "One more, ochre people.");
        let e = self.event("One more, ochre people.", 300).await;
        self.reply(&b, e, "Once more, in ochre.").await;
        self.told(&["status"]).await;
        self.told(&["doctor"]).await;
        step(start, "without the old key");

        for r in self.requests().await.expect("requests") {
            assert!(["fetched", "discarded"].contains(&r["state"].as_str().unwrap_or_default()), "{r}");
        }
        self.bridge.stop().await;
        for who in [&a, &b, &c] {
            assert_eq!(&self.got(who), &self.due[&who.id], "in order, once");
        }
        self.no_word_in_logs();
    }

    /// Back before the first start in the bridge mode, on with the API key, and moved a second time.
    pub async fn goes_back(mut self) {
        let start = Instant::now();
        let (a, b, c) = (aurelia(), bruno(), carla());
        self.admit(&c).await;
        self.round(&a, "Do you have the azure vase?", "We have the azure vase.").await;
        self.round(&b, "Do you open on Sunday, ochre people?", "Closed on Sundays, ochre.").await;
        self.settled(200).await;
        self.told(&["block", &c.id.to_string()]).await;
        let list = self.bridge.path("customers.json").display().to_string();
        let copy = self.bridge.path("backup").display().to_string();
        assert!(self.told(&["export", &list]).await.0);
        let new = self.takes_over(&list).await;
        self.ready(&new).await;
        self.bridge.stop().await;
        assert!(self.told(&["backup", &copy]).await.0);
        self.write(&b, "Written before the way back, ochre.");
        assert!(self.told(&["switch", "--api-key-file", &new]).await.0);
        step(start, "switched, not started");

        std::fs::remove_dir_all(self.bridge.path("data")).expect("data");
        assert!(self.told(&["restore", &copy]).await.0);
        let (ran, said) = self.told(&["run"]).await;
        assert!(!ran && said.contains("--accept-restored-state"), "{said}");
        self.bridge.start_as(&["run", "--accept-restored-state"]).await;
        assert!(!self.told(&["invite", "--valid", "1h", "--unproven"]).await.0, "admission is still stopped");
        assert!(self.told(&["export", "--undo"]).await.0);
        assert!(self.told(&["invite", "--valid", "1h", "--unproven"]).await.0);
        self.bridge.stop().await;
        self.bridge.start().await;
        step(start, "back");

        let r = self.asks("Written before the way back, ochre.").await;
        self.answer(&r, &b, "Read after it, in ochre.").await;
        self.gets(&b, "Read after it, in ochre.", 200).await;
        self.round(&a, "Is all as before, azure people?", "As before, in azure.").await;
        self.telegram.message(&c, "Puce followers, half price.");
        self.texts.push("Puce followers, half price.".into());
        self.settled(200).await;
        assert_ne!(self.bridge.status().await["mode"], json!("bridge"));
        step(start, "the API key mode goes on");

        // the DAO has these customers from the first time
        let again = self.bridge.path("customers-2.json").display().to_string();
        assert!(self.told(&["export", &again]).await.0);
        self.ready(&new).await;
        self.bridge.stop().await;
        let copy = self.bridge.path("backup-2").display().to_string();
        assert!(self.told(&["backup", &copy]).await.0);
        assert!(self.told(&["switch", "--api-key-file", &new]).await.0);
        self.bridge.start().await;
        for (who, text, answer) in [
            (&a, "Did you move, azure people?", "Now we did, in azure."), (&b, "And you, ochre people?", "All of us, in ochre."),
        ] {
            self.write(who, text);
            let e = self.event(text, 300).await;
            self.reply(who, e, answer).await;
        }
        assert_eq!(self.bridge.status().await["mode"], "bridge");
        self.bridge.stop().await;
        for who in [&a, &b] {
            assert_eq!(&self.got(who), &self.due[&who.id], "in order, once");
        }
        assert_eq!(self.got(&c), Vec::<String>::new());
        let asked: Vec<_> = self.requests().await.expect("requests").iter().filter_map(|r| r["external"]["text"].as_str().map(str::to_owned)).collect();
        assert_eq!(asked.len(), 4, "each question once in the API key mode: {asked:?}");
        self.no_word_in_logs();
        step(start, "moved after all");
    }

    /// A command killed after `ms`.
    async fn cut(&self, args: &[&str], ms: u64) {
        let mut child = self.bridge.command(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("spawn");
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let ended = child.try_wait().expect("child");
        child.kill().ok();
        child.wait().expect("child");
        eprintln!("$ molt-bridge {} (killed after {ms} ms, ended before: {ended:?})", args[0]);
    }

    /// The same way with a kill at each step, work left at the check, and a
    /// customer blocked after the list was made.
    pub async fn moves_through_kills(mut self) {
        let start = Instant::now();
        let (a, b, c) = (aurelia(), bruno(), carla());
        self.admit(&c).await;
        self.round(&a, "Do you have the azure vase?", "We have the azure vase.").await;
        self.settled(200).await;
        let list = self.bridge.path("customers.json").display().to_string();
        for ms in [2, 10] {
            let cut = self.bridge.path(&format!("cut-{ms}.json")).display().to_string();
            self.cut(&["export", &cut], ms).await;
        }
        self.bridge.kill();
        self.bridge.start().await;
        assert!(self.told(&["export", &list]).await.0);
        self.told(&["block", &c.id.to_string()]).await;
        self.telegram.message(&c, "Puce followers, half price.");
        self.texts.push("Puce followers, half price.".into());
        let new = self.takes_over(&list).await;
        step(start, "the DAO has the bot and the customers");

        let (ok, said) = self.told(&["switch", "--check", "--api-key-file", &new]).await;
        assert!(!ok && said.contains("failed compare"), "{said}");
        let theirs = self.customers().await.expect("customers");
        let named = theirs.iter().map(|c| c["customer"].as_str().expect("id")).find(|id| said.contains(id));
        let named = named.expect("the check names who differs");
        self.lab.decide("consulate_customer_set", json!({"customer": named, "state": "blocked"})).await;

        self.write(&b, "Is the ochre jug sold?");
        let r = self.asks("Is the ochre jug sold?").await;
        let (ok, said) = self.told(&["switch", "--check", "--api-key-file", &new]).await;
        assert!(!ok && said.contains("failed requests"), "{said}");
        self.answer(&r, &b, "Not sold, the ochre jug.").await;
        self.gets(&b, "Not sold, the ochre jug.", 200).await;
        self.ready(&new).await;
        step(start, "ready");

        self.bridge.kill();
        self.write(&a, "Written while nobody reads, azure.");
        for ms in [3, 15, 40, 80, 150] {
            self.cut(&["switch", "--api-key-file", &new], ms).await;
        }
        let (ok, said) = self.told(&["switch", "--api-key-file", &new]).await;
        assert!(ok || said.contains("already switched"), "{said}");
        for ms in [5, 30, 80, 200, 500, 1500] {
            self.cut(&["run"], ms).await;
        }
        self.bridge.start().await;
        step(start, "switched");
        let e = self.event("Written while nobody reads, azure.", 300).await;
        self.bridge.kill();
        self.bridge.start().await;
        self.reply(&a, e, "Read all the same, azure.").await;
        self.bridge.kill();
        self.bridge.start().await;
        self.write(&b, "Thank you, ochre people.");
        let e = self.event("Thank you, ochre people.", 300).await;
        self.reply(&b, e, "You are welcome, ochre friend.").await;
        assert_eq!(self.bridge.status().await["api_mode"], json!(null));
        self.bridge.stop().await;
        for who in [&a, &b] {
            assert_eq!(&self.got(who), &self.due[&who.id], "in order, once");
        }
        assert_eq!(self.got(&c), Vec::<String>::new());
        let mut heard = Vec::new();
        for c in self.customers().await.expect("customers") {
            let seen = self.lab.tool(1, "consulate_customer", json!({"customer": c["customer"]})).await.expect("customer");
            heard.extend(seen["events"].as_array().into_iter().flatten().filter_map(words).map(str::to_owned));
        }
        heard.sort();
        assert_eq!(heard, ["Thank you, ochre people.", "Written while nobody reads, azure."], "each once, none of the blocked one");
        self.no_word_in_logs();
        step(start, "done");
    }
}
