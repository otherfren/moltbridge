use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use super::body;
use super::decide::{Act, Event, Now, Pace, Step, Submits};
use crate::consulate::{Api, Doubt, Error};
use crate::flow::fair::Limits;
use crate::flow::gate::Gate;
use crate::store::{self, CustomerState, DoorKey, InboxRecord, InboxState, Store, TelegramId};

/// Sends what is stored and follows it until it ends or is answered.
pub struct Submitter {
    api: Arc<Api>,
    store: Arc<Store>,
    gate: Arc<Gate>,
    limits: Limits,
    pace: Pace,
}

/// The stored state between two commits.
struct Snapshot {
    inbox: Vec<InboxRecord>,
    active: HashSet<TelegramId>,
    key: Option<DoorKey>,
}

impl Submitter {
    pub fn new(api: Arc<Api>, store: Arc<Store>, gate: Arc<Gate>, limits: Limits, pace: Pace) -> Submitter {
        Submitter { api, store, gate, limits, pace }
    }

    /// Runs until `stop` is true or its sender is gone. Only the store ends it with an
    /// error. A call that `stop` cuts off is repeated by the next run.
    pub async fn run(&self, mut stop: watch::Receiver<bool>, mut report: impl FnMut(Event)) -> Result<(), store::Error> {
        let (mut commits, mut changes) = (self.store.commits(), self.gate.changes());
        let mut submits = Submits::new(self.limits, self.pace);
        let mut snapshot = None;
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            if commits.has_changed().unwrap_or(false) {
                snapshot = None;
            }
            let s = match snapshot.take() {
                Some(s) => s,
                None => {
                    commits.borrow_and_update();
                    self.read()?
                }
            };
            changes.borrow_and_update();
            let step = match &s.key {
                Some(key) if !self.gate.refuses(key.generation) => {
                    (submits.next(&s.inbox, &s.active, &self.gate, now()), key)
                }
                // without a key there is nothing to do but wait for one
                _ => {
                    let woken = unless(&mut stop, async {
                        tokio::select! { _ = commits.changed() => {}, _ = changes.changed() => {} }
                    });
                    if woken.await.is_none() {
                        return Ok(());
                    }
                    continue;
                }
            };
            match step {
                (Step::Submit(i), key) => {
                    let work = self.submit(&s, &s.inbox[i], key, &mut submits, &mut report);
                    let Some(done) = unless(&mut stop, work).await else { return Ok(()) };
                    done?;
                }
                (Step::Ask(i), key) => {
                    let m = &s.inbox[i];
                    let call = self.api.status(&key.secret, m.request_id.as_deref().unwrap_or_default());
                    let Some(result) = unless(&mut stop, call).await else { return Ok(()) };
                    let (act, event) = submits.asked(m, result, (&self.gate, key.generation), now());
                    if self.carry_out(m, act, key.generation)? {
                        event.into_iter().for_each(&mut report);
                    }
                }
                (Step::Wait(until), _) => {
                    let sleep = async {
                        match until {
                            Some(until) => tokio::time::sleep_until(until.into()).await,
                            None => std::future::pending().await,
                        }
                    };
                    let woken = unless(&mut stop, async {
                        tokio::select! {
                            _ = commits.changed() => true,
                            _ = changes.changed() => false,
                            _ = sleep => false,
                        }
                    });
                    match woken.await {
                        None => return Ok(()),
                        Some(true) => continue,
                        Some(false) => {}
                    }
                }
            }
            snapshot = Some(s);
        }
    }

    fn read(&self) -> Result<Snapshot, store::Error> {
        let customers = self.store.customers()?;
        let active = customers.into_iter().filter(|c| c.state == CustomerState::Active).map(|c| c.user_id).collect();
        Ok(Snapshot { inbox: self.store.inbox()?, active, key: self.store.current_door_key()? })
    }

    async fn submit(
        &self,
        s: &Snapshot,
        m: &InboxRecord,
        current: &DoorKey,
        submits: &mut Submits,
        report: &mut impl FnMut(Event),
    ) -> Result<(), store::Error> {
        let stored;
        let body = match &m.body {
            Some(body) => body,
            None => {
                if !self.build(s, m, current.generation)? {
                    return Ok(());
                }
                // what is sent is what a restart would find
                stored = self.store.message(&m.key)?.and_then(|m| m.body);
                let Some(body) = &stored else { return Ok(()) };
                body
            }
        };
        let result = match self.store.door_key(body.key_generation)? {
            Some(key) => self.api.submit(&key.secret, &body.json).await,
            // dropped after two renewals: dead at the door as well
            None => Err(Error::InvalidKey),
        };
        let result = match result {
            Ok(a) if self.store.request(&a.request.id)?.is_some_and(|r| r.key != m.key) => {
                Err(Error::MaybeSent(Doubt::Unreadable(if a.created { 201 } else { 200 })))
            }
            other => other,
        };
        let gate = (&*self.gate, current.generation);
        let (act, event) = submits.submitted((m, body.key_generation), result, gate, &s.inbox, now());
        if self.carry_out(m, act, current.generation)? {
            report(event);
        }
        Ok(())
    }

    /// Commits the body. False if the message is gone.
    fn build(&self, s: &Snapshot, m: &InboxRecord, generation: u32) -> Result<bool, store::Error> {
        let Some(customer) = self.store.customer(m.chat_id)? else { return Ok(false) };
        let outbox = if m.reply_to.is_some() { self.store.outbox()? } else { Vec::new() };
        let json = body::build(m, &customer.profile, &s.inbox, &outbox);
        self.unless_ended(m, self.store.store_body(&m.key, &json, generation))
    }

    /// False if the message has ended elsewhere since.
    fn carry_out(&self, m: &InboxRecord, act: Act, generation: u32) -> Result<bool, store::Error> {
        let done = match act {
            Act::None => return Ok(true),
            Act::Accept { request_id, received_at, then } => {
                let taken = self.store.store_request_id(&m.key, &request_id, received_at);
                match then {
                    Some(why) => taken.and_then(|()| self.store.close_request(&m.key, why)),
                    None => taken,
                }
            }
            Act::End(why) => self.store.close_request(&m.key, why),
            Act::Rekey => self.store.rekey_body(&m.key, generation),
            Act::Reopen => self.store.reopen_request(&m.key),
        };
        self.unless_ended(m, done)
    }

    /// An answer or an operator can end a message while a call about it runs.
    fn unless_ended(&self, m: &InboxRecord, done: Result<(), store::Error>) -> Result<bool, store::Error> {
        match done {
            Ok(()) => Ok(true),
            Err(e) => match self.store.message(&m.key)?.map(|m| m.state) {
                None | Some(InboxState::Closed) => Ok(false),
                Some(_) => Err(e),
            },
        }
    }
}

fn now() -> Now {
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    Now { wall: i64::try_from(wall).unwrap_or(i64::MAX), mono: Instant::now() }
}

/// `None` once `stop` is true or has no sender; the work is then dropped.
async fn unless<T>(stop: &mut watch::Receiver<bool>, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => None,
        done = work => Some(done),
    }
}
