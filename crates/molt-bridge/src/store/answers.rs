//! What becomes of a stored answer until its records are deleted.

use std::collections::HashMap;
use std::ops::Bound;

use redb::{ReadableDatabase, ReadableTable};
use serde::de::DeserializeOwned;

use super::db::{decode, definition, unix_now, version_id, Store, Tx, BOT};
use super::records::{
    Bot, CustomerState, Ended, InboxRecord, InboxState, NewAnswer, Note, Outcome, OutboxRecord, Part, PartMark, Report,
    RequestRecord, Shelved, Unclaimed, Version, NOBODY,
};
use super::seal::{IdempotencyKey, Private, Table, TelegramId};
use super::{Error, Result};

pub(super) const OUTGOING: &[u8] = b"outgoing";
pub(super) const NOTES: &[u8] = b"notes";
pub(super) const PLACES: &[u8] = b"places";

/// Seconds a closed request stays known.
pub const MAP_KEPT: i64 = 30 * 24 * 60 * 60;

/// Seconds a text waits for its request to become known.
pub const SHELF_KEPT: i64 = 7 * 24 * 60 * 60;
/// With so many texts, or bytes of them, nothing more is read for the shelf.
pub const SHELF_MAX: usize = 100;
pub const SHELF_BYTES: usize = 4 * 1024 * 1024;

/// How far the deletion of old records has come. Starts over in each process.
#[derive(Debug, Default)]
pub struct Sweep {
    versions: bool,
    after: Option<Vec<u8>>,
}

impl Store {
    /// Parts left in `sending` become uncertain. Only while nothing is being sent.
    pub fn settle_interrupted_sends(&self) -> Result<()> {
        if !self.outgoing()?.iter().any(|o| o.parts.iter().any(|p| p.mark == PartMark::Sending)) {
            return Ok(());
        }
        self.write(|tx| {
            for id in tx.outgoing_ids()? {
                let mut o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
                let Some(part) = o.parts.iter_mut().find(|p| p.mark == PartMark::Sending) else { continue };
                part.mark = PartMark::Uncertain;
                tx.report(&mut o, Outcome::Uncertain)?;
                tx.put_answer(o)?;
            }
            Ok(())
        })
    }

    pub(super) fn change_answer(&self, id: &str, f: impl FnOnce(&Tx, &mut OutboxRecord) -> Result<()>) -> Result<()> {
        self.write(|tx| {
            let mut o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
            f(tx, &mut o)?;
            tx.put_answer(o)
        })
    }

    /// Answers that still have to be sent, confirmed or resolved: first what has begun, then in
    /// the order of the door's queue.
    pub fn outgoing(&self) -> Result<Vec<OutboxRecord>> {
        let ids: Vec<String> = self.get(Table::Meta, OUTGOING)?.unwrap_or_default();
        let mut found = Vec::new();
        for id in ids {
            found.extend(self.answer(&id)?);
        }
        let places = self.places()?;
        found.sort_by_key(|o| (!o.is_begun(), places.get(&o.id).copied().unwrap_or(o.seq), o.seq));
        Ok(found)
    }

    /// Where each answer and message stands in the order of the door's queue, by id.
    pub fn places(&self) -> Result<HashMap<String, u64>> {
        Ok(self.get(Table::Meta, PLACES)?.unwrap_or_default())
    }

    /// Keeps what was read until its request is known: of the answers to one request only this
    /// one. Read again it waits no longer, and once given up it is not kept again. Never
    /// refused: who reads asks [`is_full`] first.
    pub fn shelve(&self, answer: &NewAnswer) -> Result<()> {
        self.write(|tx| tx.shelve(answer))
    }

    /// Moves it to the outbox if it is still on the shelf and its request is a customer's.
    /// True if there is something to send.
    pub fn claim(&self, id: &str) -> Result<bool> {
        self.write(|tx| {
            let Some(s) = tx.get::<Shelved>(Table::Shelf, id.as_bytes())? else { return Ok(false) };
            let request: Option<RequestRecord> = tx.get(Table::Requests, s.answer.request_id.as_bytes())?;
            if request.is_none_or(|r| r.chat_id == NOBODY) {
                return Ok(false);
            }
            tx.remove(Table::Shelf, id.as_bytes())?;
            tx.store_answer(&s.answer)
        })
    }

    /// In the order of reading.
    pub fn shelf(&self) -> Result<Vec<Shelved>> {
        Ok(in_order(self.all(Table::Shelf)?))
    }

    /// It is about a report, so it is for nobody.
    pub fn unshelve(&self, id: &str) -> Result<()> {
        self.write(|tx| tx.remove(Table::Shelf, id.as_bytes()))
    }

    /// Gives up what was read [`SHELF_KEPT`] before `now` and still has no request, and notes
    /// it. Returns the ids.
    pub fn clear_shelf(&self, now: i64) -> Result<Vec<String>> {
        let before = now.saturating_sub(SHELF_KEPT);
        let is_old = |s: &Shelved| s.read_at <= before;
        if !self.shelf()?.iter().any(is_old) {
            return Ok(Vec::new());
        }
        self.write(|tx| {
            let mut gone = Vec::new();
            for NewAnswer { id, request_id, .. } in tx.shelf()?.into_iter().filter(is_old).map(|s| s.answer) {
                if tx.get::<RequestRecord>(Table::Requests, request_id.as_bytes())?.is_some() {
                    continue;
                }
                tx.remove(Table::Shelf, id.as_bytes())?;
                tx.note(&id, Unclaimed::UnknownRequest, Some(&request_id))?;
                gone.push(id);
            }
            Ok(gone)
        })
    }

    /// Marks a part `sending` and returns its text. `None` if it cannot go now: something
    /// changed, or its customer is not active.
    pub fn begin_part(&self, id: &str, index: usize) -> Result<Option<Private>> {
        self.write(|tx| {
            let mut o: OutboxRecord = tx.need(Table::Outbox, id.as_bytes(), "answer")?;
            let customer = tx.customer(o.chat_id)?;
            if o.next_part() != Some(index) || customer.as_ref().is_none_or(|c| c.customer.state != CustomerState::Active) {
                return Ok(None);
            }
            o.parts[index].mark = PartMark::Sending;
            o.signs = customer.map_or(0, |c| c.signs);
            let text = o.parts[index].text.clone();
            tx.put_answer(o)?;
            Ok(text)
        })
    }

    /// Certainly refused: what is not sent yet fails with it.
    pub fn fail_answer(&self, id: &str) -> Result<()> {
        self.change_answer(id, |tx, o| tx.fail(o))
    }

    /// The customer blocked the bot, says the answer to this part. False if they have shown
    /// up since the part began: it is then to be sent again.
    pub fn customer_left(&self, id: &str, index: usize) -> Result<bool> {
        let mut left = true;
        self.change_answer(id, |tx, o| {
            if tx.customer(o.chat_id)?.is_some_and(|c| c.customer.state == CustomerState::Active && c.signs != o.signs) {
                left = false;
                let part = o.parts.get_mut(index).filter(|p| p.mark == PartMark::Sending);
                part.ok_or(Error::Illegal("part mark"))?.mark = PartMark::Pending;
                o.drop_unless_held();
                return Ok(());
            }
            tx.update_customer(o.chat_id, CustomerState::Active, |c| c.state = CustomerState::Left)?;
            tx.fail(o)
        })?;
        Ok(left)
    }

    /// [`Store::resolve`] for whichever part is uncertain. Returns its index.
    #[cfg(feature = "testing")]
    pub fn resolve_part(&self, id: &str, arrived: bool) -> Result<usize> {
        let mut resolved = 0;
        self.change_answer(id, |_, o| {
            resolved = o.uncertain_part().ok_or(Error::Illegal("no uncertain part"))?;
            o.parts[resolved].mark = if arrived { PartMark::Sent { message_id: None } } else { PartMark::Failed };
            Ok(())
        })?;
        Ok(resolved)
    }

    /// The DAO answered a report. False if it did so before.
    pub fn close_report(&self, request_id: &str) -> Result<bool> {
        self.write(|tx| {
            let request: RequestRecord = tx.need(Table::Requests, request_id.as_bytes(), "request")?;
            let key = request.key.as_str().as_bytes();
            let mut m: InboxRecord = tx.need(Table::Inbox, key, "message")?;
            if m.report.is_none() {
                return Err(Error::Illegal("a customer's request closed as a report"));
            }
            let news = m.state != InboxState::Closed;
            if news {
                (m.state, m.body, m.closed_at) = (InboxState::Closed, None, Some(unix_now()));
                (m.closing, m.missing, m.answered) = (None, false, false);
                tx.put(Table::Inbox, key, &m)?;
            }
            Ok(news)
        })
    }

    pub fn notes(&self) -> Result<Vec<Note>> {
        Ok(self.get(Table::Meta, NOTES)?.unwrap_or_default())
    }

    /// Looks at the next `rows` records and deletes what ended more than [`MAP_KEPT`]
    /// before `now`. Returns how many messages went.
    pub fn clean_up(&self, now: i64, sweep: &mut Sweep, rows: usize) -> Result<usize> {
        let before = now.saturating_sub(MAP_KEPT);
        if sweep.versions {
            let old: Vec<Version> = self.page(Table::Versions, sweep, rows)?;
            let old: Vec<_> = old.into_iter().filter(|v| v.at <= before).collect();
            if !old.is_empty() {
                self.delete_versions(&old, before)?;
            }
            return Ok(0);
        }
        let mut gone = Vec::new();
        for m in self.page::<InboxRecord>(Table::Inbox, sweep, rows)? {
            if m.closed_at.is_some_and(|at| at <= before) && finished(&m, |t, id| self.get(t, id), |id| self.answer(id))? {
                gone.push(m.key);
            }
        }
        if gone.is_empty() {
            return Ok(0);
        }
        self.write(|tx| {
            let mut removed = 0;
            for key in &gone {
                let id = key.as_str().as_bytes();
                let Some(m) = tx.get::<InboxRecord>(Table::Inbox, id)? else { continue };
                let answer = |id: &str| tx.get(Table::Outbox, id.as_bytes());
                if m.state != InboxState::Closed || !finished(&m, |t, id| tx.get(t, id), answer)? {
                    continue;
                }
                if let Some(request_id) = &m.request_id {
                    let request: Option<RequestRecord> = tx.get(Table::Requests, request_id.as_bytes())?;
                    for answer in request.iter().flat_map(|r| &r.answers) {
                        tx.remove(Table::Outbox, answer.as_bytes())?;
                    }
                    tx.remove(Table::Requests, request_id.as_bytes())?;
                }
                tx.remove(Table::Inbox, id)?;
                removed += 1;
            }
            Ok(removed)
        })
    }

    /// Deletes those of the versions that are still from `before` or older.
    pub(super) fn delete_versions(&self, old: &[Version], before: i64) -> Result<()> {
        self.write(|tx| {
            for v in old {
                let id = version_id(v.chat_id, v.message_id);
                // an edit may have renewed it since it was read
                if tx.get::<Version>(Table::Versions, &id)?.is_some_and(|v| v.at <= before) {
                    tx.remove(Table::Versions, &id)?;
                }
            }
            Ok(())
        })
    }

    /// The next `rows` records of the table; the sweep turns to the other one at its end.
    fn page<T: DeserializeOwned>(&self, t: Table, sweep: &mut Sweep, rows: usize) -> Result<Vec<T>> {
        let table = self.db.begin_read()?.open_table(definition(t))?;
        let from = sweep.after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut out = Vec::new();
        let mut last = None;
        for row in table.range((from, Bound::<&[u8]>::Unbounded))?.take(rows.max(1)) {
            let (k, v) = row?;
            out.push(decode(&self.sealer, t, k.value(), v.value())?);
            last = Some(k.value().to_vec());
        }
        if out.len() < rows.max(1) {
            (sweep.versions, last) = (!sweep.versions, None);
        }
        sweep.after = last;
        Ok(out)
    }
}

/// Whether nothing is left to do for the message's answers.
fn finished(
    m: &InboxRecord,
    request: impl Fn(Table, &[u8]) -> Result<Option<RequestRecord>>,
    answer: impl Fn(&str) -> Result<Option<OutboxRecord>>,
) -> Result<bool> {
    let Some(request_id) = &m.request_id else { return Ok(true) };
    let request = request(Table::Requests, request_id.as_bytes())?;
    for id in request.iter().flat_map(|r| &r.answers) {
        if answer(id)?.is_some_and(|o| !o.is_done()) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Shelved {
    pub fn is_answer_to(&self, request_id: &str) -> bool {
        self.answer.closes_request && self.answer.request_id == request_id
    }
}

impl OutboxRecord {
    /// What is not sent of an answer that no longer holds never is.
    pub(super) fn drop_unless_held(&mut self) {
        if !self.holds {
            self.parts.iter_mut().filter(|p| p.mark == PartMark::Pending).for_each(|p| p.mark = PartMark::Dropped);
        }
    }
}

fn in_order(mut shelf: Vec<Shelved>) -> Vec<Shelved> {
    shelf.sort_by_key(|s| s.seq);
    shelf
}

/// Whether nothing more is to be read for the shelf.
pub fn is_full(shelf: &[Shelved]) -> bool {
    let bytes = shelf.iter().flat_map(|s| &s.answer.parts).map(|t| t.expose().len()).sum::<usize>();
    shelf.len() >= SHELF_MAX || bytes >= SHELF_BYTES
}

/// What a reply can read and change.
impl Tx<'_> {
    pub(crate) fn shelf(&self) -> Result<Vec<Shelved>> {
        self.all(Table::Shelf).map(in_order)
    }

    /// Answers with something left to do, in no order.
    pub(crate) fn outgoing(&self) -> Result<Vec<OutboxRecord>> {
        let mut found = Vec::new();
        for id in self.outgoing_ids()? {
            found.extend(self.answer(&id)?);
        }
        Ok(found)
    }

    /// Takes over the order of a new list. What it does not name keeps its place while there
    /// is something to do for it.
    pub(crate) fn put_in_order(&self, listed: &[&str]) -> Result<()> {
        let mut places: HashMap<String, u64> = self.get(Table::Meta, PLACES)?.unwrap_or_default();
        let open: Vec<String> = self.outgoing_ids()?.into_iter().chain(self.shelf()?.into_iter().map(|s| s.answer.id)).collect();
        let in_order = listed.is_sorted_by_key(|id| places.get(*id)) && listed.iter().all(|id| places.contains_key(*id));
        let is_used = |id: &String| listed.contains(&id.as_str()) || open.contains(id);
        if in_order && places.keys().all(is_used) {
            return Ok(());
        }
        places.retain(|id, _| is_used(id));
        let mut last = 0;
        for id in listed {
            last = match places.get(*id) {
                Some(place) if *place > last => *place,
                _ => self.next_seq()?,
            };
            places.insert((*id).to_owned(), last);
        }
        self.put(Table::Meta, PLACES, &places)
    }

    /// See `Store::shelve`.
    pub(crate) fn shelve(&self, answer: &NewAnswer) -> Result<()> {
        if answer.closes_request {
            self.drop_shelved(&answer.request_id, &answer.id)?;
        }
        let id = answer.id.as_bytes();
        let given_up = self.request(&answer.request_id)?.is_none() && self.is_noted(&answer.id, Unclaimed::UnknownRequest)?;
        if given_up || self.get::<Shelved>(Table::Shelf, id)?.is_some() {
            return Ok(());
        }
        self.give_place(&answer.id)?;
        self.put(Table::Shelf, id, &Shelved { answer: answer.clone(), seq: self.next_seq()?, read_at: unix_now() })
    }

    /// The text of the request's newest answer was deleted before it was read: ends the
    /// request if it is open, and tells the DAO once. False if that is done. Nothing older
    /// holds.
    pub(crate) fn answer_expired(&self, request_id: &str) -> Result<bool> {
        let request: RequestRecord = self.need(Table::Requests, request_id.as_bytes(), "request")?;
        let key = request.key.as_str().as_bytes();
        let mut m: InboxRecord = self.need(Table::Inbox, key, "message")?;
        let news = if m.state == InboxState::Closed {
            m.report.is_none() && self.report_expired(request_id)?
        } else {
            self.close(&mut m, Ended::Expired)?;
            self.put(Table::Inbox, key, &m)?;
            m.report.is_none()
        };
        self.drop_replaced(&request, "").map(|()| news)
    }

    /// The door needs no confirmation any more. False if that is known.
    pub(crate) fn set_confirmed(&self, id: &str) -> Result<bool> {
        match self.answer(id)? {
            Some(o) if !o.confirmed => self.put_answer(OutboxRecord { confirmed: true, ..o }).map(|()| true),
            _ => Ok(false),
        }
    }

    /// The answer no longer holds and nothing took its place. `open`: its request waits for
    /// another one.
    pub(crate) fn withdraw_answer(&self, id: &str, open: bool) -> Result<()> {
        let mut o: OutboxRecord = self.need(Table::Outbox, id.as_bytes(), "answer")?;
        o.holds = false;
        o.drop_unless_held();
        if open {
            let request: RequestRecord = self.need(Table::Requests, o.request_id.as_bytes(), "request")?;
            let key = request.key.as_str().as_bytes();
            let mut m: InboxRecord = self.need(Table::Inbox, key, "message")?;
            // without its body it could not be sent once more
            if m.state == InboxState::Closed && m.body.is_some() {
                (m.state, m.closed_at, m.answered) = (InboxState::Open, None, false);
                self.put(Table::Inbox, key, &m)?;
            }
        }
        self.put_answer(o)
    }

    /// The newest answer of the request has no text: nothing older goes out any more.
    pub(crate) fn answer_without_text(&self, request_id: &str) -> Result<()> {
        let request: RequestRecord = self.need(Table::Requests, request_id.as_bytes(), "request")?;
        self.drop_replaced(&request, "")?;
        let key = request.key.as_str().as_bytes();
        let mut m: InboxRecord = self.need(Table::Inbox, key, "message")?;
        self.stop_waiting(&m)?;
        (m.state, m.ended, m.closed_at) = (InboxState::Closed, Some(Ended::NoText), Some(unix_now()));
        (m.closing, m.missing, m.answered) = (None, false, false);
        (m.text, m.body) = (None, None);
        self.put(Table::Inbox, key, &m)
    }

    /// Remembers a queue entry without a recipient. False if it is known for this reason.
    /// `about`: the request it names, if the queue did not.
    pub(crate) fn note(&self, id: &str, why: Unclaimed, about: Option<&str>) -> Result<bool> {
        if self.is_noted(id, why)? {
            return Ok(false);
        }
        let mut notes: Vec<Note> = self.get(Table::Meta, NOTES)?.unwrap_or_default();
        notes.retain(|n| n.id != id);
        notes.push(Note { id: id.to_owned(), why, about: about.map(str::to_owned) });
        self.put(Table::Meta, NOTES, &notes).map(|()| true)
    }

    /// Forgets every note the queue no longer lists.
    pub(crate) fn keep_notes(&self, listed: impl Fn(&str) -> bool) -> Result<()> {
        let mut notes: Vec<Note> = self.get(Table::Meta, NOTES)?.unwrap_or_default();
        let before = notes.len();
        notes.retain(|n| listed(&n.id));
        if notes.len() == before { Ok(()) } else { self.put(Table::Meta, NOTES, &notes) }
    }

    /// Only the newest answer of a request holds. `by`: that one, "" if it is nowhere.
    pub(crate) fn drop_shelved(&self, request_id: &str, by: &str) -> Result<()> {
        for s in self.shelf()?.iter().filter(|s| s.is_answer_to(request_id) && s.answer.id != by) {
            self.remove(Table::Shelf, s.answer.id.as_bytes())?;
        }
        Ok(())
    }

    /// Ends a message as the door says. False if the answer that expired there waits on the
    /// shelf: it is taken from there instead. One in the outbox has ended the message before.
    pub(super) fn end(&self, m: &mut InboxRecord, ended: Ended) -> Result<bool> {
        if let (Ended::Expired, false, Some(request_id)) = (ended, m.state == InboxState::Closed, &m.request_id) {
            if self.shelf()?.iter().any(|s| s.is_answer_to(request_id)) {
                (m.missing, m.answered) = (false, true);
                return Ok(false);
            }
        }
        self.close(m, ended).map(|()| true)
    }

    fn is_noted(&self, id: &str, why: Unclaimed) -> Result<bool> {
        let notes: Vec<Note> = self.get(Table::Meta, NOTES)?.unwrap_or_default();
        Ok(notes.iter().any(|n| n.id == id && n.why == why))
    }

    fn outgoing_ids(&self) -> Result<Vec<String>> {
        Ok(self.get(Table::Meta, OUTGOING)?.unwrap_or_default())
    }

    /// Behind all others, if it has none.
    pub(super) fn give_place(&self, id: &str) -> Result<()> {
        let mut places: HashMap<String, u64> = self.get(Table::Meta, PLACES)?.unwrap_or_default();
        if places.contains_key(id) {
            return Ok(());
        }
        places.insert(id.to_owned(), self.next_seq()?);
        self.put(Table::Meta, PLACES, &places)
    }

    /// Keeps the list of answers with something left to do.
    pub(super) fn track(&self, id: &str, open: bool) -> Result<()> {
        let mut ids = self.outgoing_ids()?;
        match (ids.iter().position(|i| i == id), open) {
            (None, true) => ids.push(id.to_owned()),
            (Some(at), false) => drop(ids.remove(at)),
            _ => return Ok(()),
        }
        self.put(Table::Meta, OUTGOING, &ids)
    }

    /// Stores the answer. Its texts go once it is settled, the customer's once the request
    /// is closed and all its answers are.
    pub(super) fn put_answer(&self, mut o: OutboxRecord) -> Result<()> {
        let settled = o.is_settled();
        if settled {
            o.parts.iter_mut().for_each(|p| p.text = None);
        }
        self.put(Table::Outbox, o.id.as_bytes(), &o)?;
        self.track(&o.id, !o.is_settled() || o.to_confirm())?;
        if !settled {
            return Ok(());
        }
        let Some(request) = self.get::<RequestRecord>(Table::Requests, o.request_id.as_bytes())? else { return Ok(()) };
        let key = request.key.as_str().as_bytes();
        let Some(mut m) = self.get::<InboxRecord>(Table::Inbox, key)? else { return Ok(()) };
        if m.state != InboxState::Closed || (m.text.is_none() && m.body.is_none()) {
            return Ok(());
        }
        for id in &request.answers {
            if self.get::<OutboxRecord>(Table::Outbox, id.as_bytes())?.is_some_and(|o| !o.is_settled()) {
                return Ok(());
            }
        }
        (m.text, m.body) = (None, None);
        self.put(Table::Inbox, key, &m)
    }

    /// `old`: the same answer, dropped in part, which holds again.
    pub(super) fn add_answer(&self, a: &NewAnswer, old: Option<OutboxRecord>, chat_id: TelegramId) -> Result<()> {
        let part = |t: &Private| Part { text: Some(t.clone()), mark: PartMark::Pending };
        let Some(mut o) = old else {
            return self.put_answer(OutboxRecord {
                seq: self.next_seq()?,
                id: a.id.clone(),
                request_id: a.request_id.clone(),
                chat_id,
                is_answer: a.closes_request,
                parts: a.parts.iter().map(part).collect(),
                holds: true,
                signs: 0,
                confirmed: false,
                reported: false,
                told: false,
            });
        };
        (o.seq, o.holds, o.confirmed) = (self.next_seq()?, true, false);
        let same_cuts = o.parts.len() == a.parts.len();
        for (i, p) in o.parts.iter_mut().enumerate().filter(|(_, p)| p.mark == PartMark::Dropped) {
            *p = if same_cuts { part(&a.parts[i]) } else { Part { text: None, mark: PartMark::Failed } };
        }
        if !same_cuts {
            self.report(&mut o, Outcome::Failed)?;
        }
        self.put_answer(o)
    }

    /// Only the newest answer of a request holds, wherever it lies. DAO messages are not
    /// replaced.
    pub(super) fn drop_replaced(&self, request: &RequestRecord, by: &str) -> Result<()> {
        self.drop_shelved(&request.request_id, by)?;
        for id in request.answers.iter().filter(|id| *id != by) {
            let o: Option<OutboxRecord> = self.get(Table::Outbox, id.as_bytes())?;
            if let Some(mut o) = o.filter(|o| o.is_answer && o.holds) {
                o.holds = false;
                o.drop_unless_held();
                self.put_answer(o)?;
            }
        }
        Ok(())
    }

    fn fail(&self, o: &mut OutboxRecord) -> Result<()> {
        for part in o.parts.iter_mut().filter(|p| matches!(p.mark, PartMark::Pending | PartMark::Sending)) {
            part.mark = PartMark::Failed;
        }
        self.report(o, Outcome::Failed)
    }

    /// The members know of it now, so the door need not list it any longer.
    pub(super) fn report_taken(&self, answer_id: &str) -> Result<()> {
        match self.get::<OutboxRecord>(Table::Outbox, answer_id.as_bytes())? {
            Some(o) if !o.told => self.put_answer(OutboxRecord { told: true, ..o }),
            _ => Ok(()),
        }
    }

    /// Queues the one report of this answer. The caller stores `o`.
    pub(super) fn report(&self, o: &mut OutboxRecord, outcome: Outcome) -> Result<()> {
        if std::mem::replace(&mut o.reported, true) {
            return Ok(());
        }
        let bot: Bot = self.need(Table::Meta, BOT, "bot")?;
        let (request_id, answer_id) = (o.request_id.clone(), Some(o.id.clone()));
        let report = Report { outcome, request_id, answer_id, is_answer: o.is_answer };
        self.queue_report(self.sealer.report_key(bot.id, &o.id), report)
    }

    /// False if that was done before.
    pub(super) fn report_expired(&self, request_id: &str) -> Result<bool> {
        let bot: Bot = self.need(Table::Meta, BOT, "bot")?;
        let key = self.sealer.expiry_key(bot.id, request_id);
        if self.get::<InboxRecord>(Table::Inbox, key.as_str().as_bytes())?.is_some() {
            return Ok(false);
        }
        let report =
            Report { outcome: Outcome::Expired, request_id: request_id.to_owned(), answer_id: None, is_answer: true };
        self.queue_report(key, report).map(|()| true)
    }

    fn queue_report(&self, key: IdempotencyKey, report: Report) -> Result<()> {
        let record = InboxRecord {
            seq: self.next_seq()?,
            key,
            chat_id: NOBODY,
            message_id: 0,
            date: unix_now(),
            edit_date: None,
            reply_to: None,
            text: None,
            omitted: None,
            body: None,
            request_id: None,
            received_at: None,
            missing: false,
            answered: false,
            state: InboxState::New,
            closing: None,
            ended: None,
            closed_at: None,
            report: Some(report),
        };
        self.put(Table::Inbox, record.key.as_str().as_bytes(), &record)
    }
}

/// Ends the process at a chosen commit.
#[cfg(feature = "testing")]
#[derive(Debug, Default)]
pub(super) struct Crash {
    at: std::sync::Mutex<Option<CrashAt>>,
}

#[cfg(feature = "testing")]
#[derive(Debug)]
struct CrashAt {
    /// Commits to go.
    left: u64,
    /// Whether the last one still happens.
    after: bool,
    unwinds: bool,
}

/// What [`Store::kill_at`] unwinds with.
#[cfg(test)]
pub(crate) struct Killed;

#[cfg(feature = "testing")]
impl Crash {
    /// True if this thread is to unwind here.
    pub(super) fn commit(&self, done: bool) -> bool {
        let mut at = self.at.lock().expect("crash");
        let Some(c) = at.as_mut() else { return false };
        c.left -= u64::from(!done);
        if c.left > 0 || c.after != done {
            return false;
        }
        if !c.unwinds {
            std::process::abort();
        }
        *at = None;
        true
    }
}

#[cfg(feature = "testing")]
impl Store {
    /// Aborts the process at the `n`th commit from here, just before it or just after.
    pub fn abort_at(&self, n: u64, after: bool) {
        *self.crash.at.lock().expect("crash") = Some(CrashAt { left: n, after, unwinds: false });
    }

    /// The same for a bridge that is only a part of this process: unwinds with [`Killed`].
    #[cfg(test)]
    pub(crate) fn kill_at(&self, n: u64, after: bool) {
        *self.crash.at.lock().expect("crash") = Some(CrashAt { left: n, after, unwinds: true });
    }

    #[cfg(test)]
    pub(crate) fn spare(&self) {
        *self.crash.at.lock().expect("crash") = None;
    }
}
