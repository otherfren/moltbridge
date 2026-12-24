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
    self, is_full, CustomerState, InboxRecord, InboxState, NewAnswer, OutboxRecord, PartMark, Private, Shelved, Store, TelegramId,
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
        // first: an answer from there closes its request
        let shelf = self.unpack(report)?;
        let inbox = self.store.inbox()?;
        // the id of a message in any other state comes later, if at all
        let on_its_way = |m: &&InboxRecord| m.state == InboxState::Submitting && m.request_id.is_none();
        let submitting: Vec<TelegramId> = inbox.iter().filter(on_its_way).map(|m| m.chat_id).collect();
        let (notes, places) = (self.store.notes()?, self.store.places()?);
        let place_of = |id: &str| places.get(id).copied().unwrap_or(u64::MAX);
        let is_full = is_full(&shelf);
        let mut listed = Vec::new();
        for entry in self.fetch.entries() {
            let id = entry_id(entry).to_owned();
            let noted = notes.iter().find(|n| n.id == id);
            let shelved = shelf.iter().map(|s| &s.answer).find(|a| a.id == id);
            let request_id = match entry {
                Entry::Answer { request_id, .. } => Some(request_id.as_str()),
                Entry::Message { about, .. } => {
                    let read = || shelved.map(|a| a.request_id.as_str());
                    about.as_deref().or(noted.and_then(|n| n.about.as_deref())).or_else(read).or(self.fetch.about(&id))
                }
            };
            let request = request_id.map(|r| self.store.request(r)).transpose()?.flatten();
            let is_unknown = request_id.is_some() && request.is_none();
            let of = if is_unknown { submitting.clone() } else { request.iter().map(|r| r.chat_id).collect() };
            let place_here = place_of(&id);
            let mut add = |task, of| listed.push(Work { task, of, place: place_here });
            match place(self.store.answer(&id)?.as_ref(), request.as_ref(), noted, shelved.is_some()) {
                Place::Nothing => {}
                Place::Confirm => add(Task::Confirm { id }, Vec::new()),
                Place::Waits => add(Task::Unknown { id }, of),
                Place::Read if is_unknown && is_full => add(Task::Unknown { id }, of),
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
            }
        }
        // read before, and no longer listed
        for id in shelf.iter().map(|s| &s.answer.id).filter(|id| !self.fetch.lists(id)) {
            listed.push(Work { task: Task::Unknown { id: id.clone() }, of: submitting.clone(), place: place_of(id) });
        }
        for m in inbox.iter().filter(|m| m.answered && m.state == InboxState::Open && m.chat_id != NOBODY) {
            if let Some(request_id) = m.request_id.clone().filter(|r| !self.fetch.lists(r)) {
                listed.push(Work { task: Task::Answered { request_id }, of: vec![m.chat_id], place: u64::MAX });
            }
        }
        let outgoing = self.store.outgoing()?;
        Ok(View { works: self.fetch.works(listed, &outgoing, now), outgoing, places })
    }

    /// Takes from the shelf what has got its request. Returns the rest.
    fn unpack(&mut self, report: Report) -> Stored<Vec<Shelved>> {
        let mut rest = Vec::new();
        for s in self.store.shelf()? {
            match self.store.request(&s.answer.request_id)? {
                Some(r) if r.chat_id != NOBODY => self.claim(s.answer, report)?,
                Some(_) => {
                    self.store.unshelve(&s.answer.id)?;
                    self.fetch.learned(&s.answer.id, s.answer.request_id);
                }
                None => rest.push(s),
            }
        }
        Ok(rest)
    }

    fn claim(&self, a: NewAnswer, report: Report) -> Stored<()> {
        if self.store.claim(&a.id)? {
            report(Event::Stored { id: a.id, request_id: a.request_id, parts: a.parts.len() });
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
        let listed: Vec<&str> = q.entries.iter().map(entry_id).collect();
        self.store.put_in_order(&listed)?;
        if q.entries.len() + q.unknown < LIST_MAX {
            self.store.keep_notes(|id| listed.contains(&id))?;
        }
        self.fetch.listed(q, &self.store.outgoing()?, &self.store.shelf()?, now).into_iter().for_each(report);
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
        match self.store.request(&about)? {
            Some(r) if r.chat_id == NOBODY => Ok(()),
            Some(_) => self.keep(m.id, about, m.text.as_ref(), false, report),
            None => self.shelve(m.id, about, m.text.as_ref(), false, report),
        }
    }

    /// What is read and has no owner yet waits for one.
    fn shelve(
        &self,
        id: String,
        request_id: String,
        text: Option<&Private>,
        closes_request: bool,
        report: Report,
    ) -> Stored<()> {
        let parts = parts(text);
        if parts.is_empty() {
            if !closes_request {
                return self.unclaimed(id, Unclaimed::NoText, Some(&request_id), report);
            }
            // it still ends its request, so it is read again once that is known
            if self.store.shelve_without_text(&id, &request_id)? {
                report(Event::Unclaimed { id, why: Unclaimed::UnknownRequest });
            }
            return Ok(());
        }
        // only a message that did not say what it is about is read without room: it stays at the door
        if !closes_request && is_full(&self.store.shelf()?) {
            return Ok(());
        }
        self.store.shelve(&NewAnswer { id, request_id, closes_request, parts })
    }

    /// Whichever answer it names counts, not the one asked for. That a request ended without one
    /// is left to the submitter, who asks until it does.
    fn result(&mut self, w: &Work, r: RequestResult, now: Instant, report: Report) -> Stored<()> {
        let task = &w.task;
        let Some(request_id) = task.request_id() else { return Ok(()) };
        // if the request became known during the call, this may be about the one on the shelf
        let told = r.answer.as_ref();
        for s in self.store.shelf()?.into_iter().filter(|s| s.is_answer_to(request_id)) {
            if told.is_none_or(|a| a.text.is_none() && a.id == s.answer.id) && self.store.request(request_id)?.is_some() {
                self.claim(s.answer, report)?;
            }
        }
        let Some(request) = self.store.request(request_id)? else { return self.unknown_result(w, r, now, report) };
        if request.chat_id == NOBODY {
            // to be confirmed: it became known during the call
            self.fetch.done(task);
            return Ok(());
        }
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

    fn unknown_result(&mut self, w: &Work, r: RequestResult, now: Instant, report: Report) -> Stored<()> {
        // the others are about stored answers, so the customer was removed meanwhile
        let Task::Read { request_id, id: asked } = &w.task else {
            self.fetch.done(&w.task);
            return Ok(());
        };
        let Some(answer) = r.answer.filter(|a| a.text.is_some() || !r.request.expired) else {
            // expired: the one on the shelf, unless the queue has named another since
            let holds = |s: &Shelved| r.request.expired && self.fetch.is_checked(&s.answer.id);
            if !self.store.shelf()?.iter().any(|s| s.is_answer_to(request_id) && holds(s)) {
                self.store.drop_shelved(request_id)?;
            }
            self.gone(w, now, report);
            return Ok(());
        };
        self.shelve(answer.id.clone(), request_id.clone(), answer.text.as_ref(), true, report)?;
        self.fetch.checked(&answer.id);
        if *asked == answer.id {
            self.fetch.done(&w.task);
        } else {
            self.fetch.replaced(&w.task, &w.of, now);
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

    /// If the customer was removed just now, it is read again as nobody's.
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
