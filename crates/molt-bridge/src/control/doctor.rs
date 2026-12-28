use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::commands::{Bridge, Request};
use super::config::Config;
use super::marker::{Marker, Standing};
use super::{check, run, show, socket, storage, Done, Fail, FAILED, OPERATOR};
use crate::consulate::{self, Protection};
use crate::store::{Bot, Error, IndexCheck, Store};
use crate::telegram;

const SWITCH: &[&str] = &["store", "machine", "customers", "answers", "requests", "dao", "compare"];
const CHECKS: &[&str] = &["config", "paths", "permissions", "store", "storage", "index", "telegram", "door", "protection"];

const BRIDGE: &[&str] = &["config", "paths", "permissions", "store", "telegram", "dao", "files"];
/// The same of a bot that sends mail.
const MAIL: &[&str] = &["config", "paths", "permissions", "store", "trial", "mail server", "signing key", "name", "subject", "closing line", "answers", "failure reports", "mode", "dao", "files"];

const TEAMS: &[&str] = &[
    "config", "paths", "permissions", "store", "trial", "microsoft", "secret", "public address", "guests", "dao", "files",
];

struct Report {
    names: &'static [&'static str],
    code: u8,
    checks: Vec<Value>,
}

impl Report {
    fn new(request: &Request, live: bool) -> Self {
        let names = match request {
            Request::SwitchCheck { .. } => SWITCH,
            _ if live => &CHECKS[3..],
            _ => CHECKS,
        };
        Self { names, code: 0, checks: Vec::new() }
    }

    fn add(&mut self, check: &str, result: &str, detail: &str) {
        let detail = detail.replace(['\n', '\r'], " ");
        self.checks.push(json!({"check": check, "result": result, "detail": detail}));
    }

    fn failed(&mut self, check: &str, e: Fail) {
        self.code = self.code.max(e.code);
        self.add(check, "failed", &e.text);
    }

    fn skip(&mut self, why: &str) {
        for name in &self.names[self.checks.len()..] {
            self.add(name, "skipped", why);
        }
    }

    fn stop(&mut self, e: Fail) {
        let check = self.names[self.checks.len()];
        self.failed(check, e);
        self.skip(&format!("check {check}"));
    }

    async fn local(&mut self, config: Done<Config>, request: Request) -> Done<()> {
        let switch = matches!(request, Request::SwitchCheck { .. });
        let config = config?;
        if !switch { self.add("config", "ok", "valid"); }
        let marker = Marker::new(&config.marker_file)?;
        if !switch { self.add("paths", "ok", "separate files"); }
        let inspected = Store::inspect(&config.data_dir, &config.key_file, None, switch);
        if let Err(e @ (Error::KeyFile(_) | Error::DataDir(_))) = inspected {
            return Err(e.into());
        }
        if !switch { self.add("permissions", "ok", "checked"); }
        match inspected {
            Err(Error::Locked) => self.socket(&config, &request).await?,
            Err(Error::Missing) => {
                marker.check_unclaimed(None)?;
                if switch { return Err(Fail::operator("run setup first")); }
                self.skip("not set up yet");
            }
            Err(Error::Db(e)) if matches!(*e, redb::Error::RepairAborted) => {
                let why = "store not closed cleanly - start the bridge once, or make a backup, which checks it";
                if switch { return Err(Fail::operator(why)); }
                self.skip(why);
            }
            Err(Error::Io(_)) if !config.key_file.exists() => return Err(run::missing_key()),
            other => self.inspect(&config, None, marker, other?, request).await?,
        }
        Ok(())
    }

    async fn socket(&mut self, config: &Config, request: &Request) -> Done<()> {
        let reply = match socket::call(config, request).await {
            Err(e) if e.text == socket::MALFORMED => {
                if matches!(request, Request::SwitchCheck { .. }) { return Err(Fail::operator("restart after upgrade")); }
                self.skip("older bridge - restart after upgrade");
                return Ok(());
            }
            Err(e) if e.text == socket::NOT_RUNNING => return Err(Fail::new("store locked - no reply from the bridge")),
            other => other?,
        };
        let checks = reply["checks"].as_array().ok_or_else(|| Fail::new("invalid doctor reply"))?;
        if reply["ok"] != true {
            self.code = if reply["operator"] == true { OPERATOR } else { FAILED };
        }
        self.checks.extend_from_slice(checks);
        Ok(())
    }

    async fn inspect(
        &mut self, config: &Config, live: Option<&Bridge>, marker: Marker, state: crate::store::Snapshot, request: Request,
    ) -> Done<()> {
        if let Some(b) = state.bridge {
            if matches!(request, Request::SwitchCheck { .. }) { return Err(Fail::operator("already switched")); }
            self.names = BRIDGE;
            let standing = marker.compare(state.lineage)?;
            return self.bridge(config, b, standing, matches!(request, Request::Doctor { offline: true }), false).await;
        }
        let (Some(bot), Some(key)) = (state.bot, state.key) else { return Err(run::unfinished()) };
        match marker.compare(state.lineage)? {
            Standing::Current => {}
            Standing::New => return Err(run::unfinished()),
            Standing::Old => return Err(run::restored()),
        }
        let switch = matches!(request, Request::SwitchCheck { .. });
        let space = match live {
            // as `switch` will find it with the bridge stopped
            Some(b) if switch => storage::current(config, state.payload, (b.disk)(&config.data_dir), storage::State::Ok),
            Some(b) => b.storage(),
            None => storage::current(config, state.payload, storage::disk(&config.data_dir), storage::State::Ok),
        };
        if switch {
            let data = state.switch.ok_or_else(|| Fail::operator("already switched"))?;
            self.here(space.state, &data, state.index)?;
            let customers = data.customers;
            let Request::SwitchCheck { key: Some(new) } = request else {
                self.stop(Fail::operator("--api-key-file not given"));
                return Ok(());
            };
            let Some(machine) = data.machine else {
                self.skip("check machine");
                return Ok(());
            };
            super::mode::own_key(&key.secret, &new)?;
            let dao = crate::bridge::Api::new(config.door_client().map_err(Fail::operator)?, new);
            match dao.speaks().await {
                Ok(true) => self.dao(&dao, &bot.id.to_string(), &machine, &customers).await,
                Ok(false) => self.stop(Fail::operator("This node does not know the bridge mode.")),
                Err(e) => self.stop(super::mode::refused(e)),
            }
            return Ok(());
        }
        self.add("store", "ok", "setup complete, marker current");
        match space.state {
            storage::State::Ok => self.add("storage", "ok", "within limits"),
            storage::State::Warning => self.add("storage", "ok", "warning - space is low"),
            storage::State::Paused(reason) => {
                self.failed("storage", Fail::operator(format!("paused - {}", super::log::word(reason))));
            }
        }
        match state.index {
            Ok(IndexCheck::Ok) => self.add("index", "ok", "matches the messages"),
            Ok(IndexCheck::Rebuild) => self.add("index", "ok", "made anew at the next start"),
            Ok(IndexCheck::Mismatch(tables)) => {
                let detail = format!("{} - make a backup and restore it", tables.join(", "));
                self.failed("index", Fail::operator(detail));
            }
            Err(e) => self.failed("index", e.into()),
        }
        if matches!(request, Request::Doctor { offline: true }) {
            self.skip("offline");
            return Ok(());
        }
        match telegram(config, bot).await {
            Ok(name) => self.add("telegram", "ok", &format!("@{name}")),
            Err(e) => self.failed("telegram", e),
        }
        let (checked, node) = match live {
            Some(b) => {
                let checked = b.check_current(&key).await;
                (checked, b.node().await.1)
            }
            None => {
                let client = config.door_client().map_err(Fail::operator)?;
                let door = consulate::Api::new(client);
                (check::key(&door, &key.secret).await, door.protection(&key.secret).await)
            }
        };
        match checked {
            Ok(detail) => self.add("door", "ok", detail),
            Err(e @ (consulate::Error::InvalidKey | consulate::Error::Forbidden | consulate::Error::NotFound)) => {
                self.failed("door", Fail::operator(e.to_string()));
            }
            Err(e) => self.failed("door", Fail::new(e.to_string())),
        }
        let detail = format!("this node only - {}", node.text());
        match node {
            Protection::On { .. } => self.add("protection", "ok", &detail),
            _ if node.temporary() => self.failed("protection", Fail::new(detail)),
            _ => self.failed("protection", Fail::operator(detail)),
        }
        Ok(())
    }

    /// The checks of a store in the bridge mode. `up`: asked by the bridge that runs.
    async fn bridge(&mut self, config: &Config, b: crate::store::mode::Bridge, standing: Standing, offline: bool, up: bool) -> Done<()> {
        use crate::bridge::{self, BotState, BridgeRefusal as No, Dao, Error as CallError};

        match standing {
            Standing::Current => {}
            Standing::New => return Err(run::unfinished()),
            Standing::Old => return Err(run::restored()),
        }
        // the three before `store` are the same in all
        let from = BRIDGE.len() - self.names.len();
        match b.row.provider.as_str() {
            "email" => self.names = &MAIL[from..],
            "teams" => self.names = &TEAMS[from..],
            _ => {}
        }
        self.add("store", "ok", "setup complete, marker current, bridge mode");
        if offline {
            if b.row.provider == "teams" {
                let t = super::teams::section(config)?;
                self.add("trial", "ok", super::teams::UNTRIED);
                self.add("microsoft", "skipped", "offline");
                self.teams_expiry(t, super::teams::Login::stored(&b.access().credential));
            }
            self.skip("offline");
            return Ok(());
        }
        let access = b.access();
        let mut certificate = false;
        // a secret goes to its own messenger and nowhere else
        if b.row.provider == "teams" {
            let login = super::teams::Login::stored(&access.credential);
            certificate = login.certificate();
            self.teams(config, &b.row.account, login, up).await?;
        } else if b.row.provider == "email" {
            self.mail(config, &b, &access.credential).await?;
        } else {
            let api = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, access.credential);
            match check::bot(&api.map_err(|e| Fail::operator(e.to_string()))?).await {
                Ok((id, name)) if id.to_string() == b.row.account => self.add("telegram", "ok", &format!("@{name}")),
                Ok(_) => self.failed("telegram", Error::OtherBot.into()),
                Err(e) => self.failed("telegram", e),
            }
        }
        let dao = bridge::Api::new(config.door_client().map_err(Fail::operator)?, access.key);
        let told = async {
            if !dao.speaks().await? { return Ok(None); }
            dao.bots().await.map(Some)
        };
        let no = |text: &str| Fail::operator(text);
        match told.await {
            Err(e @ (CallError::NotSent | CallError::MaybeSent)) => self.failed("dao", Fail::new(e.to_string())),
            Err(e @ CallError::Refused(No::Busy | No::NoBridge | No::NotSynced | No::RateLimited)) => {
                self.failed("dao", Fail::new(e.to_string()));
            }
            Err(e) => self.failed("dao", no(&e.to_string())),
            Ok(None) => self.failed("dao", no("this node does not know the bridge mode")),
            Ok(Some(bots)) if bots.rid != b.rid => self.failed("dao", no("another DAO answers")),
            Ok(Some(bots)) => match bots.bots.iter().find(|r| r.bot == b.row.bot) {
                None => self.failed("dao", no("bot not named")),
                Some(r) if r.pk != b.row.pk => self.failed("dao", no("another machine is named")),
                Some(r) => match r.state {
                    BotState::On => self.add("dao", "ok", "bot on"),
                    BotState::Paused => self.add("dao", "ok", "bot paused"),
                    BotState::Ended => self.failed("dao", no("bot ended")),
                },
            },
        }
        if self.checks.last().is_some_and(|c| c["result"] != "ok") {
            self.skip("check dao");
            return Ok(());
        }
        if !b.reads() {
            // no customer's file is ever read, so the DAO's limit for them says nothing
            self.add("files", "ok", &super::show::files_together());
            return Ok(());
        }
        match dao.files_max().await {
            Ok(max) => {
                let from = Some(max.min(bridge::FILE_IN_MAX));
                let detail = if b.row.provider == "teams" { super::show::teams_files(config, from, certificate) } else { super::show::files(from) };
                self.add("files", "ok", &detail);
            }
            Err(e) => self.failed("files", Fail::new(e.to_string())),
        }
        Ok(())
    }

    async fn mail(&mut self, config: &Config, b: &crate::store::mode::Bridge, password: &crate::store::Private) -> Done<()> {
        use super::email;
        let s = &email::section(config)?.settings;
        self.add("trial", "ok", email::UNTRIED);
        let checked = if s.address == b.row.account {
            email::sender_checked(config, password).await
        } else {
            Err(Fail::operator("the DAO voted another address"))
        };
        match checked {
            Ok(()) => self.add("mail server", "ok", "TLS 1.3, login and sender address taken"),
            Err(e) => self.failed("mail server", e),
        }
        match crate::email::signs(b.mail_key(), s, SystemTime::now()) {
            Err(why) => self.failed("signing key", Fail::operator(format!("{why} - {}", email::NEW_KEY))),
            Ok(until) => {
                match email::key_end(UNIX_EPOCH + Duration::from_secs(until.into()), SystemTime::now()) {
                    Ok(detail) => self.add("signing key", "ok", &detail),
                    Err(e) => self.failed("signing key", e),
                }
            }
        }
        // nothing compares these with a vote: the operator does
        self.add("name", "ok", &s.display_name);
        self.add("subject", "ok", &s.subject);
        self.add("closing line", "ok", &s.closing);
        self.add("answers", "ok", &s.reply_to.as_ref().map_or_else(
            || format!("go to {}, where nobody here reads", s.address), |to| format!("go to {to}"),
        ));
        self.add("failure reports", "ok", &format!("go to {}", s.bounces.as_ref().unwrap_or(&s.address)));
        self.add("mode", "ok", email::ONE_WAY);
        Ok(())
    }

    fn teams_expiry(&mut self, t: &super::config::Teams, login: super::teams::Login<'_>) {
        let kind = login.kind();
        match super::teams::end(t, login, crate::store::unix_now()) {
            Ok(detail) => self.add(kind, "ok", &detail),
            Err(e) => self.failed(kind, e),
        }
    }

    async fn teams(&mut self, config: &Config, account: &str, login: super::teams::Login<'_>, up: bool) -> Done<()> {
        use super::teams;
        let t = teams::section(config)?;
        self.add("trial", "ok", teams::UNTRIED);
        let kind = login.kind();
        match teams::hosts(config, account, login).await {
            Ok(()) => self.add("microsoft", "ok", &format!("{kind} taken, all hosts answer")),
            Err(e) => self.failed("microsoft", e),
        }
        self.teams_expiry(t, login);
        if !up {
            self.add("public address", "skipped", "start the bridge first");
        } else if let Err(e) = teams::probe(config).await {
            self.failed("public address", e);
        } else {
            self.add("public address", "ok", "reaches the bridge, and nothing else passes");
        }
        self.add("guests", "skipped", "look yourself: the app is only for \"Specific users or groups\"");
        Ok(())
    }

    /// What `switch` is refused for in this store.
    fn here(&mut self, space: storage::State, data: &crate::store::Switch, index: Result<IndexCheck, Error>) -> Done<()> {
        if let storage::State::Paused(reason) = space {
            return Err(Fail::operator(format!("paused - {}", super::log::word(reason))));
        }
        if let IndexCheck::Mismatch(_) = index? {
            return Err(Fail::operator("index mismatch - make a backup and restore it"));
        }
        self.add("store", "ok", "setup complete, marker current");
        if data.machine.is_some() {
            self.add("machine", "ok", "present");
        } else {
            self.failed("machine", Fail::operator("run identity first"));
        }
        let n = data.customers.len();
        let mut detail = if n == 1 { "1 customer".into() } else { format!("{n} customers") };
        if let Some(at) = data.exported {
            detail.push_str(&format!(" - admission stopped since {at}"));
        }
        match crate::bridge::export::Export::rows(data.customers.clone()) {
            Ok(_) => self.add("customers", "ok", &detail),
            Err(why) => self.failed("customers", Fail::operator(format!("{detail} - {why}"))),
        }
        let mut problems = Vec::new();
        if data.uncertain > 0 { problems.push(format!("{} uncertain - resolve", data.uncertain)); }
        if data.undecided > 0 { problems.push(format!("{} undecided - decide", data.undecided)); }
        if problems.is_empty() {
            self.add("answers", "ok", "no decisions pending");
        } else {
            self.failed("answers", Fail::operator(problems.join(", ")));
        }
        let messages = if data.unfinished == 1 { "message" } else { "messages" };
        let answers = if data.answers == 1 { "answer" } else { "answers" };
        let mut detail = format!("{} {messages}, {} {answers} unfinished", data.unfinished, data.answers);
        if data.unfinished == 0 && data.answers == 0 && data.work > 0 {
            detail = "reports of answers not delivered yet - let the bridge run".into();
        }
        if data.unfinished > 0 || data.answers > 0 || data.work > 0 {
            self.failed("requests", Fail::operator(detail));
        } else {
            self.add("requests", "ok", &detail);
        }
        Ok(())
    }

    /// What `switch` would be refused for at the DAO.
    async fn dao(&mut self, dao: &impl crate::bridge::Dao, account: &str, pk: &str, rows: &[crate::store::Customer]) {
        let (rid, bot, there) = match super::mode::asked(dao, account, pk).await {
            Ok(told) => told,
            Err(e) => return self.stop(e),
        };
        self.add("dao", "ok", "bot on");
        match same_customers(&bot, account, rows, &there) {
            Ok(()) if crate::store::mode::takes(&rid, bot, rows, &there).is_err() => {
                self.failed("compare", Fail::operator("the DAO's rows cannot be taken over"));
            }
            Ok(()) => self.add("compare", "ok", "the same on both sides"),
            Err(why) => self.failed("compare", Fail::operator(why)),
        }
    }
}

/// The first thing in this store `switch` is refused for: what its check shows.
pub(super) fn blocked(config: &Config, store: &Store) -> Done<()> {
    let state = Store::inspect(&config.data_dir, &config.key_file, Some(store), true)?;
    let data = state.switch.ok_or_else(|| Fail::operator("already switched"))?;
    let space = storage::current(config, state.payload, storage::disk(&config.data_dir), storage::State::Ok);
    let mut r = Report { names: SWITCH, code: 0, checks: Vec::new() };
    r.here(space.state, &data, state.index)?;
    let failed = r.checks.iter().find(|c| c["result"] == "failed");
    failed.map_or(Ok(()), |c| Err(Fail::operator(c["detail"].as_str().unwrap_or_default())))
}

/// What `switch` and its check both ask: the customers are the same on both sides, blocked ones too.
pub(super) fn same_customers(
    row: &crate::bridge::BotRow, account: &str, here: &[crate::store::Customer], there: &[crate::bridge::CustomerRow],
) -> Result<(), String> {
    use crate::bridge::{self, CustomerState as C};
    let secret = row.secret.as_ref().and_then(|s| bridge::decode::<32>(s.expose())).map(zeroize::Zeroizing::new);
    let secret = secret.ok_or("cannot compare customers")?;
    let mut local: std::collections::HashMap<_, _> = here.iter().map(|c| {
        let context = bridge::context_id(&secret, "telegram", account, &c.user_id.0.to_string());
        (bridge::customer_id(&row.bot, &context), c.state == crate::store::CustomerState::Blocked)
    }).collect();
    // each customer once: a second row of one would be judged differently by the commit
    if !there.windows(2).all(|pair| pair[0].customer < pair[1].customer) {
        return Err("the DAO's list names a customer twice or out of order".into());
    }
    let (mut strangers, mut differ) = (Vec::new(), Vec::new());
    for r in there.iter().filter(|r| !matches!(r.state, C::Ended | C::Unknown)) {
        match local.remove(&r.customer) {
            None => strangers.push(r.customer.as_str()),
            Some(blocked) if blocked != (r.state == C::Blocked) => differ.push(r.customer.as_str()),
            Some(_) => {}
        }
    }
    let named = |all: &[&str]| {
        // an id is all that is ever shown of a customer
        let id = |s: &&str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        let ids: Vec<_> = all.iter().copied().filter(id).take(20).collect();
        let more = if all.len() > ids.len() { format!(" and {} more", all.len() - ids.len()) } else { String::new() };
        if ids.is_empty() { String::new() } else { format!(": {}{more}", ids.join(" ")) }
    };
    let mut parts = Vec::new();
    if !strangers.is_empty() {
        parts.push(format!("{} at the DAO not in this store{} - the DAO ends them, or export again", strangers.len(), named(&strangers)));
    }
    if !differ.is_empty() {
        // the DAO takes no second list with somebody it knows
        parts.push(format!("{} blocked on one side only{} - the DAO votes on them", differ.len(), named(&differ)));
    }
    if !local.is_empty() {
        parts.push(format!("{} of this store not at the DAO - export again", local.len()));
    }
    if parts.is_empty() { Ok(()) } else { Err(parts.join("; ")) }
}

async fn telegram(config: &Config, bot: Bot) -> Done<String> {
    let client = config.telegram_client().map_err(Fail::operator)?;
    let api = telegram::Api::new(client, bot.token).map_err(|e| Fail::operator(e.to_string()))?;
    let (id, name) = check::bot(&api).await?;
    if id != bot.id {
        return Err(Error::OtherBot.into());
    }
    Ok(name)
}

pub(super) async fn running(b: &Bridge, request: Request) -> Value {
    let mut report = Report::new(&request, true);
    let switch = matches!(request, Request::SwitchCheck { .. });
    let config = &b.config;
    let result = async {
        let marker = Marker::new(&config.marker_file)?;
        let (dir, key, store) = (config.data_dir.clone(), config.key_file.clone(), b.store.clone());
        let state = tokio::task::spawn_blocking(move || Store::inspect(&dir, &key, Some(&store), switch))
            .await.map_err(|_| Fail::new("store check interrupted"))??;
        report.inspect(config, Some(b), marker, state, request).await
    }.await;
    if let Err(e) = result {
        report.stop(e);
    }
    json!({"ok": report.code == 0, "operator": report.code == OPERATOR, "checks": report.checks})
}

pub(super) async fn bridge_running(config: &Config, store: &Store, offline: bool) -> Value {
    let mut report = Report { names: &BRIDGE[3..], code: 0, checks: Vec::new() };
    let result = async {
        let standing = Marker::new(&config.marker_file)?.standing(store)?;
        report.bridge(config, store.bridge()?, standing, offline, true).await
    }.await;
    if let Err(e) = result {
        report.stop(e);
    }
    json!({"ok": report.code == 0, "operator": report.code == OPERATOR, "checks": report.checks})
}

pub(super) fn report(config: Done<Config>, request: Request, json: bool) -> (u8, String) {
    let mut r = Report::new(&request, false);
    if let Err(e) = run::unless_ended(r.local(config, request)).and_then(|r| r) {
        r.stop(e);
    }
    let text = if json {
        show::json(&json!({"ok": r.code == 0, "checks": r.checks}))
    } else {
        r.checks.iter().map(|row| {
            let field = |name: &str| row[name].as_str().unwrap_or_default();
            format!("{} {} {}", field("result"), field("check"), field("detail"))
        }).collect::<Vec<_>>().join("\n")
    };
    (r.code, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BridgeRefusal as No, CustomerState as C, Error as CallError};
    use crate::store::{Customer, CustomerState, Private, Profile, TelegramId};
    use crate::testing::dao::{Call, FakeDao};

    const BOT: &str = "0123456789abcdef";

    fn node() -> FakeDao {
        let d = FakeDao::new(&"a".repeat(64), "seat");
        d.bot(BOT, "42", [3; 32], "seat", "machine");
        d
    }

    async fn check(d: &FakeDao, pk: &str, rows: &[Customer]) -> Report {
        let mut r = Report { names: &["dao", "compare"], code: 0, checks: vec![] };
        r.dao(d, "42", pk, rows).await;
        assert_eq!(r.checks.len(), 2);
        r
    }

    #[tokio::test]
    async fn switch_dao_failures() {
        use CallError::*;
        let d = node();
        for e in [NotSent, MaybeSent, Refused(No::Busy), Refused(No::NotSynced)] {
            d.fault(e);
            assert_eq!(check(&d, "machine", &[]).await.code, FAILED);
        }
        // no bot voted for the key yet: nothing a later try would change
        d.fault(Refused(No::NoBridge));
        assert_eq!(check(&d, "machine", &[]).await.code, OPERATOR);
        for e in [No::Machine, No::Malformed { why: Private::new("fictional") }] {
            d.fault(Refused(e));
            let r = check(&d, "machine", &[]).await;
            assert_eq!(r.code, OPERATOR);
            assert!(!json!(r.checks).to_string().contains("fictional"));
        }
    }

    #[tokio::test]
    async fn switch_named_machine() {
        let d = node();
        let other = check(&d, "other", &[]).await;
        assert_eq!(other.code, OPERATOR);
        assert_eq!(other.checks[0]["detail"], "The DAO does not name this machine for the bot.");
        d.pause(BOT, true);
        assert_eq!(check(&d, "machine", &[]).await.code, OPERATOR);
        d.end_bot(BOT);
        assert_eq!(check(&d, "machine", &[]).await.code, OPERATOR);
        d.bot(BOT, "43", [3; 32], "seat", "machine");
        let r = check(&d, "machine", &[]).await;
        assert_eq!(r.code, OPERATOR);
        assert_eq!(r.checks[0]["detail"], "The DAO does not name this machine for the bot.");
        assert_eq!(r.checks[1]["result"], "skipped");
        assert_eq!(d.calls(), [Call::Bots; 4]);
    }

    #[tokio::test]
    async fn switch_compare_pages() {
        let d = node();
        let rows: Vec<_> = (1..=103).map(|id| {
            d.import(BOT, id, C::Active);
            Customer {
                user_id: TelegramId(id), state: if id == 1 { CustomerState::Blocked } else { CustomerState::Active },
                profile: Profile { first_name: Private::new("fictional"), last_name: None, username: None },
            }
        }).collect();
        use crate::bridge::Dao;
        assert!(d.customers(BOT, "").await.expect("imported").iter().all(|c| c.context_id.is_none()));
        // blocked here and active at the DAO: the words `switch` refuses with
        let r = check(&d, "machine", &rows).await;
        assert_eq!(r.code, OPERATOR);
        let id = |chat: i64| crate::bridge::customer_id(BOT, &crate::bridge::context_id(&[3; 32], "telegram", "42", &chat.to_string()));
        assert_eq!(r.checks[1]["detail"], format!("1 blocked on one side only: {} - the DAO votes on them", id(1)));
        d.import(BOT, 1, C::Blocked);
        let r = check(&d, "machine", &rows).await;
        assert_eq!((r.code, r.checks[1]["detail"].as_str()), (0, Some("the same on both sides")));
        assert!(d.calls().iter().filter(|c| **c == Call::Customers).count() >= 2);
        d.import(BOT, 2, C::Blocked);
        d.import(BOT, 3, C::Ended);
        d.import(BOT, 4, C::Unknown);
        d.import(BOT, 104, C::Active);
        let r = check(&d, "machine", &rows).await;
        assert_eq!(r.code, OPERATOR);
        let both = format!(
            "1 at the DAO not in this store: {} - the DAO ends them, or export again; \
             1 blocked on one side only: {} - the DAO votes on them; 2 of this store not at the DAO - export again",
            id(104), id(2),
        );
        assert_eq!(r.checks[1]["detail"], both.as_str());
        d.repeat_page();
        let r = check(&d, "machine", &rows).await;
        assert_eq!((r.code, r.checks[0]["detail"].as_str()), (FAILED, Some("customer page did not advance")));
    }

    #[tokio::test]
    async fn the_check_refuses_what_the_commit_would_not_take() {
        use crate::bridge::{customer_id, CustomerRow};
        use crate::store::mode::takes;
        let bot = || crate::bridge::BotRow {
            bot: BOT.into(), provider: "telegram".into(), account: "42".into(), pk: "machine".into(),
            state: crate::bridge::BotState::On, secret: Some(Private::new("03".repeat(32))), invites: vec![],
        };
        let rid = "a".repeat(64);
        let row = CustomerRow {
            customer: customer_id(BOT, &crate::bridge::context_id(&[3; 32], "telegram", "42", "7")),
            context_id: None, context: None, generation: 1, held_until: None, state: C::Active,
        };
        let here = [Customer {
            user_id: TelegramId(7), state: CustomerState::Active,
            profile: Profile { first_name: Private::new("fictional"), last_name: None, username: None },
        }];
        takes(&rid, bot(), &here, std::slice::from_ref(&row)).expect("taken");
        assert!(takes(&rid, bot(), &here, &[CustomerRow { generation: 0, ..row.clone() }]).is_err());
        assert!(takes(&rid, bot(), &here, &[CustomerRow { context_id: Some("d".repeat(64)), ..row.clone() }]).is_err());
        assert!(takes("no id", bot(), &here, &[row]).is_err());
        let d = FakeDao::new("no id", "seat");
        d.bot(BOT, "42", [3; 32], "seat", "machine");
        let r = check(&d, "machine", &[]).await;
        assert_eq!((r.code, r.checks[1]["detail"].as_str()), (OPERATOR, Some("the DAO's rows cannot be taken over")));
    }

    #[tokio::test]
    async fn the_comparison_shows_nothing_of_a_row_that_is_no_customer_id() {
        use crate::bridge::{CustomerRow, Dao};
        let d = node();
        let bot = d.bots().await.expect("bots").bots.pop().expect("bot");
        let row = |customer: &str| CustomerRow {
            customer: customer.into(), context_id: None, context: None, generation: 1, held_until: None, state: C::Active,
        };
        // a customer the DAO names twice: the later row would undo the earlier in the commit
        let ended = |customer: &str| CustomerRow { state: C::Ended, ..row(customer) };
        same_customers(&bot, "42", &[], &[ended("00112233445566aa"), ended("00112233445566ff")]).expect("in order");
        for rows in [[ended("00112233445566aa"), ended("00112233445566aa")], [ended("00112233445566ff"), ended("00112233445566aa")]] {
            assert_eq!(same_customers(&bot, "42", &[], &rows).expect_err("twice"), "the DAO's list names a customer twice or out of order");
        }
        let twice = same_customers(&bot, "42", &[], &[row("00112233445566aa"), row("00112233445566aa")]).expect_err("active");
        assert_eq!(twice, "the DAO's list names a customer twice or out of order");
        let said = same_customers(&bot, "42", &[], &[row("7314159265"), row("Aurelia Q")]).expect_err("strangers");
        assert_eq!(said, "2 at the DAO not in this store - the DAO ends them, or export again");
        let said = same_customers(&bot, "42", &[], &[row("00112233445566ff"), row("Aurelia Q")]).expect_err("strangers");
        assert_eq!(said, "2 at the DAO not in this store: 00112233445566ff and 1 more - the DAO ends them, or export again");
    }
}
