//! A Teams bot's machine: its way out, the address Microsoft calls, and what `doctor` asks both.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::config::{Config, Listen, Teams};
use super::mode::{Away, Machine, Runs};
use super::socket::Socket;
use super::{log, Done, Fail};
use crate::bridge::ActionView;
use crate::flow::bridge::{Attempt, Connector, Got, NoSend, Sent, Stopping};
use crate::net::{Client, Limits, Outcome, Request};
use crate::store::{self, Private, Store};
use crate::teams::{self, Api, Certificate, Credential, Event, Intake, Keys, Listener, Message, Own, Pace};

pub(super) const UNTRIED: &str = "never tried with Microsoft";
const REFUSED: &str = "Microsoft does not take this client secret.";
const DAY: i64 = 86_400;

#[derive(clap::Args)]
pub(super) struct Files {
    /// Teams app certificate in PEM
    #[arg(long, value_name = "FILE", requires = "private_key_file", conflicts_with = "token_file")]
    certificate_file: Option<PathBuf>,
    /// Teams RSA private key in PEM, PKCS#8 or PKCS#1
    #[arg(long, value_name = "FILE", requires = "certificate_file")]
    private_key_file: Option<PathBuf>,
}

impl Files {
    pub fn unused(&self) -> Done<()> {
        if self.certificate_file.is_some() {
            return Err(Fail::operator("For a certificate use setup --bridge and certificate = true under [teams]."));
        }
        Ok(())
    }

    pub fn credential(&self, config: &Config, token_file: Option<&Path>) -> Done<Private> {
        if config.teams.as_ref().is_some_and(|t| t.secret_ends.is_none()) {
            section(config)?;
            let (Some(cert), Some(key)) = (&self.certificate_file, &self.private_key_file) else {
                return Err(Fail::operator("Give --certificate-file and --private-key-file."));
            };
            let cert = pem(cert, "certificate", false)?;
            let key = pem(key, "private key", true)?;
            return Ok(Private::new(format!("{}\0{}", cert.expose(), key.expose())));
        }
        self.unused()?;
        super::secret::read(config.credential(), token_file)
    }
}

fn pem(path: &Path, what: &str, private: bool) -> Done<Private> {
    const MAX: usize = 32 * 1024;
    let failed = |e| Fail::io(what, e);
    // Opening a pipe would wait for a writer.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err(Fail::operator(format!("{what}: give a regular PEM file")));
    }
    let file = std::fs::File::open(path).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() { return Err(Fail::operator(format!("{what}: give a regular PEM file"))); }
    if private { store::check_private(path, &meta).map_err(|why| Fail::operator(format!("{what}: {why}")))?; }
    let mut text = zeroize::Zeroizing::new(String::with_capacity(MAX + 1));
    file.take(MAX as u64 + 1).read_to_string(&mut text).map_err(failed)?;
    if text.len() > MAX || text.contains('\0') || text.matches("-----BEGIN ").count() != 1 {
        return Err(Fail::operator(format!("{what}: give one PEM block up to 32 KiB")));
    }
    Ok(Private::new(std::mem::take(&mut *text)))
}

enum Door {
    Tcp(TcpListener),
    Unix(Socket),
}

pub(super) struct Bot {
    own: Own,
    out: teams::Connector,
    api: Arc<Api>,
    /// Taken by the run.
    way_in: Mutex<Option<(Door, Client)>>,
    intake: OnceLock<Arc<Intake>>,
}

/// The section, if this version may run it.
pub(super) fn section(config: &Config) -> Done<&Teams> {
    let t = config.teams.as_ref().ok_or_else(|| Fail::operator("config: the section [teams] is missing"))?;
    if !t.trial {
        return Err(Fail::operator(format!("This version cannot run a bot for teams: {UNTRIED}. For a trial: trial = true under [teams].")));
    }
    Ok(t)
}

fn api(config: &Config, t: &Teams, stored: &Private, checking: bool) -> Done<Api> {
    let client = |host| config.microsoft_client(t, host).map_err(Fail::operator);
    let credential = if t.secret_ends.is_none() {
        let cert = Certificate::read(stored).map_err(Fail::operator)?;
        if checking { cert.valid(store::unix_now()).map_err(Fail::operator)?; }
        Credential::Certificate(cert)
    } else {
        if stored.expose().contains('\0') { return Err(Fail::operator("Use certificate = true instead of secret_ends.")); }
        Credential::Secret(stored.clone())
    };
    Ok(Api::with_credential(t.own.clone(), credential, client(teams::LOGIN_AT)?, client(teams::SERVICE_AT)?))
}

pub(super) async fn credential_checked(config: &Config, account: &str, stored: &Private) -> Done<()> {
    let t = section(config)?;
    if t.own.account() != account { return Err(Fail::operator("The config names another bot.")); }
    api(config, t, stored, true)?.check().await.map_err(|fault| match fault {
        teams::Fault::Secret => Fail::operator(REFUSED),
        teams::Fault::Certificate => Fail::operator("Microsoft login failed - check the certificate and registration."),
        fault => Fail::new(format!("Microsoft: {fault}")),
    })
}

impl Bot {
    /// Takes the address at once, so that one in use ends the start.
    pub async fn new(config: &Config, store: Arc<Store>) -> Done<Bot> {
        let t = section(config)?;
        let api = Arc::new(api(config, t, &store.bridge_access()?.credential, false)?);
        let door = match &t.listen {
            Listen::Tcp(at) => {
                let failed = |e| Fail::io(format!("teams.listen {at}"), e);
                Door::Tcp(TcpListener::bind(at).await.map_err(failed)?)
            }
            // the proxy's user is in the bridge's group
            Listen::Unix(path) => Door::Unix(Socket::bind_for(path, 0o660).await?),
        };
        let keys = config.microsoft_client(t, teams::KEYS_AT).map_err(Fail::operator)?;
        log::warn("trial").with("why", UNTRIED).write();
        Ok(Bot {
            own: t.own.clone(), out: teams::Connector::new(store, api.clone()), api,
            way_in: Mutex::new(Some((door, keys))), intake: OnceLock::new(),
        })
    }
}

impl Connector for Bot {
    type Ready = Message;

    fn check(&self, context: &str, v: &ActionView) -> Result<(), NoSend> {
        self.out.check(context, v)
    }

    async fn fetch(&self, reference: &str, max: u64, stopped: &dyn Fn() -> bool) -> Got {
        self.out.fetch(reference, max, stopped).await
    }

    fn no_files(&self) -> Option<&'static str> {
        self.out.no_files()
    }

    fn ready(&self, attempt: Attempt) -> Result<Message, NoSend> {
        self.out.ready(attempt)
    }

    async fn send(&self, message: Message, stop: &Stopping) -> Sent {
        self.out.send(message, stop).await
    }
}

impl Runs for Bot {
    /// Without a call: a secret that ran out must not keep out what customers write.
    async fn account(&self) -> Result<String, Away> {
        Ok(self.own.account())
    }

    async fn intake(m: &Arc<Machine<Self>>, mut stop: watch::Receiver<bool>) -> Result<(), store::Error> {
        if !m.known(&mut stop).await? { return Ok(()); }
        let bot = m.messenger();
        let Some((door, keys)) = bot.way_in.lock().unwrap_or_else(PoisonError::into_inner).take() else { return Ok(()) };
        let (room, told) = (Arc::downgrade(m), Arc::downgrade(m));
        let intake = Intake::new(
            bot.own.clone(), m.store().clone(), Keys::new(keys, Pace::default()), bot.api.clone(),
            move || room.upgrade().is_some_and(|m| m.storage().reason.is_none()),
            move |e| {
                log::teams(&e).write();
                let Some(m) = told.upgrade() else { return };
                if let Event::Keys { fetched } = e { m.read((!fetched).then(|| "no key list, so no message is taken".into())); }
            },
        );
        let intake = bot.intake.get_or_init(|| intake).clone();
        match door {
            Door::Tcp(l) => intake.run(&Listener::tcp(l)?, &stop).await,
            Door::Unix(s) => intake.run(&Listener::Unix(s.listener()), &stop).await,
        }
    }

    async fn check_credential(config: &Config, account: &str, new: &Private) -> Done<()> {
        if section(config)?.secret_ends.is_none() { return Err(Fail::operator("Stop the bridge before replacing a certificate.")); }
        credential_checked(config, account, new).await
    }

    fn set_credential(&self, new: Private) -> Done<()> {
        self.out.renew_secret(new);
        Ok(())
    }

    fn trouble(&self) -> Option<(Duration, String)> {
        self.out.trouble().map(|(since, why)| (since, why.into()))
    }

    fn certificate_end(&self) -> Option<i64> { self.api.certificate_end() }

    fn refused_calls(&self) -> Option<Value> {
        let r = self.intake.get().map(|i| i.refused()).unwrap_or_default();
        Some(json!({"token": r.token, "tenant": r.tenant, "guest": r.guest}))
    }
}

/// What the three hosts say to this machine and its credential.
pub(super) async fn hosts(config: &Config, account: &str, secret: &Private) -> Done<()> {
    let t = section(config)?;
    credential_checked(config, account, secret).await?;
    for (host, path) in [(teams::KEYS_AT, teams::KEYS_PATH), (teams::SERVICE_AT, "/")] {
        let limits = Limits { connect: Duration::from_secs(20), total: Duration::from_secs(60), reply: 4 << 20 };
        let client = config.microsoft_client(t, host).map_err(Fail::operator)?;
        let good = match client.exchange(&Request::get(path), limits).await {
            Outcome::Reply(r) => host == teams::SERVICE_AT || r.status == 200,
            _ => false,
        };
        if !good { return Err(Fail::new(format!("no answer from {host}"))); }
    }
    Ok(())
}

fn expiry(seconds: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(seconds).expect("X.509 date");
    format!("{} {:02}:{:02}:{:02} UTC", t.date(), t.hour(), t.minute(), t.second())
}

pub(super) fn trial(ends: Option<i64>) -> String {
    match ends {
        Some(at) => format!("{UNTRIED} - certificate {} {}", if at <= store::unix_now() { "ended" } else { "ends" }, expiry(at)),
        None => UNTRIED.into(),
    }
}

pub(super) fn end(t: &Teams, stored: &Private, now: i64) -> Done<String> {
    let (ends_at, ends) = if let Some(day) = t.secret_ends {
        (day.unix_timestamp(), day.date().to_string())
    } else {
        let c = Certificate::read(stored).map_err(Fail::operator)?;
        (c.ends, expiry(c.ends))
    };
    let act = "make a new one, then new-token";
    match ends_at - now {
        ..=0 => Err(Fail::operator(format!("ended on {ends} - {act}"))),
        left if left < 30 * DAY => Err(Fail::operator(format!("ends on {ends} - {act}"))),
        _ => Ok(format!("ends on {ends}")),
    }
}

const BODY: usize = 256 << 10;

/// Calls the bridge from outside the way a stranger would. Each one counts as a refused call.
pub(super) async fn probe(config: &Config) -> Done<()> {
    let client = config.public_client(section(config)?).map_err(Fail::operator)?;
    let limits = Limits { connect: Duration::from_secs(20), total: Duration::from_secs(45), reply: 64 << 10 };
    let ask = async |request: Request| match client.exchange(&request, limits).await {
        Outcome::Reply(r) => Some((r.status, r.body.is_empty())),
        _ => None,
    };
    let post = |path: &str, body: Vec<u8>| Request::post(path, body);
    match ask(post(teams::PATH, b"{}".to_vec())).await {
        Some((403, true)) => {}
        Some((status, _)) => return Err(Fail::operator(format!("answers {status}, not the bridge's 403 - look at the proxy"))),
        None => return Err(Fail::new("no answer")),
    }
    for (what, request) in [("GET", Request::get(teams::PATH)), ("another path", post("/", b"{}".to_vec()))] {
        match ask(request).await {
            Some((status, _)) if status >= 400 => {}
            Some(_) => return Err(Fail::operator(format!("the proxy takes {what}"))),
            None => return Err(Fail::new("no answer")),
        }
    }
    match ask(post(teams::PATH, vec![b' '; BODY + 1])).await {
        Some((413, _)) => Ok(()),
        Some(_) => Err(Fail::operator("the proxy passes on calls over 256 KiB")),
        // it may close before it read all, but has to be there still
        None => match ask(post(teams::PATH, b"{}".to_vec())).await {
            Some((403, true)) => Ok(()),
            _ => Err(Fail::new("no answer")),
        },
    }
}
