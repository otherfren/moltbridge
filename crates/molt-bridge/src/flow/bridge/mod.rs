//! The rounds of the bridge mode: the store is brought up to the DAO, what it owes is told, and
//! what the DAO released is delivered. A round makes no call beyond what it is allowed.

mod deliver;
mod round;
mod run;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use crate::bridge::{self as b, BridgeRefusal as No, ByMachine, Dao, MachineKey, Signed};
use crate::store::{self, mode::Bridge, Store};

pub use deliver::{Attempt, Connector, Got, NoSend, Piece, Sent, Stop as Stopping, LEAVE};
pub(crate) use round::resting;
pub use run::Pace;
use run::Saved;

/// Seconds before a reply that did not move is looked at again; doubles up to `LOOK_MAX`.
const LOOK_FIRST: u64 = 2;
const LOOK_MAX: u64 = 30;

/// Seconds before the DAO is asked again how large a customer's file may be.
const FILES_MAX_AGE: u64 = 600;
/// The least seconds between two looks at the list that starts bring forward, however many wait.
const EARLY: u64 = 10;

/// Seconds an event rests after a word that names no time.
const REST: u64 = 30;

/// The calls a round may still make, by the DAO's two budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calls {
    pub polls: u32,
    pub checks: u32,
    /// Files fetched and brought, counted on their own.
    pub files: u32,
}

impl Calls {
    fn poll(&mut self) -> bool {
        take(&mut self.polls)
    }

    fn check(&mut self) -> bool {
        take(&mut self.checks)
    }

    fn file(&mut self) -> bool {
        take(&mut self.files)
    }
}

fn take(left: &mut u32) -> bool {
    let some = *left > 0;
    *left -= u32::from(some);
    some
}

/// Why a round ended early.
#[derive(Debug, thiserror::Error)]
pub enum Halt {
    #[error("{0}")]
    Store(#[from] store::Error),
    /// The call did not get through, or the DAO refuses this bridge as a whole.
    #[error("{0}")]
    Dao(b::Error),
    #[error("another DAO answers")]
    OtherDao,
    #[error("no machine key")]
    NoKey,
    /// Another machine runs the bot, and this one's key is valid no more.
    #[error("another machine runs the bot")]
    Former,
}

/// For the operator. Safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The DAO refuses one thing; it stays and is tried again. `id` is its id at the DAO, if one thing was sent.
    Stuck { what: &'static str, id: String, refusal: No },
    /// The store does not take what the DAO said.
    Odd { what: &'static str, why: &'static str },
    Part { action: String, part: u32, result: &'static str },
    /// A round ended early; the next one comes after the pause.
    Halted { why: String, pause: std::time::Duration },
    /// Nothing leaves, for this reason; or it is put right.
    Waits { why: Option<&'static str> },
    /// The DAO answers again.
    Resumed,
}

/// What the DAO said of its budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    pub polls_per_min: u32,
    pub checks_per_min: u32,
}

/// How far a list was read; it is read on in the next round when the calls run out.
#[derive(Default)]
struct Paging {
    after: Option<String>,
    seen: HashSet<String>,
}

impl Paging {
    /// False if the list is at its end, or names a page it named before.
    fn on(&mut self, next: Option<String>, what: &'static str, report: &mut impl FnMut(Event)) -> bool {
        match next {
            Some(next) if self.seen.insert(next.clone()) => {
                self.after = Some(next);
                return true;
            }
            Some(_) => report(Event::Odd { what, why: "page repeats" }),
            None => {}
        }
        false
    }
}

pub struct Rounds<'a, D, M> {
    dao: &'a D,
    messenger: &'a M,
    store: &'a Store,
    key: MachineKey,
    /// The messenger's word in the bot's row, which never changes.
    provider: String,
    /// The messenger takes a reply as one message.
    whole: bool,
    /// The customer served last, so the next batch of events begins behind them.
    after: String,
    /// One event a call, after the DAO refused a batch.
    single: bool,
    /// Customers whose events rest, until when, and why: `held`, `limit` or `wait`.
    resting: HashMap<String, (u64, &'static str)>,
    /// What did not move, a reply or an admission: when to look again, and the pause before that.
    looks: HashMap<String, (u64, u64)>,
    /// What the DAO last said of its budgets.
    told: Option<Budgets>,
    /// The customers are being read.
    customers: Option<Paging>,
    actions: Paging,
    /// Replies the list named that were not looked at yet.
    fresh: std::collections::VecDeque<String>,
    /// What the pages of the list named so far.
    listed: std::collections::HashSet<String>,
    /// The calls come in by the clock while the loop runs.
    saved: Option<Saved>,
    /// Calls the last full look at bot and customers took.
    sync_cost: u32,
    /// The DAO names another machine for the bot: this one sends no part and only reports what it did.
    former: bool,
    /// Another machine is named. A key that is not the bot's says nothing about the machine: with a new one it goes on.
    replaced: bool,
    /// What was asked about and gave no answer that reads: until when it rests, and for how long.
    odd: HashMap<String, (u64, u64)>,
    /// A customer's file waits, and the last call for a file went to a reply: the next one is the customer's.
    wanted: bool,
    replied: bool,
    /// The customer whose file was brought last.
    brought: String,
    /// Whose turn it is among the kinds of calls, for checks and for polls.
    turns: (usize, usize),
    /// The one served last of a kind, so that the next of it comes behind.
    served: HashMap<round::Kind, String>,
    /// The messenger takes nothing before then.
    messenger_until: u64,
    /// The most bytes of a customer's file the DAO takes, and when it said so.
    files_max: Option<(u64, std::time::Instant)>,
    /// What the store had taken in when the list of customers was begun: the list judges nothing newer.
    listed_from: Option<u64>,
    /// Not before this is the list fetched early for a start that waits.
    early: u64,
    /// The files' budget ran out under the last step: it is tried again soon, not ever more rarely.
    starved: bool,
    /// Files of a reply not begun that the DAO gave whole, by action: how many from the first.
    had: HashMap<String, usize>,
    /// A file fetched for a part that waits for its look.
    kept: Option<deliver::Kept>,
    /// No further call and no further part: the bridge is to stop.
    stopping: deliver::Stop,
}

impl<'a, D: Dao, M: Connector> Rounds<'a, D, M> {
    pub fn new(dao: &'a D, messenger: &'a M, store: &'a Store) -> Result<Self, Halt> {
        let key = store.machine_key()?.ok_or(Halt::NoKey)?;
        // a bridge that starts again counts by what the DAO said last
        let here = store.bridge()?;
        let told = here.budgets.map(|(polls_per_min, checks_per_min)| Budgets { polls_per_min, checks_per_min });
        Ok(Rounds {
            dao, messenger, store, key, whole: here.whole(), provider: here.row.provider.clone(), after: String::new(), single: false, resting: HashMap::new(),
            looks: HashMap::new(), told, customers: None, actions: Paging::default(), fresh: Default::default(), listed: Default::default(), saved: None,
            sync_cost: 2, former: false, replaced: false, brought: String::new(), odd: HashMap::new(), wanted: false, replied: false, turns: (0, 0), served: HashMap::new(), messenger_until: 0,
            files_max: None, starved: false, had: HashMap::new(), kept: None, listed_from: None, early: 0, stopping: Default::default(),
        })
    }

    /// The bot's row and the customers as the DAO has them. `None` until the customers are read to their end.
    pub async fn sync(&mut self, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<Option<Budgets>, Halt> {
        if self.replaced { self.store.drop_waiting()?; }
        let here = self.store.bridge()?;
        if self.customers.is_none() {
            if !self.poll(calls) { return Ok(None); }
            self.sync_cost = 1;
            if let Some(end) = self.bot(&here, report).await? { return Ok(end); }
            self.customers = Some(Paging::default());
            self.listed_from = None;
        }
        // a call that fails begins the list anew
        while let Some(mut paging) = self.customers.take() {
            if !self.poll(calls) {
                self.customers = Some(paging);
                return Ok(None);
            }
            self.sync_cost += 1;
            // read before the first page is asked for, and the same for every page of this list
            let from = match self.listed_from {
                Some(from) => from,
                None => *self.listed_from.insert(self.store.bridge()?.starts_mark()),
            };
            let page = self.dao.customers(&here.row.bot, paging.after.as_deref().unwrap_or_default()).await.map_err(Halt::Dao)?;
            for row in &page.rows {
                // a hold that was lifted or shortened ends the rest it brought
                if let Some((until, "held")) = self.resting.get(&row.customer).copied() {
                    match row.held_until {
                        Some(held) if held < until => self.rest(&row.customer, held, "held"),
                        Some(_) => {}
                        None => {
                            self.resting.remove(&row.customer);
                            self.store.rests(&row.customer, None);
                        }
                    }
                }
            }
            if soft(self.store.take_customers_after(&page.rows, from), "customers", report)?.is_some_and(|left| left > 0) {
                report(Event::Odd { what: "customers", why: "rows not taken" });
            }
            let last = page.next.is_none();
            if paging.on(page.next, "customers", report) {
                self.customers = Some(paging);
            } else if last {
                self.store.customers_whole_after(from)?;
            }
        }
        if !here.reads() { return Ok(self.told); }
        // once a run, for `status`, behind all the list needs; a file to bring asks again when this is old
        if self.store.files_max().is_none() { self.files_max = None; }
        if !self.former && self.files_max.is_none_or(|(_, at)| at.elapsed().as_secs() >= FILES_MAX_AGE) && self.poll(calls) {
            let key = self.store.key_count();
            match self.dao.files_max().await {
                Ok(_) if key != self.store.key_count() => {}
                Ok(max) => { self.heard_files_max(max); }
                Err(b::Error::Refused(no)) if whole(&no) => return Err(Halt::Dao(b::Error::Refused(no))),
                Err(_) => {}
            }
        }
        Ok(self.told)
    }

    /// The bot's row as the DAO has it now. `Some` is what ends a `sync` here.
    async fn bot(&mut self, here: &Bridge, report: &mut impl FnMut(Event)) -> Result<Option<Option<Budgets>>, Halt> {
        // read before the call: the list judges the starts that came before it was asked for
        let mark = here.starts_mark();
        let bots = match self.dao.bots().await {
            Ok(bots) => bots,
            // the key is shown no bot any more: what this machine did is still to be told
            Err(b::Error::Refused(No::NoBridge | No::NotYourBot)) => return Ok(Some(Some(self.unnamed(report)))),
            Err(b::Error::Refused(No::InvalidKey)) => {
                self.store.unlisted("API key refused");
                // the key of a machine that was replaced is revoked: nothing of it is heard any more
                return Err(if self.former { Halt::Former } else { Halt::Dao(b::Error::Refused(No::InvalidKey)) });
            }
            Err(e) => return Err(Halt::Dao(e)),
        };
        if bots.rid != here.rid { return Err(Halt::OtherDao); }
        self.told = Some(Budgets { polls_per_min: bots.polls_per_min, checks_per_min: bots.checks_per_min });
        self.store.set_budgets(bots.polls_per_min, bots.checks_per_min)?;
        let Some(row) = bots.bots.into_iter().find(|r| r.bot == here.row.bot) else {
            return Ok(Some(Some(self.unnamed(report))));
        };
        self.former = row.pk != self.key.public();
        // what waits is dropped for good, so only for a name that is a key
        self.replaced = self.former && b::is_hex(&row.pk, 64);
        if self.replaced { self.store.drop_waiting()?; }
        if self.former {
            self.store.unlisted("another machine is named");
            report(Event::Odd { what: "bot", why: "another machine is named" });
            return Ok(Some(self.told));
        }
        soft(self.store.set_bridge_after(&here.rid, row, mark), "bot", report)?;
        Ok(None)
    }

    /// The customer's events wait until `until`, and `status` says why.
    fn rest(&mut self, customer: &str, until: u64, why: &'static str) {
        self.resting.insert(customer.into(), (until, why));
        self.store.rests(customer, Some((until, why)));
    }

    fn unnamed(&mut self, report: &mut impl FnMut(Event)) -> Budgets {
        self.former = true;
        self.store.unlisted("not named to this key");
        report(Event::Odd { what: "bot", why: "not named to this key" });
        self.told.unwrap_or(run::UNTOLD)
    }

    /// Whether `key` is not to be asked about yet.
    fn rests(&self, key: &str, now: u64) -> bool {
        let later = |rest: Option<&(u64, u64)>| rest.is_some_and(|(until, _)| *until > now);
        later(self.looks.get(key)) || later(self.odd.get(key)) || later(self.odd.get(&file_key(key)))
    }

    /// What did not move is looked at again after a pause that doubles.
    fn looked(&mut self, key: &str, moved: bool, now: u64) {
        if std::mem::take(&mut self.starved) {
            self.looks.insert(key.into(), (now + LOOK_FIRST, LOOK_FIRST));
        } else if moved {
            self.looks.remove(key);
        } else {
            let pause = self.looks.get(key).map_or(LOOK_FIRST, |(_, pause)| (pause * 2).min(LOOK_MAX));
            self.looks.insert(key.into(), (now + pause, pause));
        }
    }

    /// The answer about one thing. While it does not read, or is a word not known, the thing rests, each time
    /// twice as long: a small budget has to leave a turn to the others between two of its failures.
    fn heard<T>(&mut self, key: &str, told: Result<T, b::Error>, now: u64) -> Result<T, b::Error> {
        match &told {
            Err(e) if unclear(e) => {
                let pause = self.odd.get(key).map_or(REST, |(_, pause)| (pause * 2).min(b::WAIT_MAX));
                self.odd.insert(key.into(), (now + pause, pause));
            }
            Err(b::Error::NotSent) => {}
            Err(b::Error::Refused(no)) if whole(no) => {}
            _ => { self.odd.remove(key); }
        }
        told
    }

    /// What came in since the last call is counted just before the next one.
    fn fill(&mut self, calls: &mut Calls) {
        if let Some(saved) = &mut self.saved {
            saved.fill(calls, self.told, std::time::Instant::now());
        }
    }

    fn poll(&mut self, calls: &mut Calls) -> bool {
        self.fill(calls);
        !self.stopping.get() && calls.poll()
    }

    fn check(&mut self, calls: &mut Calls) -> bool {
        self.fill(calls);
        !self.stopping.get() && calls.check()
    }

    fn file(&mut self, calls: &mut Calls) -> bool {
        self.fill(calls);
        !self.stopping.get() && calls.file()
    }

    fn signed<T: Signed>(&self, rid: &str, said: T) -> Result<ByMachine<T>, Halt> {
        let sig = said.sign_as(&self.provider, rid, &self.key).map_err(|why| Halt::Store(store::Error::Illegal(why)))?;
        Ok(ByMachine { sig, pk: self.key.public(), said })
    }
}

/// A refusal of the bridge as a whole, not of the one thing sent.
fn whole(no: &No) -> bool {
    matches!(no, No::InvalidKey | No::Forbidden | No::RateLimited | No::NoBridge | No::NotSynced | No::Busy
        | No::NotYourBot | No::Machine | No::Other { .. })
}

/// The files of a reply: a look at it that reads says nothing of them.
fn file_key(action: &str) -> String {
    format!("file {action}")
}

/// An answer that may be the fault of the one thing asked about, though it ends the round.
fn unclear(e: &b::Error) -> bool {
    matches!(e, b::Error::MaybeSent | b::Error::Refused(No::Other { .. }))
}

/// The one thing stays; the round goes on.
fn item(what: &'static str, id: &str, error: b::Error, report: &mut impl FnMut(Event)) -> Result<(), Halt> {
    match error {
        b::Error::Refused(refusal) if !whole(&refusal) => {
            report(Event::Stuck { what, id: id.into(), refusal });
            Ok(())
        }
        e => Err(Halt::Dao(e)),
    }
}

/// What the store does not take is said, not fatal: a node that is behind says such things.
fn soft<T>(done: store::Result<T>, what: &'static str, report: &mut impl FnMut(Event)) -> Result<Option<T>, Halt> {
    match done {
        Ok(v) => Ok(Some(v)),
        Err(store::Error::Illegal(why)) => {
            report(Event::Odd { what, why });
            Ok(None)
        }
        Err(e) => Err(Halt::Store(e)),
    }
}
