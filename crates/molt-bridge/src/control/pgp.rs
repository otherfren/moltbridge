//! Commands for the holder of a mailbox's main key, a member who need not be the operator of the bridge:
//! only public files go between the two. They need no bridge, no config and no store.
//! The main key goes from memory to the Vault or into a backup under a passphrase, and nowhere else.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, Read, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::commands::Request as Asked;
use super::config::real;
use super::vault::{self, Dao, Handed, Node};
use super::{run, secret, show, Done, Fail};
use crate::email::{self, Broken, Cert, MainKey, Request, State};
use crate::file;
use crate::store::Private;

pub(super) const NO_VAULT: &str = "No Vault here. The main key will lie with you alone.";
const MAIN: &str = "main.pub";
const KEY: &str = "key.pub";
const ENDED: &str = "ended.pub";
const REQUEST: &str = "request.pub";
const WKD: &str = "openpgpkey";
/// The rounds of an OpenPGP passphrase cost a guesser little: length has to do it.
const PASSPHRASE: usize = 20;

#[derive(Subcommand)]
pub(super) enum Pgp {
    /// Make the main key of a mailbox and certify the bridge's first signing key
    New {
        #[command(flatten)]
        place: Place,
        /// The mailbox
        #[arg(long)]
        address: String,
        /// Shown to customers beside the address, for good
        #[arg(long)]
        name: String,
    },
    /// Certify a new signing key of the bridge; writes key.pub
    Certify {
        #[command(flatten)]
        kept: Kept,
        /// The public key customers have now, to compare with
        #[arg(long, value_name = "FILE")]
        current: PathBuf,
        /// Revoke this signing key too, by its fingerprint
        #[arg(long, value_name = "FINGERPRINT")]
        revoke: Vec<String>,
        /// What `pgp request` wrote on the bridge
        request: PathBuf,
    },
    /// End the whole key for good; writes ended.pub
    Revoke {
        #[command(flatten)]
        kept: Kept,
        /// The public key customers have now
        current: PathBuf,
    },
    /// On the bridge: make a signing key; writes request.pub
    Request {
        /// main.pub, or for a renewal the public key customers have now
        current: PathBuf,
    },
    /// On the bridge: take key.pub, and sign with it from now on
    Accept { key: PathBuf },
    /// On the bridge: write the folder openpgpkey for the web server's .well-known
    Wkd,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub(super) struct Place {
    /// MCP port of your seat's node on this machine, whose DAO has a Vault
    #[arg(long, value_name = "127.0.0.1:PORT")]
    node: Option<String>,
    /// Without a Vault: main key and revocation in this file, under a passphrase
    #[arg(long, value_name = "FILE")]
    backup: Option<PathBuf>,
}

#[derive(Args)]
pub(super) struct Kept {
    #[command(flatten)]
    place: Place,
    /// Id of the deposit in the Vault. Your seat must be its elected reader
    #[arg(long, value_name = "ID", required_unless_present = "backup", conflicts_with = "backup")]
    secret: Option<String>,
}

enum From {
    Node(std::net::SocketAddr, String),
    Backup(PathBuf),
}

/// `bridge` asks the store or the bridge that runs over it.
pub(super) fn act(what: Pgp, json: bool, bridge: impl Fn(Asked) -> Done<Value>) -> Done<String> {
    match what {
        Pgp::Request { current } => ask(&current, json, bridge),
        Pgp::Accept { key } => {
            let told = bridge(Asked::TakeMailKey { cert: cert(&key)?.armored().map_err(broken(key.display()))? })?;
            Ok(if json { show::json(&told) } else { taken_key(&told) })
        }
        Pgp::Wkd => wkd(json, bridge),
        Pgp::New { place, address, name } => new(place, &address, &name, json),
        Pgp::Certify { kept, current, revoke, request } => certify(kept, &current, &revoke, &request, json),
        Pgp::Revoke { kept, current } => revoke(kept, &current, json),
    }
}

fn ask(current: &Path, json: bool, bridge: impl Fn(Asked) -> Done<Value>) -> Done<String> {
    free(Path::new(REQUEST))?;
    let told = bridge(Asked::AskMailKey { cert: cert(current)?.armored().map_err(broken(current.display()))? })?;
    put(Path::new(REQUEST), told["request"].as_str().unwrap_or_default())?;
    if json { return Ok(show::json(&told)); }
    let word = |name: &str| told[name].as_str().unwrap_or_default().to_owned();
    let other = if told["other_main"] == true { "\nThis is another main key than the one in use." } else { "" };
    Ok(format!(
        "Main key {}{other}\nSigning key {}\nWritten: {REQUEST}. Give it to the holder of the main key and compare the signing key by voice.",
        word("main"), word("fingerprint"),
    ))
}

fn taken_key(told: &Value) -> String {
    if let Some(done) = told["done"].as_str() { return done.to_owned(); }
    let word = |name: &str| told[name].as_str().unwrap_or_default().to_owned();
    let until = told["runs_out"].as_u64().and_then(|t| u32::try_from(t).ok()).map(day).unwrap_or_default();
    format!("Main key {}\nSigning key {}, runs out {until}\nMails are signed with it from now on. Next: molt-bridge pgp wkd", word("main"), word("fingerprint"))
}

fn wkd(json: bool, bridge: impl Fn(Asked) -> Done<Value>) -> Done<String> {
    free(Path::new(WKD))?;
    let told = bridge(Asked::MailKey {})?;
    let word = |name: &str| told[name].as_str().unwrap_or_default().to_owned();
    let cert = Cert::from_armored(&word("cert")).map_err(broken("public key"))?;
    for (name, bytes) in email::directory(&word("address"), &cert).map_err(broken("public key"))? {
        let path = Path::new(WKD).join(name);
        let failed = |e| Fail::io(path.display(), e);
        path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(failed)?;
        std::fs::write(&path, bytes).map_err(failed)?;
        // the web server has to read them, whatever the umask
        for (path, mode) in path.ancestors().take_while(|p| !p.as_os_str().is_empty()).zip([0o644, 0o755, 0o755, 0o755]) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(failed)?;
        }
    }
    if json { return Ok(show::json(&json!({"ok": true, "fingerprint": cert.fingerprint(), "files": [WKD]}))); }
    Ok(format!("Main key {}\nWritten: {WKD}. Copy it into the folder .well-known of the web server.", cert.fingerprint()))
}

fn new(place: Place, address: &str, name: &str, json: bool) -> Done<String> {
    free(Path::new(MAIN))?;
    free(Path::new(KEY))?;
    let now = SystemTime::now();
    let mut random = Zeroizing::new([0; 32]);
    let mut make = || {
        getrandom::getrandom(&mut *random).map_err(|e| Fail::new(format!("random: {e}")))?;
        let main = email::main(name, address, now, &random).map_err(broken("main key"))?;
        let end = email::revocation(&main, now).map_err(broken("revocation"))?;
        Done::Ok((main, end))
    };
    let (main, end, vault) = match (&place.node, &place.backup) {
        (Some(node), _) => {
            let node = Node::new(vault::address(node)?, secret::read("Seat token", None)?);
            let dao = run::unless_ended(node.dao())??;
            say(&format!("DAO: {}", dao.name));
            let (main, end) = make()?;
            (main, end, Some((node, dao)))
        }
        (None, Some(backup)) => {
            free(backup)?;
            if [MAIN, KEY].iter().any(|name| real(Path::new(name)) == real(backup)) {
                return Err(Fail::operator(format!("--backup: {MAIN} and {KEY} are names of the public files.")));
            }
            say(NO_VAULT);
            let phrase = new_passphrase()?;
            let (main, end) = make()?;
            let locked = email::lock(&main, &end, &phrase).map_err(broken("backup"))?;
            put(backup, &locked)?;
            // what lies there now is what counts
            open_backup(backup, &phrase)?;
            (main, end, None)
        }
        (None, None) => unreachable!("clap requires one"),
    };
    let public = main.cert();
    put(Path::new(MAIN), &public.armored().map_err(broken(MAIN))?)?;
    say(&format!("Main key {}\n{MAIN} is written. Give it to the operator of the bridge, who runs: molt-bridge pgp request {MAIN}", main.fingerprint()));

    let mut handed = Handed::default();
    let mut finish = || {
        let request = asked_request(&public)?;
        let cert = email::certify(&main, &request, SystemTime::now()).map_err(broken("request"))?;
        hand_over(&cert, &main, &end, vault.as_ref(), &mut handed)?;
        Ok(cert)
    };
    let done = finish();
    let lost = |e: Fail| Fail { text: match &place.backup {
        None if handed.maybe_both() => format!(
            "{}\nThe key may be in the Vault. Look for the votes `{}` and `{}`{}.\n\
             If both are there and get sealed, its elected reader runs, in another folder with {MAIN} and the request: \
             molt-bridge pgp certify --node .. --secret ID --current {MAIN} REQUEST\n\
             If not, decline the one there is, delete {MAIN} and start again.",
            e.text, deposit_name(&main), deposit_name_of_end(&main),
            handed.votes.iter().map(|v| format!(", {v}")).collect::<String>(),
        ),
        None if handed.unanswered || !handed.votes.is_empty() => format!(
            "{}\nThe main key is gone. Decline the vote on `{}`, delete {MAIN} and start again.", e.text, deposit_name_of_end(&main),
        ),
        None => format!("{}\nThe main key is gone. Delete {MAIN} and start again.", e.text),
        Some(b) => format!("{}\nGo on with: molt-bridge pgp certify --backup {} --current {MAIN} REQUEST", e.text, b.display()),
    }, ..e };
    report(&done.map_err(lost)?, Some(&public), &[MAIN, KEY], &handed.votes, json)
}

fn deposit_name(main: &MainKey) -> String {
    format!("mail key {}", main.fingerprint())
}

fn deposit_name_of_end(main: &MainKey) -> String {
    format!("mail key end {}", main.fingerprint())
}

/// The public key goes to its place only once the deposits are up for a vote.
fn hand_over(cert: &Cert, main: &MainKey, end: &Private, vault: Option<&(Node, Dao)>, handed: &mut Handed) -> Done<()> {
    let text = cert.armored().map_err(broken(KEY))?;
    let Some((node, dao)) = vault else {
        return put(Path::new(KEY), &text);
    };
    free(Path::new(KEY))?;
    let (name, name_of_end) = (deposit_name(main), deposit_name_of_end(main));
    let armored = main.armored().map_err(broken("main key"))?;
    let made = file::put_made(Path::new(KEY), false, |mut new, _| {
        new.write_all(text.as_bytes())?;
        // if only one arrives, it is the one that gives nothing away
        let deposits = [(name_of_end.as_str(), "revocation", end), (name.as_str(), "key", &armored)];
        run::unless_ended(node.deposit(dao, deposits, handed))?
    });
    made.or_else(|e| in_place(Path::new(KEY), &text, e))
}

/// Asks until there is a request for this main key, then for the person's word.
fn asked_request(main: &Cert) -> Done<Request> {
    loop {
        let path = PathBuf::from(line("Request file: ")?);
        let good = request(&path).and_then(|r| {
            let changes = r.cert().since(main).map_err(broken(path.display()))?;
            // certified by this key, which is new: nobody can have made it by the way shown here
            if changes.new.is_empty() { Ok(r) } else { Err(Fail::operator(format!("{}: holds other signing keys", path.display()))) }
        });
        match good {
            Ok(request) => {
                say(&format!("Signing key of the bridge: {}", request.fingerprint()));
                agree("Did the operator see the same on the bridge? yes/no: ")?;
                return Ok(request);
            }
            Err(e) => say(&e.text),
        }
    }
}

fn certify(kept: Kept, current: &Path, revoke: &[String], asked: &Path, json: bool) -> Done<String> {
    let from = kept.from()?;
    free(Path::new(KEY))?;
    let now = SystemTime::now();
    let (before, asked_by) = (cert(current)?, asked.display());
    let asked = request(asked)?;
    let revoke = to_revoke(revoke, &before, now)?;

    // all that needs no main key comes first: an old request must not cost a look at it
    let known = asked.cert();
    nothing_lost(&known, &before, &asked_by.to_string())?;
    let changes = known.since(&before).map_err(broken(&asked_by))?;
    let mut plan = format!("Main key {}\n", known.fingerprint());
    for s in known.subkeys(now).map_err(broken(&asked_by))? {
        let does = if revoke.contains(&s.fingerprint) { "will be revoked" } else { "stays" };
        let new = if changes.new.contains(&s.fingerprint) { ", new: not in the current public key" } else { "" };
        let _ = writeln!(plan, "  {}  {does}, {}{new}", s.fingerprint, state(s.state));
    }
    let _ = write!(plan, "  {}  new, will be certified", asked.fingerprint());
    say(&plan);
    agree("Did the operator see the same new key on the bridge, and is the rest right? yes/no: ")?;

    let main = MainKey::from_armored(&from.take(false)?).map_err(broken("main key"))?;
    // the holders may have taken a day
    let now = SystemTime::now();
    let mut done = email::certify(&main, &asked, now).map_err(broken(&asked_by))?;
    for subkey in &revoke {
        done = email::revoke(&main, &done, subkey, now).map_err(broken("--revoke"))?;
    }
    drop(main);
    nothing_lost(&done, &before, KEY)?;
    put(Path::new(KEY), &done.armored().map_err(broken(KEY))?)?;
    report(&done, Some(&before), &[KEY], &[], json)
}

fn revoke(kept: Kept, current: &Path, json: bool) -> Done<String> {
    let from = kept.from()?;
    free(Path::new(ENDED))?;
    let before = cert(current)?;
    if before.ended() {
        return Err(Fail::operator(format!("{}: {}", current.display(), Broken::Ended)));
    }
    let ended = email::end(&before, &from.take(true)?).map_err(broken("revocation"))?;
    put(Path::new(ENDED), &ended.armored().map_err(broken(ENDED))?)?;
    report(&ended, Some(&before), &[ENDED], &[], json)
}

impl Kept {
    fn from(self) -> Done<From> {
        match (self.place.node, self.secret, self.place.backup) {
            (Some(node), Some(id), _) => {
                vault::deposit_id(&id)?;
                Ok(From::Node(vault::address(&node)?, id))
            }
            (_, _, Some(backup)) => Ok(From::Backup(backup)),
            _ => unreachable!("clap requires one"),
        }
    }
}

impl From {
    /// The main key, or what ends it.
    fn take(&self, end: bool) -> Done<Private> {
        match self {
            From::Node(at, id) => {
                let node = Node::new(*at, secret::read("Seat token", None)?);
                let told = |have, need| say(&format!("{have} of {need} holders have answered. This can take a day; Ctrl-C and again is fine."));
                run::unless_ended(node.read(id, told))?
            }
            From::Backup(path) => {
                let (main, revocation) = open_backup(path, &secret::read("Passphrase", None)?)?;
                Ok(if end { revocation } else { main })
            }
        }
    }
}

/// The library binds what the request shows. What an old one leaves out would be gone or valid again.
pub(super) fn nothing_lost(after: &Cert, before: &Cert, what: &str) -> Done<()> {
    let changes = after.since(before).map_err(broken(what))?;
    let missing = changes.missing.iter().map(|f| format!("\n  {f}  missing"));
    let lost: String = missing.chain(changes.unrevoked.iter().map(|f| format!("\n  {f}  revoked, but not here"))).collect();
    match lost.as_str() {
        "" => Ok(()),
        lost => Err(Fail::operator(format!(
            "{what} does not hold all of the current public key:{lost}\nThe operator has to make the request anew, from the current public key."
        ))),
    }
}

fn to_revoke(given: &[String], before: &Cert, now: SystemTime) -> Done<Vec<String>> {
    let known = before.subkeys(now).map_err(broken("current public key"))?;
    let mut all = Vec::new();
    for text in given {
        let id = text.replace(' ', "").to_ascii_lowercase();
        match known.iter().find(|s| s.fingerprint == id) {
            Some(_) if all.contains(&id) => {}
            Some(s) if s.state != State::Revoked => all.push(id),
            Some(_) => return Err(Fail::operator(format!("--revoke: {id} is revoked already."))),
            None => return Err(Fail::operator("--revoke: not a signing key of the current public key.")),
        }
    }
    Ok(all)
}

fn report(cert: &Cert, before: Option<&Cert>, files: &[&str], votes: &[u64], json: bool) -> Done<String> {
    let of = broken("public key");
    let subkeys = cert.subkeys(SystemTime::now()).map_err(&of)?;
    let new = before.map(|b| cert.since(b)).transpose().map_err(&of)?.unwrap_or_default().new;
    if json {
        let rows: Vec<_> = subkeys.iter().map(|s| json!({
            "fingerprint": s.fingerprint, "made": s.made, "runs_out": s.runs_out, "state": state(s.state),
            "new": new.contains(&s.fingerprint),
        })).collect();
        return Ok(show::json(&json!({
            "ok": true, "fingerprint": cert.fingerprint(), "ended": cert.ended(), "subkeys": rows, "files": files, "votes": votes,
        })));
    }
    let mut out = format!("Main key {}{}\nSigning keys:", cert.fingerprint(), if cert.ended() { ", ended" } else { "" });
    for s in &subkeys {
        let mark = if new.contains(&s.fingerprint) { ", new" } else { "" };
        let _ = write!(out, "\n  {}  made {}, runs out {}, {}{mark}", s.fingerprint, day(s.made), day(s.runs_out), state(s.state));
    }
    let _ = write!(out, "\nWritten: {}", files.join(", "));
    if let [end, key] = votes {
        let _ = write!(out, "\nVotes: {end} and {key}. Give {KEY} to the operator only once both deposits are sealed.");
    }
    Ok(out)
}

fn state(state: State) -> &'static str {
    match state {
        State::Valid => "valid",
        State::Early => "not valid yet",
        State::RunOut => "run out",
        State::Revoked => "revoked",
    }
}

fn day(seconds: u32) -> String {
    email::day(UNIX_EPOCH + Duration::from_secs(seconds.into()))
}

fn new_passphrase() -> Done<Private> {
    let phrase = secret::read("New passphrase", None)?;
    if phrase.expose().len() < PASSPHRASE || !phrase.expose().is_ascii() {
        return Err(Fail::operator(format!("The passphrase needs {PASSPHRASE} plain characters or more, such as six random words.")));
    }
    if secret::read("The same again", None)? != phrase {
        return Err(Fail::operator("The two passphrases differ."));
    }
    Ok(phrase)
}

fn open_backup(path: &Path, passphrase: &Private) -> Done<(Private, Private)> {
    email::unlock(&read(path, 4 * email::FILE_MAX)?, passphrase).map_err(broken(path.display()))
}

fn cert(path: &Path) -> Done<Cert> {
    Cert::from_armored(&read(path, email::FILE_MAX)?).map_err(broken(path.display()))
}

fn request(path: &Path) -> Done<Request> {
    Request::from_armored(&read(path, email::FILE_MAX)?).map_err(broken(path.display()))
}

fn read(path: &Path, most: usize) -> Done<String> {
    let failed = |e| Fail::io(path.display(), e);
    // a pipe would block
    if !path.metadata().map_err(failed)?.is_file() {
        return Err(Fail::operator(format!("{}: not a file", path.display())));
    }
    let mut text = String::new();
    File::open(path).map_err(failed)?.take(most as u64 + 1).read_to_string(&mut text).map_err(failed)?;
    Ok(text)
}

fn put(path: &Path, text: &str) -> Done<()> {
    let made = file::put(path, text.as_bytes(), false).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => taken(path),
        _ => Fail::io(path.display(), e),
    });
    made.or_else(|e| in_place(path, text, e))
}

/// The last step, to have the folder on the disk too, can fail with the file in its place.
fn in_place(path: &Path, text: &str, e: Fail) -> Done<()> {
    if !read(path, text.len()).is_ok_and(|there| there == text) {
        return Err(e);
    }
    say(&format!("{} is written, but a power cut now could take it: {}", path.display(), e.text));
    Ok(())
}

fn free(path: &Path) -> Done<()> {
    if path.symlink_metadata().is_ok() { Err(taken(path)) } else { Ok(()) }
}

fn taken(path: &Path) -> Fail {
    Fail::operator(format!("{} already exists. Work in an empty folder.", path.display()))
}

fn broken(what: impl std::fmt::Display) -> impl Fn(Broken) -> Fail {
    move |e| Fail::operator(format!("{what}: {e}"))
}

/// What goes on; the result alone goes to stdout.
fn say(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

fn agree(question: &str) -> Done<()> {
    match line(question)?.as_str() {
        "yes" => Ok(()),
        _ => Err(Fail::operator("Nothing was certified.")),
    }
}

fn line(question: &str) -> Done<String> {
    let _ = write!(io::stderr(), "{question}");
    let read = || {
        let mut line = String::new();
        io::stdin().lock().take(4096).read_line(&mut line).map(|_| line)
    };
    let given = run::unless_ended(async { tokio::task::spawn_blocking(read).await.map_err(io::Error::other)? })?;
    match given.map_err(|e| Fail::io("stdin", e))?.trim() {
        "" => Err(Fail::new("Nothing was given.")),
        line => Ok(line.to_owned()),
    }
}
