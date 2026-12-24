use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};

use super::desk::{Desk, Letter, Post, Reply};
use super::fetch::{Standing, Step, Task};
use super::{Event, Pace};
use crate::consulate::{self, Error};
use crate::flow::gate::{Access, Gate};
use crate::flow::{at, unless};
use crate::store::{self, DoorKey, OutboxRecord, PartMark, Store, Sweep, TelegramId, Unclaimed};
use crate::telegram;

/// Records the deletion looks at in one go.
const CLEAN_ROWS: usize = 200;

/// Brings answers and DAO messages to the customers. Only one may run at a time.
pub struct Answers {
    door: Arc<consulate::Api>,
    telegram: Arc<telegram::Api>,
    store: Arc<Store>,
    gate: Arc<Gate>,
    pace: Pace,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
    may_send: Option<watch::Receiver<bool>>,
}

impl Answers {
    pub fn new(
        door: Arc<consulate::Api>,
        telegram: Arc<telegram::Api>,
        store: Arc<Store>,
        gate: Arc<Gate>,
        pace: Pace,
    ) -> Answers {
        Answers { door, telegram, store, gate, pace, clock: Box::new(store::unix_now), may_send: None }
    }

    /// Unix seconds from elsewhere than the system, for the deletion.
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Answers {
        self.clock = Box::new(clock);
        self
    }

    /// Sends nothing to Telegram before this is true.
    pub fn once(mut self, may_send: watch::Receiver<bool>) -> Answers {
        self.may_send = Some(may_send);
        self
    }

    /// Runs until `stop` is true or its sender is gone. Only the store ends it with an error.
    pub async fn run(&self, stop: watch::Receiver<bool>, report: impl FnMut(Event)) -> Result<(), store::Error> {
        let report = Mutex::new(report);
        let report = |e: Event| (*report.lock().unwrap_or_else(PoisonError::into_inner))(e);
        self.settle(&report, |_| true)?;
        let (tell, standing) = watch::channel(Standing::default());
        tokio::try_join!(
            self.fetch(stop.clone(), tell, &report),
            self.send(stop.clone(), standing, &report),
            self.clean(stop, &report),
        )?;
        Ok(())
    }

    /// Nothing may be on its way.
    fn settle(&self, report: &impl Fn(Event), told: impl Fn(&str) -> bool) -> Result<(), store::Error> {
        self.store.settle_interrupted_sends()?;
        for o in self.store.outgoing()?.into_iter().filter(|o| told(&o.id)) {
            if let Some(part) = o.uncertain_part() {
                report(Event::Uncertain { id: o.id, request_id: o.request_id, part });
            }
        }
        Ok(())
    }

    async fn clean(&self, mut stop: watch::Receiver<bool>, report: &impl Fn(Event)) -> Result<(), store::Error> {
        let mut sweep = Sweep::default();
        while unless(&mut stop, tokio::time::sleep(self.pace.clean)).await.is_some() {
            let now = (self.clock)();
            for id in self.store.clear_shelf(now)? {
                report(Event::Unclaimed { id, why: Unclaimed::UnknownRequest });
            }
            self.store.clean_up(now, &mut sweep, CLEAN_ROWS)?;
        }
        Ok(())
    }

    // --- from the door ---

    async fn fetch(
        &self,
        mut stop: watch::Receiver<bool>,
        tell: watch::Sender<Standing>,
        report: &impl Fn(Event),
    ) -> Result<(), store::Error> {
        let (mut commits, mut changes) = (self.store.commits(), self.gate.changes());
        let mut desk = Desk::new(self.store.clone(), self.pace);
        loop {
            commits.borrow_and_update();
            changes.borrow_and_update();
            let now = Instant::now();
            let key = self.store.current_door_key()?;
            let view = desk.view(now, report)?;
            let standing = desk.standing(&view, now);
            tell.send_if_modified(|old| {
                let news = *old != standing;
                *old = standing;
                news
            });
            let access = key.as_ref().map(|k| self.gate.access(k.generation, now));
            let step = match key {
                Some(key) if access == Some(Access::Free) => {
                    match desk.next(&view, &self.gate, now) {
                        Step::Wait(until) => Err(until),
                        step => match self.gate.enter(key.generation, now) {
                            Some(pass) => Ok((step, key, pass)),
                            // the other loop is trying the key just now
                            None => continue,
                        },
                    }
                }
                // without a key there is nothing to do but wait
                _ => {
                    let until = if let Some(Access::Wait(until)) = access { until } else { None };
                    Err(until.into_iter().chain(desk.clock(now)).min())
                }
            };
            let ended = match step {
                Ok((step, key, pass)) => {
                    let Some(reply) = unless(&mut stop, self.ask(&step, &key)).await else { return Ok(()) };
                    desk.replied(&step, reply, &view, &pass, Instant::now(), report)?;
                    continue;
                }
                Err(until) => {
                    let woken = async {
                        tokio::select! { _ = commits.changed() => {}, _ = changes.changed() => {}, _ = at(until) => {} }
                    };
                    unless(&mut stop, woken).await.is_none()
                }
            };
            if ended {
                return Ok(());
            }
        }
    }

    async fn ask(&self, step: &Step, key: &DoorKey) -> Result<Reply, Error> {
        let (door, key) = (&self.door, &key.secret);
        match step {
            Step::Queue | Step::Wait(_) => door.queue(key).await.map(Reply::Queue),
            Step::Do(Task::Confirm { id }) => door.confirm(key, id).await.map(|()| Reply::Confirmed),
            Step::Do(task) => match task.request_id() {
                Some(request_id) => door.result(key, request_id).await.map(Reply::Result),
                None => door.message(key, task.id()).await.map(Reply::Message),
            },
        }
    }

    // --- to Telegram ---

    async fn send(
        &self,
        mut stop: watch::Receiver<bool>,
        mut told: watch::Receiver<Standing>,
        report: &impl Fn(Event),
    ) -> Result<(), store::Error> {
        if let Some(mut may) = self.may_send.clone() {
            if unless(&mut stop, async move { may.wait_for(|may| *may).await.is_ok() }).await != Some(true) {
                return Ok(());
            }
        }
        let mut commits = self.store.commits();
        let mut post = Post::new(self.store.clone(), self.pace);
        let mut flying = JoinSet::new();
        while !*stop.borrow() {
            commits.borrow_and_update();
            let standing = told.borrow_and_update().clone();
            let until = match post.next(&standing, Instant::now())? {
                Ok(Letter { chat, id, part, text }) => {
                    let api = self.telegram.clone();
                    flying.spawn(async move { (chat, id, part, api.send_message(chat, text.expose()).await) });
                    continue;
                }
                Err(until) => until,
            };
            let woken = unless(&mut stop, async {
                tokio::select! {
                    Some(sent) = flying.join_next() => Some(sent),
                    _ = commits.changed() => None,
                    Ok(()) = told.changed() => None,
                    _ = at(until) => None,
                }
            });
            match woken.await {
                None => break,
                Some(Some(flown)) => sent(flown, &mut post, report)?,
                Some(None) => {}
            }
        }
        let end = tokio::time::Instant::now() + self.pace.grace;
        while let Ok(Some(flown)) = tokio::time::timeout_at(end, flying.join_next()).await {
            sent(flown, &mut post, report)?;
        }
        if !flying.is_empty() {
            flying.shutdown().await;
            let cut: HashSet<String> = self.store.outgoing()?.into_iter().filter(is_sending).map(|o| o.id).collect();
            self.settle(report, |id| cut.contains(id))?;
        }
        Ok(())
    }
}

type Flown = (TelegramId, String, usize, Result<i64, telegram::Error>);

fn sent(flown: Result<Flown, JoinError>, post: &mut Post, report: &impl Fn(Event)) -> Result<(), store::Error> {
    let (chat, id, part, result) = match flown {
        Ok(flown) => flown,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    };
    post.ended(chat, id, part, result, Instant::now(), report)
}

fn is_sending(o: &OutboxRecord) -> bool {
    o.parts.iter().any(|p| p.mark == PartMark::Sending)
}
