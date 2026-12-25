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
    self, is_full, CustomerState, Unfinished, InboxState, NewAnswer, OutboxRecord, PartMark, Private, RequestRecord, Shelved, Store,
    TelegramId, Tx, Unclaimed, NOBODY,
};
use crate::telegram::{self, split::split};

type Report<'a> = &'a dyn Fn(Event);
type Stored<T> = Result<T, store::Error>;

#[cfg_attr(test, derive(Clone))]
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
    #[cfg(test)]
    full_read: bool,
}

impl Desk {
    pub fn new(store: Arc<Store>, pace: Pace) -> Desk {
        Desk {
            store, fetch: Fetch::new(pace),
            #[cfg(test)]
            full_read: false,
        }
    }

    /// Found anew each time from the store and what the door said.
    pub fn view(&mut self, now: Instant, report: Report) -> Stored<View> {
        // first: an answer from there closes its request
        let shelf = self.unpack(report)?;
        #[cfg(not(test))]
        let inbox = self.store.unfinished()?;
        #[cfg(test)]
        let inbox = if self.full_read {
            self.store.inbox()?.iter().map(Unfinished::from).collect()
        } else {
            self.store.unfinished()?
        };
        // the id of a message in any other state comes later, if at all
        let on_its_way = |m: &&Unfinished| m.state == InboxState::Submitting && m.request_id.is_none();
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
                    let is_open = request.map(|r| self.store.is_unfinished(&r.key)).transpose()?.unwrap_or(false);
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

    #[cfg(test)]
    pub(super) fn check_decisions(&self, now: Instant) {
        let decide = |full_read| {
            let store = Arc::new(self.store.copy().expect("copy"));
            let mut desk = Desk { store, fetch: self.fetch.clone(), full_read };
            let view = desk.view(now, &|_| ()).expect("view");
            let gate = Gate::new(60).expect("gate");
            (desk.next(&view, &gate, now), desk.standing(&view, now), view.works)
        };
        assert_eq!(decide(false), decide(true));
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
        let fetch = &mut self.fetch;
        let events = self.store.reply(|tx| {
            let mut taken = Taken { tx, fetch, now, events: Vec::new() };
            taken.take(reply, work)?;
            Ok(taken.events)
        })?;
        events.into_iter().for_each(report);
        Ok(())
    }
}

/// One reply on its way into the store. All it means goes there in one commit, so a crash
/// leaves all of it or nothing.
struct Taken<'a> {
    tx: &'a Tx<'a>,
    fetch: &'a mut Fetch,
    now: Instant,
    events: Vec<Event>,
}

impl Taken<'_> {
    fn take(&mut self, reply: Option<Reply>, work: Option<&Work>) -> Stored<()> {
        match (reply, work) {
            (Some(Reply::Queue(q)), _) => self.listed(q),
            (_, None) => Ok(()),
            (Some(Reply::Confirmed), Some(w)) => self.confirmed(&w.task),
            (Some(Reply::Message(m)), Some(w)) => self.message(w, m),
            (Some(Reply::Result(r)), Some(w)) => self.result(w, r),
            (None, Some(w)) => {
                match w.task {
                    // only its text is deleted
                    Task::Check { .. } => self.holds(&w.task),
                    _ => self.gone(w),
                }
                Ok(())
            }
        }
    }

    fn listed(&mut self, q: Queue) -> Stored<()> {
        let listed: Vec<&str> = q.entries.iter().map(entry_id).collect();
        self.tx.put_in_order(&listed)?;
        if q.entries.len() + q.unknown < LIST_MAX {
            self.tx.keep_notes(|id| listed.contains(&id))?;
        }
        let news = self.fetch.listed(q, &self.tx.outgoing()?, &self.tx.shelf()?, self.now);
        self.events.extend(news);
        Ok(())
    }

    fn confirmed(&mut self, task: &Task) -> Stored<()> {
        let id = task.id();
        if self.tx.set_confirmed(id)? {
            self.events.push(Event::Confirmed { id: id.to_owned() });
        }
        self.fetch.done(task);
        self.fetch.confirmed(id);
        Ok(())
    }

    fn holds(&mut self, task: &Task) {
        self.fetch.done(task);
        self.fetch.checked(task.id());
    }

    fn gone(&mut self, w: &Work) {
        let news = self.fetch.gone(&w.task, &w.of, self.now);
        if news && !matches!(w.task, Task::Answered { .. }) {
            self.events.push(Event::Gone { id: w.task.id().to_owned() });
        }
    }

    fn unclaimed(&mut self, id: String, why: Unclaimed, about: Option<&str>) -> Stored<()> {
        if self.tx.note(&id, why, about)? {
            self.events.push(Event::Unclaimed { id, why });
        }
        Ok(())
    }

    fn message(&mut self, w: &Work, m: DaoMessage) -> Stored<()> {
        self.fetch.done(&w.task);
        if self.tx.answer(&m.id)?.is_some() {
            self.fetch.checked(&m.id);
            return Ok(());
        }
        let Some(about) = m.about else { return self.unclaimed(m.id, Unclaimed::NoRequest, None) };
        self.fetch.learned(&m.id, about.clone());
        let parts = parts(m.text.as_ref());
        let request = self.tx.request(&about)?;
        if request.as_ref().is_some_and(|r| r.chat_id == NOBODY) {
            return Ok(());
        }
        if parts.is_empty() {
            return self.unclaimed(m.id, Unclaimed::NoText, Some(&about));
        }
        let new = NewAnswer { id: m.id, request_id: about, closes_request: false, parts };
        if request.is_some() {
            return self.store(new);
        }
        // only a message that did not say what it is about is read without room: it stays at the door
        if is_full(&self.tx.shelf()?) { Ok(()) } else { self.tx.shelve(&new) }
    }

    fn store(&mut self, new: NewAnswer) -> Stored<()> {
        if self.tx.store_answer(&new)? {
            self.events.push(Event::Stored { id: new.id, request_id: new.request_id, parts: new.parts.len() });
        }
        Ok(())
    }

    /// Whichever answer it names counts, not the one asked for. What it means is decided from
    /// it, the last list and the store as they are now: the request may have become known
    /// during the call, or its customer been removed.
    fn result(&mut self, w: &Work, r: RequestResult) -> Stored<()> {
        let task = &w.task;
        let Some(request_id) = task.request_id() else { return Ok(()) };
        let request = self.tx.request(request_id)?;
        // the others are about stored answers, so the customer was removed meanwhile
        let is_removed = request.is_none() && !matches!(task, Task::Read { .. });
        if is_removed || request.as_ref().is_some_and(|r| r.chat_id == NOBODY) {
            self.fetch.done(task);
            return Ok(());
        }
        let shelf = self.tx.shelf()?.into_iter().filter(|s| s.is_answer_to(request_id));
        let mut current: Vec<String> = shelf.map(|s| s.answer.id).collect();
        for id in request.iter().flat_map(|r| &r.answers) {
            current.extend(self.tx.answer(id)?.filter(|o| o.is_answer && o.holds).map(|o| o.id));
        }
        // of a current one only the text is deleted
        let still = match (&r.answer, r.request.status) {
            (Some(a), _) => current.iter().find(|id| a.text.is_none() && **id == a.id),
            // what it named since the last list is newer than what that list named
            (None, Status::Answered) => {
                let named = current.iter().find(|id| self.fetch.is_checked(id));
                named.or_else(|| current.iter().find(|id| *id == task.id()))
            }
            (None, _) => None,
        };
        let id = match (still, r.answer) {
            (Some(id), _) => id.clone(),
            (None, Some(a)) => {
                self.take_answer(a.id.clone(), request_id, request.is_some(), a.text.as_ref())?;
                a.id
            }
            (None, None) => return self.no_answer(w, request.as_ref(), r.request.status),
        };
        self.fetch.checked(&id);
        match task {
            Task::Read { id: asked, .. } if *asked != id => self.fetch.replaced(task, &w.of, self.now),
            _ => self.fetch.done(task),
        }
        Ok(())
    }

    /// The newest answer of its request: none before it holds.
    fn take_answer(&mut self, id: String, request_id: &str, is_known: bool, text: Option<&Private>) -> Stored<()> {
        let parts = parts(text);
        let is_empty = parts.is_empty();
        let new = NewAnswer { id, request_id: request_id.to_owned(), closes_request: true, parts };
        match (is_known, is_empty) {
            (true, false) => self.store(new),
            // it waits for its request
            (false, false) => self.tx.shelve(&new),
            (true, true) => {
                self.tx.answer_without_text(request_id)?;
                self.unclaimed(new.id, Unclaimed::NoText, None)
            }
            // it still ends its request, so it is read again once that is known
            (false, true) => {
                self.tx.drop_shelved(request_id, "")?;
                self.unclaimed(new.id, Unclaimed::UnknownRequest, Some(request_id))
            }
        }
    }

    /// Nothing holds, or what does was deleted before it was read. That a request ended without
    /// an answer is left to the submitter, who asks until it does.
    fn no_answer(&mut self, w: &Work, request: Option<&RequestRecord>, status: Status) -> Stored<()> {
        match request {
            // the shelf holds nothing else to it
            None => self.tx.drop_shelved(w.task.request_id().unwrap_or_default(), "")?,
            Some(r) if status == Status::Answered => drop(self.tx.answer_expired(&r.request_id)?),
            Some(r) => {
                self.withdraw(r, !matches!(status, Status::Discarded | Status::Withdrawn))?;
                if let Task::Check { .. } = w.task {
                    self.fetch.done(&w.task);
                    return Ok(());
                }
            }
        }
        self.gone(w);
        Ok(())
    }

    /// `open`: the request waits for another answer.
    fn withdraw(&mut self, r: &RequestRecord, open: bool) -> Stored<()> {
        self.tx.drop_shelved(&r.request_id, "")?;
        for id in &r.answers {
            let Some(o) = self.tx.answer(id)?.filter(|o| o.is_answer && o.holds) else { continue };
            self.tx.withdraw_answer(id, open)?;
            if o.has_pending() {
                self.events.push(Event::Withdrawn { id: o.id });
            }
        }
        if self.tx.message(&r.key)?.is_some_and(|m| m.state == InboxState::Open && (m.missing || m.answered)) {
            self.tx.looked_up(&r.key, false)?;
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
