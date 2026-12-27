//! Microsoft's public keys, kept in memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jsonwebtoken::DecodingKey;
use serde::Deserialize;
use tokio::sync::{watch, Notify, Semaphore};

use crate::flow::unless;
use crate::json::object_bytes;
use crate::net::{Client, Limits, Outcome, Request};

/// Callers that may wait for a fetch at once: fewer than the listener has connections.
const WAITERS: usize = 4;
pub const PATH: &str = "/v1/.well-known/keys";
/// It has 776 KB today.
const LIMITS: Limits = Limits { connect: Duration::from_secs(20), total: Duration::from_secs(60), reply: 4 << 20 };

#[derive(Clone, Copy)]
pub struct Pace {
    /// A list is not used longer than this.
    pub kept: Duration,
    /// After this it is fetched again.
    pub renewed: Duration,
    /// Between two fetches, whoever wants them.
    pub rest: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        let hours = |n: u64| Duration::from_secs(n * 3600);
        Pace { kept: hours(24), renewed: hours(12), rest: Duration::from_secs(300) }
    }
}

#[derive(Deserialize)]
struct List {
    keys: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    kty: String,
    kid: String,
    #[serde(default)]
    n: String,
    #[serde(default)]
    e: String,
    #[serde(default)]
    endorsements: Vec<String>,
}

/// The keys that may sign for Teams, by their id.
type Known = HashMap<String, Arc<DecodingKey>>;

/// `None`: not a list of keys.
fn parse(reply: &[u8]) -> Option<Known> {
    let list: List = object_bytes(reply)?;
    // 2048 bits are 342 characters
    let teams = |r: &Row| r.kty == "RSA" && r.n.len() >= 342 && r.endorsements.iter().any(|e| e == "msteams");
    let known: Known = list.keys.iter().filter(|r| teams(r))
        .filter_map(|r| Some((r.kid.clone(), Arc::new(DecodingKey::from_rsa_components(&r.n, &r.e).ok()?)))).collect();
    (!known.is_empty()).then_some(known)
}

#[derive(Default)]
struct State {
    known: Known,
    read: Option<Instant>,
    asked: Option<Instant>,
    asking: bool,
}

pub enum Found {
    Key(Arc<DecodingKey>),
    Unknown,
    /// There is no list to look into.
    NoList,
}

pub struct Keys {
    client: Client,
    pace: Pace,
    state: Mutex<State>,
    wanted: Notify,
    news: watch::Sender<()>,
    waiters: Semaphore,
}

impl Keys {
    pub fn new(client: Client, pace: Pace) -> Keys {
        Keys { client, pace, state: Mutex::default(), wanted: Notify::new(), news: watch::Sender::new(()), waiters: Semaphore::new(WAITERS) }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a fetch at most once, and only if one runs or may begin.
    pub async fn find(&self, id: &str) -> Found {
        let mut news = self.news.subscribe();
        for last in [false, true] {
            let (fresh, asking) = {
                let s = self.state();
                let fresh = s.read.is_some_and(|at| at.elapsed() < self.pace.kept);
                if let Some(key) = s.known.get(id).filter(|_| fresh) { return Found::Key(key.clone()); }
                let rests = !s.asking && s.asked.is_some_and(|at| at.elapsed() < self.pace.rest);
                if last || rests { return if fresh { Found::Unknown } else { Found::NoList }; }
                (fresh, s.asking)
            };
            let Ok(_seat) = self.waiters.try_acquire() else { return Found::NoList };
            // the fetch under way answers this wish too
            if !asking { self.wanted.notify_one(); }
            if news.changed().await.is_err() { return if fresh { Found::Unknown } else { Found::NoList }; }
        }
        Found::NoList
    }

    /// The one task that fetches. `report` gets whether it worked.
    pub async fn run(&self, stop: &mut watch::Receiver<bool>, report: impl Fn(bool)) {
        loop {
            let asked = Instant::now();
            {
                let mut s = self.state();
                (s.asked, s.asking) = (Some(asked), true);
            }
            let Some(out) = unless(stop, self.client.exchange(&Request::get(PATH), LIMITS)).await else { return };
            let known = match out {
                Outcome::Reply(r) if r.status == 200 => parse(&r.body),
                _ => None,
            };
            let worked = known.is_some();
            {
                let mut s = self.state();
                s.asking = false;
                if let Some(known) = known { (s.known, s.read) = (known, Some(Instant::now())); }
            }
            self.news.send_replace(());
            report(worked);
            // the fetches a stranger can cause keep to `rest`; this one is the bridge's own wish
            // after a good one from the same moment as in `find`, or a wish could come while this still sleeps;
            // after a failed one from its end, or a host that hangs would be asked all the time
            let pause = if worked { self.pace.rest.saturating_sub(asked.elapsed()) } else { self.pace.rest / 5 };
            if unless(stop, tokio::time::sleep(pause)).await.is_none() { return; }
            if !worked { continue; }
            let renewed = tokio::time::sleep(self.pace.renewed.saturating_sub(self.pace.rest));
            let next = async { tokio::select! { () = renewed => {}, () = self.wanted.notified() => {} } };
            if unless(stop, next).await.is_none() { return; }
        }
    }
}
