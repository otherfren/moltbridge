//! The service in the bridge mode, what it does for its operator, and the switch to it.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::watch;

use super::commands::Request;
use super::config::Config;
use super::marker::{Marker, Standing};
use super::{log, run, socket, storage, Done, Fail};
use crate::bridge::{self, BotState, Dao, Step};
use crate::flow::bridge::{Connector, Event, Halt, Pace, Rounds};
use crate::flow::unless;
use crate::store::{self, unix_now, Private, Store};
use crate::{email, telegram};

/// Why a messenger does not say whose the credential is.
pub(super) struct Away {
    error: String,
    /// What it asks for before the next question.
    wait: Option<Duration>,
}

/// What a run needs of a messenger besides the way out.
pub(super) trait Runs: Connector + Send + Sync + Sized + 'static {
    /// The account the credential is for, compared with the voted one before anything is read or sent.
    async fn account(&self) -> Result<String, Away>;
    /// Reads what customers write, until `stop`. For a messenger that only sends the check of the account is all.
    async fn intake(m: &Arc<Machine<Self>>, mut stop: watch::Receiver<bool>) -> Result<(), store::Error> {
        m.known(&mut stop).await.map(|_| ())
    }
    /// Whether `new` is a credential of `account`.
    fn check_credential(config: &Config, account: &str, new: &Private) -> impl Future<Output = Done<()>> + Send;
    fn set_credential(&self, new: Private) -> Done<()>;
    /// Since when nothing gets through on the way out, and why.
    fn trouble(&self) -> Option<(Duration, String)> {
        None
    }
    fn certificate_end(&self) -> Option<i64> { None }

    /// Calls from outside that were refused, by reason, where the messenger calls the bridge.
    fn refused_calls(&self) -> Option<Value> {
        None
    }
}

impl Runs for email::Connector {
    /// The login names no account: the address is what the operator set.
    async fn account(&self) -> Result<String, Away> {
        Ok(self.address().to_owned())
    }

    async fn check_credential(config: &Config, account: &str, new: &Private) -> Done<()> {
        password_checked(config, account, new).await
    }

    fn set_credential(&self, new: Private) -> Done<()> {
        self.set_password(new);
        Ok(())
    }

    fn trouble(&self) -> Option<(Duration, String)> {
        email::Connector::trouble(self).map(|(since, fault)| (since, fault.to_string()))
    }
}

impl Runs for telegram::Api {
    async fn account(&self) -> Result<String, Away> {
        self.get_me().await.map(|me| me.id.0.to_string()).map_err(|error| Away {
            wait: if let telegram::Error::RetryAfter(told) = error { Some(told) } else { None },
            error: error.to_string(),
        })
    }

    async fn intake(m: &Arc<Machine<Self>>, stop: watch::Receiver<bool>) -> Result<(), store::Error> {
        m.updates(stop, telegram::Pace::default()).await
    }

    async fn check_credential(config: &Config, account: &str, new: &Private) -> Done<()> {
        token_checked(config, account, new).await
    }

    fn set_credential(&self, new: Private) -> Done<()> {
        self.set_token(new).map_err(|e| Fail::new(e.to_string()))
    }
}

/// All that runs in the bridge mode, over one store.
pub(super) struct Machine<M> {
    config: Config,
    store: Arc<Store>,
    messenger: Arc<M>,
    dao: bridge::Api,
    started: Instant,
    /// Why the last round ended early, while that still holds.
    halted: std::sync::Mutex<Option<String>>,
    /// Since when reading the messenger fails, and the last error.
    reading: std::sync::Mutex<Option<(Instant, String)>>,
    /// The messenger said that the credential is this bot's: nothing is read or sent before.
    checked: watch::Sender<bool>,
    /// What the API key mode left is gone, or a run went on beside it before: nothing is read or told before.
    cleared: watch::Sender<bool>,
    disk: fn(&std::path::Path) -> Option<(u64, u64)>,
    storage_state: std::sync::Mutex<storage::State>,
}

fn now() -> u64 {
    unix_now().max(0) as u64
}

/// Runs the bot with the messenger its row names, until the bridge is told to stop.
pub(super) async fn start(config: Config, store: Store, marker: Marker, signals: &mut run::Signals) -> Done<()> {
    let provider = store.bridge()?.row.provider;
    same_messenger(&config, &provider)?;
    let store = Arc::new(store);
    match provider.as_str() {
        "telegram" => serve(Arc::new(on_telegram(config, store)?), marker, signals).await,
        "email" => serve(Arc::new(on_email(config, store)?), marker, signals).await,
        "teams" => {
            let bot = super::teams::Bot::new(&config, store.clone()).await?;
            serve(Arc::new(machine(config, store, bot)?), marker, signals).await
        }
        _ => Err(Fail::operator(format!("This version cannot run a bot for {provider}."))),
    }
}

/// A section for one messenger beside the bot of another is a mistake, and a secret could go to the wrong one.
fn same_messenger(config: &Config, provider: &str) -> Done<()> {
    let other = |here: bool, name| here && provider != name;
    if other(config.email.is_some(), "email") || other(config.teams.is_some(), "teams") {
        return Err(Fail::operator("The config is for another messenger than the stored bot."));
    }
    Ok(())
}

fn on_email(config: Config, store: Arc<Store>) -> Done<Machine<email::Connector>> {
    let wrong = |e| Fail::operator(format!("config: {e}"));
    let settings = super::email::section(&config)?.settings.clone();
    let mailer = config.mailer(store.bridge_access()?.credential).map_err(wrong)?;
    log::warn("trial").with("why", super::email::UNTRIED).write();
    let connector = email::Connector::new(store.clone(), settings, mailer);
    machine(config, store, connector)
}

fn on_telegram(config: Config, store: Arc<Store>) -> Done<Machine<telegram::Api>> {
    let telegram = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, store.bridge_access()?.credential);
    machine(config, store, telegram.map_err(|e| Fail::new(e.to_string()))?)
}

fn machine<M>(config: Config, store: Arc<Store>, messenger: M) -> Done<Machine<M>> {
    Ok(Machine {
        messenger: Arc::new(messenger),
        dao: bridge::Api::new(config.door_client().map_err(Fail::operator)?, store.bridge_access()?.key),
        store,
        started: Instant::now(),
        halted: Default::default(),
        reading: Default::default(),
        checked: watch::channel(false).0,
        cleared: watch::channel(false).0,
        disk: storage::disk,
        storage_state: Default::default(),
        config,
    })
}

async fn serve<M: Runs>(m: Arc<Machine<M>>, marker: Marker, signals: &mut run::Signals) -> Done<()> {
    if signals.asked_by_now().await {
        log::info("stopped").write();
        return Ok(());
    }
    let socket = socket::Socket::bind(&m.config.socket).await?;
    m.storage();
    log::info("ready").with("version", env!("CARGO_PKG_VERSION")).with("mode", "bridge").write();

    let (stop, stopped) = watch::channel(false);
    let handler = m.clone();
    let owner = rustix::process::geteuid().as_raw();
    let mut all = std::pin::pin!(async {
        tokio::try_join!(
            async { M::intake(&m, stopped.clone()).await.map_err(Fail::from) },
            m.rounds(stopped.clone()),
            m.leftovers(stopped.clone()),
            async { marker.follow(&m.store, stopped.clone()).await.map_err(Fail::from) },
            async { socket.serve(owner, stopped.clone(), move |r| handler.clone().answer(r)).await.map_err(Fail::from) },
        )
        .map(|_| ())
    });
    let ended = tokio::select! {
        ended = &mut all => ended,
        () = signals.ended() => {
            log::info("stopping").write();
            stop.send_replace(true);
            match tokio::time::timeout(Duration::from_secs(40), &mut all).await {
                Ok(ended) => ended,
                Err(_) => Err(Fail::new("not stopped in time")),
            }
        }
    };
    ended?;
    marker.update(&m.store)?;
    log::info("stopped").write();
    Ok(())
}

impl Machine<telegram::Api> {
    async fn updates(&self, mut stop: watch::Receiver<bool>, pace: telegram::Pace) -> Result<(), store::Error> {
        if !self.known(&mut stop).await? { return Ok(()); }
        // who writes is judged by the DAO's list as this run read it, and only while this is the bot's machine
        let poller = telegram::Poller::new(self.messenger.clone(), self.store.clone(), pace);
        poller.run(stop, || self.store.listed() && self.storage().reason.is_none(), |e| {
            log::updates(&e).write();
            match e {
                telegram::Event::Failed { error, .. } => self.read(Some(error.to_string())),
                telegram::Event::Stuck { .. } => self.read(Some("telegram: unreadable updates".into())),
                telegram::Event::Batch { .. } | telegram::Event::Back => self.read(None),
            }
        }).await
    }
}

impl<M: Runs> Machine<M> {
    pub(super) fn messenger(&self) -> &M {
        &self.messenger
    }

    pub(super) fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Nothing is read or sent before the messenger has said that the credential is this bot's. False: told to stop.
    pub(super) async fn known(&self, stop: &mut watch::Receiver<bool>) -> Result<bool, store::Error> {
        let account = self.store.bridge()?.row.account;
        let mut pause = Duration::from_secs(1);
        loop {
            let Some(told) = unless(stop, self.messenger.account()).await else { return Ok(false) };
            match told {
                Ok(told) if told == account => break,
                Ok(_) => return Err(store::Error::OtherBot),
                Err(Away { error, wait }) => {
                    if let Some(told) = wait { pause = told.min(Duration::from_secs(3600)); }
                    log::warn("bot_not_checked").with("error", &error).with("retry_s", pause.as_secs()).write();
                    self.read(Some(error));
                }
            }
            if unless(stop, tokio::time::sleep(pause)).await.is_none() { return Ok(false); }
            pause = (pause * 2).min(Duration::from_secs(60));
        }
        log::info("bot_checked").write();
        self.read(None);
        let mut cleared = self.cleared.subscribe();
        if !matches!(unless(stop, cleared.wait_for(|c| *c)).await, Some(Ok(_))) { return Ok(false); }
        self.checked.send_replace(true);
        Ok(true)
    }

    /// While it is paused nothing is read; what is owed to the DAO and its replies go on.
    pub(super) fn storage(&self) -> storage::Storage {
        storage::watched(&self.config, self.store.payload(), self.disk, &self.storage_state)
    }

    /// Reading the messenger failed with `error`, or works again.
    pub(super) fn read(&self, error: Option<String>) {
        let mut reading = self.reading.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let since = reading.as_ref().map_or_else(Instant::now, |(since, _)| *since);
        *reading = error.map(|error| (since, error));
    }

    /// The first run after `switch`: once the DAO names this machine for the bot under the new key, what the
    /// API key mode left goes in one commit. Until then no update is read and nothing is told.
    async fn leftovers(&self, mut stop: watch::Receiver<bool>) -> Done<()> {
        let b = self.store.bridge()?;
        let Some(left) = b.leftovers else {
            self.cleared.send_replace(true);
            return Ok(());
        };
        if left.kept { self.cleared.send_replace(true); }
        let mut pause = Duration::from_secs(1);
        loop {
            let Some(bots) = unless(&mut stop, self.dao.bots()).await else { return Ok(()) };
            match bots {
                Ok(told) if told.rid != b.rid => return Err(Fail::operator("Another DAO answers at the door.")),
                Ok(told) if told.bots.iter().any(|r| r.bot == b.row.bot && r.pk == b.row.pk) => break,
                Ok(_) => log::warn("api_mode_waits").with("why", "the DAO does not name this machine").write(),
                Err(error) => log::warn("api_mode_waits").with("error", &error).write(),
            }
            if unless(&mut stop, tokio::time::sleep(pause)).await.is_none() { return Ok(()); }
            pause = (pause * 2).min(Duration::from_secs(60));
        }
        let store = self.store.clone();
        let removed = tokio::task::spawn_blocking(move || store.end_api_mode()).await.map_err(|e| Fail::new(e.to_string()))??;
        if removed {
            log::info("api_mode_ended").write();
        } else if !left.kept {
            log::warn("api_mode_kept").with("why", "work left in its tables").write();
        }
        self.cleared.send_replace(true);
        Ok(())
    }

    async fn rounds(&self, mut stop: watch::Receiver<bool>) -> Done<()> {
        let ended = |halt| match halt {
            Halt::Store(e) => Fail::from(e),
            Halt::OtherDao => Fail::operator("Another DAO answers at the door."),
            Halt::Former => Fail::operator("Another machine runs the bot, and this one's API key is no longer valid."),
            halt => Fail::operator(halt.to_string()),
        };
        let mut checked = self.checked.subscribe();
        if !matches!(unless(&mut stop, checked.wait_for(|c| *c)).await, Some(Ok(_))) { return Ok(()); }
        let mut rounds = Rounds::new(&self.dao, &*self.messenger, &self.store).map_err(ended)?;
        let report = |e: Event| {
            let mut halted = self.halted.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match e {
                Event::Stuck { what, id, refusal } => {
                    log::warn("refused").with("what", what).with("id", id).with("word", refusal).write();
                }
                Event::Odd { what, why } => log::warn("not_taken").with("what", what).with("why", why).write(),
                Event::Part { action, part, result } => {
                    log::info("part").with("reply", action).with("part", part + 1).with("result", result).write();
                }
                Event::Halted { why, pause } => {
                    log::warn("dao_wait").with("error", &why).with("retry_s", pause.as_secs()).write();
                    *halted = Some(why);
                }
                Event::Waits { why: Some(why) } => log::warn("nothing_leaves").with("why", why).write(),
                Event::Waits { why: None } => log::info("replies_leave_again").write(),
                Event::Resumed => {
                    log::info("dao_back").write();
                    *halted = None;
                }
            }
        };
        rounds.run(stop, Pace::default(), now, report).await.map_err(ended)
    }

    pub async fn answer(self: Arc<Self>, request: Request) -> Value {
        let done = match request {
            Request::Identity {} => self.store.ensure_machine_key().map(|k| json!({"machine_key": k.public()})),
            Request::Status {} => self.status(),
            // parts count from 1 for the operator
            Request::Resolve { part: 0, .. } => Err(store::Error::Illegal("parts count from 1")),
            Request::Resolve { answer, part, arrived } => {
                let part = part - 1;
                let step = if arrived {
                    Step::Accepted { part, reference: "operator".into() }
                } else {
                    Step::Refused { part, reason: Private::new("operator") }
                };
                self.store.resolve_delivery(&answer, step, now()).map(|()| json!({"done": "Noted."}))
            }
            // the second word ends a reply at rest and nothing else, whatever became of it meanwhile
            Request::Settle { answer, rest: true } => match self.store.delivery_rest(&answer) {
                Ok((sent, refused, all)) if sent + refused == all => {
                    return json!({"ok": false, "operator": true, "error": rest_line(&answer, sent, refused, all)});
                }
                Ok(_) => self.store.end_rest(&answer, now()).map(|()| {
                    log::info("reply_ended").with("reply", &answer).write();
                    json!({"done": "Ended."})
                }),
                Err(e) => Err(e),
            },
            Request::Settle { answer, rest: false } => match self.store.said_ended_report(&answer) {
                Ok(Some(report)) => return self.end(report).await,
                Ok(None) => match self.store.drop_delivery(&answer) {
                    // not stopped for the operator: it may be one that waits
                    Err(store::Error::Illegal(_)) => match self.store.delivery_rest(&answer) {
                        Ok((sent, refused, all)) => {
                            return json!({"ok": false, "operator": true, "error": rest_line(&answer, sent, refused, all)});
                        }
                        Err(e) => Err(e),
                    },
                    done => done.map(|()| json!({"done": "Ended."})),
                },
                Err(e) => Err(e),
            },
            Request::NewToken { token } => return told(self.new_token(token).await),
            Request::NewKey { key } => return told(self.new_key(key).await),
            Request::SwitchCheck { .. } => {
                let checks = json!([{"check": "store", "result": "failed", "detail": "already switched"}]);
                return json!({"ok": false, "operator": true, "checks": checks});
            }
            Request::Doctor { offline } => return super::doctor::bridge_running(&self.config, &self.store, offline).await,
            Request::Reachable { customer } => self.store.reachable(&customer, now()).map(|()| json!({"done": "Noted. The DAO is told."})),
            Request::AskMailKey { .. } | Request::TakeMailKey { .. } | Request::MailKey {} => {
                return told(super::mailkey::act(&self.store, &request));
            }
            _ => return json!({"ok": false, "operator": true, "error": "not in the bridge mode"}),
        };
        match done {
            Ok(mut reply) => {
                reply["ok"] = json!(true);
                reply
            }
            Err(store::Error::Illegal(why)) => json!({"ok": false, "operator": true, "error": format!("not possible: {why}")}),
            Err(e) => json!({"ok": false, "error": e.to_string(), "operator": e.is_lasting()}),
        }
    }

    /// The operator's end of a reply with no delivery here: told once, now. Nothing is kept; a failure is tried again by hand.
    async fn end(&self, report: bridge::Report) -> Value {
        use bridge::{Dao, ReportResult, Signed};
        let failed = |why: String| json!({"ok": false, "operator": true, "error": why});
        let signed = self.store.bridge().map_err(|e| e.to_string()).and_then(|b| {
            let key = self.store.ensure_machine_key().map_err(|e| e.to_string())?;
            let sig = report.sign_as(&b.row.provider, &b.rid, &key).map_err(String::from)?;
            Ok(bridge::ByMachine { sig, pk: key.public(), said: report.clone() })
        });
        let signed = match signed {
            Ok(signed) => signed,
            Err(why) => return failed(why),
        };
        match self.dao.report(signed).await {
            Ok(told) if told.result != ReportResult::Unknown => {
                self.store.said_ended_told(&report.action);
                json!({"ok": true, "done": "Ended."})
            }
            Ok(_) => failed("Not ended - try again. The DAO did not store it.".into()),
            Err(error) => {
                // as in a round: a key the DAO takes no more ends the reading
                if matches!(error, bridge::Error::Refused(bridge::BridgeRefusal::InvalidKey)) { self.store.unlisted("API key refused"); }
                failed(format!("Not ended - try again. DAO: {error}"))
            }
        }
    }

    async fn new_token(&self, token: Private) -> Done<Value> {
        M::check_credential(&self.config, &self.store.bridge()?.row.account, &token).await?;
        self.store.renew_credential(&super::teams::for_store(&self.config, &token))?;
        self.messenger.set_credential(token)?;
        log::info("token_renewed").write();
        Ok(json!({"ok": true, "done": renewed(&self.store.bridge()?.row.provider)}))
    }

    async fn new_key(&self, key: Private) -> Done<Value> {
        key_checked(&self.config, &self.store.bridge()?, &key).await?;
        self.store.renew_key(&key)?;
        self.dao.set_key(key);
        log::info("key_renewed").write();
        Ok(json!({"ok": true, "done": "API key checked and stored."}))
    }

    fn status(&self) -> store::Result<Value> {
        let b = self.store.bridge()?;
        let due = self.store.due(now(), "")?;
        let (redemptions, contacts, customers) = self.store.backlog()?;
        let halted = self.halted.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let reading = self.reading.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let seen = self.store.seen(now());
        let certificate_end = self.messenger.certificate_end();
        let left = |until: u64| until.saturating_sub(now());
        Ok(json!({
            "mode": "bridge",
            "provider": b.row.provider,
            "up": self.started.elapsed().as_secs(),
            "bot": b.row.bot,
            "state": log::word(b.row.state),
            "dao": halted,
            "machine": seen.unnamed,
            (if b.row.provider == "teams" { "microsoft" } else { "telegram" }):
                reading.map(|(since, error)| json!({"failing": since.elapsed().as_secs(), "error": error})),
            "trial": match b.row.provider.as_str() {
                "teams" => Some(super::teams::trial(&self.config, certificate_end)),
                "email" => Some(super::email::UNTRIED.to_owned()),
                _ => None,
            },
            "one_way": (b.row.provider == "email").then_some(super::email::ONE_WAY),
            "refused_calls": self.messenger.refused_calls(),
            "held": seen.held.iter().map(|(reply, (customer, why, until))| {
                json!({"reply": reply, "customer": customer, "why": why, "seconds": until.map(left)})
            }).collect::<Vec<_>>(),
            "resting": seen.resting.iter().filter(|(_, (_, why))| *why == "limit").map(|(customer, (until, _))| {
                json!({"customer": customer, "seconds": left(*until)})
            }).collect::<Vec<_>>(),
            "waiting": {
                "redemptions": redemptions, "contacts": contacts, "customers": customers,
                "reports": due.owed,
            },
            "stopped": due.stopped.iter().map(|(reply, why)| {
                let customer = due.doubts.iter().find(|(action, _)| action == reply).map(|(_, customer)| customer);
                json!({"reply": reply, "why": why, "customer": customer})
            }).collect::<Vec<_>>(),
            "uncertain": due.uncertain.iter().map(|(reply, part)| {
                // what to look for in the mail server's log
                let id = if b.row.provider == "email" { b.message_id(reply, *part).ok() } else { None };
                json!({"reply": reply, "part": part + 1, "message_id": id})
            }).collect::<Vec<_>>(),
            "seats": due.seats.iter().map(|(reply, have, need)| json!({"reply": reply, "have": have, "need": need})).collect::<Vec<_>>(),
            "conflicts": due.conflicts,
            "storage": self.storage(),
            "files": match b.row.provider.as_str() {
                "teams" => super::show::teams_files(&self.config, self.store.files_max(), certificate_end.is_some()),
                _ if b.whole() => super::show::files_together(),
                _ => super::show::files(self.store.files_max()),
            },
            "later": self.store.deliveries()?.iter().filter(|d| d.next.is_some() && crate::flow::bridge::resting(d, now())).map(|d| {
                json!({"reply": d.action, "seconds": left(d.later), "tries": d.tries})
            }).collect::<Vec<_>>(),
            "sending": {"waits": seen.waits, "last_answer": self.messenger.last_answer().map(|d| d.as_secs()),
                "trouble": self.messenger.trouble().map(|(since, error)| json!({"failing": since.as_secs(), "error": error})),
            },
            "dropped": due.dropped,
            "starts": {"waiting": b.starts().0, "dropped": b.starts().1},
            "blocked": {"waiting": b.blocked().0, "dropped": b.blocked().1},
            "old_key": b.old_key,
            "api_mode": b.leftovers.map(|l| if l.kept { "kept" } else { "there" }),
        }))
    }
}

/// What `settle` says of a reply at rest.
fn rest_line(answer: &str, sent: usize, refused: usize, all: usize) -> String {
    let refused_too = if refused > 0 { format!(", {refused} refused") } else { String::new() };
    if sent + refused == all {
        format!("{sent} of {all} parts sent{refused_too} - only the DAO's answer is missing")
    } else {
        format!("{sent} of {all} parts sent{refused_too} - the rest waits. To end it: settle {answer} --rest")
    }
}

fn told(done: Done<Value>) -> Value {
    done.unwrap_or_else(|e| json!({"ok": false, "operator": e.code == super::OPERATOR, "error": e.text}))
}

/// A token is taken only when the messenger says it is the bot's this bridge runs.
async fn token_checked(config: &Config, account: &str, token: &Private) -> Done<()> {
    let api = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, token.clone());
    let (id, _) = super::check::bot(&api.map_err(|e| Fail::operator(e.to_string()))?).await?;
    if id.to_string() != account { return Err(Fail::operator("This token is another bot's.")); }
    Ok(())
}

/// Whose mailbox the login opens the server does not say; that it takes the login is all there is to check.
/// It goes out only for the address the DAO voted.
async fn password_checked(config: &Config, account: &str, password: &Private) -> Done<()> {
    if super::email::section(config)?.settings.address != account { return Err(Fail::operator(super::email::OTHER_ADDRESS)); }
    let mailer = super::email::asker(config, password)?;
    super::email::answer(mailer.login()).await
}

fn renewed(provider: &str) -> &'static str {
    match provider {
        "email" => "Password checked and stored.",
        "teams" => "Client secret checked and stored. Put its last day into the config, secret_ends.",
        _ => "Bot token checked and stored.",
    }
}

/// A key is taken only when the same DAO, asked with it, names this machine for this bot.
async fn key_checked(config: &Config, b: &crate::store::mode::Bridge, key: &Private) -> Done<()> {
    if crate::store::door_key_id(key.expose()).is_none() { return Err(Fail::operator("This is not an API key.")); }
    let dao = bridge::Api::new(config.door_client().map_err(Fail::operator)?, key.clone());
    if !dao.speaks().await.map_err(refused)? {
        return Err(Fail::operator("This node does not know the bridge mode."));
    }
    let bots = dao.bots().await.map_err(refused)?;
    if bots.rid != b.rid { return Err(Fail::operator("Another DAO answers at the door.")); }
    if !bots.bots.iter().any(|r| r.bot == b.row.bot && r.pk == b.row.pk) {
        return Err(Fail::operator("The DAO does not name this machine for the bot under this key."));
    }
    Ok(())
}

/// `new-token` and `new-key` with the bridge stopped.
pub(super) fn renew(config: &Config, store: &Store, request: &Request) -> Done<Value> {
    let b = store.bridge()?;
    run::unless_ended(async {
        match request {
            Request::NewToken { token } => {
                same_messenger(config, &b.row.provider)?;
                match b.row.provider.as_str() {
                    "email" => password_checked(config, &b.row.account, token).await?,
                    "teams" => super::teams::credential_checked(config, &b.row.account, token).await?,
                    _ => token_checked(config, &b.row.account, token).await?,
                }
                store.renew_credential(&super::teams::for_store(config, token))?;
                let done = if b.row.provider == "teams" && super::teams::section(config)?.secret_ends.is_none() {
                    "Certificate checked and stored."
                } else {
                    renewed(&b.row.provider)
                };
                Ok(json!({"ok": true, "done": done}))
            }
            Request::NewKey { key } => {
                key_checked(config, &b, key).await?;
                store.renew_key(key)?;
                Ok(json!({"ok": true, "done": "API key checked and stored."}))
            }
            _ => Err(Fail::new("no renewal")),
        }
    })?
}

/// `identity` before anything else: the DAO has to name the machine before a bridge can be set up for it.
pub(super) fn first_identity(config: &Config) -> Done<Value> {
    Marker::new(&config.marker_file)?.check_unclaimed(None)?;
    super::setup::make_parent(&config.key_file)?;
    super::setup::make_parent(&config.marker_file)?;
    config.check_places()?;
    if !config.key_file.exists() {
        crate::store::create_key_file(&config.key_file)?;
    }
    let store = Store::create(&config.data_dir, &config.key_file)?;
    Ok(json!({"ok": true, "machine_key": store.ensure_machine_key()?.public()}))
}

fn named(bots: Vec<bridge::BotRow>, provider: &str, account: &str, machine: &str) -> Done<bridge::BotRow> {
    let row = bots.into_iter().find(|b| b.provider == provider && b.account == account && b.pk == machine);
    let row = row.ok_or_else(|| Fail::operator("The DAO does not name this machine for the bot."))?;
    if row.state != BotState::On { return Err(Fail::operator("The bot is not on at the DAO.")); }
    Ok(row)
}

/// What `switch` and its check both read at the DAO: the bot's row for this machine and all its customers.
pub(super) async fn asked(
    dao: &impl bridge::Dao, account: &str, machine: &str,
) -> Done<(String, bridge::BotRow, Vec<bridge::CustomerRow>)> {
    let bots = dao.bots().await.map_err(refused)?;
    let row = named(bots.bots, "telegram", account, machine)?;
    let (mut rows, mut after) = (Vec::new(), String::new());
    loop {
        let page = dao.customers(&row.bot, &after).await.map_err(refused)?;
        rows.extend(page.rows);
        match page.next {
            Some(next) if next > after => after = next,
            Some(_) => return Err(Fail::new("customer page did not advance")),
            None => break,
        }
    }
    Ok((bots.rid, row, rows))
}

pub(super) fn refused(e: bridge::Error) -> Fail {
    use bridge::BridgeRefusal as No;
    match e {
        // nothing to wait for: the members have to vote the bot first
        bridge::Error::Refused(No::NoBridge) => Fail::operator("The DAO names no bot for this key."),
        bridge::Error::Refused(no) if !matches!(no, No::Busy | No::NotSynced | No::RateLimited) => {
            Fail::operator(format!("DAO: {no}"))
        }
        e => Fail::new(e.to_string()),
    }
}

fn finished(marker: &Marker, store: &Store, done: String) -> Done<Value> {
    let claim = marker.lock()?;
    marker.start(store)?;
    drop(claim);
    Ok(json!({"ok": true, "done": done}))
}

/// A new bridge, straight in the bridge mode, for the machine `identity` made.
pub(super) fn setup(
    config: &Config, token_file: Option<&std::path::Path>, key_file: Option<&std::path::Path>, certificate: &super::teams::Files,
) -> Done<Value> {
    let mut store = run::open(config)?.ok_or_else(|| Fail::operator("Run identity first."))?;
    let marker = Marker::new(&config.marker_file)?;
    if store.is_bridge() && store.first_lineage()?.is_some() {
        // a setup that was cut off after it wrote the store ends here
        marker.check_unclaimed(Some(&store))?;
        match store.bridge()?.row.provider.as_str() {
            "teams" => drop(super::teams::section(config)?),
            "email" => return finished(&marker, &store, format!("Setup finished. Bridge mode.\n{}", super::email::next(super::email::section(config)?))),
            _ => {}
        }
        return finished(&marker, &store, "Setup finished. Bridge mode.".into());
    }
    if store.is_bridge() || store.bot()?.is_some() { return Err(Fail::operator("Already set up.")); }
    marker.check_unclaimed(Some(&store))?;
    let machine = store.machine_key()?.ok_or_else(|| Fail::operator("Run identity first."))?.public();
    if config.teams.is_some() { super::teams::section(config)?; }
    let email = config.email.as_ref().map(|_| super::email::section(config)).transpose()?;
    let token = certificate.credential(config, token_file)?;
    let key = super::secret::read("API key", key_file)?;
    if crate::store::door_key_id(key.expose()).is_none() { return Err(Fail::operator("This is not an API key.")); }
    let dao = bridge::Api::new(config.door_client().map_err(Fail::operator)?, key.clone());
    let (name, bots) = run::unless_ended(async {
        let (provider, account, name) = if let Some(t) = &config.teams {
            let account = t.own.account();
            super::teams::credential_checked(config, &account, &token).await?;
            ("teams", account, if t.secret_ends.is_some() { "Client secret" } else { "Certificate" }.to_owned())
        } else if let Some(e) = email {
            ("email", e.settings.address.clone(), "Mailbox password".to_owned())
        } else {
            let telegram = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, token.clone());
            let telegram = telegram.map_err(|e| Fail::new(e.to_string()))?;
            let (id, name) = super::check::bot(&telegram).await?;
            ("telegram", id.to_string(), format!("Bot @{name}"))
        };
        if !dao.speaks().await.map_err(refused)? {
            return Err(Fail::operator("This node does not know the bridge mode."));
        }
        let bots = dao.bots().await.map_err(refused)?;
        let here = |own: bool| bots.bots.iter().any(|b| b.provider == provider && b.pk == machine && (b.account == account) == own);
        if email.is_some() && here(false) && !here(true) {
            return Err(Fail::operator(super::email::OTHER_ADDRESS));
        }
        let row = named(bots.bots, provider, &account, &machine)?;
        // the password goes out only for an address the DAO voted
        if email.is_some() { super::email::sender_checked(config, &token).await?; }
        Ok((name, (bots.rid, row)))
    })??;
    let claim = marker.lock()?;
    Marker::new(&config.marker_file)?.check_unclaimed(Some(&store))?;
    let credential = super::teams::for_store(config, &token).into_owned();
    store.found_bridge(&bots.0, bots.1, crate::store::mode::Access { key, credential })?;
    marker.start(&store)?;
    drop(claim);
    let next = email.map(|e| format!("\n{}", super::email::next(e))).unwrap_or_default();
    Ok(json!({"ok": true, "done": format!("{name} and API key checked and stored. Bridge mode.{next}")}))
}

/// The bot's key at the DAO is a key of its own: the one of the API key mode cannot be it.
pub(super) fn own_key(old: &Private, new: &Private) -> Done<()> {
    let Some(id) = crate::store::door_key_id(new.expose()) else {
        return Err(Fail::operator("This is not an API key."));
    };
    // a renewed key keeps its id
    if crate::store::door_key_id(old.expose()) == Some(id) {
        return Err(Fail::operator("This is the key of the API key mode. The bot needs a new key of its own."));
    }
    Ok(())
}

/// From the API key mode, with the bridge stopped. `key` is the new key the DAO's bot names.
pub(super) fn switch(config: &Config, key_file: Option<&std::path::Path>) -> Done<Value> {
    let mut store = run::open(config)?.ok_or_else(|| Fail::operator("run setup first"))?;
    if store.is_bridge() { return Err(Fail::operator("already switched")); }
    let (Some(bot), Some(old)) = (store.bot()?, store.current_door_key()?) else { return Err(run::unfinished()) };
    let marker = Marker::new(&config.marker_file)?;
    if marker.standing(&store)? != Standing::Current { return Err(run::restored()); }
    let machine = store.machine_key()?.ok_or_else(|| Fail::operator("run identity first"))?.public();
    super::doctor::blocked(config, &store)?;
    let key = super::secret::read("New API key", key_file)?;
    own_key(&old.secret, &key)?;
    let dao = bridge::Api::new(config.door_client().map_err(Fail::operator)?, key.clone());
    let account = bot.id.to_string();
    let customers = store.customers()?;
    let (rid, row, rows) = run::unless_ended(async {
        if !dao.speaks().await.map_err(refused)? {
            return Err(Fail::operator("This node does not know the bridge mode."));
        }
        asked(&dao, &account, &machine).await
    })??;
    super::doctor::same_customers(&row, &account, &customers, &rows).map_err(Fail::operator)?;
    store.begin_bridge(&rid, row, &key, &rows, now().saturating_mul(1000))?;
    marker.update(&store)?;
    log::info("switched").write();
    Ok(json!({"ok": true, "done": "Switched to the bridge mode. Until the first run a backup from before is the way back."}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_counts_what_arrived_and_offers_an_end_only_where_a_part_is_left() {
        assert_eq!(rest_line("r1", 1, 1, 3), "1 of 3 parts sent, 1 refused - the rest waits. To end it: settle r1 --rest");
        assert_eq!(rest_line("r1", 0, 0, 1), "0 of 1 parts sent - the rest waits. To end it: settle r1 --rest");
        assert_eq!(rest_line("r1", 1, 1, 2), "1 of 2 parts sent, 1 refused - only the DAO's answer is missing");
    }

    #[test]
    fn the_old_key_is_refused_by_name() {
        let old = Private::new("mrk_0123456789abcdef_first");
        let e = own_key(&old, &old).expect_err("old key");
        assert!(e.code == super::super::OPERATOR && e.text.contains("new key of its own"));
        assert!(own_key(&old, &Private::new("not a key")).is_err());
        let renewed = own_key(&old, &Private::new("mrk_0123456789abcdef_second")).expect_err("the same key, renewed");
        assert!(renewed.text.contains("new key of its own"));
        own_key(&old, &Private::new("mrk_fedcba9876543210_second")).expect("another key");
    }

    #[tokio::test]
    async fn a_full_disk_stops_the_reading_and_nothing_else() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use crate::bridge::{customer_id, context_id, DeliveryState, Inbound, InboundOp, Incoming, Mark};
        use crate::control::storage::MB;
        use crate::flow::bridge::Calls;
        use crate::store::{create_key_file, mode::Access, Lineage};
        use crate::testing::{dao::FakeDao, dao_http::FakeDaoServer, telegram::{FakeTelegram, BOT_ID, TOKEN}};
        static FREE: AtomicU64 = AtomicU64::new(63 * MB);
        const BOT: &str = "00000000000000aa";
        const KEY: &str = "mrk_0123456789abcdef_first";
        const ANNA: i64 = 7_314_159_265;

        let dir = tempfile::tempdir().expect("directory");
        let (rid, code) = ("a".repeat(64), format!("{:064x}", 0xb0));
        let (t, dao) = (FakeTelegram::start().await, Arc::new(FakeDao::new(&rid, KEY)));
        t.meet(ANNA);
        dao.advance(now());
        let server = FakeDaoServer::start(dao.clone()).await;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!(
            "door = '{}'\ntelegram = '{}'\ntor = 'off'\ndata_dir = '{}/data'\nkey_file = '{}/key'",
            server.origin(), t.origin(), dir.path().display(), dir.path().display(),
        )).expect("config");
        let config = Config::load(&path).expect("load");
        create_key_file(&config.key_file).expect("key");
        let mut store = Store::create(&config.data_dir, &config.key_file).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        dao.bot(BOT, &BOT_ID.to_string(), [3; 32], KEY, &store.ensure_machine_key().expect("identity").public());
        dao.invite(BOT, "0000000000000001", &Private::new(&code), now() + 90_000);
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        store.found_bridge(&rid, row, Access { key: Private::new(KEY), credential: Private::new(TOKEN) }).expect("bridge");
        let mut m = on_telegram(config, Arc::new(store)).unwrap_or_else(|e| panic!("{}", e.text));
        m.disk = |_| Some((FREE.load(Ordering::Relaxed), 1000 * MB));

        // from before: a customer with a reply that waits
        let step = |id: u64, op| m.store.bridge_intake(Mark::Telegram { offset: id as i64 + 1, received_at: 0 }, &[Inbound {
            id: id.to_string(), context: Private::new(ANNA.to_string()), at: id, contact_ms: id * 1000, ops: vec![op],
        }]).expect("intake");
        let rounds = async || {
            let mut r = Rounds::new(&*dao, &*m.messenger, &m.store).expect("rounds");
            let mut calls = Calls { polls: 100, checks: 100, files: 0 };
            r.sync(&mut calls, &mut |_| {}).await.expect("sync");
            for _ in 0..3 {
                r.round(now(), &mut calls, &mut |_| {}).await.expect("round");
            }
        };
        rounds().await;
        step(1, InboundOp::Redeem { code: Private::new(&code), name: Private::new("Aurelia"), username: None });
        rounds().await;
        dao.admit(BOT, &dao.pending(BOT).remove(0));
        dao.advance(600);
        rounds().await;
        step(2, InboundOp::Message(Incoming {
            event: "m:2".into(), edits: None, reply_to: None, at: 2, text: Some(Private::new("Where is my parcel?")),
            omitted: None, file: None,
        }));
        rounds().await;
        let customer = customer_id(BOT, &context_id(&[3; 32], "telegram", &BOT_ID.to_string(), &ANNA.to_string()));
        let id = dao.reply(&customer, "On its way.", now() + 50_000);
        dao.advance(600);

        let until = async |what: &str, done: &dyn Fn() -> bool| {
            for _ in 0..3000 {
                if done() { return; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never: {what}");
        };
        let (stop, stopped) = watch::channel(false);
        m.cleared.send_replace(true);
        let pace = telegram::Pace { storage: Duration::from_millis(10), ..Default::default() };
        let test = async {
            until("the reply", &|| t.sent().iter().any(|s| s.chat_id == ANNA)).await;
            until("its reports", &|| m.store.deliveries().expect("rows").is_empty()).await;
            assert_eq!(dao.action(&id).await.expect("action").state, DeliveryState::Done);
            assert!(t.polls().is_empty() && m.store.listed(), "read on a full disk");
            let status = m.status().expect("status");
            assert_eq!((&status["storage"]["state"], &status["storage"]["reason"]), (&json!("paused"), &json!("disk")));
            FREE.store(500 * MB, Ordering::Relaxed);
            until("reading", &|| !t.polls().is_empty()).await;
            assert_ne!(m.status().expect("status")["storage"]["state"], "paused");
            stop.send_replace(true);
        };
        let (updates, rounds, ()) = tokio::join!(m.updates(stopped.clone(), pace), m.rounds(stopped), test);
        updates.expect("updates");
        assert!(rounds.is_ok());
    }

    #[tokio::test]
    async fn a_reply_ends_only_with_the_word_of_the_dao() {
        use crate::bridge::{BridgeRefusal as No, DeliveryState, Error};
        use crate::flow::bridge::Calls;
        use crate::store::{create_key_file, mode::Access, Lineage};
        use crate::testing::{dao::{Call, FakeDao}, dao_http::FakeDaoServer};
        const BOT: &str = "00000000000000aa";
        const KEY: &str = "mrk_0123456789abcdef_first";

        let dir = tempfile::tempdir().expect("directory");
        let rid = "a".repeat(64);
        let dao = Arc::new(FakeDao::new(&rid, KEY));
        dao.advance(now());
        let server = FakeDaoServer::start(dao.clone()).await;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!(
            "door = '{}'\ntor = 'off'\ndata_dir = '{}/data'\nkey_file = '{}/key'", server.origin(), dir.path().display(), dir.path().display(),
        )).expect("config");
        let config = Config::load(&path).expect("load");
        create_key_file(&config.key_file).expect("key");
        let mut store = Store::create(&config.data_dir, &config.key_file).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        dao.bot_of("email", BOT, "office@example.org", [3; 32], KEY, &store.ensure_machine_key().expect("identity").public());
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        store.found_bridge(&rid, row, Access { key: Private::new(KEY), credential: Private::new("password") }).expect("bridge");
        let anna = dao.list(BOT, "anna@example.net");
        let id = dao.reply(&anna, "On its way.", now() + 50_000);
        dao.said_ended(&id);
        dao.advance(600);
        let m = Arc::new(machine(config, Arc::new(store), Silent::default()).unwrap_or_else(|e| panic!("{}", e.text)));
        let mut r = Rounds::new(&*dao, &*m.messenger, &m.store).expect("rounds");
        let mut calls = Calls { polls: 100, checks: 100, files: 0 };
        r.sync(&mut calls, &mut |_| {}).await.expect("sync");
        r.round(now(), &mut calls, &mut |_| {}).await.expect("round");
        let shown = || m.store.said_ended_known() == std::slice::from_ref(&id);
        let settle = async || m.clone().answer(Request::Settle { answer: id.clone(), rest: false }).await;
        assert!(shown());

        dao.fault_at(Call::Report, Error::Refused(No::NotFound));
        let said = settle().await;
        assert!(said["ok"] == false && said["error"] == "Not ended - try again. DAO: DAO refused the call - not_found", "{said}");
        assert!(shown() && m.status().expect("status")["machine"].is_null());
        dao.no_fault();
        assert_eq!(settle().await["done"], "Ended.");
        assert!(!shown());
        assert_eq!(dao.action(&id).await.expect("action").state, DeliveryState::Cancelled);

        // A refused key invalidates the lists read under it.
        let id = dao.reply(&anna, "And one more.", now() + 50_000);
        dao.said_ended(&id);
        dao.advance(600);
        r.round(now(), &mut calls, &mut |_| {}).await.expect("round");
        assert_eq!(m.store.said_ended_known(), std::slice::from_ref(&id));
        dao.rekey("mrk_fedcba9876543210_second");
        let said = m.clone().answer(Request::Settle { answer: id, rest: false }).await;
        assert!(said["ok"] == false && said["error"].as_str().is_some_and(|e| e.ends_with("invalid_key")), "{said}");
        assert!(m.store.said_ended_known().is_empty() && !m.store.listed());
        assert_eq!(m.status().expect("status")["machine"], "API key refused");
    }

    /// Sends whole replies and reads nothing.
    #[derive(Default)]
    struct Silent(std::sync::Mutex<Vec<String>>);

    impl Connector for Silent {
        type Ready = crate::flow::bridge::Attempt;

        fn ready(&self, a: Self::Ready) -> Result<Self::Ready, crate::flow::bridge::NoSend> { Ok(a) }

        async fn send(&self, a: Self::Ready, _: &crate::flow::bridge::Stopping) -> crate::flow::bridge::Sent {
            self.0.lock().expect("sent").push(a.context.expose().into());
            crate::flow::bridge::Sent::Accepted { reference: "<1@example.org>".into() }
        }
    }

    impl Runs for Silent {
        async fn account(&self) -> Result<String, Away> { Ok("office@example.org".into()) }
        async fn check_credential(_: &Config, _: &str, _: &Private) -> Done<()> { Ok(()) }
        fn set_credential(&self, _: Private) -> Done<()> { Ok(()) }
    }

    #[tokio::test]
    async fn a_bot_without_intake_reads_nothing() {
        use crate::bridge::DeliveryState;
        use crate::store::{create_key_file, mode::Access, Lineage};
        use crate::testing::{dao::FakeDao, dao_http::FakeDaoServer, telegram::FakeTelegram};
        const BOT: &str = "00000000000000aa";
        const KEY: &str = "mrk_0123456789abcdef_first";

        let dir = tempfile::tempdir().expect("directory");
        let rid = "a".repeat(64);
        let (t, dao) = (FakeTelegram::start().await, Arc::new(FakeDao::new(&rid, KEY)));
        dao.advance(now());
        let server = FakeDaoServer::start(dao.clone()).await;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!(
            "door = '{}'\ntelegram = '{}'\ntor = 'off'\ndata_dir = '{}/data'\nkey_file = '{}/key'",
            server.origin(), t.origin(), dir.path().display(), dir.path().display(),
        )).expect("config");
        let config = Config::load(&path).expect("load");
        create_key_file(&config.key_file).expect("key");
        let mut store = Store::create(&config.data_dir, &config.key_file).expect("create");
        store.start_lineage(&Lineage::new().expect("lineage")).expect("start");
        dao.bot_of("email", BOT, "office@example.org", [3; 32], KEY, &store.ensure_machine_key().expect("identity").public());
        let row = dao.bots().await.expect("bots").bots.pop().expect("bot");
        store.found_bridge(&rid, row, Access { key: Private::new(KEY), credential: Private::new("password") }).expect("bridge");
        let anna = dao.list(BOT, "anna@example.net");
        let id = dao.reply(&anna, "On its way.", now() + 50_000);
        dao.advance(600);

        let m = Arc::new(machine(config, Arc::new(store), Silent::default()).unwrap_or_else(|e| panic!("{}", e.text)));
        let (stop, stopped) = watch::channel(false);
        let test = async {
            for _ in 0..3000 {
                if dao.action(&id).await.is_ok_and(|a| a.state == DeliveryState::Done) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            stop.send_replace(true);
        };
        let (read, cleared, rounds, ()) = tokio::join!(
            Silent::intake(&m, stopped.clone()), m.leftovers(stopped.clone()), m.rounds(stopped), test,
        );
        assert!(read.is_ok() && cleared.is_ok() && rounds.is_ok());
        assert_eq!(dao.action(&id).await.expect("action").state, DeliveryState::Done);
        assert_eq!(*m.messenger.0.lock().expect("sent"), ["anna@example.net"]);
        assert!(t.polls().is_empty());
        let status = m.status().expect("status");
        assert_eq!(status["files"], "to customers up to 20 MB, text and files together");
    }
}
