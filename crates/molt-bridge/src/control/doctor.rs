use serde_json::{json, Value};

use super::commands::{Bridge, Request};
use super::config::Config;
use super::marker::{Marker, Standing};
use super::{check, run, show, socket, storage, Done, Fail, FAILED, OPERATOR};
use crate::consulate::{self, Protection};
use crate::store::{Bot, Error, IndexCheck, Store};
use crate::telegram;

const CHECKS: &[&str] = &["config", "paths", "permissions", "store", "storage", "index", "telegram", "door", "protection"];

struct Report {
    names: &'static [&'static str],
    code: u8,
    checks: Vec<Value>,
}

impl Report {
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

    async fn local(&mut self, config: Done<Config>, offline: bool) -> Done<()> {
        let config = config?;
        self.add("config", "ok", "valid");
        let marker = Marker::new(&config.marker_file)?;
        self.add("paths", "ok", "separate files");
        let inspected = Store::inspect(&config.data_dir, &config.key_file, None);
        if let Err(e @ (Error::KeyFile(_) | Error::DataDir(_))) = inspected {
            return Err(e.into());
        }
        self.add("permissions", "ok", "checked");
        match inspected {
            Err(Error::Locked) => self.socket(&config, offline).await?,
            Err(Error::Missing) => {
                marker.check_unclaimed(None)?;
                self.skip("not set up yet");
            }
            Err(Error::Db(e)) if matches!(*e, redb::Error::RepairAborted) => {
                self.skip("store not closed cleanly - start the bridge once, or make a backup, which checks it");
            }
            Err(Error::Io(_)) if !config.key_file.exists() => return Err(run::missing_key()),
            other => self.inspect(&config, None, marker, other?, offline).await?,
        }
        Ok(())
    }

    async fn socket(&mut self, config: &Config, offline: bool) -> Done<()> {
        let reply = match socket::call(config, &Request::Doctor { offline }).await {
            Err(e) if e.text == socket::MALFORMED => {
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
        &mut self, config: &Config, live: Option<&Bridge>, marker: Marker, state: crate::store::Snapshot, offline: bool,
    ) -> Done<()> {
        let (Some(bot), Some(key)) = (state.bot, state.key) else { return Err(run::unfinished()) };
        match marker.compare(state.lineage)? {
            Standing::Current => {}
            Standing::New => return Err(run::unfinished()),
            Standing::Old => return Err(run::restored()),
        }
        self.add("store", "ok", "setup complete, marker current");
        let space = match live {
            Some(b) => b.storage(),
            None => storage::current(config, state.payload, storage::disk(&config.data_dir), storage::State::Ok),
        };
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
        if offline {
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

pub(super) async fn running(b: &Bridge, offline: bool) -> Value {
    let mut report = Report { names: &CHECKS[3..], code: 0, checks: Vec::new() };
    let config = &b.config;
    let result = async {
        let marker = Marker::new(&config.marker_file)?;
        let (dir, key, store) = (config.data_dir.clone(), config.key_file.clone(), b.store.clone());
        let state = tokio::task::spawn_blocking(move || Store::inspect(&dir, &key, Some(&store)))
            .await.map_err(|_| Fail::new("store check interrupted"))??;
        report.inspect(config, Some(b), marker, state, offline).await
    }.await;
    if let Err(e) = result {
        report.stop(e);
    }
    json!({"ok": report.code == 0, "operator": report.code == OPERATOR, "checks": report.checks})
}

pub(super) fn report(config: Done<Config>, offline: bool, json: bool) -> (u8, String) {
    let mut r = Report { names: CHECKS, code: 0, checks: Vec::new() };
    if let Err(e) = run::unless_ended(r.local(config, offline)).and_then(|r| r) {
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
