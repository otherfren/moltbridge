//! What the members do for a bot of theirs: seat 1 proposes, seat 0 votes.

use serde_json::{json, Value};

use super::bridge::Bridge;
use super::lab::{until, Lab};

/// The text of an event at the members.
pub fn words(event: &Value) -> Option<&str> {
    event["contents"][0]["external"]["text"].as_str()
}

impl Lab {
    /// The DAO takes bots. The texts are read here as the members do, not as an agent.
    pub async fn takes_bots(&self) {
        for seat in 0..self.seats.len() {
            self.insist(seat, "patch_settings", json!({"consulate_check": false})).await;
        }
        let features = json!({"op": "set_features", "value": "memory block-v2 consulate consulate-bots"});
        self.decide("propose", json!({"surface": "organization", "payload": features})).await;
    }

    /// Votes the bot this bridge runs under `key`, and returns its id.
    pub async fn bot(&self, provider: &str, account: &str, key: &str, bridge: &Bridge) -> String {
        let pk = bridge.say(&["identity"]).await.trim().to_owned();
        self.decide("consulate_bot_create", json!({
            "provider": provider, "account": account, "name": "Desk", "machine": {"key": key, "pk": pk},
        })).await;
        until("bot", 120, async || {
            let all = self.tool(1, "consulate_bots", json!({})).await?;
            let new = all["bots"].as_array().into_iter().flatten().find(|b| b["provider"] == provider && b["account"] == account);
            Ok(new.and_then(|b| b["bot"].as_str()).map(str::to_owned))
        }).await
    }

    /// The code of a new invitation.
    pub async fn invitation(&self, bot: &str) -> String {
        self.decide("consulate_invite_create", json!({"bot": bot})).await;
        let invite = until("invitation", 60, async || {
            let b = self.tool(1, "consulate_bots", json!({})).await?;
            let open = b["invites"].as_array().into_iter().flatten().find(|i| i["to_reveal"] == true);
            Ok(open.and_then(|i| i["invite"].as_str()).map(str::to_owned))
        }).await;
        let r = self.insist(1, "consulate_invite_reveal", json!({"invitation": invite})).await;
        r["secret"].as_str().expect("code").to_owned()
    }

    /// The rows of those who are in.
    pub async fn customers(&self, bot: &str) -> Result<Vec<Value>, String> {
        let l = self.tool(1, "consulate_customers", json!({"bot": bot})).await?;
        Ok(l["rows"].as_array().ok_or("no rows")?.iter().filter(|r| r["pending"] != true).cloned().collect())
    }

    pub async fn customer(&self, id: &str) -> Result<Value, String> {
        self.tool(1, "consulate_customer", json!({"customer": id})).await
    }

    /// The event with this text at the members, once it is there.
    pub async fn asks(&self, customer: &str, text: &str) -> Value {
        until(text, 300, async || {
            let c = self.customer(customer).await?;
            let found = c["events"].as_array().into_iter().flatten().find(|e| words(e) == Some(text));
            Ok(found.cloned())
        }).await
    }

    /// Votes a reply and returns its id; an empty text is none. `files` are paths on the seats' machine.
    pub async fn reply(&self, customer: &str, closes: &[&str], text: &str, files: &[&str]) -> String {
        let old = self.replies(customer).await.expect("replies").len();
        let closes: Vec<Value> = closes.iter().map(|e| json!({"event": e})).collect();
        let mut taken = Vec::new();
        for path in files {
            taken.push(self.insist(1, "external_file_add", json!({"store": "bots", "to": customer, "path": path})).await["file"].clone());
        }
        let text = Some(text).filter(|t| !t.is_empty());
        let draft = json!({"customer": customer, "closes": closes, "text": text, "files": taken});
        self.decide("consulate_reply", draft).await;
        until("reply listed", 60, async || {
            Ok(self.replies(customer).await?.get(old).and_then(|r| r["reply"].as_str()).map(str::to_owned))
        }).await
    }

    pub async fn replies(&self, customer: &str) -> Result<Vec<Value>, String> {
        Ok(self.customer(customer).await?["replies"].as_array().cloned().unwrap_or_default())
    }

    /// Until the members see what `fits` of the reply.
    pub async fn until_reply(&self, what: &str, customer: &str, reply: &str, fits: impl Fn(&Value) -> bool) {
        until(what, 900, async || {
            let r = self.replies(customer).await?.into_iter().find(|r| r["reply"] == reply).ok_or("no such reply")?;
            if fits(&r) { Ok(Some(())) } else { Err(r.to_string()) }
        }).await;
    }

    pub async fn done(&self, customer: &str, reply: &str) {
        self.until_reply("done", customer, reply, |r| r["state"] == "done").await;
    }
}
