//! What the running bridge does for its operator.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use super::config::Config;
use super::log::{self, word};
use super::waits::{Replied, Waits};
use super::{check, storage};
use crate::flow::gate::{Access, Gate, Poll};
use crate::store::{
    self, is_full, unix_now, Bot, CustomerState, InboxState, Keys, PartMark, Private, Removal, Store, TelegramId, Unfinished,
};
use crate::consulate::{Protection, Why};
use crate::{consulate, telegram};

/// Ids a reply lists at most of one kind.
const LISTED: usize = 100;
/// `status` and `invite` ask the node again after this.
const NODE_ASKED: Duration = Duration::from_secs(60);
/// The same if it did not say.
const NODE_SILENT: Duration = Duration::from_secs(10);
const NODE_WITHOUT_SPARE: Duration = Duration::from_secs(600);
const RENEWING: &str = "another renewal is running";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Status {},
    Identity {},
    Export { undo: bool },
    Doctor { offline: bool },
    /// With the bot's new key the DAO is asked too.
    SwitchCheck {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Private>,
    },
    Invite {
        seconds: u32,
        #[serde(default)]
        unproven: bool,
    },
    Invites {},
    RevokeInvite { id: Private },
    Customers {},
    Block { customer: i64 },
    Unblock { customer: i64 },
    Remove { customer: i64, discard: bool },
    /// Parts count from 1.
    Resolve { answer: String, part: u32, arrived: bool },
    Settle { answer: String, #[serde(default)] rest: bool },
    Decide { message: String, keys: Keys, again: bool },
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
    /// Telegram has said that the token is this bot's.
    pub checked: watch::Sender<bool>,
    /// One key or token at a time, or an older one could be stored last.
    pub renewing: Mutex<()>,
    pub waits: Waits,
    /// What the node last said of its check, and when.
    pub node: Mutex<Option<(Instant, i64, Protection)>>,
    pub started: Instant,
    pub dropped: AtomicU64,
    pub disk: fn(&Path) -> Option<(u64, u64)>,
    pub storage_state: std::sync::Mutex<storage::State>,
}

/// The reply, or why nothing was done.
type Reply = Result<Value, String>;

fn told(e: store::Error) -> String {
    match e {
        store::Error::Unknown("bot name") => "the bot's name is not known yet".into(),
        store::Error::Unknown("invitation") => "Unknown invitation. It was used, revoked or has expired.".into(),
        store::Error::Illegal(why) => format!("not possible: {why}"),
        e => e.to_string(),
    }
}

pub(super) fn export(store: &Store, undo: bool) -> store::Result<Value> {
    if undo {
        if let Some(count) = store.undo_export()? {
            log::info("export_undone").with("customers", count).write();
        }
        return Ok(json!({"ok": true, "done": "Admission open."}));
    }
    let list = store.export()?;
    log::info("exported").with("customers", list.customers.len()).write();
    Ok(json!({"ok": true, "list": list}))
}

impl Bridge {
    /// Who may use the socket besides root.
    pub fn owner(&self) -> u32 {
        rustix::process::geteuid().as_raw()
    }

    pub async fn answer(self: Arc<Self>, request: Request) -> Value {
        let done = match request {
            Request::Identity {} => {
                self.store.ensure_machine_key().map(|k| json!({"machine_key": k.public()})).map_err(told)
            }
            Request::Export { undo } => return match export(&self.store, undo) {
                Ok(reply) => reply,
                Err(e) => json!({"ok": false, "error": e.to_string(), "operator": e.is_lasting()}),
            },
            Request::Doctor { .. } | Request::SwitchCheck { .. } => return super::doctor::running(&self, request).await,
            Request::Status {} => {
                let (asked, node) = self.node().await;
                self.status(asked, node).map_err(told)
            }
            Request::Invite { seconds, unproven } => {
                if let Ok(Some(_)) = self.store.exported_at() {
                    return json!({"ok": false, "operator": true, "error": store::ADMISSION_STOPPED});
                }
                let (_, node) = self.node().await;
                if !matches!(node, Protection::On { .. }) && !unproven {
                    let temporary = node.temporary();
                    let error = format!("This node: {}. Use --unproven for one invitation.", node.text());
                    return json!({"ok": false, "error": error, "operator": !temporary});
                }
                match self.invite(seconds, node) {
                    Err(store::Error::Export(why)) => return json!({"ok": false, "operator": true, "error": why}),
                    other => other.map_err(told),
                }
            }
            Request::Invites {} => self.invites().map_err(told),
            Request::RevokeInvite { id } => self.revoke_invite(id.expose()).map_err(told),
            Request::Customers {} => self.customers().map_err(told),
            Request::Block { customer } => self.block(TelegramId(customer)),
            Request::Unblock { customer } => self.unblock(TelegramId(customer)),
            Request::Remove { customer, discard } => self.remove(TelegramId(customer), discard).map_err(told),
            Request::Resolve { answer, part, arrived } => self.resolve(&answer, part, arrived).map_err(told),
            Request::Settle { answer, .. } => self.settle(&answer).map_err(told),
            Request::Decide { message, keys, again } => self.decide(&message, keys, again).map_err(told),
            Request::NewKey { key } => match self.renewing.try_lock() {
                Ok(_alone) => self.new_key(key).await,
                Err(_) => Err(RENEWING.into()),
            },
            Request::NewToken { token } => match self.renewing.try_lock() {
                Ok(_alone) => self.new_token(token).await,
                Err(_) => Err(RENEWING.into()),
            },
        };
        match done {
            Ok(mut reply) => {
                reply["ok"] = json!(true);
                reply
            }
            Err(why) => json!({"ok": false, "error": why}),
        }
    }

    pub(super) fn storage(&self) -> storage::Storage {
        use storage::State::*;
        let dir = &self.config.data_dir;
        let mut state = self.storage_state.lock().expect("storage state");
        let s = storage::current(&self.config, self.store.payload(), (self.disk)(dir), *state);
        if *state != s.state {
            *state = s.state;
            let line = match s.state {
                Ok => log::info("storage_ok"),
                Warning => log::warn("storage_warning"),
                Paused(reason) => log::alert("storage_paused").with("reason", word(reason)),
            };
            let free = s.disk_free.map_or_else(|| "unknown".into(), |n| n.to_string());
            line.with("used", s.used).with("free", free).write();
        }
        s
    }

    /// Read for the operator alone: no message waits for it or depends on it.
    pub(super) async fn node(&self) -> (i64, Protection) {
        let mut last = self.node.lock().await;
        let keep = |p: &Protection| if matches!(p, Protection::Unknown(_)) { NODE_SILENT } else { NODE_ASKED };
        if let Some((_, asked, p)) = last.as_ref().filter(|(at, _, p)| at.elapsed() < keep(p)) {
            return (*asked, *p);
        }
        let Some(said) = self.ask_node().await else {
            if let Some((at, asked, p)) = *last {
                if at.elapsed() < NODE_WITHOUT_SPARE {
                    return (asked, p);
                }
            }
            return (unix_now(), Protection::Unknown(Why::RateLimited));
        };
        let asked = unix_now();
        *last = Some((Instant::now(), asked, said));
        (asked, said)
    }

    /// None only when the poll would take a place needed for delivery.
    async fn ask_node(&self) -> Option<Protection> {
        let Ok(Some(key)) = self.store.current_door_key() else { return Some(Protection::Unknown(Why::InvalidKey)) };
        if self.gate.access(key.generation, Instant::now()) != Access::Free {
            return Some(Protection::Unknown(Why::InvalidKey));
        }
        if !self.gate.spare(Instant::now()) {
            return None;
        }
        // its own client: a reply to this ends no wait of the others
        Some(match self.config.door_client() {
            Ok(http) => consulate::Api::new(http).protection(&key.secret).await,
            Err(_) => Protection::Unknown(Why::Unreachable),
        })
    }

    fn status(&self, asked: i64, node: Protection) -> Result<Value, store::Error> {
        let all = self.store.overview()?;
        let (inbox, outbox) = (&all.inbox, &all.outbox);
        let states: HashMap<TelegramId, CustomerState> = all.customers.iter().map(|(c, _)| (c.user_id, c.state)).collect();
        let key = self.store.current_door_key()?.map_or(0, |k| k.generation);
        let count = |state| all.totals.count(state);
        let open = inbox.iter().filter(|m| m.state == InboxState::Open).count();
        let parts = |mark: fn(PartMark) -> bool| outbox.iter().filter(move |o| o.parts.iter().any(|p| mark(p.mark)));
        let failed = &all.totals.failed;
        let undecided: HashSet<TelegramId> =
            inbox.iter().filter(|m| m.state == InboxState::Undecided).map(|m| m.chat_id).collect();
        let doubtful: HashSet<TelegramId> = parts(|m| m == PartMark::Uncertain).map(|o| o.chat_id).collect();

        let mut held: BTreeMap<&str, usize> = BTreeMap::new();
        let customer = |id| match states.get(&id) {
            Some(CustomerState::Blocked) => Some("customer_blocked"),
            Some(CustomerState::Left) => Some("customer_left"),
            _ => None,
        };
        for (&chat, &n) in &all.waiting {
            let why = customer(chat).or(undecided.contains(&chat).then_some("earlier_message_undecided"));
            why.into_iter().for_each(|why| *held.entry(why).or_default() += n);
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
        if let Some(until) = self.gate.refused_until(key, now) {
            waits.push(json!({"what": "door", "reason": consulate::Error::InvalidKey.to_string(), "seconds": seconds(until)}));
        }

        // possibly taken, so it is repeated until the door says what became of it
        let on_the_way = |m: &&Unfinished| {
            m.state == InboxState::Submitting && m.maybe_taken
                && states.get(&m.chat_id) == Some(&CustomerState::Blocked)
        };
        let shelf = self.store.shelf()?;
        let time = unix_now();
        let last_hour = time - 3600;
        let oldest = inbox.iter()
            .filter(|m| m.report.is_none() && matches!(m.state, InboxState::Submitting | InboxState::Undecided))
            .map(|m| m.edit_date.unwrap_or(m.date)).chain(all.oldest).min();
        let mut report = node.json();
        report["asked_at"] = json!(asked);
        let warn = !states.is_empty() && !matches!(node, Protection::On { .. });
        Ok(json!({
            "node": report,
            "warnings": if warn { json!(["unproven"]) } else { json!([]) },
            "version": env!("CARGO_PKG_VERSION"),
            "up": self.started.elapsed().as_secs(),
            "now": time,
            "exported_at": self.store.exported_at()?,
            "storage": self.storage(),
            "dropped_since_start": self.dropped.load(Ordering::Relaxed),
            "messages": {
                "oldest_waiting_s": oldest.map(|at| time.saturating_sub(at).max(0)),
                "new": count(InboxState::New),
                "submitting": count(InboxState::Submitting),
                "undecided": count(InboxState::Undecided),
                "open": count(InboxState::Open),
                "closed": count(InboxState::Closed),
            },
            "requests": {
                "open": open,
                "open_limit": self.config.limits.open,
                "last_hour": inbox.iter().filter_map(|m| m.received_at)
                    .chain(all.totals.received.values().map(|&(_, at)| at)).filter(|&at| at > last_hour).count(),
                "hour_limit": self.config.limits.per_hour,
                "reports_unfinished": all.reports,
            },
            "answers": {
                "waiting": parts(|m| m == PartMark::Pending).count(),
                "sending": parts(|m| m == PartMark::Sending).count(),
                "uncertain": parts(|m| m == PartMark::Uncertain).count(),
                "failed": failed.len(),
                "unconfirmed": outbox.iter().filter(|o| o.to_confirm()).count(),
            },
            "uncertain": outbox.iter()
                .filter_map(|o| Some(json!({"answer": o.id, "part": o.uncertain_part()? + 1, "parts": o.parts.len()})))
                .take(LISTED).collect::<Vec<_>>(),
            "failed": failed.values().rev().take(LISTED).map(|o| &o.id).collect::<Vec<_>>(),
            "untold": all.untold().take(LISTED).map(|o| &o.id).collect::<Vec<_>>(),
            "undecided": inbox.iter()
                .filter_map(|m| Some(json!({"message": m.key.as_str(), "keys": m.undecided_keys(key)?})))
                .take(LISTED).collect::<Vec<_>>(),
            "shelf": {"waiting": shelf.len(), "full": is_full(&shelf)},
            "unclaimed": self.store.notes()?.iter()
                .take(LISTED).map(|n| json!({"id": n.id, "why": word(n.why)})).collect::<Vec<_>>(),
            "dropped": all.customers.iter().map(|(_, dropped)| dropped).sum::<u64>(),
            "held": held,
            "blocked_on_the_way": inbox.iter().filter(on_the_way).count(),
            "waits": waits,
            "telegram": {"last_contact": telegram.map(|r| r.1)},
            "door": {"last_contact": door.map(|r| r.1)},
        }))
    }

    fn invite(&self, seconds: u32, node: Protection) -> store::Result<Value> {
        let name = self.store.bot_name()?.ok_or(store::Error::Unknown("bot name"))?;
        let (now, expires) = (unix_now(), unix_now() + i64::from(seconds));
        let (code, id) = self.store.create_invite(now, expires)?;
        let mut line = log::info("invited").with("valid_s", seconds);
        let link = format!("https://t.me/{name}?start={}", code.expose());
        let mut reply = json!({"link": link, "expires_at": expires, "id": id});
        let unproven = match node {
            Protection::On { .. } => None,
            Protection::Off { .. } => Some("off"),
            Protection::Unknown(why) => Some(why.word()),
        };
        if let Some(why) = unproven {
            line = line.with("unproven", why);
            reply["unproven"] = json!(why);
            reply["warning"] = json!(format!("This node: {}.", node.text()));
        }
        line.write();
        Ok(reply)
    }

    fn invites(&self) -> Result<Value, store::Error> {
        let now = unix_now();
        let invites: Vec<_> = self.store.invites(now)?.into_iter()
            .map(|(id, expires_at)| json!({"id": id, "expires_at": expires_at})).collect();
        Ok(json!({"invites": invites, "now": now}))
    }

    fn revoke_invite(&self, id: &str) -> Result<Value, store::Error> {
        self.store.revoke_invite(id)?;
        log::info("invite_revoked").with("id", id).write();
        Ok(json!({"done": "Revoked. The link admits nobody any more."}))
    }

    fn customers(&self) -> Result<Value, store::Error> {
        #[derive(Default)]
        struct Theirs<'a> {
            waiting: usize,
            open: usize,
            undecided: Vec<&'a str>,
            uncertain: Vec<&'a str>,
        }
        let mut all = self.store.overview()?;
        all.customers.sort_by_key(|(c, _)| c.user_id.0);
        let mut theirs: HashMap<TelegramId, Theirs> = HashMap::new();
        for m in &all.inbox {
            let t = theirs.entry(m.chat_id).or_default();
            *(if m.state == InboxState::Open { &mut t.open } else { &mut t.waiting }) += 1;
            if m.state == InboxState::Undecided {
                t.undecided.push(m.key.as_str());
            }
        }
        for o in all.outbox.iter().filter(|o| o.uncertain_part().is_some()) {
            theirs.entry(o.chat_id).or_default().uncertain.push(&o.id);
        }
        let one = |(c, dropped): &(store::Customer, u64)| {
            let t = theirs.remove(&c.user_id).unwrap_or_default();
            json!({
                "id": c.user_id.0,
                "state": word(c.state),
                "first_name": c.profile.first_name,
                "last_name": c.profile.last_name,
                "username": c.profile.username,
                "waiting": t.waiting + all.waiting.get(&c.user_id).copied().unwrap_or_default(),
                "open": t.open,
                "dropped": dropped,
                "uncertain": t.uncertain,
                "undecided": t.undecided,
            })
        };
        Ok(json!({"customers": all.customers.iter().map(one).collect::<Vec<_>>()}))
    }

    fn known(&self, id: TelegramId) -> Result<CustomerState, String> {
        self.store.customer(id).map_err(told)?.map(|c| c.state).ok_or("unknown customer".into())
    }

    fn block(&self, id: TelegramId) -> Reply {
        self.known(id)?;
        self.store.set_customer_state(id, CustomerState::Blocked).map_err(told)?;
        log::info("customer_blocked").write();
        Ok(json!({"done": "Blocked. What they sent waits, but a message already on its way to the DAO still goes."}))
    }

    fn unblock(&self, id: TelegramId) -> Reply {
        if self.known(id)? != CustomerState::Blocked {
            return Err("this customer is not blocked".into());
        }
        self.store.set_customer_state(id, CustomerState::Active).map_err(told)?;
        log::info("customer_unblocked").write();
        Ok(json!({"done": "Unblocked."}))
    }

    fn remove(&self, id: TelegramId, discard: bool) -> Result<Value, store::Error> {
        let Removal { removed, messages, answers } = self.store.remove(id, discard)?;
        let event = if removed { "customer_removed" } else { "customer_discarded" };
        log::info(event).with("messages", messages).with("answers", answers).write();
        let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let discarded = format!("Discarded {} and {}.", count(messages, "message"), count(answers, "answer"));
        let done = match (removed, messages + answers) {
            (true, 0) => "Removed, with all that was stored about them.".into(),
            (true, _) => format!("{discarded} Removed, with all that was stored about them."),
            (false, _) => format!("{discarded} The DAO is told first: remove them again after that."),
        };
        Ok(json!({"done": done, "removed": removed, "discarded": {"messages": messages, "answers": answers}}))
    }

    fn resolve(&self, answer: &str, part: u32, arrived: bool) -> Result<Value, store::Error> {
        // 0 is no part
        self.store.resolve(answer, (part as usize).wrapping_sub(1), arrived)?;
        let outcome = if arrived { "sent" } else { "failed" };
        log::info("resolved").with("answer", answer).with("part", part).with("as", outcome).write();
        Ok(json!({"done": format!("Part {part} counts as {outcome}."), "part": part}))
    }

    fn settle(&self, answer: &str) -> Result<Value, store::Error> {
        self.store.settle_untold(answer)?;
        log::info("failure_settled").with("answer", answer).write();
        Ok(json!({"done": "Settled. The DAO is not told."}))
    }

    fn decide(&self, message: &str, keys: Keys, again: bool) -> Result<Value, store::Error> {
        self.store.decide(message, keys, again)?;
        log::info("decided").with("message", message).with("keys", keys).with("as", if again { "again" } else { "close" }).write();
        Ok(json!({"done": match again {
            // to the door the same key is only a repeat
            true if keys.sent == keys.next => "It will be sent again.",
            true => "It will be sent again. The DAO may get it twice.",
            false => "Closed. The customer gets no answer.",
        }}))
    }

    pub(super) async fn check_current(&self, key: &store::DoorKey) -> Result<&'static str, consulate::Error> {
        let pass = self.gate.enter(key.generation, Instant::now()).ok_or(consulate::Error::InvalidKey)?;
        let _ = self.gate.poll(Poll::Queue, Instant::now());
        let checked = check::key(&self.door, &key.secret).await;
        match &checked {
            Ok(_) => pass.accepted(key.generation),
            Err(consulate::Error::InvalidKey) => { pass.refused(Instant::now()); }
            _ => {}
        }
        checked
    }

    async fn new_key(&self, key: Private) -> Reply {
        let current = self.store.current_door_key().map_err(told)?;
        if let Some(current) = current.filter(|k| k.secret == key) {
            self.gate.resume();
            self.check_current(&current).await.map_err(|e| e.to_string())?;
            return Ok(json!({"done": "This key is already in use. Calls to the door go on."}));
        }
        let _ = self.gate.poll(Poll::Queue, Instant::now());
        check::key(&self.door, &key).await.map_err(|e| e.to_string())?;
        let current_dead = check::current_is_dead(&self.door, &self.store, &key).await.map_err(told)?;
        let generation = self.store.renew_door_key(&key, current_dead).map_err(told)?;
        log::info("key_renewed").with("generation", generation).write();
        Ok(json!({"done": "API key checked and stored."}))
    }

    async fn new_token(&self, token: Private) -> Reply {
        let api = telegram::Api::new(self.config.telegram_client()?, token.clone()).map_err(|e| e.to_string())?;
        let (id, name) = check::bot(&api).await.map_err(|e| e.text)?;
        self.store.renew_bot(&Bot { id, token: token.clone() }, &name).map_err(told)?;
        self.telegram.set_token(token).map_err(|e| e.to_string())?;
        // ends the check at the start, whatever it waits for
        self.checked.send_replace(true);
        log::info("token_renewed").write();
        Ok(json!({"done": "Bot token checked and stored."}))
    }
}
