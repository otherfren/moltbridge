//! The rounds of the bridge mode: the store is brought up to the DAO, what it owes is told, and
//! what the DAO released is delivered. A round makes no call beyond what it is allowed.

mod deliver;
mod run;
mod tell;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use crate::bridge::{self as b, BridgeRefusal as No, ByMachine, Dao, MachineKey, Signed};
use crate::store::{self, Store};

pub use deliver::{Messenger, Sent};
pub use run::Pace;

/// Seconds before a reply that did not move is looked at again; doubles up to `LOOK_MAX`.
const LOOK_FIRST: u64 = 2;
const LOOK_MAX: u64 = 30;

/// Seconds an event rests after a word that names no time.
const REST: u64 = 30;

/// The calls a round may still make, by the DAO's two budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calls {
    pub polls: u32,
    pub checks: u32,
}

impl Calls {
    fn poll(&mut self) -> bool {
        take(&mut self.polls)
    }

    fn check(&mut self) -> bool {
        take(&mut self.checks)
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
}

/// For the operator. Safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The DAO refuses one thing; it stays and is tried again.
    Stuck { what: &'static str, refusal: No },
    /// The store does not take what the DAO said.
    Odd { what: &'static str, why: &'static str },
    Part { action: String, part: u32, result: &'static str },
    /// A round ended early; the next one comes after the pause.
    Halted { why: String, pause: std::time::Duration },
    /// The DAO answers again.
    Resumed,
}

/// What the DAO said of its budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    pub polls_per_min: u32,
    pub checks_per_min: u32,
}

pub struct Rounds<'a, D, M> {
    dao: &'a D,
    messenger: &'a M,
    store: &'a Store,
    key: MachineKey,
    /// The customer served last, so the next batch of events begins behind them.
    after: String,
    /// One event a call, after the DAO refused a batch.
    single: bool,
    /// Customers whose events rest, and until when.
    resting: HashMap<String, u64>,
    /// Replies that did not move: when to look again, and the pause before that.
    looks: HashMap<String, (u64, u64)>,
    /// The messenger takes nothing before then.
    messenger_until: u64,
    /// No further call and no further part: the bridge is to stop.
    stopping: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<'a, D: Dao, M: Messenger> Rounds<'a, D, M> {
    pub fn new(dao: &'a D, messenger: &'a M, store: &'a Store) -> Result<Self, Halt> {
        let key = store.machine_key()?.ok_or(Halt::NoKey)?;
        Ok(Rounds {
            dao, messenger, store, key, after: String::new(), single: false, resting: HashMap::new(),
            looks: HashMap::new(), messenger_until: 0, stopping: Default::default(),
        })
    }

    /// The bot's row and the customers as the DAO has them.
    pub async fn sync(&mut self, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<Option<Budgets>, Halt> {
        if !self.poll(calls) { return Ok(None); }
        let here = self.store.bridge()?;
        let bots = self.dao.bots().await.map_err(Halt::Dao)?;
        if bots.rid != here.rid { return Err(Halt::OtherDao); }
        let budgets = Budgets { polls_per_min: bots.polls_per_min, checks_per_min: bots.checks_per_min };
        let row = bots.bots.into_iter().find(|r| r.bot == here.row.bot).ok_or(Halt::Dao(b::Error::Refused(No::NotYourBot)))?;
        soft(self.store.set_bridge(&here.rid, row), "bot", report)?;
        let mut after = String::new();
        while self.poll(calls) {
            let page = self.dao.customers(&here.row.bot, &after).await.map_err(Halt::Dao)?;
            soft(self.store.take_customers(&page.rows), "customers", report)?;
            match page.next {
                Some(next) if next > after => after = next,
                Some(_) => {
                    report(Event::Odd { what: "customers", why: "page repeats" });
                    break;
                }
                None => break,
            }
        }
        Ok(Some(budgets))
    }

    fn poll(&self, calls: &mut Calls) -> bool {
        !self.stopping.get() && calls.poll()
    }

    fn check(&self, calls: &mut Calls) -> bool {
        !self.stopping.get() && calls.check()
    }

    fn signed<T: Signed>(&self, rid: &str, said: T) -> Result<ByMachine<T>, Halt> {
        let sig = said.sign(rid, &self.key).map_err(|why| Halt::Store(store::Error::Illegal(why)))?;
        Ok(ByMachine { sig, pk: self.key.public(), said })
    }
}

/// A refusal of the bridge as a whole, not of the one thing sent.
fn whole(no: &No) -> bool {
    matches!(no, No::InvalidKey | No::Forbidden | No::RateLimited | No::NoBridge | No::NotSynced | No::Busy
        | No::NotYourBot | No::Machine | No::Other { .. })
}

/// The one thing stays; the round goes on.
fn item(what: &'static str, error: b::Error, report: &mut impl FnMut(Event)) -> Result<(), Halt> {
    match error {
        b::Error::Refused(refusal) if !whole(&refusal) => {
            report(Event::Stuck { what, refusal });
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
