//! A Teams bot's machine: its way out, the address Microsoft calls, and what `doctor` asks both.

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
use crate::teams::{self, Api, Event, Intake, Keys, Listener, Message, Own, Pace};

pub(super) const UNTRIED: &str = "never tried with Microsoft";
const REFUSED: &str = "Microsoft does not take this client secret.";
const DAY: i64 = 86_400;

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

fn api(config: &Config, t: &Teams, secret: &Private) -> Done<Api> {
    let client = |host| config.microsoft_client(t, host).map_err(Fail::operator);
    Ok(Api::new(t.own.clone(), secret.clone(), client(teams::LOGIN_AT)?, client(teams::SERVICE_AT)?))
}

/// A secret is taken only when Microsoft gives a token for it.
pub(super) async fn secret_checked(config: &Config, account: &str, secret: &Private) -> Done<()> {
    let t = section(config)?;
    if t.own.account() != account { return Err(Fail::operator("The config names another bot.")); }
    api(config, t, secret)?.check().await.map_err(|fault| match fault {
        teams::Fault::Secret => Fail::operator(REFUSED),
        fault => Fail::new(format!("Microsoft: {fault}")),
    })
}

impl Bot {
    /// Takes the address at once, so that one in use ends the start.
    pub async fn new(config: &Config, store: Arc<Store>) -> Done<Bot> {
        let t = section(config)?;
        let api = Arc::new(api(config, t, &store.bridge_access()?.credential)?);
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
        secret_checked(config, account, new).await
    }

    fn set_credential(&self, new: Private) -> Done<()> {
        self.out.renew_secret(new);
        Ok(())
    }

    fn trouble(&self) -> Option<(Duration, String)> {
        self.out.trouble().map(|(since, why)| (since, why.into()))
    }

    fn refused_calls(&self) -> Option<Value> {
        let r = self.intake.get().map(|i| i.refused()).unwrap_or_default();
        Some(json!({"token": r.token, "tenant": r.tenant, "guest": r.guest}))
    }
}

/// What the three hosts say to this machine and its secret.
pub(super) async fn hosts(config: &Config, account: &str, secret: &Private) -> Done<()> {
    let t = section(config)?;
    secret_checked(config, account, secret).await?;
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

/// How the secret's last day stands at `now`.
pub(super) fn end(t: &Teams, now: i64) -> Done<String> {
    let act = "make a new one, then new-token";
    match t.ends_at - now {
        ..=0 => Err(Fail::operator(format!("ended on {} - {act}", t.ends))),
        left if left < 30 * DAY => Err(Fail::operator(format!("ends on {} - {act}", t.ends))),
        _ => Ok(format!("ends on {}", t.ends)),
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
