//! The words of the door and of Telegram on one side, the store on the other. No I/O but the
//! store's, so `tests/simulation.rs` runs all of it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use super::fetch::{entry_id, place, Fetch, Place, Standing, Step, Task, Work, LIST_MAX};
use super::send::{Mark, Next, Sends};
use super::{Call, Event, Pace};
use crate::consulate::{DaoMessage, Entry, Error, Queue, RequestResult, Status};
use crate::flow::gate::{Gate, Pass};
use crate::store::{
    self, CustomerState, InboxRecord, InboxState, NewAnswer, OutboxRecord, PartMark, Private, Store, TelegramId,
    Unclaimed, NOBODY,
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
    places: HashMap<String, u64>,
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
        let inbox = self.store.inbox()?;
        let submitting = submitting(&inbox);
        self.unpack(&submitting, report)?;
        let (notes, places) = (self.store.notes()?, self.store.places()?);
        let place_of = |id: &str| places.get(id).copied().unwrap_or(u64::MAX);
        let shelf = self.store.shelf()?;
        let mut listed = Vec::new();
        for entry in self.fetch.entries() {
            let id = entry_id(entry).to_owned();
            let noted = notes.iter().find(|n| n.id == id);
            let request_id = match entry {
                Entry::Answer { request_id, .. } => Some(request_id.as_str()),
                Entry::Message { about, .. } => {
                    let read = || shelf.iter().find(|s| s.id == id).map(|s| s.request_id.as_str());
                    about.as_deref().or(noted.and_then(|n| n.about.as_deref())).or_else(read).or(self.fetch.about(&id))
                }
            };
            let request = request_id.map(|r| self.store.request(r)).transpose()?.flatten();
            let of: Vec<TelegramId> = request.iter().map(|r| r.chat_id).collect();
            let place_here = place_of(&id);
            let mut add = |task, of| listed.push(Work { task, of, place: place_here });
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
                    if why == Unclaimed::UnknownRequest && !submitting.is_empty() {
                        add(Task::Unknown { id }, submitting.clone());
                    } else if noted.is_none_or(|n| n.why != why) {
                        self.unclaimed(id, why, request_id, report)?;
                    }
                }
            }
        }
        // read before, and no longer listed
        for s in shelf.iter().filter(|s| !self.fetch.lists(&s.id)) {
            listed.push(Work { task: Task::Unknown { id: s.id.clone() }, of: submitting.clone(), place: place_of(&s.id) });
        }
        for m in inbox.iter().filter(|m| m.answered && m.state == InboxState::Open && m.chat_id != NOBODY) {
            if let Some(request_id) = m.request_id.clone().filter(|r| !self.fetch.lists(r)) {
                listed.push(Work { task: Task::Answered { request_id }, of: vec![m.chat_id], place: u64::MAX });
            }
        }
        let outgoing = self.store.outgoing()?;
        Ok(View { works: self.fetch.works(listed, &outgoing, now), outgoing, places })
    }

    /// Takes from the shelf what waits for its request no longer.
    fn unpack(&mut self, submitting: &[TelegramId], report: Report) -> Stored<()> {
        for new in self.store.shelf()? {
            match self.store.request(&new.request_id)? {
                Some(r) if r.chat_id != NOBODY => self.put(new, report)?,
                Some(_) => {
                    self.store.unshelve(&new.id)?;
                    self.fetch.learned(&new.id, new.request_id);
                }
                None if submitting.is_empty() => {
                    self.store.unshelve(&new.id)?;
                    self.unclaimed(new.id, Unclaimed::UnknownRequest, Some(&new.request_id), report)?;
                }
                None => {}
            }
        }
        Ok(())
    }

    fn unclaimed(&self, id: String, why: Unclaimed, about: Option<&str>, report: Report) -> Stored<()> {
        if self.store.note(&id, why, about)? {
            report(Event::Unclaimed { id, why });
        }
        Ok(())
    }

    pub fn standing(&self, view: &View, now: Instant) -> Standing {
        self.fetch.standing(&view.works, &view.outgoing, &view.places, now)
    }

    /// When the standing changes by itself.
    pub fn clock(&self, now: Instant) -> Option<Instant> {
        self.fetch.clock(now)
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
            (Some(Reply::Message(m)), Some(w)) => self.message(w, m, report),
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
        self.store.put_in_order(&q.entries.iter().map(entry_id).collect::<Vec<_>>())?;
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
        let news = self.fetch.gone(&w.task, &w.of, now);
        if news && !matches!(w.task, Task::Answered { .. }) {
            report(Event::Gone { id: w.task.id().to_owned() });
        }
    }

    fn message(&mut self, w: &Work, m: DaoMessage, report: Report) -> Stored<()> {
        self.fetch.done(&w.task);
        if self.store.answer(&m.id)?.is_some() {
            self.fetch.checked(&m.id);
            return Ok(());
        }
        let Some(about) = m.about else { return self.unclaimed(m.id, Unclaimed::NoRequest, None, report) };
        self.fetch.learned(&m.id, about.clone());
        // first, or a request stored just now would be in neither
        let submitting = submitting(&self.store.inbox()?);
        match self.store.request(&about)? {
            Some(r) if r.chat_id == NOBODY => Ok(()),
            Some(_) => self.keep(m.id, about, m.text.as_ref(), false, report),
            None if submitting.is_empty() => Ok(()),
            None => match parts(m.text.as_ref()) {
                parts if parts.is_empty() => self.unclaimed(m.id, Unclaimed::NoText, Some(&about), report),
                parts => self.store.shelve(&NewAnswer { id: m.id, request_id: about, closes_request: false, parts }),
            },
        }
    }

    /// Whichever answer it names counts, not the one asked for. That a request ended without one
    /// is left to the submitter, who asks until it does.
    fn result(&mut self, w: &Work, r: RequestResult, now: Instant, report: Report) -> Stored<()> {
        let task = &w.task;
        let Some(request) = task.request_id().map(|r| self.store.request(r)).transpose()?.flatten() else {
            self.fetch.done(task);
            return Ok(());
        };
        let (request_id, status) = (request.request_id, r.request.status);
        let mut stored = Vec::new();
        for id in &request.answers {
            stored.extend(self.store.answer(id)?.filter(|o| o.is_answer && o.holds));
        }
        if r.answer.is_none() && status != Status::Answered {
            let open = !matches!(status, Status::Discarded | Status::Withdrawn);
            for o in &stored {
                if known(self.store.withdraw_answer(&o.id, open))? && o.has_pending() {
                    report(Event::Withdrawn { id: o.id.clone() });
                }
            }
            if self.store.message(&request.key)?.is_some_and(|m| m.state == InboxState::Open && (m.missing || m.answered)) {
                known(self.store.looked_up(&request.key, false))?;
            }
            match task {
                Task::Check { .. } => self.fetch.done(task),
                _ => self.gone(w, now, report),
            }
            return Ok(());
        }
        let text = r.answer.as_ref().and_then(|a| a.text.as_ref());
        // what it named since the last list is newer than what that list named
        let checked = || stored.iter().find(|o| self.fetch.is_checked(&o.id)).map(|o| o.id.clone());
        let id = match r.answer.as_ref().map(|a| a.id.clone()).or_else(checked) {
            Some(id) => id,
            None => task.id().to_owned(),
        };
        let is_stored = stored.iter().any(|o| o.id == id);
        if text.is_none() && !is_stored && (r.request.expired || r.answer.is_none()) {
            if r.request.expired {
                known(self.store.answer_expired(&request_id).map(|_| ()))?;
            }
            self.gone(w, now, report);
            return Ok(());
        }
        // of a stored one only the text is deleted
        if text.is_some() || !is_stored {
            self.keep(id.clone(), request_id, text, true, report)?;
        }
        self.fetch.checked(&id);
        match task {
            Task::Read { id: asked, .. } if *asked != id => self.fetch.replaced(task, &w.of, now),
            _ => self.fetch.done(task),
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
        let parts = parts(text);
        if parts.is_empty() {
            if is_answer && !known(self.store.answer_without_text(&request_id))? {
                return Ok(());
            }
            let about = (!is_answer).then_some(request_id.as_str());
            return self.unclaimed(id, Unclaimed::NoText, about, report);
        }
        self.put(NewAnswer { id, request_id, closes_request: is_answer, parts }, report)
    }

    fn put(&self, new: NewAnswer, report: Report) -> Stored<()> {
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

/// Whose request id may be on its way to the store.
fn submitting(inbox: &[InboxRecord]) -> Vec<TelegramId> {
    let on_its_way = |m: &&InboxRecord| m.state == InboxState::Submitting && m.request_id.is_none();
    inbox.iter().filter(on_its_way).map(|m| m.chat_id).collect()
}

fn parts(text: Option<&Private>) -> Vec<Private> {
    split(text.map_or("", |t| t.expose())).into_iter().map(Private::new).collect()
}

/// False if the customer was removed meanwhile, with all that is theirs.
fn known(done: Result<(), store::Error>) -> Result<bool, store::Error> {
    match done {
        Ok(()) => Ok(true),
        Err(store::Error::Unknown(_)) => Ok(false),
        Err(e) => Err(e),
    }
}
