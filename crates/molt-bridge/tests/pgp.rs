//! The key commands as a person runs them: the real binary, a fake node, a folder that is searched afterwards.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use molt_bridge::email::{self, Cert, MainKey, Request};
use molt_bridge::store::Private;
use serde_json::{json, Value};
use zeroize::Zeroizing;

#[path = "../src/email/gpg.rs"]
mod gpg;

const TOKEN: &str = "seat-token-0123456789";
const PHRASE: &str = "correct horse battery staple";
const ID: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const LONG: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq)]
enum Seals {
    Takes,
    /// Refuses with a text that quotes what it was given.
    Quotes,
    /// The same, but takes the first.
    QuotesSecond,
    /// Takes the first and hangs up on the second.
    HangsUp,
    /// Takes both and hangs up in place of the second answer.
    Swallows,
    /// Takes them, and never answers the one of this number.
    Stalls(usize),
}

const STALL: &str = "stall";

struct State {
    vault: Value,
    founded: u64,
    /// Held and allowed at once.
    cards: (u64, u64),
    seals: Seals,
    sealed: Vec<(String, String, String)>,
    deposits: BTreeMap<String, String>,
    /// The public file, looked for at each deposit.
    watched: Option<PathBuf>,
    /// Somebody else puts a file there at the second.
    plants: bool,
    /// Answers `vault_pending` that often.
    pending: u8,
    calls: Vec<String>,
}

struct Node {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl Node {
    fn new(vault: &str) -> Node {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let state = Arc::new(Mutex::new(State {
            vault: json!(vault), founded: 7, cards: (0, 10), seals: Seals::Takes, sealed: vec![], deposits: BTreeMap::new(),
            watched: None, plants: false, pending: 0, calls: vec![],
        }));
        let of = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let of = of.clone();
                thread::spawn(move || drop(serve(stream.expect("stream"), &of)));
            }
        });
        Node { port, state }
    }

    fn at(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock().expect("state"));
    }

    fn sealed(&self) -> Vec<(String, String, String)> {
        self.state.lock().expect("state").sealed.clone()
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().expect("state").calls.clone()
    }
}

/// As the node's line form: no word before the token, an error of a tool as a result with `isError`.
fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut known = false;
    let mut out = stream.try_clone()?;
    for line in BufReader::new(stream).lines() {
        let ask: Value = serde_json::from_str(&line?).expect("json");
        let mut reply = json!({"jsonrpc": "2.0", "id": ask["id"]});
        let mut s = state.lock().expect("state");
        if ask["method"] == "initialize" {
            s.calls.push("initialize".into());
            known = ask["params"]["token"] == TOKEN;
            if known {
                reply["result"] = json!({"protocolVersion": "2025-03-26", "instructions": "x"});
            } else {
                reply["error"] = json!({"code": -32001, "message": "unauthorized: missing or invalid MCP token"});
            }
        } else {
            assert!(known && ask["method"] == "tools/call", "{}", ask["method"]);
            let (tool, args) = (ask["params"]["name"].as_str().expect("a tool"), &ask["params"]["arguments"]);
            s.calls.push(tool.into());
            match call(&mut s, tool, args) {
                Some(Ok(v)) => {
                    let text = serde_json::to_string_pretty(&v).expect("json");
                    reply["result"] = json!({"content": [{"type": "text", "text": text}], "isError": false});
                }
                Some(Err(text)) if text == STALL => {
                    drop(s);
                    thread::sleep(LONG);
                    return Ok(());
                }
                Some(Err(text)) => reply["result"] = json!({"content": [{"type": "text", "text": text}], "isError": true}),
                None => return Ok(()),
            }
        }
        drop(s);
        writeln!(out, "{reply}")?;
    }
    Ok(())
}

fn call(s: &mut State, tool: &str, args: &Value) -> Option<Result<Value, String>> {
    let arg = |name: &str| args[name].as_str().expect("an argument").to_owned();
    Some(Ok(match tool {
        "status" => {
            let mut status = json!({"reply": "status", "name": "Example DAO\u{1b}[2J", "founded_ts": s.founded,
                "open_proposals": s.cards.0, "open_proposals_max": s.cards.1});
            // an older node does not know the field
            if !s.vault.is_null() {
                status["vault_enable"] = s.vault.clone();
            }
            status
        }
        "vault_seal" => {
            let text = arg("text");
            match s.seals {
                Seals::QuotesSecond if s.sealed.is_empty() => {}
                Seals::Quotes | Seals::QuotesSecond => return Some(Err(format!("cannot take {}", &text[text.len() / 2..]))),
                Seals::HangsUp if !s.sealed.is_empty() => return None,
                _ => {}
            }
            s.sealed.push((arg("name"), arg("kind"), text));
            if let Some(file) = &s.watched {
                assert!(!file.exists(), "there before both deposits are");
                if s.plants && s.sealed.len() == 2 {
                    fs::write(file, "mine").expect("write");
                }
            }
            if s.seals == Seals::Stalls(s.sealed.len()) {
                return Some(Err(STALL.into()));
            }
            if s.seals == Seals::Swallows && s.sealed.len() == 2 {
                return None;
            }
            json!({"reply": "proposed", "id": 40 + s.sealed.len(), "warnings": []})
        }
        "vault_read" => {
            let id = arg("secret_id");
            let Some(text) = s.deposits.get(&id) else { return Some(Err("vault: not the reader".into())) };
            if s.pending > 0 {
                s.pending -= 1;
                return Some(Ok(json!({"reply": "vault_pending", "secret_id": id, "have": 1, "need": 3})));
            }
            json!({"reply": "vault_text", "secret_id": id, "name": "n", "kind": "key", "text": text})
        }
        other => return Some(Err(format!("unknown tool: {other}"))),
    }))
}

/// The folder the commands run in.
struct Desk(tempfile::TempDir);

struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    said: Arc<Mutex<String>>,
    readers: Vec<thread::JoinHandle<()>>,
    stdout: Arc<Mutex<String>>,
}

struct Ended {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Desk {
    fn new() -> Desk {
        Desk(tempfile::tempdir().expect("a folder"))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).expect("write");
    }

    fn names(&self) -> Vec<String> {
        let mut all: Vec<_> = fs::read_dir(self.0.path()).expect("folder")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf-8")).collect();
        all.sort();
        all
    }

    fn start(&self, args: &[&str]) -> Running {
        let mut c = Command::new(env!("CARGO_BIN_EXE_molt-bridge"));
        c.arg("pgp").args(args).current_dir(self.0.path());
        let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn");
        let (said, stdout) = (Arc::default(), Arc::default());
        let readers = vec![
            follow(child.stderr.take().expect("stderr"), Arc::clone(&said)),
            follow(child.stdout.take().expect("stdout"), Arc::clone(&stdout)),
        ];
        Running { stdin: child.stdin.take(), child, said, stdout, readers }
    }

    /// With all it is told at once.
    fn run(&self, args: &[&str], lines: &[&str]) -> Ended {
        let mut r = self.start(args);
        lines.iter().for_each(|l| r.say(l));
        r.end()
    }

    fn cert(&self, name: &str) -> Cert {
        Cert::from_armored(&self.read(name)).expect("a public key")
    }

    /// The bridge's side, with the public key in `from`.
    fn request(&self, from: &str, to: &str, n: u8) -> String {
        let (_, request) = email::request(&self.cert(from), SystemTime::now(), &Zeroizing::new([n; 32])).expect("request");
        self.write(to, &request.armored().expect("armor"));
        request.fingerprint()
    }

    /// Neither printed nor in any file here.
    fn nowhere(&self, ended: &Ended, secret: &str) {
        // the secret number stands in the second line; the end of a key is its public signature, which
        // now and then falls into the same letters as in the public file
        let parts: Vec<&str> = secret.lines().filter(|l| l.len() >= 16 && !l.contains("-----")).take(2).collect();
        assert!(!parts.is_empty());
        for part in parts {
            assert!(!ended.out.contains(part) && !ended.err.contains(part), "printed");
            for name in self.names() {
                let held = String::from_utf8_lossy(&fs::read(self.path(&name)).expect("read")).into_owned();
                assert!(!held.contains(part), "in {name}");
            }
        }
    }
}

fn follow(mut from: impl Read + Send + 'static, to: Arc<Mutex<String>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            to.lock().expect("text").push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    })
}

impl Running {
    fn say(&mut self, line: &str) {
        // one that ended already is judged by its end
        let _ = writeln!(self.stdin.as_mut().expect("open"), "{line}");
    }

    /// Waits until it said this.
    fn hear(&mut self, what: &str) {
        let start = Instant::now();
        while !self.said.lock().expect("text").contains(what) {
            let over = self.child.try_wait().expect("child").is_some();
            assert!(!over && start.elapsed() < LONG, "never said {what:?}: {}", self.said.lock().expect("text"));
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn end(mut self) -> Ended {
        drop(self.stdin.take());
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("child") {
                break status;
            }
            if start.elapsed() > LONG {
                let _ = self.child.kill();
                panic!("still running: {}", self.said.lock().expect("text"));
            }
            thread::sleep(Duration::from_millis(10));
        };
        self.readers.drain(..).for_each(|r| r.join().expect("reader"));
        let text = |t: &Mutex<String>| t.lock().expect("text").clone();
        Ended { code: status.code(), out: text(&self.stdout), err: text(&self.said) }
    }
}

const WHO: [&str; 4] = ["--address", "noreply@example.org", "--name", "Example help"];

fn new_at<'a>(place: &[&'a str]) -> Vec<&'a str> {
    [&["new"], place, &WHO].concat()
}

/// A DAO whose key is made and in use, with the main key in the node's Vault.
fn in_use(node: &Node) -> (Desk, MainKey, String) {
    let desk = Desk::new();
    let now = SystemTime::now();
    let main = email::main("Example help", "noreply@example.org", now, &Zeroizing::new([1; 32])).expect("main key");
    desk.write("main.pub", &main.cert().armored().expect("armor"));
    let first = desk.request("main.pub", "first.pub", 2);
    let request = Request::from_armored(&desk.read("first.pub")).expect("request");
    let cert = email::certify(&main, &request, now).expect("certify");
    desk.write("current.pub", &cert.armored().expect("armor"));
    node.set(|s| drop(s.deposits.insert(ID.into(), main.armored().expect("armor").expose().into())));
    (desk, main, first)
}

#[test]
fn the_main_key_reaches_only_the_vault() {
    let (node, desk) = (Node::new("on"), Desk::new());
    node.set(|s| s.watched = Some(desk.path("key.pub")));
    let at = node.at();
    let mut run = desk.start(&new_at(&["--node", &at]));
    run.say(TOKEN);
    run.hear("Request file: ");
    assert_eq!(desk.names(), ["main.pub"]);
    assert_eq!(node.sealed(), [], "nothing before the key is certified");
    let subkey = desk.request("main.pub", "request.pub", 2);
    run.say("request.pub");
    run.hear(&subkey);
    run.say("yes");
    let done = run.end();
    assert_eq!(done.code, Some(0), "{}", done.err);

    let [(end_name, end_kind, end), (name, kind, main)] = &node.sealed()[..] else { panic!("two deposits") };
    let cert = desk.cert("key.pub");
    assert_eq!((name.as_str(), kind.as_str()), (&*format!("mail key {}", cert.fingerprint()), "key"));
    assert_eq!((end_name.as_str(), end_kind.as_str()), (&*format!("mail key end {}", cert.fingerprint()), "revocation"));
    assert_eq!(MainKey::from_armored(&Private::new(main)).expect("the main key").fingerprint(), cert.fingerprint());
    assert!(email::end(&cert, &Private::new(end)).expect("its end").ended());
    assert_eq!(cert.signing(SystemTime::now()).expect("time"), std::slice::from_ref(&subkey));

    assert_eq!(desk.names(), ["key.pub", "main.pub", "request.pub"]);
    desk.nowhere(&done, main);
    desk.nowhere(&done, end);
    desk.nowhere(&done, TOKEN);
    for part in [&cert.fingerprint(), &subkey, "valid", "41", "42", "sealed"] {
        assert!(done.out.contains(part), "{part}: {}", done.out);
    }
    assert!(!done.err.contains('\u{1b}') && done.err.contains("Example DAO"));
}

#[test]
fn without_a_vault_nothing_is_made() {
    let desk = Desk::new();
    let states = [
        (json!("offer"), "set_features"), (json!("bounds"), "No Vault here."), (json!("needs_newer_republic"), "No Vault here."),
        (Value::Null, "Vault"), (json!("later"), "Vault"),
    ];
    for (vault, says) in states {
        let node = Node::new("");
        node.set(|s| s.vault = vault.clone());
        let done = desk.run(&new_at(&["--node", &node.at()]), &[TOKEN]);
        assert_eq!(done.code, Some(2), "{vault}: {}", done.err);
        assert!(done.err.contains(says), "{vault}: {}", done.err);
        assert_eq!((desk.names().len(), node.calls()), (0, vec!["initialize".to_owned(), "status".to_owned()]));
    }
    // a wrong token, a node with no room for two votes, no node
    let node = Node::new("on");
    let done = desk.run(&new_at(&["--node", &node.at()]), &["another"]);
    assert!(done.code == Some(2) && done.err.contains("unauthorized") && !done.err.contains("another"), "{}", done.err);
    node.set(|s| s.cards = (9, 10));
    let done = desk.run(&new_at(&["--node", &node.at()]), &[TOKEN]);
    assert!(done.code == Some(2) && done.err.contains("open proposals"), "{}", done.err);
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("address").to_string();
    assert_eq!(desk.run(&new_at(&["--node", &closed]), &[TOKEN]).code, Some(1));
    assert_eq!(desk.names().len(), 0);
}

#[test]
fn a_backup_needs_a_passphrase() {
    let desk = Desk::new();
    let args = new_at(&["--backup", "main.backup"]);
    for lines in [&[][..], &[""], &["too short", "too short"], &[PHRASE, "correct horse battery stable"], &[PHRASE],
        &["mit Umlauten für mehr Länge", "mit Umlauten für mehr Länge"]] {
        let done = desk.run(&args, lines);
        assert!(done.code != Some(0) && !done.err.contains("correct") && !done.err.contains("too short"), "{}", done.err);
        assert_eq!(desk.names().len(), 0, "{lines:?}");
    }

    let mut run = desk.start(&args);
    run.say(PHRASE);
    run.say(PHRASE);
    run.hear("Request file: ");
    // the only copy is safe before anything is asked of the bridge
    assert_eq!(desk.names(), ["main.backup", "main.pub"]);
    desk.request("main.pub", "request.pub", 2);
    run.say("request.pub");
    run.say("yes");
    let done = run.end();
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert!(done.err.contains("No Vault here. The main key will lie with you alone."));
    assert_eq!(desk.path("main.backup").metadata().expect("backup").permissions().mode() & 0o777, 0o600);
    let (main, end) = email::unlock(&desk.read("main.backup"), &Private::new(PHRASE)).expect("opens");
    desk.nowhere(&done, main.expose());
    desk.nowhere(&done, end.expose());
    desk.nowhere(&done, PHRASE);

    // what it is for
    let next = Desk::new();
    let backup = desk.path("main.backup");
    let (backup, current) = (backup.to_str().expect("path"), desk.path("key.pub"));
    next.write("current.pub", &fs::read_to_string(&current).expect("key"));
    next.request("current.pub", "request.pub", 3);
    let certify = ["certify", "--backup", backup, "--current", "current.pub", "request.pub"];
    let done = next.run(&certify, &["yes", "a wrong passphrase of length"]);
    assert!(done.code == Some(2) && done.err.contains("passphrase"), "{}", done.err);
    assert_eq!(next.names(), ["current.pub", "request.pub"]);
    let done = next.run(&certify, &["yes", PHRASE]);
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert_eq!(next.cert("key.pub").signing(SystemTime::now()).expect("time").len(), 2);
    let done = next.run(&["revoke", "--backup", backup, "current.pub"], &[PHRASE]);
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert!(next.cert("ended.pub").ended());
    next.nowhere(&done, main.expose());
}

#[test]
fn a_node_off_loopback_is_refused() {
    let desk = Desk::new();
    for at in ["192.0.2.1:4040", "0.0.0.0:4040", "[2001:db8::1]:4040", "localhost:4040", "node.example.org:4040", "127.0.0.1", "http://127.0.0.1:4040"] {
        let mut run = desk.start(&new_at(&["--node", at]));
        let start = Instant::now();
        // it ends before it is told anything
        while run.child.try_wait().expect("child").is_none() {
            assert!(start.elapsed() < LONG, "{at}: waits");
            thread::sleep(Duration::from_millis(10));
        }
        let done = run.end();
        assert!(done.code == Some(2) && done.err.contains("127.0.0.1:"), "{at}: {}", done.err);
        assert!(!done.err.contains("Seat token"), "{at}");
    }
    assert_eq!(desk.names().len(), 0);
}

#[test]
fn one_place_must_be_named() {
    let desk = Desk::new();
    let both = new_at(&["--node", "127.0.0.1:1", "--backup", "b"]);
    let no_id = ["certify", "--node", "127.0.0.1:1", "--current", "a", "b"];
    let id_of_a_file = ["certify", "--backup", "f", "--secret", ID, "--current", "a", "b"];
    for args in [&new_at(&[])[..], &both, &no_id, &id_of_a_file, &["certify", "--backup", "f", "b"]] {
        let done = desk.run(args, &[]);
        assert!(done.code == Some(2) && done.err.contains("Usage"), "{args:?}: {}", done.err);
    }
    // whatever is taken for an id is not repeated
    desk.write("a", "");
    let done = desk.run(&["revoke", "--node", "127.0.0.1:1", "--secret", TOKEN, "a"], &[]);
    assert!(done.code == Some(2) && done.err.contains("--secret") && !done.err.contains(TOKEN), "{}", done.err);
}

#[test]
fn what_lies_there_stays() {
    let node = Node::new("on");
    let at = node.at();
    for name in ["main.pub", "key.pub", "main.backup"] {
        let desk = Desk::new();
        desk.write(name, "mine");
        let args = if name == "main.backup" { new_at(&["--backup", name]) } else { new_at(&["--node", &at]) };
        let done = desk.run(&args, &[TOKEN]);
        assert!(done.code == Some(2) && done.err.contains(&format!("{name} already exists")), "{}", done.err);
        assert_eq!((desk.names(), desk.read(name)), (vec![name.to_owned()], "mine".to_owned()));
    }
    // a key.pub that turns up while it waits: no deposit leaves without its public key
    let desk = Desk::new();
    let mut run = desk.start(&new_at(&["--node", &at]));
    run.say(TOKEN);
    run.hear("Request file: ");
    desk.request("main.pub", "request.pub", 2);
    desk.write("key.pub", "mine");
    run.say("request.pub");
    run.say("yes");
    let done = run.end();
    assert!(done.code == Some(2) && done.err.contains("already exists"), "{}", done.err);
    assert_eq!((desk.read("key.pub"), node.sealed().len()), ("mine".to_owned(), 0));
}

#[test]
fn a_deposit_that_fails_leaves_no_public_key_and_quotes_nothing() {
    for (seals, held) in [(Seals::Quotes, 0), (Seals::QuotesSecond, 1), (Seals::HangsUp, 1), (Seals::Swallows, 2)] {
        let (node, desk) = (Node::new("on"), Desk::new());
        node.set(|s| s.seals = seals);
        let at = node.at();
        let mut run = desk.start(&new_at(&["--node", &at]));
        run.say(TOKEN);
        run.hear("Request file: ");
        desk.request("main.pub", "request.pub", 2);
        run.say("request.pub");
        run.say("yes");
        let done = run.end();
        assert_eq!((done.code, node.sealed().len()), (Some(1), held), "{}", done.err);
        assert!(done.err.contains("start again"), "{}", done.err);
        // without its answer nobody knows what the node did
        let refused = matches!(seals, Seals::Quotes | Seals::QuotesSecond);
        assert_eq!(done.err.contains("The main key is gone"), refused, "{}", done.err);
        assert_eq!(done.err.contains("may be in the Vault"), !refused, "{}", done.err);
        assert_eq!(done.err.contains("mail key end "), held > 0, "{}", done.err);
        assert_eq!(desk.names(), ["main.pub", "request.pub"]);
        // 16 letters in a row of armor are of the secret
        let run_of = |t: &str| t.split(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '/').any(|w| w.len() > 40);
        assert!(!run_of(&done.err) && !done.err.contains("BEGIN"), "{}", done.err);
    }
}

/// Whatever stops it once the node has something: the person is not told that the key is gone.
#[test]
fn a_key_that_may_be_in_the_vault_is_not_called_gone() {
    for stalls in [0, 1, 2] {
        let (node, desk) = (Node::new("on"), Desk::new());
        node.set(|s| (s.watched, s.plants) = (Some(desk.path("key.pub")), stalls == 0));
        let at = node.at();
        let mut run = desk.start(&new_at(&["--node", &at]));
        run.say(TOKEN);
        run.hear("Request file: ");
        desk.request("main.pub", "request.pub", 2);
        run.say("request.pub");
        run.hear("yes/no");
        if stalls > 0 {
            node.set(|s| s.seals = Seals::Stalls(stalls));
            run.say("yes");
            let start = Instant::now();
            while node.sealed().len() < stalls {
                assert!(start.elapsed() < LONG, "no deposit");
                thread::sleep(Duration::from_millis(10));
            }
            let pid = rustix::process::Pid::from_child(&run.child);
            rustix::process::kill_process(pid, rustix::process::Signal::INT).expect("signal");
            let done = run.end();
            assert!(done.code == Some(1) && done.err.contains("interrupted") && done.err.contains("mail key end "), "{}", done.err);
            // the main key is the second
            assert_eq!(done.err.contains("may be in the Vault"), stalls == 2, "{}", done.err);
            assert_eq!(done.err.contains("is gone"), stalls == 1, "{}", done.err);
            assert_eq!(desk.names(), ["main.pub", "request.pub"]);
            continue;
        }
        run.say("yes");
        let done = run.end();
        assert!(done.err.contains("may be in the Vault") && done.err.contains(", 41, 42."), "{}", done.err);
        assert_eq!((desk.read("key.pub"), node.sealed().len()), ("mine".to_owned(), 2));
        assert_eq!(desk.names(), ["key.pub", "main.pub", "request.pub"]);

        // the way it names
        let next = Desk::new();
        for name in ["main.pub", "request.pub"] {
            next.write(name, &desk.read(name));
        }
        node.set(|s| drop(s.deposits.insert(ID.into(), s.sealed[1].2.clone())));
        let done = next.run(&["certify", "--node", &at, "--secret", ID, "--current", "main.pub", "request.pub"], &["yes", TOKEN]);
        assert_eq!(done.code, Some(0), "{}", done.err);
        assert_eq!(next.cert("key.pub").signing(SystemTime::now()).expect("time").len(), 1);
    }
}

#[test]
fn the_first_request_holds_no_other_key_and_a_backup_no_public_name() {
    let desk = Desk::new();
    for name in ["key.pub", "./main.pub", desk.path("key.pub").to_str().expect("path")] {
        let done = desk.run(&new_at(&["--backup", name]), &[]);
        assert!(done.code == Some(2) && done.err.contains("--backup"), "{}", done.err);
        assert_eq!(desk.names().len(), 0);
    }
    let mut run = desk.start(&new_at(&["--backup", "main.backup"]));
    run.say(PHRASE);
    run.say(PHRASE);
    run.hear("Request file: ");
    let (main, _) = email::unlock(&desk.read("main.backup"), &Private::new(PHRASE)).expect("opens");
    let main = MainKey::from_armored(&main).expect("main key");
    desk.request("main.pub", "first.pub", 2);
    let first = Request::from_armored(&desk.read("first.pub")).expect("request");
    let cert = email::certify(&main, &first, SystemTime::now()).expect("certify");
    desk.write("other.pub", &cert.armored().expect("armor"));
    desk.request("other.pub", "request.pub", 3);
    run.say("request.pub");
    run.hear("request.pub: holds other signing keys");
    assert_ne!(run.end().code, Some(0));
}

/// A subkey made more than a day ahead is refused, so the time of the signature shows.
#[test]
fn the_clock_is_read_after_the_wait_for_the_holders() {
    let node = Node::new("on");
    let (desk, _, _) = in_use(&node);
    node.set(|s| s.pending = 3);
    let made = SystemTime::now() + Duration::from_secs(24 * 60 * 60 + 4);
    let (_, request) = email::request(&desk.cert("current.pub"), made, &Zeroizing::new([3; 32])).expect("request");
    desk.write("request.pub", &request.armored().expect("armor"));
    let done = desk.run(&["certify", "--node", &node.at(), "--secret", ID, "--current", "current.pub", "request.pub"], &["yes", TOKEN]);
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert!(done.out.contains("not valid yet"), "{}", done.out);
}

#[test]
fn another_dao_in_the_node_gets_nothing() {
    let (node, desk) = (Node::new("on"), Desk::new());
    let at = node.at();
    let mut run = desk.start(&new_at(&["--node", &at]));
    run.say(TOKEN);
    run.hear("Request file: ");
    node.set(|s| s.founded = 8);
    desk.request("main.pub", "request.pub", 2);
    run.say("request.pub");
    run.say("yes");
    let done = run.end();
    assert!(done.code == Some(2) && done.err.contains("another DAO"), "{}", done.err);
    assert_eq!((node.sealed().len(), desk.path("key.pub").exists()), (0, false));
}

#[test]
fn a_wrong_request_is_asked_for_again_and_a_no_signs_nothing() {
    let (node, desk) = (Node::new("on"), Desk::new());
    let at = node.at();
    let other = email::main("Other", "noreply@example.org", SystemTime::now(), &Zeroizing::new([9; 32])).expect("key");
    desk.write("other.pub", &other.cert().armored().expect("armor"));
    desk.request("other.pub", "foreign.pub", 3);
    let mut run = desk.start(&new_at(&["--node", &at]));
    run.say(TOKEN);
    run.hear("Request file: ");
    let subkey = desk.request("main.pub", "request.pub", 2);
    for name in ["missing.pub", "main.pub", "foreign.pub"] {
        run.say(name);
        run.hear(&format!("{name}: "));
    }
    run.say("request.pub");
    run.hear(&subkey);
    run.say("no");
    let done = run.end();
    assert_ne!(done.code, Some(0));
    assert_eq!((node.sealed().len(), desk.path("key.pub").exists()), (0, false));
}

#[test]
fn certify_takes_the_main_key_out_and_shows_every_subkey() {
    let node = Node::new("on");
    let (desk, main, first) = in_use(&node);
    node.set(|s| s.pending = 1);
    let second = desk.request("current.pub", "request.pub", 3);
    let at = node.at();
    let args = ["certify", "--node", &at, "--secret", ID, "--current", "current.pub", "--revoke", &first.to_uppercase(),
        "--revoke", &first, "request.pub"];
    // what it will do is shown before the main key is asked for
    let mut run = desk.start(&args);
    run.hear(&second);
    assert_eq!(node.calls().len(), 0);
    run.say("yes");
    run.say(TOKEN);
    run.hear("1 of 3");
    let done = run.end();
    assert_eq!(done.code, Some(0), "{}", done.err);
    let cert = desk.cert("key.pub");
    assert_eq!(cert.signing(SystemTime::now()).expect("time"), std::slice::from_ref(&second));
    let row = |fp: &str| done.out.lines().find(|l| l.contains(fp)).unwrap_or_else(|| panic!("{fp}: {}", done.out)).to_owned();
    assert!(row(&first).contains("revoked") && !row(&first).contains("new"), "{}", done.out);
    assert!(row(&second).contains("valid") && row(&second).contains("new"), "{}", done.out);
    desk.nowhere(&done, main.armored().expect("armor").expose());
    desk.nowhere(&done, TOKEN);

    // the same, for a program
    let desk2 = Desk::new();
    for name in ["current.pub", "request.pub"] {
        desk2.write(name, &desk.read(name));
    }
    let done = desk2.run(&["certify", "--json", "--node", &at, "--secret", ID, "--current", "current.pub", "request.pub"], &["yes", TOKEN]);
    let v: Value = serde_json::from_str(&done.out).unwrap_or_else(|e| panic!("{e}: {}{}", done.out, done.err));
    assert_eq!(v["fingerprint"], main.fingerprint());
    let subkeys = v["subkeys"].as_array().expect("a list");
    let short: Vec<_> = subkeys.iter().map(|s| (s["fingerprint"].as_str().expect("text"), &s["state"], &s["new"])).collect();
    assert_eq!(short, [(&*first, &json!("valid"), &json!(false)), (&*second, &json!("valid"), &json!(true))]);
    let (made, end) = (subkeys[0]["made"].as_u64().expect("made"), subkeys[0]["runs_out"].as_u64().expect("runs out"));
    assert_eq!(end - made, 2 * 365 * 24 * 60 * 60);
}

#[test]
fn a_replayed_request_is_named_and_not_signed() {
    let node = Node::new("on");
    let (desk, main, first) = in_use(&node);
    let now = SystemTime::now();
    let at = node.at();
    // made before the first subkey was certified, and before it was revoked
    let old = desk.request("main.pub", "old.pub", 4);
    let revoked = email::revoke(&main, &desk.cert("current.pub"), &first, now).expect("revoke");
    desk.write("revoked.pub", &revoked.armored().expect("armor"));
    desk.request("current.pub", "forgets.pub", 5);
    for (current, request, says) in [("current.pub", "old.pub", "missing"), ("revoked.pub", "forgets.pub", "revoked")] {
        let done = desk.run(&["certify", "--node", &at, "--secret", ID, "--current", current, request], &["yes", TOKEN]);
        assert_eq!(done.code, Some(2), "{}", done.err);
        let named = done.err.lines().find(|l| l.contains(&first)).unwrap_or_else(|| panic!("{}", done.err));
        assert!(named.contains(says), "{named}");
        assert!(!desk.path("key.pub").exists());
    }
    assert_eq!(node.calls().len(), 0, "the main key stays where it is");

    // an old public file in the person's hand: both are named as new
    let request = desk.request("current.pub", "request.pub", 6);
    let done = desk.run(&["certify", "--node", &at, "--secret", ID, "--current", "main.pub", "request.pub"], &["no"]);
    assert_ne!(done.code, Some(0));
    for fp in [&first, &request] {
        assert!(done.err.lines().any(|l| l.contains(fp) && l.contains("new")), "{}", done.err);
    }
    assert!(!done.err.contains(&old));
}

#[test]
fn only_a_living_known_subkey_is_revoked() {
    let node = Node::new("on");
    let (desk, main, first) = in_use(&node);
    let next = desk.request("current.pub", "request.pub", 3);
    let at = node.at();
    let revoked = email::revoke(&main, &desk.cert("current.pub"), &first, SystemTime::now()).expect("revoke");
    desk.write("revoked.pub", &revoked.armored().expect("armor"));
    desk.request("revoked.pub", "after.pub", 4);
    for (current, request, which) in [("current.pub", "request.pub", "ab".repeat(20)), ("current.pub", "request.pub", next),
        ("current.pub", "request.pub", "x".into()), ("revoked.pub", "after.pub", first)] {
        let done = desk.run(&["certify", "--node", &at, "--secret", ID, "--current", current, "--revoke", &which, request], &["yes", TOKEN]);
        assert!(done.code == Some(2) && done.err.contains("--revoke"), "{which}: {}", done.err);
    }
    assert_eq!((node.calls().len(), desk.path("key.pub").exists()), (0, false));
}

#[test]
fn revoke_ends_the_key_without_the_main_key() {
    let node = Node::new("on");
    let (desk, main, first) = in_use(&node);
    let end = email::revocation(&main, SystemTime::now()).expect("end");
    let id = "ff".repeat(32);
    node.set(|s| drop(s.deposits.insert(id.clone(), end.expose().into())));
    let at = node.at();
    let args = |id: &'static str| ["revoke", "--node", &at, "--secret", id, "current.pub"].map(str::to_owned);
    let run = |args: &[String]| desk.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), &[TOKEN]);
    // the main key itself is not the end of it, and is not repeated
    let done = run(&args(ID));
    assert_eq!(done.code, Some(2), "{}", done.err);
    desk.nowhere(&done, main.armored().expect("armor").expose());
    let done = desk.run(&["revoke", "--node", &at, "--secret", &id, "current.pub"], &[TOKEN]);
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert!(desk.cert("ended.pub").ended());
    assert!(done.out.lines().any(|l| l.contains(&first) && l.contains("revoked")), "{}", done.out);
    desk.nowhere(&done, end.expose());
    desk.request("current.pub", "next.pub", 7);
    let done = desk.run(&["certify", "--node", &at, "--secret", &"0".repeat(64), "--current", "current.pub", "next.pub"], &["yes", TOKEN]);
    assert!(done.code == Some(2) && done.err.contains("not the reader"), "{}", done.err);
    assert_eq!((node.calls().last().map(String::as_str), desk.path("key.pub").exists()), (Some("vault_read"), false));
}

/// GnuPG opens the backup without this program, and what is in it does not end the key by accident.
#[test]
#[ignore = "needs gpg"]
fn gnupg_opens_the_backup_and_reads_the_files() {
    let desk = Desk::new();
    let mut run = desk.start(&new_at(&["--backup", "main.backup"]));
    run.say(PHRASE);
    run.say(PHRASE);
    run.hear("Request file: ");
    let subkey = desk.request("main.pub", "request.pub", 2);
    run.say("request.pub");
    run.say("yes");
    let done = run.end();
    assert_eq!(done.code, Some(0), "{}", done.err);

    let g = gpg::Gpg::new(false);
    let file = g.file("main.backup", desk.read("main.backup").as_bytes());
    let open = ["--pinentry-mode", "loopback", "--passphrase", PHRASE, "--decrypt", file.as_str()];
    let clear = g.run(&open, b"");
    assert!(clear.contains("DECRYPTION_OKAY") && clear.contains("GOODMDC"), "{clear}");
    let wrong = ["--pinentry-mode", "loopback", "--passphrase", "x", "--decrypt", file.as_str()];
    assert!(!g.try_run(&wrong, b"").0);
    g.run(&["--import"], clear.as_bytes());
    g.run(&["--import"], desk.read("key.pub").as_bytes());
    let fp = desk.cert("key.pub").fingerprint().to_uppercase();
    let list = || g.run(&["--with-colons", "--list-secret-keys", &fp], b"");
    let listed = list();
    assert!(listed.lines().any(|l| l.starts_with("sec:") && !l.starts_with("sec:r")), "{listed}");
    let public = g.run(&["--with-colons", "--list-keys", &fp], b"");
    assert!(public.contains(&subkey.to_uppercase()), "{public}");

    // with the colon taken away, as GnuPG's own files say it
    let end = clear.split_once("\n:-----BEGIN PGP PUBLIC").expect("the end").1;
    g.run(&["--import"], format!("-----BEGIN PGP PUBLIC{end}").as_bytes());
    let listed = g.run(&["--with-colons", "--list-keys", &fp], b"");
    assert!(listed.lines().any(|l| l.starts_with("pub:r")), "{listed}");
}
