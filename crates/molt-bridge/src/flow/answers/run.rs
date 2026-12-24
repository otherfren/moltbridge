use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};

use super::fetch::{entry_id, holds, place, Fetch, Holds, Place, Standing, Step, Task, Work, LIST_MAX};
use super::send::{Mark, Next, Sends};
use super::{Call, Event, Pace};
use crate::consulate::{Entry, Error, Queue, Status};
use crate::flow::gate::{Access, Gate, Pass};
use crate::flow::{at, unless};
use crate::store::{
    self, CustomerState, DoorKey, InboxState, NewAnswer, OutboxRecord, PartMark, Private, Store, Sweep, TelegramId,
    Unclaimed, NOBODY,
};
use crate::telegram::split::split;
use crate::{consulate, telegram};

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
            self.clean(stop),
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

    async fn clean(&self, mut stop: watch::Receiver<bool>) -> Result<(), store::Error> {
        let mut sweep = Sweep::default();
        while unless(&mut stop, tokio::time::sleep(self.pace.clean)).await.is_some() {
            self.store.clean_up((self.clock)(), &mut sweep, CLEAN_ROWS)?;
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
        let mut fetch = Fetch::new(self.pace);
        loop {
            commits.borrow_and_update();
            changes.borrow_and_update();
            let now = Instant::now();
            let key = self.store.current_door_key()?;
            if fetch.waits_for_a_request() {
                fetch.submitting(&self.submitting()?);
            }
            let outgoing = self.store.outgoing()?;
            let standing = fetch.standing(&outgoing, now);
            tell.send_if_modified(|old| {
                let news = *old != standing;
                *old = standing;
                news
            });
            let access = key.as_ref().map(|k| self.gate.access(k.generation, now));
            let step = match key {
                Some(key) if access == Some(Access::Free) => {
                    let step = fetch.next(&outgoing, &self.gate, now);
                    match step {
                        Step::Wait(until) => Err(until),
                        step => match self.gate.enter(key.generation, now) {
                            Some(pass) => Ok((step, key, pass)),
                            // the other loop is trying the key just now
                            None => continue,
                        },
                    }
                }
                // without a key there is nothing to do but wait
                _ => Err(if let Some(Access::Wait(until)) = access { until } else { None }),
            };
            let done = match step {
                Ok((Step::Do(task), key, pass)) => unless(&mut stop, self.work(&task, &key, &pass, &mut fetch, report)).await,
                Ok((_, key, pass)) => unless(&mut stop, self.look(&key, &pass, &mut fetch, report)).await,
                Err(until) => {
                    let woken = async {
                        tokio::select! { _ = commits.changed() => {}, _ = changes.changed() => {}, _ = at(until) => {} }
                    };
                    unless(&mut stop, woken).await.map(Ok)
                }
            };
            match done {
                None => return Ok(()),
                Some(done) => done?,
            }
        }
    }

    /// Reads the queue and sorts what it lists.
    async fn look(
        &self,
        key: &DoorKey,
        pass: &Pass<'_>,
        fetch: &mut Fetch,
        report: &impl Fn(Event),
    ) -> Result<(), store::Error> {
        let q = match self.door.queue(&key.secret).await {
            Ok(q) => q,
            Err(e) => {
                let event = fetch.failed(Call::Queue, None, e, pass, Instant::now());
                event.into_iter().for_each(report);
                return Ok(());
            }
        };
        pass.accepted(key.generation);
        let tasks = self.sort(&q, fetch, report)?;
        if q.entries.len() + q.unknown < LIST_MAX {
            let listed: HashSet<&str> = q.entries.iter().map(entry_id).collect();
            self.store.keep_notes(|id| listed.contains(id))?;
        }
        fetch.listed(&q, tasks, &self.store.outgoing()?, Instant::now()).into_iter().for_each(report);
        Ok(())
    }

    fn sort(&self, q: &Queue, fetch: &Fetch, report: &impl Fn(Event)) -> Result<Vec<Work>, store::Error> {
        let (notes, submitting) = (self.store.notes()?, self.submitting()?);
        let mut tasks = Vec::new();
        for entry in &q.entries {
            let id = entry_id(entry);
            let noted = notes.iter().find(|n| n.id == id);
            let request_id = match entry {
                Entry::Answer { request_id, .. } => Some(request_id.as_str()),
                Entry::Message { about, .. } => {
                    about.as_deref().or(noted.and_then(|n| n.about.as_deref())).or(fetch.about(id))
                }
            };
            let request = match request_id {
                Some(about) => self.store.request(about)?,
                None => None,
            };
            let of: Vec<TelegramId> = request.iter().map(|r| r.chat_id).collect();
            let mut add = |task, of| tasks.push(Work { task, of });
            let id = id.to_owned();
            match place(entry, self.store.answer(&id)?.as_ref(), request_id, request.as_ref(), noted) {
                Place::Nothing => {}
                Place::Confirm => add(Task::Confirm { id }, of),
                Place::Read => match entry {
                    Entry::Answer { request_id, .. } => add(Task::Read { request_id: request_id.clone(), id }, of),
                    Entry::Message { .. } => add(Task::ReadMessage { id }, of),
                },
                Place::Report => {
                    let about = request_id.unwrap_or_default();
                    // a message about it is no answer yet
                    if matches!(entry, Entry::Answer { .. }) && self.store.close_report(about)? {
                        report(Event::ReportAnswered { id: id.clone(), request_id: about.to_owned() });
                    }
                    add(Task::Confirm { id }, of);
                }
                Place::Unclaimed(Unclaimed::UnknownRequest) if !submitting.is_empty() => {
                    add(Task::Unknown { id }, submitting.clone());
                }
                Place::Unclaimed(why) => self.unclaimed(id, why, request_id, report)?,
            }
        }
        Ok(tasks)
    }

    /// Whose request id may be on its way to the store.
    fn submitting(&self) -> Result<Vec<TelegramId>, store::Error> {
        let mut inbox = self.store.inbox()?;
        inbox.retain(|m| m.state == InboxState::Submitting && m.request_id.is_none());
        Ok(inbox.into_iter().map(|m| m.chat_id).collect())
    }

    fn unclaimed(
        &self,
        id: String,
        why: Unclaimed,
        about: Option<&str>,
        report: &impl Fn(Event),
    ) -> Result<(), store::Error> {
        if self.store.note(&id, why, about)? {
            report(Event::Unclaimed { id, why });
        }
        Ok(())
    }

    async fn work(
        &self,
        task: &Task,
        key: &DoorKey,
        pass: &Pass<'_>,
        fetch: &mut Fetch,
        report: &impl Fn(Event),
    ) -> Result<(), store::Error> {
        let (call, result) = match task {
            Task::Unknown { .. } => return Ok(()),
            Task::Confirm { id } => (Call::Confirm, self.confirm(id, key, report).await?),
            Task::ReadMessage { id } => (Call::Read, self.read_message(id, key, fetch, report).await?),
            Task::Read { request_id, id } | Task::Check { request_id, id } => {
                (Call::Read, self.read(request_id, id, matches!(task, Task::Check { .. }), key, report).await?)
            }
        };
        match result {
            Ok(done) => {
                pass.accepted(key.generation);
                match done {
                    Done::Yes => fetch.done(task),
                    Done::Kept(id) => {
                        fetch.done(task);
                        fetch.read(&id);
                    }
                    Done::Holds => {
                        fetch.done(task);
                        fetch.checked(task.id());
                    }
                    Done::OfReport => {
                        fetch.done(task);
                        fetch.confirm(task.id());
                    }
                    Done::Gone => {
                        if fetch.gone(task, Instant::now()) {
                            report(Event::Gone { id: task.id().to_owned() });
                        }
                    }
                    Done::Replaced => fetch.replaced(task, Instant::now()),
                    Done::Waits { about, chat } => fetch.identified(task.id(), about, chat),
                    Done::NotYet { about, of } => fetch.learned(task.id(), about, of, Instant::now()),
                }
            }
            Err(e) => {
                let event = fetch.failed(call, Some(task), e, pass, Instant::now());
                event.into_iter().for_each(report);
            }
        }
        Ok(())
    }

    async fn confirm(&self, id: &str, key: &DoorKey, report: &impl Fn(Event)) -> Worked {
        match self.door.confirm(&key.secret, id).await {
            // not known any more: nothing is left to confirm
            Ok(()) | Err(Error::NotFound) => {}
            Err(e) => return Ok(Err(e)),
        }
        if self.store.answer(id)?.is_some_and(|o| !o.confirmed) {
            self.store.set_confirmed(id)?;
            report(Event::Confirmed { id: id.to_owned() });
        }
        Ok(Ok(Done::Yes))
    }

    async fn read_message(&self, id: &str, key: &DoorKey, fetch: &Fetch, report: &impl Fn(Event)) -> Worked {
        let m = match self.door.message(&key.secret, id).await {
            Ok(m) => m,
            Err(Error::NotFound) => return Ok(Ok(Done::Gone)),
            Err(e) => return Ok(Err(e)),
        };
        let Some(about) = m.about else {
            self.unclaimed(m.id, Unclaimed::NoRequest, None, report)?;
            return Ok(Ok(Done::Yes));
        };
        let of = self.submitting()?;
        match self.store.request(&about)? {
            Some(r) if r.chat_id == NOBODY => return Ok(Ok(Done::OfReport)),
            Some(r) if fetch.must_wait(id, r.chat_id, Instant::now()) => {
                return Ok(Ok(Done::Waits { about, chat: r.chat_id }));
            }
            Some(_) => {}
            None if !of.is_empty() => return Ok(Ok(Done::NotYet { about, of })),
            None => {
                self.unclaimed(m.id, Unclaimed::UnknownRequest, Some(&about), report)?;
                return Ok(Ok(Done::Yes));
            }
        }
        Ok(Ok(self.keep(m.id, about, m.text.as_ref(), false, report)?))
    }

    /// `check`: `id` is stored and has left the queue.
    async fn read(&self, request_id: &str, id: &str, check: bool, key: &DoorKey, report: &impl Fn(Event)) -> Worked {
        let r = match self.door.result(&key.secret, request_id).await {
            Ok(r) => r,
            Err(Error::NotFound) => return Ok(Ok(if check { Done::Holds } else { Done::Gone })),
            Err(e) => return Ok(Err(e)),
        };
        if check {
            match holds(id, &r) {
                Holds::Yes => return Ok(Ok(Done::Holds)),
                Holds::Replaced => {}
                Holds::No { open } => {
                    if known(self.store.withdraw_answer(id, open))? {
                        report(Event::Withdrawn { id: id.to_owned() });
                    }
                    return Ok(Ok(Done::Yes));
                }
            }
        }
        let expired = r.request.expired && r.request.status == Status::Answered;
        if expired && r.answer.as_ref().is_none_or(|a| a.text.is_none()) {
            known(self.store.answer_expired(request_id).map(|_| ()))?;
            return Ok(Ok(Done::Gone));
        }
        let Some(a) = r.answer else { return Ok(Ok(Done::Gone)) };
        if a.id != id {
            known(self.store.answer_replaced(request_id, &a.id))?;
            return Ok(Ok(Done::Replaced));
        }
        Ok(Ok(self.keep(a.id, request_id.to_owned(), a.text.as_ref(), true, report)?))
    }

    /// Stores it with its parts.
    fn keep(
        &self,
        id: String,
        request_id: String,
        text: Option<&Private>,
        is_answer: bool,
        report: &impl Fn(Event),
    ) -> Result<Done, store::Error> {
        let parts: Vec<Private> = split(text.map_or("", |t| t.expose())).into_iter().map(Private::new).collect();
        if parts.is_empty() {
            if is_answer && !known(self.store.answer_without_text(&request_id))? {
                return Ok(Done::Yes);
            }
            return self.unclaimed(id, Unclaimed::NoText, None, report).map(|()| Done::Yes);
        }
        let new = NewAnswer { id, request_id, closes_request: is_answer, parts };
        match self.store.store_answer(&new) {
            Ok(true) => {
                report(Event::Stored { id: new.id.clone(), request_id: new.request_id, parts: new.parts.len() });
            }
            other => {
                known(other.map(|_| ()))?;
            }
        }
        Ok(Done::Kept(new.id))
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
        let mut sends = Sends::new(self.pace);
        let mut flying = JoinSet::new();
        while !*stop.borrow() {
            commits.borrow_and_update();
            let standing = told.borrow_and_update().clone();
            let (outgoing, active) = (self.store.outgoing()?, self.active()?);
            let until = match sends.next(&outgoing, &standing, &active, Instant::now()) {
                Next::Go { id, index, chat } => {
                    // `None`: changed since it was read, so read it again
                    if let Some(text) = self.store.begin_part(&id, index)? {
                        sends.begun(chat, Instant::now());
                        let api = self.telegram.clone();
                        flying.spawn(async move { (chat, id, index, api.send_message(chat, text.expose()).await) });
                    }
                    continue;
                }
                Next::Wait(until) => until,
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
                Some(Some(sent)) => self.sent(sent, &mut sends, report)?,
                Some(None) => {}
            }
        }
        let end = tokio::time::Instant::now() + self.pace.grace;
        while let Ok(Some(sent)) = tokio::time::timeout_at(end, flying.join_next()).await {
            self.sent(sent, &mut sends, report)?;
        }
        if !flying.is_empty() {
            flying.shutdown().await;
            let cut: HashSet<String> = self.store.outgoing()?.into_iter().filter(is_sending).map(|o| o.id).collect();
            self.settle(report, |id| cut.contains(id))?;
        }
        Ok(())
    }

    fn active(&self) -> Result<HashSet<TelegramId>, store::Error> {
        let customers = self.store.customers()?.into_iter();
        Ok(customers.filter(|c| c.state == CustomerState::Active).map(|c| c.user_id).collect())
    }

    fn sent(&self, sent: Result<Flown, JoinError>, sends: &mut Sends, report: &impl Fn(Event)) -> Result<(), store::Error> {
        let (chat, id, part, result) = match sent {
            Ok(sent) => sent,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        };
        let mut mark = sends.ended(chat, &result, Instant::now());
        let stored = match mark {
            Mark::Sent(id_there) => self.store.mark_part(&id, part, PartMark::Sent { message_id: Some(id_there) }),
            Mark::Again(_) => self.store.mark_part(&id, part, PartMark::Pending),
            Mark::Uncertain => self.store.mark_part(&id, part, PartMark::Uncertain),
            Mark::Fail { left: true } => self.store.customer_left(&id, part).map(|left| {
                if !left {
                    mark = Mark::Again(self.pace.chat);
                }
            }),
            Mark::Fail { left: false } => self.store.fail_answer(&id),
        };
        if !known(stored)? {
            return Ok(());
        }
        let request_id = || Ok::<_, store::Error>(self.store.answer(&id)?.map(|o| o.request_id).unwrap_or_default());
        report(match (mark, result) {
            (Mark::Again(pause), Err(error)) => Event::NotSent { error, pause },
            (Mark::Fail { .. }, Err(error)) => Event::Failed { request_id: request_id()?, id, error },
            (Mark::Uncertain, _) => Event::Uncertain { request_id: request_id()?, id, part },
            _ => Event::Sent { id, part },
        });
        Ok(())
    }
}

type Flown = (TelegramId, String, usize, Result<i64, telegram::Error>);

enum Done {
    Yes,
    /// This answer is stored and holds.
    Kept(String),
    /// The stored answer stands.
    Holds,
    /// It is about a delivery report of ours.
    OfReport,
    /// Its request id may be on its way to the store, for a message of one of these.
    NotYet { about: String, of: Vec<TelegramId> },
    /// It is for this customer, and an earlier entry of theirs is not settled.
    Waits { about: String, chat: TelegramId },
    /// The queue will list a newer answer.
    Replaced,
    Gone,
}

/// What the door said, inside what the store did.
type Worked = Result<Result<Done, Error>, store::Error>;

/// False if the customer was removed meanwhile, with all that is theirs.
fn known(done: Result<(), store::Error>) -> Result<bool, store::Error> {
    match done {
        Ok(()) => Ok(true),
        Err(store::Error::Unknown(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_sending(o: &OutboxRecord) -> bool {
    o.parts.iter().any(|p| p.mark == PartMark::Sending)
}
