//! A republic of real `moltd` nodes on this machine: headless, own ports, one local relay.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::fs::{access, Access};
use serde_json::{json, Value};

use super::model::{marks, Model};
use super::wire::{http, Call};

pub struct Seat {
    name: &'static str,
    mcp: u16,
    pub door: u16,
    token: String,
    /// Its read-only key and its checker's.
    read: String,
    check: String,
    node: Option<Running>,
}

pub struct Lab {
    dir: PathBuf,
    moltd: PathBuf,
    _relay: Running,
    pub checked: Option<Checked>,
    pub seats: Vec<Seat>,
}

/// A moltd that checks what clients write before an agent reads it.
pub struct Checked {
    script: PathBuf,
    pub model: Model,
    /// Whether the seats are founded with a checker.
    set_up: bool,
}

pub enum Checker {
    Optional,
    Required { set_up: bool },
}

fn check_programs(
    moltd: Option<&Path>, relay: Option<&Path>, script: Option<&Path>, required: bool, path: Option<&std::ffi::OsStr>,
) -> Result<(), String> {
    let usable = |p: &Path, mode| p.is_file() && access(p, mode).is_ok();
    let mut errors = Vec::new();
    let mut check = |name: &str, file: Option<&Path>, mode| match file {
        None => errors.push(format!("{name} is unset")),
        Some(p) if !usable(p, mode) => {
            let need = if mode == Access::READ_OK { "readable" } else { "executable" };
            errors.push(format!("{name}={} - {need} file required", p.display()));
        }
        Some(_) => (),
    };
    check("MOLTD", moltd, Access::EXEC_OK);
    check("DEV_RELAY", relay, Access::EXEC_OK);
    if required || script.is_some() {
        check("MOLT_CHECK", script, Access::READ_OK);
        if !path.is_some_and(|p| std::env::split_paths(p).any(|d| usable(&d.join("python3"), Access::EXEC_OK))) {
            errors.push("python3 needs to be executable on PATH".into());
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("\n")) }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_relay(path: &Path, timeout: Duration) -> Result<(Running, String), String> {
    use std::sync::mpsc::{channel, RecvTimeoutError};

    let mut cmd = Command::new(path);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut relay = Running(cmd.spawn().map_err(|e| format!("DEV_RELAY={} - {e}", path.display()))?);
    let mut said = BufReader::new(relay.0.stdout.take().expect("stdout"));
    let (send, receive) = channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        while let Ok(1..) = said.read_line(&mut line) {
            if let Some(at) = line.find("ws://127.0.0.1:").filter(|_| line.ends_with('\n')) {
                let url = line[at..].split_whitespace().next().expect("url").to_owned();
                let _ = send.send(url);
                let _ = std::io::copy(&mut said, &mut std::io::sink());
                break;
            }
            line.clear();
        }
    });
    let url = receive.recv_timeout(timeout).map_err(|e| match e {
        RecvTimeoutError::Timeout => format!("dev_relay address timed out after {timeout:?}"),
        RecvTimeoutError::Disconnected => "dev_relay closed stdout without an address".to_owned(),
    })?;
    Ok((relay, url))
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.seats.clear();
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Asks until there is an answer.
pub async fn until<T>(what: &str, within: u64, mut ask: impl AsyncFnMut() -> Result<Option<T>, String>) -> T {
    let start = Instant::now();
    loop {
        let last = match ask().await {
            Ok(Some(found)) => return found,
            Ok(None) => "not yet".to_owned(),
            Err(e) => e,
        };
        assert!(start.elapsed() < Duration::from_secs(within), "never: {what}: {last}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

impl Lab {
    /// Founds it with two votes needed, the Consulate switched on and every door open.
    pub async fn found(names: &[&'static str], checker: Checker) -> Lab {
        let get = |name| std::env::var_os(name).map(PathBuf::from);
        let (moltd, relay, script) = (get("MOLTD"), get("DEV_RELAY"), get("MOLT_CHECK"));
        let (required, set_up) = match checker {
            Checker::Optional => (false, true),
            Checker::Required { set_up } => (true, set_up),
        };
        let path = std::env::var_os("PATH");
        check_programs(moltd.as_deref(), relay.as_deref(), script.as_deref(), required, path.as_deref())
            .unwrap_or_else(|e| panic!("{e}"));
        let moltd = std::path::absolute(moltd.expect("MOLTD")).expect("moltd path");
        let dev_relay = std::path::absolute(relay.expect("DEV_RELAY")).expect("relay path");
        let checked = if let Some(script) = script {
            let script = std::path::absolute(script).expect("checker path");
            Some(Checked { script, model: Model::start().await, set_up })
        } else {
            None
        };
        let root = std::env::var_os("REAL_DOOR_DIR").map_or_else(|| env!("CARGO_TARGET_TMPDIR").into(), PathBuf::from);
        let dir = root.join(format!("real-door-{}-{}", std::process::id(), names.concat()));
        // removed at the end, so it has to be new
        fs::create_dir_all(&root).and_then(|()| fs::create_dir(&dir)).expect("lab folder");
        let (relay, url) = start_relay(&dev_relay, Duration::from_secs(30)).unwrap_or_else(|e| panic!("{e}"));
        let seat = |name: &&'static str| Seat {
            name, mcp: free_port(), door: free_port(), token: hex(24), read: hex(24), check: hex(24), node: None,
        };
        let mut lab = Lab { dir, moltd, _relay: relay, checked, seats: names.iter().map(seat).collect() };
        for i in 0..names.len() {
            lab.configure(i, &url, None);
            lab.start(i);
        }
        lab.ritual(&url).await;
        lab
    }

    fn home(&self, seat: usize) -> PathBuf {
        self.dir.join(self.seats[seat].name)
    }

    fn configure(&self, seat: usize, relay: &str, workspace: Option<&str>) {
        let (s, home) = (&self.seats[seat], self.home(seat));
        fs::create_dir_all(home.join("home")).expect("home");
        let open = workspace.map(|w| format!("open_on_start = \"{w}\"\n")).unwrap_or_default();
        let (mut wake, mut keys, mut check) = (String::new(), String::new(), String::new());
        if let Some(c) = &self.checked {
            wake = format!(
                "poke_wake_command = '''echo \"$MOLT_WAKE_REASON\" >> '{}' '''\nwake_on = [\"vote_pending\", \"external\"]\n\
                 wake_min_interval_secs = 0\nwake_external_min_interval_secs = 0\nwake_external_daily_max = 1440\n",
                home.join("wakes").display(),
            );
            keys = format!("read_token = \"{}\"\n", s.read);
            if c.set_up {
                keys += &format!("check_token = \"{}\"\n", s.check);
                check = format!("check_command = '''{} '''\n", self.check_command(seat));
            }
        }
        let text = format!(
            "[node]\nheadless = true\n{open}{wake}[storage]\nworkspace_dir = \"{}\"\n\
             [mcp]\nport = {}\nallow = \"127.0.0.1\"\ntoken = \"{}\"\n{keys}\
             [consulate]\nrest = true\nport = {}\n{check}\
             [transport.nostr]\nclearnet_enabled = true\n[[transport.nostr.relay]]\nurl = \"{relay}\"\nconfirmed = true\n",
            home.join("ws").display(), s.mcp, s.token, s.door,
        );
        fs::write(home.join("config.toml"), text).expect("config");
    }

    /// Writes the checker's config and says how it is started.
    fn check_command(&self, seat: usize) -> String {
        let (s, c, path) = (&self.seats[seat], self.checked.as_ref().expect("checked"), self.home(seat).join("check.json"));
        let url = format!("http://127.0.0.1:{}/{seat}/v1/chat/completions", c.model.port);
        let config = json!({
            "mcp": format!("127.0.0.1:{}", s.mcp), "checker_key": s.check, "backend": "openai", "model": "fake", "url": url,
        });
        let _ = fs::remove_file(&path);
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
        file.and_then(|mut f| f.write_all(config.to_string().as_bytes())).expect("check.json");
        format!("python3 -I '{}' --config '{}'", c.script.display(), path.display())
    }

    /// Sets the checker up as an operator without a window does, and tries it.
    pub async fn set_up_check(&mut self) {
        self.checked.as_mut().expect("checked").set_up = true;
        for i in 0..self.seats.len() {
            let patch = json!({"mcp_check_token": self.seats[i].check, "consulate_check_command": self.check_command(i)});
            self.insist(i, "patch_settings", patch).await;
            self.insist(i, "test_check", json!({})).await;
        }
        for i in 0..self.seats.len() {
            until("check tried", 60, async || {
                let s = self.session(i).await?;
                if s["check_test"] == "OK" { Ok(Some(())) } else { Err(s["check_test"].to_string()) }
            })
            .await;
        }
    }

    pub fn model(&self) -> &Model {
        &self.checked.as_ref().expect("checked").model
    }

    /// The reasons this seat's agent was woken for, one line for each wake.
    pub fn wakes(&self, seat: usize) -> Vec<String> {
        let all = fs::read_to_string(self.home(seat).join("wakes")).unwrap_or_default();
        all.lines().map(str::to_owned).collect()
    }

    /// All this node ever logged.
    pub fn logs(&self, seat: usize) -> String {
        let mut all = fs::read_to_string(self.log(seat)).expect("log");
        let mut folders = vec![self.home(seat).join("logs")];
        while let Some(f) = folders.pop() {
            for e in fs::read_dir(f).into_iter().flatten() {
                let path = e.expect("entry").path();
                if path.is_dir() {
                    folders.push(path);
                // a packed dump may hold any two letters
                } else if path.extension().is_some_and(|e| e == "log") {
                    all += &String::from_utf8_lossy(&fs::read(path).expect("log"));
                }
            }
        }
        all
    }

    pub fn log(&self, seat: usize) -> PathBuf {
        self.home(seat).join("log")
    }

    pub fn start(&mut self, seat: usize) {
        let home = self.home(seat);
        let log = fs::OpenOptions::new().append(true).create(true).mode(0o600).open(self.log(seat)).expect("log");
        let node = Command::new(&self.moltd)
            .arg("--config").arg(home.join("config.toml"))
            .env("HOME", home.join("home"))
            .env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY")
            // it ends with this pipe, so with this process
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn();
        self.seats[seat].node = Some(Running(node.expect("moltd")));
    }

    /// Without a chance to save anything.
    pub fn kill(&mut self, seat: usize) {
        drop(self.seats[seat].node.take().expect("runs"));
    }

    /// As an operator stops it.
    pub async fn stop(&mut self, seat: usize) {
        let mut node = self.seats[seat].node.take().expect("runs");
        drop(node.0.stdin.take());
        until("node ends", 40, async || node.0.try_wait().map_err(|e| e.to_string())).await;
    }

    /// One tool of a seat over its member MCP.
    pub async fn tool(&self, seat: usize, name: &str, arguments: Value) -> Result<Value, String> {
        self.tool_as(seat, &self.seats[seat].token, name, arguments).await
    }

    /// The same with its read-only key.
    pub async fn reads(&self, seat: usize, name: &str, arguments: Value) -> Result<Value, String> {
        self.tool_as(seat, &self.seats[seat].read, name, arguments).await
    }

    /// No reply shows a mark the model did not let through for this seat, and a log none at all.
    pub fn look(&self, seat: usize, name: &str, said: &str) {
        let Some(c) = &self.checked else { return };
        for mark in marks(said) {
            let passed = c.model.mind().passed.contains(&(seat, mark.clone()));
            assert!(passed && !name.ends_with("_log"), "LEAK seat {seat} {name} {mark}: {said}");
        }
    }

    async fn tool_as(&self, seat: usize, key: &str, name: &str, arguments: Value) -> Result<Value, String> {
        let s = &self.seats[seat];
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
        let auth = format!("Bearer {key}");
        let headers = [
            ("Authorization", auth.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ];
        let r = http(s.mcp, Call { method: "POST", path: "/mcp", headers: &headers, body: call.to_string().into_bytes() }).await?;
        let text = String::from_utf8_lossy(&r.body).into_owned();
        self.look(seat, name, &text);
        // the reply comes as an event or plain
        let line = text.lines().filter_map(|l| l.strip_prefix("data:")).find(|l| l.contains("\"id\"")).unwrap_or(&text);
        let v: Value = serde_json::from_str(line).map_err(|e| format!("{name}: {e}: {} {text}", r.status))?;
        let said = v["result"]["content"][0]["text"].as_str().unwrap_or_default();
        if v["result"]["isError"] == true || v.get("error").is_some() {
            return Err(format!("{name}: {said}{}", v["error"]));
        }
        Ok(serde_json::from_str(said).unwrap_or_else(|_| json!(said)))
    }

    pub async fn session(&self, seat: usize) -> Result<Value, String> {
        self.tool(seat, "read_session", json!({})).await
    }

    /// Tries a tool until the node takes it.
    pub async fn insist(&self, seat: usize, name: &str, arguments: Value) -> Value {
        until(name, 120, async || self.tool(seat, name, arguments.clone()).await.map(Some)).await
    }

    async fn ritual(&mut self, relay: &str) {
        let joiners = 1..self.seats.len();
        let (name, first) = ("Lab", self.seats[0].name);
        for i in 0..self.seats.len() {
            until("relay", 60, async || {
                let s = self.session(i).await?;
                let relays = s["settings"]["relays"].as_array().ok_or("no relays")?;
                Ok(relays.iter().any(|r| r["confirmed"] == true).then_some(()))
            })
            .await;
        }
        self.insist(0, "create_start", json!({"name": name, "member": first, "threshold": 2, "members": self.seats.len()})).await;
        for i in joiners.clone() {
            until("join", 60, async || {
                let s = self.session(0).await?;
                let link = s["create"]["seats"][i - 1]["link"].as_str().ok_or("no link")?;
                self.tool(i, "join_start", json!({"invite": link, "member": self.seats[i].name})).await.map(Some)
            })
            .await;
        }
        until("all joined", 60, async || Ok((self.session(0).await?["create"]["can_propose"] == true).then_some(()))).await;
        self.insist(0, "create_propose", json!({"name": name, "agenda": "A test", "features": ["memory"]})).await;
        for i in joiners.clone() {
            until("charter", 60, async || Ok((self.session(i).await?["join"]["awaiting_ratify"] == true).then_some(()))).await;
            self.insist(i, "join_confirm_charter", json!({})).await;
        }
        for i in joiners.clone() {
            until("phrase", 60, async || {
                let s = self.session(i).await?;
                let phrase = s["join"]["seed"].as_str().filter(|_| s["join"]["awaiting_backup"] == true).ok_or("no phrase")?;
                self.tool(i, "confirm_seed_backup", json!({"phrase": phrase})).await.map(Some)
            })
            .await;
        }
        until("ratified", 60, async || {
            let s = self.session(0).await?;
            let seats = s["create"]["seats"].as_array().ok_or("no seats")?;
            let phrase = s["create"]["seed"].as_str().filter(|p| !p.is_empty()).ok_or("no phrase")?;
            if !seats.iter().all(|s| s["state"] == 2 || s["state"] == 4) {
                return Ok(None);
            }
            self.tool(0, "confirm_seed_backup", json!({"phrase": phrase})).await.map(Some)
        })
        .await;
        for i in 0..self.seats.len() {
            let (side, finish) = if i == 0 { ("create", "create_finish") } else { ("join", "join_finish") };
            until("sealed", 60, async || Ok((self.session(i).await?[side]["outcome"] == 1).then_some(()))).await;
            self.insist(i, finish, json!({})).await;
        }
        for i in 0..self.seats.len() {
            let w = until("workspace", 60, async || Ok(self.session(i).await?["active_workspace"].as_str().map(str::to_owned))).await;
            self.configure(i, relay, Some(&w));
        }
        self.decide("propose", json!({
            "surface": "organization", "payload": {"op": "set_features", "value": "memory block-v2 consulate"},
        }))
        .await;
        for i in 0..self.seats.len() {
            until("consulate", 120, async || Ok(self.tool(i, "consulate_keys", json!({})).await?["mode"].is_object().then_some(()))).await;
        }
    }

    /// Seat 1 proposes, seat 0 votes yes: enough. Returns once both have the block.
    pub async fn decide(&self, tool: &str, arguments: Value) -> Value {
        let before = self.height(0).await.unwrap_or(0);
        let proposed = self.insist(1, tool, arguments).await;
        self.vote(before).await;
        proposed
    }

    /// Seat 0 votes yes, and both have a block above `before`.
    pub async fn vote(&self, before: u64) {
        until("vote", 120, async || {
            let l = self.tool(0, "list_proposals", json!({})).await?;
            let open = l["proposals"].as_array().ok_or("no list")?.iter().find(|p| p["state"] == "proposed").cloned();
            let Some(p) = open else { return Err("no proposal here".into()) };
            self.tool(0, "approve", json!({"proposal_id": p["id"]})).await.map(Some)
        })
        .await;
        for seat in [0, 1] {
            until("block", 120, async || Ok((self.height(seat).await? > before).then_some(()))).await;
        }
    }

    pub async fn height(&self, seat: usize) -> Result<u64, String> {
        let c = self.tool(seat, "read_chain", json!({})).await?;
        Ok(c["blocks"].as_array().into_iter().flatten().filter_map(|b| b["height"].as_u64()).max().unwrap_or(0))
    }

    /// Votes a key and returns its id and secret.
    pub async fn key(&self, limits: Value) -> (String, String) {
        self.decide("consulate_key_create", json!({"desc": "Telegram", "limits": limits})).await;
        let id = until("key", 60, async || {
            let k = self.tool(1, "consulate_keys", json!({})).await?;
            let new = k["keys"].as_array().into_iter().flatten().find(|k| k["to_reveal"] == true);
            Ok(new.and_then(|k| k["key"].as_str()).map(str::to_owned))
        })
        .await;
        let secret = self.reveal(&id).await;
        (id, secret)
    }

    pub async fn reveal(&self, key: &str) -> String {
        let r = self.insist(1, "consulate_key_reveal", json!({"key": key})).await;
        r["secret"].as_str().expect("secret").to_owned()
    }

    /// What the door of this seat says to the key. The call is refused before it counts.
    async fn probe(&self, seat: usize, key: &str) -> Result<(u16, String), String> {
        let auth = format!("Bearer {key}");
        let call = Call { method: "GET", path: "/v1/queue?x", headers: &[("Authorization", &auth)], body: Vec::new() };
        let r = http(self.seats[seat].door, call).await?;
        Ok((r.status, String::from_utf8_lossy(&r.body).into_owned()))
    }

    /// Until the door of this seat takes the key.
    pub async fn ready(&self, seat: usize, key: &str, within: u64) -> Duration {
        let start = Instant::now();
        let mut last = String::new();
        until("door ready", within, async || {
            let (status, said) = self.probe(seat, key).await?;
            if status == 400 {
                return Ok(Some(()));
            }
            if said != last {
                eprintln!("  door: {status} {said} at {:.1} s", start.elapsed().as_secs_f32());
            }
            last.clone_from(&said);
            Err(said)
        })
        .await;
        start.elapsed()
    }

    /// Until it takes no key.
    pub async fn refuses(&self, seat: usize, key: &str, within: u64) {
        until("door refuses", within, async || Ok((self.probe(seat, key).await?.0 == 503).then_some(()))).await;
    }
}

fn hex(bytes: usize) -> String {
    let mut b = vec![0; bytes];
    getrandom::getrandom(&mut b).expect("random");
    b.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use rustix::process::{test_kill_process, Pid};

    #[test]
    fn missing_programs_are_listed_together() {
        let err = check_programs(None, None, None, true, None).expect_err("missing programs");
        for name in ["MOLTD", "DEV_RELAY", "MOLT_CHECK", "python3", "PATH"] {
            assert!(err.contains(name), "{err}");
        }
    }

    #[test]
    fn unusable_programs_include_their_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let node = tmp.path().join("node");
        let script = tmp.path().join("missing");
        fs::write(&node, "").expect("non-executable");
        let err = check_programs(Some(&node), Some(tmp.path()), Some(&script), false, None).expect_err("bad paths");
        for (name, path) in [("MOLTD", node.as_path()), ("DEV_RELAY", tmp.path()), ("MOLT_CHECK", &script)] {
            assert!(err.contains(&format!("{name}={}", path.display())), "{err}");
        }
    }

    #[test]
    fn optional_checker_needs_python_only_when_set() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe = std::env::current_exe().expect("exe");
        let script = tmp.path().join("check.py");
        fs::write(&script, "").expect("readable script");
        let check = |script: Option<&Path>| {
            check_programs(Some(&exe), Some(&exe), script, false, Some(tmp.path().as_os_str()))
        };
        check(None).expect("no checker");
        let err = check(Some(&script)).expect_err("missing interpreter");
        assert!(err.contains("python3") && err.contains("PATH"), "{err}");
        std::os::unix::fs::symlink(exe.as_path(), tmp.path().join("python3")).expect("interpreter");
        check(Some(&script)).expect("script need not be executable");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o000)).expect("unreadable");
        // A privileged test runner can still read a mode 000 file.
        if fs::File::open(&script).is_err() {
            let err = check(Some(&script)).expect_err("unreadable optional checker");
            assert!(err.contains("MOLT_CHECK"), "{err}");
        }
    }

    fn relay_script(body: &str, timeout: Duration) -> Result<String, String> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (text, path) = (tmp.path().join("text"), tmp.path().join("dev_relay"));
        fs::write(&text, format!("#!/bin/sh\necho $$ > \"$0.pid\"\n{body}\n")).expect("relay script");
        fs::set_permissions(&text, fs::Permissions::from_mode(0o700)).expect("executable");
        // written here, a fork of another test could hold it open: "text file busy"
        assert!(Command::new("cp").arg(&text).arg(&path).status().expect("cp").success());
        let start = Instant::now();
        let result = start_relay(&path, timeout).map(|(_, url)| url);
        let pid = fs::read_to_string(path.with_extension("pid")).expect("relay pid");
        let pid = Pid::from_raw(pid.trim().parse().expect("number")).expect("pid");
        assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
        assert!(start.elapsed() < Duration::from_secs(20), "relay deadline missed");
        result
    }

    const SHORT: Duration = Duration::from_millis(500);
    const LONG: Duration = Duration::from_secs(15);

    #[test]
    fn silent_relay_times_out() {
        assert_eq!(relay_script("exec sleep 60", SHORT).expect_err("silent"), "dev_relay address timed out after 500ms");
    }

    #[test]
    fn partial_relay_line_times_out() {
        let err = relay_script("printf 'ws://127.0.0.1:12'; exec sleep 60", SHORT).expect_err("partial");
        assert_eq!(err, "dev_relay address timed out after 500ms");
    }

    #[test]
    fn noisy_relay_times_out() {
        let err = relay_script("while :; do echo waiting; done", SHORT).expect_err("no address");
        assert_eq!(err, "dev_relay address timed out after 500ms");
    }

    #[test]
    fn relay_eof_fails() {
        assert_eq!(relay_script("exit 0", LONG).expect_err("early exit"), "dev_relay closed stdout without an address");
    }

    #[test]
    fn half_an_address_at_the_end_fails() {
        let err = relay_script("printf 'ws://127.0.0.1:12'", LONG).expect_err("half a line");
        assert_eq!(err, "dev_relay closed stdout without an address");
    }

    #[test]
    fn relay_address_is_read() {
        let url = relay_script("echo 'ready ws://127.0.0.1:1234 now'; exec sleep 60", LONG).expect("address");
        assert_eq!(url, "ws://127.0.0.1:1234");
    }
}
