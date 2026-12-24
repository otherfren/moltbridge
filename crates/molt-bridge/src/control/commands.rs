//! What the running bridge does for its operator.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config::Config;
use super::log::{self, word};
use super::waits::{Replied, Waits};
use super::check;
use crate::flow::gate::{Gate, Poll};
use crate::store::{
    self, unix_now, Bot, CustomerState, IdempotencyKey, InboxRecord, InboxState, PartMark, Private, Store,
    TelegramId,
};
use crate::{consulate, telegram};

/// Ids a reply lists at most of one kind.
const LISTED: usize = 100;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Status {},
    Invite { seconds: u32 },
    Customers {},
    Block { customer: i64 },
    Unblock { customer: i64 },
    Remove { customer: i64 },
    Resolve { answer: String, arrived: bool },
    Decide { message: String, again: bool },
    NewKey { key: Private },
    NewToken { token: Private },
}

/// All that runs, over one store.
pub(super) struct Bridge {
    pub config: Config,
    pub store: Arc<Store>,
    pub telegram: Arc<telegram::Api>,
    pub door: Arc<consulate::Api>,
    pub gate: Arc<Gate>,
    pub waits: Waits,
    pub started: Instant,
}

/// The reply, or why nothing was done.
type Reply = Result<Value, String>;

fn told(e: store::Error) -> String {
    match e {
        store::Error::Illegal(why) => format!("not possible: {why}"),
        e => e.to_string(),
    }
}

impl Bridge {
    /// Who may use the socket besides root.
    pub fn owner(&self) -> u32 {
        rustix::process::geteuid().as_raw()
    }

    pub async fn answer(self: Arc<Self>, request: Request) -> Value {
        let done = match request {
            Request::Status {} => self.status().map_err(told),
            Request::Invite { seconds } => self.invite(seconds),
            Request::Customers {} => self.customers().map_err(told),
            Request::Block { customer } => self.block(TelegramId(customer)),
            Request::Unblock { customer } => self.unblock(TelegramId(customer)),
            Request::Remove { customer } => self.remove(TelegramId(customer)).map_err(told),
            Request::Resolve { answer, arrived } => self.resolve(&answer, arrived).map_err(told),
            Request::Decide { message, again } => self.decide(&message, again),
            Request::NewKey { key } => self.new_key(key).await,
            Request::NewToken { token } => self.new_token(token).await,
        };
        match done {
            Ok(mut reply) => {
                reply["ok"] = json!(true);
                reply
            }
            Err(why) => json!({"ok": false, "error": why}),
        }
    }

    fn states(&self) -> Result<HashMap<TelegramId, CustomerState>, store::Error> {
        Ok(self.store.customers()?.into_iter().map(|c| (c.user_id, c.state)).collect())
    }

    fn status(&self) -> Result<Value, store::Error> {
        let (inbox, outbox, states) = (self.store.inbox()?, self.store.outbox()?, self.states()?);
        let count = |state| inbox.iter().filter(|m| m.report.is_none() && m.state == state).count();
        let open = inbox.iter().filter(|m| m.state == InboxState::Open).count();
        let reports = inbox.iter().filter(|m| m.report.is_some() && m.state != InboxState::Closed).count();
        let parts = |mark: fn(PartMark) -> bool| outbox.iter().filter(move |o| o.parts.iter().any(|p| mark(p.mark)));
        let failed = || parts(|m| m == PartMark::Failed);
        let undecided: HashSet<TelegramId> =
            inbox.iter().filter(|m| m.state == InboxState::Undecided).map(|m| m.chat_id).collect();
        let doubtful: HashSet<TelegramId> = parts(|m| m == PartMark::Uncertain).map(|o| o.chat_id).collect();

        let mut held: BTreeMap<&str, usize> = BTreeMap::new();
        let customer = |id| match states.get(&id) {
            Some(CustomerState::Blocked) => Some("customer_blocked"),
            Some(CustomerState::Left) => Some("customer_left"),
            _ => None,
        };
        for m in inbox.iter().filter(|m| m.report.is_none() && m.state == InboxState::New) {
            let why = customer(m.chat_id).or(undecided.contains(&m.chat_id).then_some("earlier_message_undecided"));
            why.into_iter().for_each(|why| *held.entry(why).or_default() += 1);
        }
        for o in outbox.iter().filter(|o| o.has_pending()) {
            let why = customer(o.chat_id).or(doubtful.contains(&o.chat_id).then_some("earlier_part_uncertain"));
            why.into_iter().for_each(|why| *held.entry(why).or_default() += 1);
        }

        let now = Instant::now();
        let (telegram, door) = (self.telegram.last_reply(), self.door.last_reply());
        let replied = Replied { telegram: telegram.map(|r| r.0), door: door.map(|r| r.0) };
        let seconds = |until: Instant| until.saturating_duration_since(now).as_secs();
        let mut waits: Vec<Value> = self.waits.current(replied, now).iter()
            .map(|w| json!({"what": w.what, "reason": w.reason, "seconds": seconds(w.until)}))
            .collect();
        let key = self.store.current_door_key()?;
        if let Some(until) = key.and_then(|k| self.gate.refused_until(k.generation, now)) {
            waits.push(json!({"what": "door", "reason": consulate::Error::InvalidKey.to_string(), "seconds": seconds(until)}));
        }

        let last_hour = unix_now() - 3600;
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "up": self.started.elapsed().as_secs(),
            "now": unix_now(),
            "messages": {
                "new": count(InboxState::New),
                "submitting": count(InboxState::Submitting),
                "undecided": count(InboxState::Undecided),
                "open": count(InboxState::Open),
                "closed": count(InboxState::Closed),
            },
            "requests": {
                "open": open,
                "open_limit": self.config.limits.open,
                "last_hour": inbox.iter().filter(|m| m.received_at.is_some_and(|at| at > last_hour)).count(),
                "hour_limit": self.config.limits.per_hour,
                "reports_unfinished": reports,
            },
            "answers": {
                "waiting": parts(|m| m == PartMark::Pending).count(),
                "sending": parts(|m| m == PartMark::Sending).count(),
                "uncertain": parts(|m| m == PartMark::Uncertain).count(),
                "failed": failed().count(),
                "unconfirmed": outbox.iter().filter(|o| o.to_confirm()).count(),
            },
            "uncertain": outbox.iter()
                .filter_map(|o| Some(json!({"answer": o.id, "part": o.uncertain_part()? + 1, "parts": o.parts.len()})))
                .take(LISTED).collect::<Vec<_>>(),
            "failed": failed().rev().take(LISTED).map(|o| &o.id).collect::<Vec<_>>(),
            "untold": self.store.untold()?.into_iter().take(LISTED).collect::<Vec<_>>(),
            "undecided": inbox.iter().filter(|m| m.state == InboxState::Undecided)
                .take(LISTED).map(|m| m.key.as_str()).collect::<Vec<_>>(),
            "unclaimed": self.store.notes()?.iter()
                .take(LISTED).map(|n| json!({"id": n.id, "why": word(n.why)})).collect::<Vec<_>>(),
            "dropped": self.store.dropped()?.iter().map(|d| d.count).sum::<u64>(),
            "held": held,
            "waits": waits,
            "telegram": {"last_contact": telegram.map(|r| r.1)},
            "door": {"last_contact": door.map(|r| r.1)},
        }))
    }

    fn invite(&self, seconds: u32) -> Reply {
        let name = self.store.bot_name().map_err(told)?.ok_or("the bot's name is not known yet")?;
        let (now, expires) = (unix_now(), unix_now() + i64::from(seconds));
        let code = self.store.create_invite(now, expires).map_err(told)?;
        log::info("invited").with("valid_s", seconds).write();
        Ok(json!({"link": format!("https://t.me/{name}?start={}", code.expose()), "expires_at": expires}))
    }

    fn customers(&self) -> Result<Value, store::Error> {
        let (inbox, outbox, dropped) = (self.store.inbox()?, self.store.outbox()?, self.store.dropped()?);
        let one = |c: store::Customer| {
            let theirs = |f: fn(&InboxRecord) -> bool| inbox.iter().filter(move |m| m.chat_id == c.user_id && f(m));
            let uncertain = outbox.iter().filter(|o| o.chat_id == c.user_id && o.uncertain_part().is_some());
            json!({
                "id": c.user_id.0,
                "state": word(c.state),
                "first_name": c.profile.first_name,
                "last_name": c.profile.last_name,
                "username": c.profile.username,
                "waiting": theirs(|m| !matches!(m.state, InboxState::Open | InboxState::Closed)).count(),
                "open": theirs(|m| m.state == InboxState::Open).count(),
                "dropped": dropped.iter().find(|d| d.user_id == c.user_id).map_or(0, |d| d.count),
                "uncertain": uncertain.map(|o| &o.id).collect::<Vec<_>>(),
                "undecided": theirs(|m| m.state == InboxState::Undecided).map(|m| m.key.as_str()).collect::<Vec<_>>(),
            })
        };
        let mut customers = self.store.customers()?;
        customers.sort_by_key(|c| c.user_id.0);
        Ok(json!({"customers": customers.into_iter().map(one).collect::<Vec<_>>()}))
    }

    fn known(&self, id: TelegramId) -> Result<CustomerState, String> {
        self.store.customer(id).map_err(told)?.map(|c| c.state).ok_or("unknown customer".into())
    }

    fn block(&self, id: TelegramId) -> Reply {
        self.known(id)?;
        self.store.set_customer_state(id, CustomerState::Blocked).map_err(told)?;
        log::info("customer_blocked").write();
        Ok(json!({"done": "Blocked. Messages they already sent wait."}))
    }

    fn unblock(&self, id: TelegramId) -> Reply {
        if self.known(id)? != CustomerState::Blocked {
            return Err("this customer is not blocked".into());
        }
        self.store.set_customer_state(id, CustomerState::Active).map_err(told)?;
        log::info("customer_unblocked").write();
        Ok(json!({"done": "Unblocked."}))
    }

    fn remove(&self, id: TelegramId) -> Result<Value, store::Error> {
        if !self.store.drop_unsent(id)? {
            return Err(store::Error::Illegal("the DAO still has to be told of a failed answer"));
        }
        self.store.remove_customer(id)?;
        log::info("customer_removed").write();
        Ok(json!({"done": "Removed, with all that was stored about them."}))
    }

    fn resolve(&self, answer: &str, arrived: bool) -> Result<Value, store::Error> {
        let known = self.store.answer(answer)?.ok_or(store::Error::Unknown("answer"))?;
        if known.uncertain_part().is_none() && !arrived {
            self.store.settle_untold(answer)?;
            log::info("failure_settled").with("answer", answer).write();
            return Ok(json!({"done": "Settled as failed. The DAO is not told."}));
        }
        let part = self.store.resolve_part(answer, arrived)? + 1;
        let outcome = if arrived { "sent" } else { "failed" };
        log::info("resolved").with("answer", answer).with("part", part).with("as", outcome).write();
        Ok(json!({"done": format!("Part {part} counts as {outcome}."), "part": part}))
    }

    fn decide(&self, message: &str, again: bool) -> Reply {
        let found = self.store.inbox().map_err(told)?.into_iter().find(|m| m.key.as_str() == message);
        let m = found.ok_or("unknown message")?;
        if m.state != InboxState::Undecided {
            return Err("this message is not undecided".into());
        }
        let done = if again { self.send_again(&m)? } else { self.close(&m.key)? };
        log::info("decided").with("message", message).with("as", if again { "again" } else { "close" }).write();
        Ok(json!({"done": done}))
    }

    fn send_again(&self, m: &InboxRecord) -> Result<&'static str, String> {
        let current = self.store.current_door_key().map_err(told)?.ok_or("no API key")?;
        self.store.rekey_body(&m.key, current.generation).map_err(told)?;
        // to the door the same key is only a repeat
        let same = m.body.as_ref().is_some_and(|b| b.key_generation == current.generation);
        Ok(if same { "Sent again." } else { "Sent again. The DAO may have it twice." })
    }

    fn close(&self, key: &IdempotencyKey) -> Result<&'static str, String> {
        self.store.close_undecided(key).map_err(told)?;
        Ok("Closed. The customer gets no answer.")
    }

    async fn new_key(&self, key: Private) -> Reply {
        // counted as one of the door's polls, but not held back by them
        let _ = self.gate.poll(Poll::Queue, Instant::now());
        let current = self.store.current_door_key().map_err(told)?;
        if let Some(current) = current.filter(|k| k.secret == key) {
            self.gate.resume();
            let pass = self.gate.enter(current.generation, Instant::now());
            let checked = check::key(&self.door, &key).await;
            match (&checked, pass) {
                (Ok(()), Some(pass)) => pass.accepted(current.generation),
                (Err(consulate::Error::InvalidKey), Some(pass)) => drop(pass.refused(Instant::now())),
                _ => {}
            }
            checked.map_err(|e| e.to_string())?;
            return Ok(json!({"done": "This key is already in use. Calls to the door go on."}));
        }
        check::key(&self.door, &key).await.map_err(|e| e.to_string())?;
        let generation = self.store.add_door_key(&key).map_err(told)?;
        log::info("key_renewed").with("generation", generation).write();
        Ok(json!({"done": "API key checked and stored."}))
    }

    async fn new_token(&self, token: Private) -> Reply {
        let api = telegram::Api::new(self.config.telegram_client()?, token.clone()).map_err(|e| e.to_string())?;
        let (id, name) = check::bot(&api).await?;
        self.store.set_bot(&Bot { id, token: token.clone() }).map_err(told)?;
        self.store.set_bot_name(&name).map_err(told)?;
        self.telegram.set_token(token).map_err(|e| e.to_string())?;
        log::info("token_renewed").write();
        Ok(json!({"done": "Bot token checked and stored."}))
    }
}
