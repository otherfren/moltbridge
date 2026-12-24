//! The words of the door and of Telegram on one side, the store on the other. No I/O but the
//! store's, so `tests/simulation.rs` runs all of it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use super::fetch::{entry_id, holds, place, Fetch, Holds, Place, Standing, Step, Task, Work, LIST_MAX};
use super::send::{Mark, Next, Sends};
use super::{Call, Event, Pace};
use crate::consulate::{Answer, DaoMessage, Entry, Error, Queue, RequestResult, Status};
use crate::flow::gate::{Gate, Pass};
use crate::store::{
    self, CustomerState, InboxState, NewAnswer, OutboxRecord, PartMark, Private, Store, TelegramId, Unclaimed,
};
use crate::telegram::{self, split::split};

type Report<'a> = &'a dyn Fn(Event);
type Stored<T> = Result<T, store::Error>;

#[derive(Debug)]
pub(super) enum Reply {
    Queue(Queue),
    Message(DaoMessage),
    Result(RequestResult),
    Confirmed,
}

/// What is to be done at one moment.
#[derive(Debug)]
pub(super) struct View {
    pub outgoing: Vec<OutboxRecord>,
    pub works: Vec<Work>,
}

/// From the door.
pub(super) struct Desk {
    store: Arc<Store>,
    fetch: Fetch,
}

impl Desk {
    pub fn new(store: Arc<Store>, pace: Pace) -> Desk {
        Desk { store, fetch: Fetch::new(pace) }
    }

    /// Found anew each time from the store and what the door said.
    pub fn view(&mut self, now: Instant, report: Report) -> Stored<View> {
        let notes = self.store.notes()?;
        let mut submitting = None;
        let mut listed = Vec::new();
        for entry in self.fetch.entries() {
            let id = entry_id(entry).to_owned();
            let noted = notes.iter().find(|n| n.id == id);
            let request_id = match entry {
                Entry::Answer { request_id, .. } => Some(request_id.as_str()),
                Entry::Message { about, .. } => {
                    about.as_deref().or(noted.and_then(|n| n.about.as_deref())).or(self.fetch.about(&id))
                }
            };
            let request = request_id.map(|r| self.store.request(r)).transpose()?.flatten();
            let of: Vec<TelegramId> = request.iter().map(|r| r.chat_id).collect();
            let mut add = |task, of| listed.push(Work { task, of });
            match place(entry, self.store.answer(&id)?.as_ref(), request_id, request.as_ref(), noted) {
                Place::Nothing => {}
                Place::Confirm => add(Task::Confirm { id }, Vec::new()),
                Place::Read => match entry {
                    Entry::Answer { request_id, .. } => add(Task::Read { request_id: request_id.clone(), id }, of),
                    Entry::Message { .. } => add(Task::ReadMessage { id }, of),
                },
                Place::Report => {
                    let message = request.map(|r| self.store.message(&r.key)).transpose()?.flatten();
                    // a message about it is no answer yet
                    let is_open = message.is_some_and(|m| m.state != InboxState::Closed);
                    if let (Entry::Answer { request_id, .. }, true) = (entry, is_open) {
                        self.store.close_report(request_id)?;
                        report(Event::ReportAnswered { id: id.clone(), request_id: request_id.clone() });
                    }
                    add(Task::Confirm { id }, Vec::new());
                }
                Place::Unclaimed(why) => {
                    if why == Unclaimed::UnknownRequest {
                        let of = match &submitting {
                            Some(of) => of,
                            None => submitting.insert(self.submitting()?),
                        };
                        if !of.is_empty() {
                            add(Task::Unknown { id }, of.clone());
                            continue;
                        }
                    }
                    if noted.is_none_or(|n| n.why != why) {
                        self.unclaimed(id, why, request_id, report)?;
                    }
                }
            }
        }
        let outgoing = self.store.outgoing()?;
        Ok(View { works: self.fetch.works(listed, &outgoing, now), outgoing })
    }

    /// Whose request id may be on its way to the store.
    fn submitting(&self) -> Stored<Vec<TelegramId>> {
        let mut inbox = self.store.inbox()?;
        inbox.retain(|m| m.state == InboxState::Submitting && m.request_id.is_none());
        Ok(inbox.into_iter().map(|m| m.chat_id).collect())
    }

    fn unclaimed(&self, id: String, why: Unclaimed, about: Option<&str>, report: Report) -> Stored<()> {
        if self.store.note(&id, why, about)? {
            report(Event::Unclaimed { id, why });
        }
        Ok(())
    }

    pub fn standing(&self, view: &View, now: Instant) -> Standing {
        self.fetch.standing(&view.outgoing, now)
    }

    /// Counts the poll if it names one.
    pub fn next(&mut self, view: &View, gate: &Gate, now: Instant) -> Step {
        self.fetch.next(&view.works, gate, now)
    }

    /// `view`: what `step` came from.
    pub fn replied(
        &mut self,
        step: &Step,
        reply: Result<Reply, Error>,
        view: &View,
        pass: &Pass,
        now: Instant,
        report: Report,
    ) -> Stored<()> {
        let work = match step {
            Step::Do(task) => view.works.iter().find(|w| w.task == *task),
            _ => None,
        };
        let reply = match (reply, work.map(|w| &w.task)) {
            // nothing is left to confirm
            (Err(Error::NotFound), Some(Task::Confirm { .. })) => Ok(Some(Reply::Confirmed)),
            (Err(Error::NotFound), Some(_)) => Ok(None),
            (reply, _) => reply.map(Some),
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(e) => {
                let call = match step {
                    Step::Do(Task::Confirm { .. }) => Call::Confirm,
                    Step::Do(_) => Call::Read,
                    _ => Call::Queue,
                };
                self.fetch.failed(call, work, e, pass, now).into_iter().for_each(report);
                return Ok(());
            }
        };
        pass.accepted(pass.generation);
        match (reply, work) {
            (Some(Reply::Queue(q)), _) => self.listed(q, now, report),
            (_, None) => Ok(()),
            (Some(Reply::Confirmed), Some(w)) => self.confirmed(&w.task, report),
            (Some(Reply::Message(m)), Some(w)) => self.message(w, m, now, report),
            (Some(Reply::Result(r)), Some(w)) => self.result(w, r, now, report),
            (None, Some(w)) => {
                match w.task {
                    // only its text is deleted
                    Task::Check { .. } => self.holds(&w.task),
                    _ => self.gone(w, now, report),
                }
                Ok(())
            }
        }
    }

    fn listed(&mut self, q: Queue, now: Instant, report: Report) -> Stored<()> {
        if q.entries.len() + q.unknown < LIST_MAX {
            let listed: HashSet<&str> = q.entries.iter().map(entry_id).collect();
            self.store.keep_notes(|id| listed.contains(id))?;
        }
        self.fetch.listed(q, &self.store.outgoing()?, now).into_iter().for_each(report);
        Ok(())
    }

    fn confirmed(&mut self, task: &Task, report: Report) -> Stored<()> {
        let id = task.id();
        if self.store.answer(id)?.is_some_and(|o| !o.confirmed) {
            self.store.set_confirmed(id)?;
            report(Event::Confirmed { id: id.to_owned() });
        }
        self.fetch.done(task);
        self.fetch.confirmed(id);
        Ok(())
    }

    fn holds(&mut self, task: &Task) {
        self.fetch.done(task);
        self.fetch.checked(task.id());
    }

    fn gone(&mut self, w: &Work, now: Instant, report: Report) {
        if self.fetch.gone(&w.task, &w.of, now) {
            report(Event::Gone { id: w.task.id().to_owned() });
        }
    }

    fn message(&mut self, w: &Work, m: DaoMessage, now: Instant, report: Report) -> Stored<()> {
        if let Task::Check { .. } = w.task {
            self.holds(&w.task);
            return Ok(());
        }
        self.fetch.done(&w.task);
        let Some(about) = m.about else { return self.unclaimed(m.id, Unclaimed::NoRequest, None, report) };
        self.fetch.learned(&m.id, about.clone());
        let view = self.view(now, report)?;
        // whose it is may be new, and that they wait for an earlier one
        if self.fetch.may_go(&view.works, &w.task, now) {
            self.keep(m.id, about, m.text.as_ref(), false, report)?;
        }
        Ok(())
    }

    fn result(&mut self, w: &Work, r: RequestResult, now: Instant, report: Report) -> Stored<()> {
        let (task, id) = (&w.task, w.task.id());
        let Some(request_id) = task.request_id() else { return Ok(()) };
        if let Task::Check { .. } = task {
            match holds(id, &r) {
                Holds::Yes => {
                    self.holds(task);
                    return Ok(());
                }
                Holds::Replaced => {}
                Holds::No { open } => {
                    if known(self.store.withdraw_answer(id, open))? {
                        report(Event::Withdrawn { id: id.to_owned() });
                    }
                    self.fetch.done(task);
                    return Ok(());
                }
            }
        }
        let expired = r.request.expired && r.request.status == Status::Answered;
        match r.answer {
            None | Some(Answer { text: None, .. }) if expired => {
                known(self.store.answer_expired(request_id).map(|_| ()))?;
                self.gone(w, now, report);
            }
            None => self.gone(w, now, report),
            Some(a) if a.id != id => {
                known(self.store.answer_replaced(request_id, &a.id))?;
                self.fetch.replaced(task, &w.of, now);
            }
            Some(a) => {
                self.fetch.done(task);
                self.keep(a.id, request_id.to_owned(), a.text.as_ref(), true, report)?;
            }
        }
        Ok(())
    }

    /// Stores it with its parts.
    fn keep(
        &self,
        id: String,
        request_id: String,
        text: Option<&Private>,
        is_answer: bool,
        report: Report,
    ) -> Stored<()> {
        let parts: Vec<Private> = split(text.map_or("", |t| t.expose())).into_iter().map(Private::new).collect();
        if parts.is_empty() {
            if is_answer && !known(self.store.answer_without_text(&request_id))? {
                return Ok(());
            }
            return self.unclaimed(id, Unclaimed::NoText, None, report);
        }
        let new = NewAnswer { id, request_id, closes_request: is_answer, parts };
        match self.store.store_answer(&new) {
            Ok(true) => report(Event::Stored { id: new.id, request_id: new.request_id, parts: new.parts.len() }),
            other => {
                known(other.map(|_| ()))?;
            }
        }
        Ok(())
    }
}

/// To Telegram.
pub(super) struct Post {
    store: Arc<Store>,
    pace: Pace,
    sends: Sends,
}

pub(super) struct Letter {
    pub chat: TelegramId,
    pub id: String,
    pub part: usize,
    pub text: Private,
}

impl Post {
    pub fn new(store: Arc<Store>, pace: Pace) -> Post {
        Post { store, pace, sends: Sends::new(pace) }
    }

    /// The next part, stored as being sent; or until when there is none.
    pub fn next(&mut self, standing: &Standing, now: Instant) -> Stored<Result<Letter, Option<Instant>>> {
        loop {
            match self.sends.next(&self.store.outgoing()?, standing, &self.active()?, now) {
                Next::Go { id, index: part, chat } => {
                    // `None`: changed since it was read, so read it again
                    if let Some(text) = self.store.begin_part(&id, part)? {
                        self.sends.begun(chat, now);
                        return Ok(Ok(Letter { chat, id, part, text }));
                    }
                }
                Next::Wait(until) => return Ok(Err(until)),
            }
        }
    }

    fn active(&self) -> Stored<HashSet<TelegramId>> {
        let customers = self.store.customers()?.into_iter();
        Ok(customers.filter(|c| c.state == CustomerState::Active).map(|c| c.user_id).collect())
    }

    pub fn ended(
        &mut self,
        chat: TelegramId,
        id: String,
        part: usize,
        result: Result<i64, telegram::Error>,
        now: Instant,
        report: Report,
    ) -> Stored<()> {
        let mut mark = self.sends.ended(chat, &result, now);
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


/// False if the customer was removed meanwhile, with all that is theirs.
fn known(done: Result<(), store::Error>) -> Result<bool, store::Error> {
    match done {
        Ok(()) => Ok(true),
        Err(store::Error::Unknown(_)) => Ok(false),
        Err(e) => Err(e),
    }
}
