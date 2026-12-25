use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use super::body;
use super::decide::{Act, Event, Now, Pace, Step, Submits};
use crate::consulate::{Api, Doubt, Error};
use crate::flow::{at, unless};
use crate::flow::fair::Limits;
use crate::flow::gate::{Access, Gate, Pass};
use crate::store::{self, CustomerState, DoorKey, InboxRecord, InboxState, Store, TelegramId, Unfinished};

/// Sends what is stored and follows it until it ends or is answered.
pub struct Submitter {
    api: Arc<Api>,
    store: Arc<Store>,
    gate: Arc<Gate>,
    limits: Limits,
    pace: Pace,
}

/// The stored state between two commits.
pub(super) struct Snapshot {
    pub inbox: Vec<Unfinished>,
    pub(super) recent: Vec<(TelegramId, i64)>,
    pub(super) active: HashSet<TelegramId>,
    pub key: Option<DoorKey>,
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
            let access = s.key.as_ref().map(|k| self.gate.access(k.generation, Instant::now()));
            let step = match &s.key {
                Some(key) if access == Some(Access::Free) => {
                    (submits.next(&s.inbox, &s.recent, &s.active, &self.gate, now()), key)
                }
                // without a key there is nothing to do but wait
                _ => {
                    let refused = if let Some(Access::Wait(until)) = access { until } else { None };
                    let woken = unless(&mut stop, async {
                        tokio::select! { _ = commits.changed() => {}, _ = changes.changed() => {}, _ = at(refused) => {} }
                    });
                    if woken.await.is_none() {
                        return Ok(());
                    }
                    continue;
                }
            };
            match step {
                (Step::Submit(i), key) => {
                    // the other loop may be trying the key just now
                    let Some(pass) = self.gate.enter(key.generation, Instant::now()) else {
                        snapshot = Some(s);
                        continue;
                    };
                    let work = self.submit(&s, &s.inbox[i], &pass, &mut submits, &mut report);
                    let Some(done) = unless(&mut stop, work).await else { return Ok(()) };
                    done?;
                }
                (Step::Ask(i), key) => {
                    let Some(pass) = self.gate.enter(key.generation, Instant::now()) else {
                        snapshot = Some(s);
                        continue;
                    };
                    let m = &s.inbox[i];
                    let call = self.api.status(&key.secret, m.request_id.as_deref().unwrap_or_default());
                    let Some(result) = unless(&mut stop, call).await else { return Ok(()) };
                    let (act, event) = submits.asked(m, result, &pass, now());
                    for event in self.carry_out(m, act, event)? {
                        report(event);
                    }
                }
                (Step::Wait(until), _) => {
                    let woken = unless(&mut stop, async {
                        tokio::select! {
                            _ = commits.changed() => true,
                            _ = changes.changed() => false,
                            _ = at(until) => false,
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

    pub(super) fn read(&self) -> Result<Snapshot, store::Error> {
        let customers = self.store.customers()?;
        let active = customers.into_iter().filter(|c| c.state == CustomerState::Active).map(|c| c.user_id).collect();
        let (inbox, recent) = self.store.submissions()?;
        Ok(Snapshot { inbox, recent, active, key: self.store.current_door_key()? })
    }

    pub(super) async fn submit(
        &self,
        s: &Snapshot,
        m: &Unfinished,
        pass: &Pass<'_>,
        submits: &mut Submits,
        report: &mut impl FnMut(Event),
    ) -> Result<(), store::Error> {
        let Some(full) = self.store.message(&m.key)? else { return Ok(()) };
        if Unfinished::from(&full) != *m {
            return Ok(());
        }
        let stored;
        let body = match &full.body {
            Some(body) if body.maybe_taken => body,
            refused => {
                let ready = match refused {
                    Some(_) => self.store.send_again(&m.key),
                    None => self.build(&full, pass.generation),
                };
                match ready {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(e) => return self.unless_ended(m, e),
                }
                // what is sent is what a restart would find
                stored = self.store.message(&m.key)?.and_then(|m| m.body);
                let Some(body) = &stored else { return Ok(()) };
                body
            }
        };
        let result = match self.store.door_key(body.key_generation)? {
            Some(key) => self.api.submit(&key.secret, &body.json).await,
            // as dead at the door as here
            None => Err(Error::InvalidKey),
        };
        let result = match result {
            Ok(a) if self.is_foreign(m, &a.request.id)? => {
                Err(Error::MaybeSent(Doubt::Unreadable(if a.created { 201 } else { 200 })))
            }
            other => other,
        };
        let (act, event) = submits.submitted((m, body.key_generation), result, pass, &s.inbox, now());
        self.carry_out(m, act, Some(event))?.into_iter().for_each(report);
        Ok(())
    }

    /// The id of another message, or another than the door gave for this one before.
    fn is_foreign(&self, m: &Unfinished, id: &str) -> Result<bool, store::Error> {
        let other = self.store.request(id)?.is_some_and(|r| r.key != m.key);
        Ok(other || m.request_id.as_deref().is_some_and(|known| known != id))
    }

    /// Commits the body. False if the customer is no longer active.
    fn build(&self, m: &InboxRecord, generation: u32) -> Result<bool, store::Error> {
        if let Some(json) = body::report_body(m) {
            return self.store.store_body(&m.key, &json, generation);
        }
        let Some(customer) = self.store.customer(m.chat_id)? else { return Ok(false) };
        let edits = m.edit_date.map(|_| self.store.request_of(m, m.message_id)).transpose()?.flatten();
        let reply = m.reply_to.map(|id| self.store.request_of(m, id)).transpose()?.flatten();
        let json = body::build(m, &customer.profile, edits.as_deref(), reply.as_deref());
        self.store.store_body(&m.key, &json, generation)
    }

    /// Returns what there is to report: nothing if the message has ended elsewhere since.
    fn carry_out(&self, m: &Unfinished, act: Act, event: Option<Event>) -> Result<Vec<Event>, store::Error> {
        let none = |()| None;
        // what these report does not happen to a message that is closed instead
        let instead = matches!(act, Act::Undecided | Act::Rekey);
        let done = match act {
            Act::None => return Ok(event.into_iter().collect()),
            Act::Accept { request_id, received_at, answered, then } => {
                self.store.accepted(&m.key, &request_id, received_at, answered, then)
            }
            Act::End(why) => match self.store.end_request(&m.key, why) {
                Ok(false) => return Ok(Vec::new()),
                ended => ended.map(|_| None),
            },
            Act::NotTaken => self.store.not_taken(&m.key),
            Act::Undecided => self.store.leave_undecided(&m.key),
            Act::Rekey => match self.store.not_taken_with_old_key(&m.key){
                Ok(Ok(generation)) => return Ok(vec![Event::Rekeyed { key: m.key.clone(), generation }]),
                Ok(Err(why)) => Ok(Some(why)),
                Err(e) => Err(e),
            },
            Act::Reopen => self.store.reopen_request(&m.key).map(none),
            Act::Known { answered } => self.store.looked_up(&m.key, answered).map(none),
        };
        match done {
            Ok(None) => Ok(event.into_iter().collect()),
            Ok(Some(why)) => {
                let closed = Event::Ended { key: m.key.clone(), why };
                Ok(event.filter(|_| !instead).into_iter().chain([closed]).collect())
            }
            Err(e) => self.unless_ended(m, e).map(|()| Vec::new()),
        }
    }

    /// An answer or an operator can end a message while a call about it runs.
    fn unless_ended(&self, m: &Unfinished, e: store::Error) -> Result<(), store::Error> {
        match self.store.message(&m.key)?.map(|m| m.state) {
            None | Some(InboxState::Closed) => Ok(()),
            Some(_) => Err(e),
        }
    }
}

pub(super) fn now() -> Now {
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    Now { wall: i64::try_from(wall).unwrap_or(i64::MAX), mono: Instant::now() }
}
