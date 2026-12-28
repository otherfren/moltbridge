use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand, ValueEnum};

use super::commands::Request;
use super::config::{real, Config};
use super::marker::{Marker, Standing};
use super::{log, run, secret, setup, show, socket, Done, Fail, FAILED, OPERATOR};
use crate::store::{backup, Error, Keys, Private, Store};

/// Connects a Telegram bot to the Consulate of a MoltRepublic DAO.
#[derive(Parser)]
#[command(name = "molt-bridge", version)]
struct Cli {
    #[arg(long, global = true, value_name = "FILE", default_value = "/etc/molt-bridge/config.toml")]
    config: PathBuf,
    /// Print the reply as one line of JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create key file and store, or renew the token and key of a stopped bridge
    Setup {
        /// Read the bot token from this file, not from a prompt or stdin
        #[arg(long, value_name = "FILE")]
        token_file: Option<PathBuf>,
        #[command(flatten)]
        certificate: super::teams::Files,
        /// Read the API key from this file, not from a prompt or stdin
        #[arg(long, value_name = "FILE")]
        api_key_file: Option<PathBuf>,
        /// A new bridge for the machine the DAO's bot names: run identity first
        #[arg(long)]
        bridge: bool,
    },
    /// Print the public machine key
    Identity,
    /// Write the customer list and stop admission
    Export {
        #[arg(required_unless_present = "undo", conflicts_with = "undo")]
        file: Option<PathBuf>,
        /// Resume admission
        #[arg(long)]
        undo: bool,
    },
    /// Switch the stopped bridge to the bridge mode
    Switch {
        /// Only check whether this bot can switch
        #[arg(long)]
        check: bool,
        /// Read the bot's new API key from this file, not from a prompt or stdin
        #[arg(long, value_name = "FILE")]
        api_key_file: Option<PathBuf>,
    },
    /// Check this installation without sending messages or reading updates
    Doctor {
        /// Skip Telegram and the door
        #[arg(long)]
        offline: bool,
    },
    /// Copy the stopped bridge to a new file
    Backup { file: PathBuf },
    /// Restore a backup into an empty data directory
    Restore {
        file: PathBuf,
        /// Check the backup without restoring it
        #[arg(long)]
        verify: bool,
        /// Check with a separate copy of the key
        #[arg(long, requires = "verify", value_name = "KEY")]
        key_file: Option<PathBuf>,
    },
    /// Run the bridge until SIGTERM or Ctrl-C
    Run {
        /// Start from a restored or copied state: messages and requests may repeat
        #[arg(long)]
        accept_restored_state: bool,
    },
    /// Show counts, waits and what needs a decision
    Status,
    /// Print a link that admits one customer
    Invite {
        /// Hours or days, such as 12h or 7d
        #[arg(long, value_name = "TIME", default_value = "7d", value_parser = valid)]
        valid: u32,
        /// Make this invitation even if the node cannot prove it withholds unchecked text
        #[arg(long)]
        unproven: bool,
    },
    /// List open invitations and time left
    Invites,
    /// Disable an invitation link
    RevokeInvite { id: String },
    /// List the customers with names and ids
    Customers,
    /// Hold a customer's messages and answers, but for a message already on its way to the DAO
    Block { customer: i64 },
    Unblock { customer: i64 },
    /// Delete a customer and all that is stored about them, once nothing is unfinished
    Remove {
        customer: i64,
        /// Give up their messages and answers that were not sent yet
        #[arg(long)]
        discard: bool,
    },
    /// Email: say that a customer's address works again
    Reachable { customer: String },
    /// Say whether an uncertain part of an answer arrived
    Resolve {
        answer: String,
        /// As status shows it, from 1
        part: u32,
        outcome: Outcome,
    },
    /// Let the door drop a failed answer the DAO was not told of
    Settle {
        answer: String,
        /// Bridge mode: end a reply that waits, after `settle` showed what was sent
        #[arg(long)]
        rest: bool,
    },
    /// Send an undecided message again, or close it
    Decide {
        message: String,
        /// As status shows them, such as 1-2
        keys: Keys,
        what: Decision,
    },
    /// Store a renewed API key
    NewKey {
        #[arg(long, value_name = "FILE")]
        api_key_file: Option<PathBuf>,
    },
    /// Store a renewed bot token
    NewToken {
        #[arg(long, value_name = "FILE")]
        token_file: Option<PathBuf>,
        #[command(flatten)]
        certificate: super::teams::Files,
    },
    /// Teams: write the app package for the administrator
    TeamsPackage(super::package::Package),
    /// For whoever holds the main key of a mailbox, on their own machine
    #[command(subcommand)]
    Pgp(super::pgp::Pgp),
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Outcome {
    Sent,
    Failed,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Decision {
    Again,
    Close,
}

/// Seconds, up to a year.
fn valid(text: &str) -> Result<u32, String> {
    let unit = if text.ends_with('h') { 3600 } else { 86_400 };
    let number = text.strip_suffix(['h', 'd']).and_then(|n| n.parse::<u32>().ok()).and_then(|n| n.checked_mul(unit));
    number.filter(|s| (1..=365 * 86_400).contains(s)).ok_or("hours or days up to a year, such as 12h or 7d".into())
}

pub fn main() -> ExitCode {
    // keys and texts are in memory: no core dump, and no other process of this user looks in
    if let Err(e) = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable) {
        let _ = writeln!(std::io::stderr(), "core dumps cannot be turned off: {e}");
        return ExitCode::from(FAILED);
    }
    // a library's panic text could quote a record
    std::panic::set_hook(Box::new(|p| {
        let at = p.location().map(|l| format!("{}:{}", l.file().rsplit('/').next().unwrap_or_default(), l.line()));
        super::log::alert("panic").with("at", at.unwrap_or_default()).write();
    }));
    // key, store and socket are nobody else's
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => return usage(&e),
    };
    let report = match &cli.command {
        Command::Doctor { offline } => Some(Request::Doctor { offline: *offline }),
        // the check asks the DAO only with the key it is given
        Command::Switch { check: true, api_key_file } => {
            match api_key_file.as_deref().map(|f| super::secret::read("New API key", Some(f))).transpose() {
                Ok(key) => Some(Request::SwitchCheck { key }),
                Err(Fail { code, text }) => {
                    let _ = writeln!(std::io::stderr(), "{text}");
                    return ExitCode::from(code);
                }
            }
        }
        _ => None,
    };
    if let Some(request) = report {
        let (code, text) = super::doctor::report(Config::load(&cli.config), request, cli.json);
        let _ = writeln!(std::io::stdout(), "{text}");
        return ExitCode::from(code);
    }
    let running = matches!(cli.command, Command::Run { .. });
    match act(cli) {
        Ok(text) => {
            let _ = if text.is_empty() { Ok(()) } else { writeln!(std::io::stdout(), "{text}") };
            ExitCode::SUCCESS
        }
        Err(Fail { code, text }) => {
            if running {
                log::alert("ended").with("error", text.replace('\n', " ")).write();
            } else {
                let _ = writeln!(std::io::stderr(), "{text}");
            }
            ExitCode::from(code)
        }
    }
}

/// clap repeats what it does not understand, which could be a secret.
fn usage(e: &clap::Error) -> ExitCode {
    let help = matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion);
    // the address of a node has a colon too
    let secret = |a: &str| a.contains("mrk_") || a.contains(':') && super::vault::address(a).is_err();
    if !help && std::env::args().any(|a| secret(&a)) {
        let _ = writeln!(std::io::stderr(), "Tokens and keys are never arguments: use a prompt, stdin or a file.");
        return ExitCode::from(OPERATOR);
    }
    let _ = e.print();
    if help { ExitCode::SUCCESS } else { ExitCode::from(OPERATOR) }
}

fn backup_failed(e: Error) -> Fail {
    use std::io::ErrorKind::{AlreadyExists, InvalidData, UnexpectedEof};
    match e {
        Error::Io(e) if e.kind() == AlreadyExists => Fail::operator("Destination already exists."),
        Error::Db(e) => match *e {
            redb::Error::Io(e) if !matches!(e.kind(), InvalidData | UnexpectedEof) => Fail::io("backup", e),
            redb::Error::DatabaseAlreadyOpen => Fail::new("File in use."),
            _ => Fail::operator("Backup incomplete or damaged."),
        },
        Error::Unseal(_) | Error::Malformed(_) | Error::Inconsistent => Fail::operator("Backup incomplete or damaged."),
        e => e.into(),
    }
}

fn local(config: &Config, request: &Request) -> Done<serde_json::Value> {
    // Never hand a PEM pair to a running program that might interpret it as a secret.
    let pair = matches!(request, Request::NewToken { .. }) && config.teams.as_ref().is_some_and(|t| t.secret_ends.is_none());
    let store = match Store::open(&config.data_dir, &config.key_file) {
        Err(Error::Locked) if pair => return Err(Fail::operator("Stop the bridge before replacing a certificate.")),
        Err(Error::Locked) => return run::unless_ended(socket::call(config, request))?,
        Err(Error::Missing) if matches!(request, Request::Identity {}) => return super::mode::first_identity(config),
        Err(Error::Missing) => return Err(Fail::operator("No bridge here yet: run setup first.")),
        Err(Error::Io(_)) if !config.key_file.exists() => return Err(run::missing_key()),
        other => other?,
    };
    let renewal = matches!(request, Request::NewKey { .. } | Request::NewToken { .. });
    if pair && !store.is_bridge() { return Err(Fail::operator("A certificate needs a Teams bridge.")); }
    if renewal && !store.is_bridge() {
        // the API key mode takes both from the running bridge alone
        drop(store);
        return run::unless_ended(socket::call(config, request))?;
    }
    let api = !store.is_bridge() && store.bot()?.is_some() && store.current_door_key()?.is_some();
    if (!api && !store.is_bridge()) || store.lineage()?.is_none() {
        // before the setup the machine has its key already, so the DAO can name it
        if let (Request::Identity {}, false, None) = (request, api, store.lineage()?) {
            return Ok(serde_json::json!({"ok": true, "machine_key": store.ensure_machine_key()?.public()}));
        }
        return Err(run::unfinished());
    }
    if let Request::Identity {} = request {
        if let Some(key) = store.machine_key()? {
            return Ok(serde_json::json!({"ok": true, "machine_key": key.public()}));
        }
    }
    let marker = Marker::new(&config.marker_file)?;
    if marker.standing(&store)? != Standing::Current {
        return Err(run::restored());
    }
    let commits = store.commits();
    let reply = match request {
        Request::Identity {} => serde_json::json!({"ok": true, "machine_key": store.ensure_machine_key()?.public()}),
        Request::Export { undo } => super::commands::export(&store, *undo)?,
        Request::NewKey { .. } | Request::NewToken { .. } => super::mode::renew(config, &store, request)?,
        Request::AskMailKey { .. } | Request::TakeMailKey { .. } | Request::MailKey {} => super::mailkey::act(&store, request)?,
        _ => unreachable!(),
    };
    if commits.has_changed().expect("store holds sender") {
        marker.update(&store)?;
    }
    Ok(reply)
}

/// The file is made first: a place that cannot be written stops no admission.
fn export(config: &Config, file: &Path) -> Done<serde_json::Value> {
    let mut stopped = false;
    crate::file::put_made(file, false, |mut new, _| {
        let reply = local(config, &Request::Export { undo: false })?;
        stopped = true;
        let list = &reply["list"];
        let count = list["customers"].as_array().ok_or_else(|| Fail::new("Missing customer list."))?.len();
        new.write_all(list.to_string().as_bytes())?;
        Ok(serde_json::json!({"ok": true, "customers": count, "digest": list["digest"]}))
    })
    .map_err(|e: Fail| match stopped {
        true => Fail::operator("File write failed after admission stopped - export again to a new file."),
        false => e,
    })
}

fn act(cli: Cli) -> Done<String> {
    if let Command::Run { accept_restored_state } = cli.command {
        return run::run(|| Config::load(&cli.config), accept_restored_state).map(|()| String::new());
    }
    if let Command::Pgp(what) = cli.command {
        return super::pgp::act(what, cli.json, |request| local(&Config::load(&cli.config)?, &request));
    }
    let config = Config::load(&cli.config)?;
    if let Command::Backup { file } | Command::Export { file: Some(file), .. } = &cli.command {
        let path = real(file);
        if path.starts_with(real(&config.data_dir)) || path == real(&config.marker_file) {
            return Err(Fail::operator("Choose a new file outside the data directory, separate from the marker."));
        }
    }
    if let Command::TeamsPackage(p) = &cli.command {
        let t = config.teams.as_ref().ok_or_else(|| Fail::operator("config: the section [teams] is missing"))?;
        let done = super::package::write(p, t)?;
        return Ok(if cli.json { show::json(&serde_json::json!({"ok": true, "done": done})) } else { done });
    }
    let mut target = None;
    let request = match cli.command {
        Command::Doctor { .. } | Command::Run { .. } | Command::Switch { check: true, .. } | Command::Pgp(_) | Command::TeamsPackage(_) => unreachable!(),
        Command::Switch { check: false, api_key_file } => {
            let done = super::mode::switch(&config, api_key_file.as_deref())?;
            return Ok(if cli.json { show::json(&done) } else { show::text(&Request::SwitchCheck { key: None }, &done) });
        }
        Command::Setup { token_file, api_key_file, bridge, certificate } => {
            let done = if bridge {
                super::mode::setup(&config, token_file.as_deref(), api_key_file.as_deref(), &certificate)?
            } else {
                certificate.unused()?;
                setup::setup(&config, token_file.as_deref(), api_key_file.as_deref())?
            };
            return Ok(match (cli.json, bridge) {
                (true, _) => show::json(&done),
                (false, true) => show::text(&Request::SwitchCheck { key: None }, &done),
                (false, false) => show::setup(&done),
            });
        }
        Command::Export { file, undo } => {
            if file.as_ref().is_some_and(|f| f.symlink_metadata().is_ok()) {
                return Err(Fail::operator("Destination already exists."));
            }
            target = file;
            Request::Export { undo }
        }
        Command::Backup { file } => {
            let marked = Marker::new(&config.marker_file)?.marked()?;
            let report = backup::make(&config.data_dir, &config.key_file, &file)?;
            return Ok(show::backup(report, marked, false, cli.json));
        }
        Command::Restore { file, verify, key_file } => {
            let marked = Marker::new(&config.marker_file)?.marked()?;
            let key = key_file.as_deref().unwrap_or(&config.key_file);
            let report = backup::restore(&config.data_dir, key, &file, verify).map_err(backup_failed)?;
            return Ok(show::backup(report, marked, !verify, cli.json));
        }
        Command::Identity => Request::Identity {},
        Command::Status => Request::Status {},
        Command::Invite { valid, unproven } => Request::Invite { seconds: valid, unproven },
        Command::Invites => Request::Invites {},
        Command::RevokeInvite { id } => Request::RevokeInvite { id: Private::new(id) },
        Command::Customers => Request::Customers {},
        Command::Block { customer } => Request::Block { customer },
        Command::Unblock { customer } => Request::Unblock { customer },
        Command::Remove { customer, discard } => Request::Remove { customer, discard },
        Command::Resolve { answer, part, outcome } => {
            Request::Resolve { answer, part, arrived: outcome == Outcome::Sent }
        }
        Command::Reachable { customer } => Request::Reachable { customer },
        Command::Settle { answer, rest } => Request::Settle { answer, rest },
        Command::Decide { message, keys, what } => Request::Decide { message, keys, again: what == Decision::Again },
        Command::NewKey { api_key_file } => Request::NewKey { key: secret::read("API key", api_key_file.as_deref())? },
        Command::NewToken { token_file, certificate } => {
            Request::NewToken { token: certificate.credential(&config, token_file.as_deref())? }
        }
    };
    let reply = match request {
        Request::Export { undo: false } => export(&config, &target.expect("clap requires a file"))?,
        Request::Identity {} | Request::Export { .. } | Request::NewKey { .. } | Request::NewToken { .. } => {
            local(&config, &request)?
        }
        _ => run::unless_ended(socket::call(&config, &request))??,
    };
    if let Some(warning) = reply["warning"].as_str() {
        let _ = writeln!(std::io::stderr(), "{warning}");
    }
    Ok(if cli.json { show::json(&reply) } else { show::text(&request, &reply) })
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_link_is_valid_for_hours_or_days() {
        assert_eq!((valid("12h"), valid("7d")), (Ok(43_200), Ok(604_800)));
        for bad in ["", "7", "h", "0d", "-1d", "366d", "99999999999d", "1w"] {
            assert!(valid(bad).is_err(), "{bad}");
        }
    }
}
