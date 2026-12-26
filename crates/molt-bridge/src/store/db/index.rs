use std::collections::{BTreeMap, HashMap};

use redb::{ReadTransaction, ReadableTableMetadata};
use serde::Deserialize;

use super::*;
use crate::store::answers::OUTGOING;
use crate::store::operator::LINEAGE;
use crate::store::{Lineage, Report};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfinished {
    pub seq: u64,
    pub key: IdempotencyKey,
    pub chat_id: TelegramId,
    pub message_id: i64,
    pub date: i64,
    pub edit_date: Option<i64>,
    pub reply_to: Option<i64>,
    pub omitted: Option<String>,
    pub key_generation: Option<u32>,
    pub maybe_taken: bool,
    pub request_id: Option<String>,
    pub received_at: Option<i64>,
    pub missing: bool,
    pub answered: bool,
    pub state: InboxState,
    pub closing: Option<Ended>,
    pub ended: Option<Ended>,
    pub closed_at: Option<i64>,
    pub report: Option<Report>,
}

impl From<&InboxRecord> for Unfinished {
    fn from(m: &InboxRecord) -> Self {
        Self {
            seq: m.seq, key: m.key.clone(), chat_id: m.chat_id, message_id: m.message_id, date: m.date,
            edit_date: m.edit_date, reply_to: m.reply_to, omitted: m.omitted.clone(),
            key_generation: m.body.as_ref().map(|b| b.key_generation),
            maybe_taken: m.body.as_ref().is_some_and(|b| b.maybe_taken),
            request_id: m.request_id.clone(), received_at: m.received_at, missing: m.missing, answered: m.answered,
            state: m.state, closing: m.closing, ended: m.ended, closed_at: m.closed_at, report: m.report.clone(),
        }
    }
}

pub(in crate::store) type Waiting = BTreeMap<u64, Unfinished>;

fn unfinished_id(key: &IdempotencyKey) -> String {
    format!("message:{}", key.as_str())
}

const INDEX_VERSION: u32 = 1;

/// Messages and answers whose references are held at once. A message edited often costs one write per portion.
const PORTION: usize = 10_000;

/// Rows done, rows in all; false to stop.
pub(super) type Progress<'a> = &'a mut dyn FnMut(u64, u64) -> bool;

#[derive(Debug, PartialEq, Eq)]
pub enum IndexCheck {
    Ok,
    Rebuild,
    Mismatch(Vec<&'static str>),
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    version: u32,
    lineage: Option<Lineage>,
    seq: u64,
    sending: usize,
    uncertain: usize,
}

impl Stamp {
    fn parts(&mut self, o: &OutboxRecord, add: bool) {
        for p in &o.parts {
            let count = match p.mark {
                PartMark::Sending => &mut self.sending,
                PartMark::Uncertain => &mut self.uncertain,
                _ => continue,
            };
            if add { *count += 1 } else { *count -= 1 }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Failure {
    pub id: String,
    pub untold: bool,
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Totals {
    stamp: Stamp,
    payload: u64,
    states: [usize; 5],
    pub failed: BTreeMap<u64, Failure>,
    // Unfinished requests carry their own time, including those being resubmitted.
    pub received: BTreeMap<u64, Received>,
}

impl Totals {
    /// Nothing is unfinished, on its way out or in doubt.
    pub(in crate::store) fn idle(&self) -> bool {
        self.stamp.sending == 0 && self.stamp.uncertain == 0 && self.states[..4] == [0; 4]
    }

    /// After every message and answer went.
    pub(in crate::store) fn emptied(&mut self) {
        self.states = [0; 5];
        self.failed.clear();
        self.received.clear();
    }
}

pub(crate) type Received = (TelegramId, i64);

fn slot(state: InboxState) -> usize {
    match state {
        InboxState::New => 0,
        InboxState::Submitting => 1,
        InboxState::Undecided => 2,
        InboxState::Open => 3,
        InboxState::Closed => 4,
    }
}

impl Totals {
    pub(crate) fn count(&self, state: InboxState) -> usize {
        self.states[slot(state)]
    }

    fn message(&mut self, m: &InboxRecord, add: bool) {
        if m.report.is_none() {
            let count = &mut self.states[slot(m.state)];
            if add { *count += 1 } else { *count -= 1 }
        }
        if m.state == InboxState::Closed {
            if let Some(at) = m.received_at {
                if add {
                    self.received.insert(m.seq, (m.chat_id, at));
                } else {
                    self.received.remove(&m.seq);
                }
            }
        }
    }

    fn answer(&mut self, o: &OutboxRecord, add: bool) {
        self.stamp.parts(o, add);
        if o.parts.iter().any(|p| p.mark == PartMark::Failed) {
            if add {
                self.failed.insert(o.seq, Failure { id: o.id.clone(), untold: o.is_untold() });
            } else {
                self.failed.remove(&o.seq);
            }
        }
    }

    fn prune(&mut self, now: i64) {
        self.received.retain(|_, (_, at)| recent(*at, now));
    }
}

fn recent(at: i64, now: i64) -> bool {
    at > now - 3600
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
struct Refs {
    messages: BTreeMap<u64, String>,
    answers: BTreeMap<u64, String>,
}

impl Refs {
    fn len(&self) -> usize {
        self.messages.len() + self.answers.len()
    }

    fn contains(&self, part: &Refs) -> bool {
        let within = |all: &BTreeMap<u64, String>, part: &BTreeMap<u64, String>| part.iter().all(|(seq, r)| all.get(seq) == Some(r));
        within(&self.messages, &part.messages) && within(&self.answers, &part.answers)
    }
}

fn sent(o: &OutboxRecord) -> impl Iterator<Item = [u8; 16]> + '_ {
    o.parts.iter().filter_map(|p| match p.mark {
        PartMark::Sent { message_id: Some(id) } => Some(version_id(o.chat_id, id)),
        _ => None,
    })
}

impl Tx<'_> {
    pub(in crate::store) fn put_message(&self, m: &InboxRecord) -> Result<()> {
        let old = self.message(&m.key)?;
        if let Some(before) = &old {
            self.totals.borrow_mut().message(before, false);
        }
        self.totals.borrow_mut().message(m, true);
        if m.report.is_none() && old.as_ref().and_then(|b| b.request_id.as_ref()) != m.request_id.as_ref() {
            self.reference(version_id(m.chat_id, m.message_id), false, m.seq, m.request_id.as_ref())?;
        }
        if let Some(before) = old.filter(|b| b.state != m.state) {
            if before.state == InboxState::New || matches!(m.state, InboxState::New | InboxState::Closed) {
                self.unlist(&before)?;
            }
        }
        match m.state {
            InboxState::New => self.waiting(m, true)?,
            InboxState::Closed => {}
            _ => self.put(Table::Unfinished, unfinished_id(&m.key).as_bytes(), &Unfinished::from(m))?,
        }
        self.insert(Table::Inbox, m.key.as_str().as_bytes(), m)
    }

    pub(in crate::store) fn remove_message(&self, m: &InboxRecord) -> Result<()> {
        self.totals.borrow_mut().message(m, false);
        if m.report.is_none() && m.request_id.is_some() {
            self.reference(version_id(m.chat_id, m.message_id), false, m.seq, None)?;
        }
        self.unlist(m)?;
        self.delete(Table::Inbox, m.key.as_str().as_bytes())
    }

    fn unlist(&self, m: &InboxRecord) -> Result<()> {
        match m.state {
            InboxState::New => self.waiting(m, false),
            InboxState::Closed => Ok(()),
            _ => self.remove(Table::Unfinished, unfinished_id(&m.key).as_bytes()),
        }
    }

    fn waiting(&self, m: &InboxRecord, add: bool) -> Result<()> {
        let id = m.chat_id.0.to_le_bytes();
        let mut row: Waiting = self.get(Table::Waiting, &id)?.unwrap_or_default();
        if add {
            row.insert(m.seq, Unfinished::from(m));
        } else {
            row.remove(&m.seq);
        }
        if row.is_empty() { self.remove(Table::Waiting, &id) } else { self.put(Table::Waiting, &id, &row) }
    }

    pub(in crate::store) fn write_answer(&self, o: &OutboxRecord) -> Result<()> {
        if let Some(old) = self.answer(&o.id)? {
            self.unindex_answer(&old)?;
        }
        self.totals.borrow_mut().answer(o, true);
        for id in sent(o) {
            self.reference(id, true, o.seq, Some(&o.request_id))?;
        }
        self.insert(Table::Outbox, o.id.as_bytes(), o)
    }

    fn unindex_answer(&self, o: &OutboxRecord) -> Result<()> {
        self.totals.borrow_mut().answer(o, false);
        for id in sent(o) {
            self.reference(id, true, o.seq, None)?;
        }
        Ok(())
    }

    pub(in crate::store) fn remove_answer(&self, id: &str) -> Result<()> {
        if let Some(old) = self.answer(id)? {
            self.unindex_answer(&old)?;
            self.track(id, false)?;
            self.delete(Table::Outbox, id.as_bytes())?;
        }
        Ok(())
    }

    fn reference(&self, id: [u8; 16], answer: bool, seq: u64, request: Option<&String>) -> Result<()> {
        let mut refs: Refs = self.get(Table::Refs, &id)?.unwrap_or_default();
        let versions = if answer { &mut refs.answers } else { &mut refs.messages };
        match request {
            Some(r) => versions.insert(seq, r.clone()),
            None => versions.remove(&seq),
        };
        if refs.messages.is_empty() && refs.answers.is_empty() {
            self.remove(Table::Refs, &id)
        } else {
            self.put(Table::Refs, &id, &refs)
        }
    }

    fn add_references(&self, id: &[u8], mut part: Refs) -> Result<()> {
        let mut refs: Refs = self.get(Table::Refs, id)?.unwrap_or_default();
        refs.messages.append(&mut part.messages);
        refs.answers.append(&mut part.answers);
        self.put(Table::Refs, id, &refs)
    }

    pub(super) fn finish_index(&self) -> Result<()> {
        let mut totals = self.totals.borrow_mut();
        totals.stamp.lineage = self.get(Table::Meta, LINEAGE)?;
        totals.stamp.seq = self.get(Table::Meta, SEQ)?.unwrap_or_default();
        totals.payload = totals.payload.checked_add_signed(self.delta.get()).ok_or(Error::Inconsistent)?;
        totals.prune(unix_now());
        self.put(Table::Totals, b"totals", &*totals)
    }
}

pub(super) fn get<T: DeserializeOwned>(tx: &ReadTransaction, s: &Sealer, t: Table, id: &[u8]) -> Result<Option<T>> {
    read_one(s, t, &tx.open_table(definition(t))?, &s.record_key(t, id))
}

fn stamp(tx: &ReadTransaction, s: &Sealer) -> Result<Stamp> {
    let mut stamp = Stamp {
        version: INDEX_VERSION,
        lineage: get(tx, s, Table::Meta, LINEAGE)?,
        seq: get(tx, s, Table::Meta, SEQ)?.unwrap_or_default(),
        ..Stamp::default()
    };
    // Older builds settle sends without counting a commit, even if a report already exists.
    for o in outgoing(tx, s)? {
        stamp.parts(&o, true);
    }
    Ok(stamp)
}

pub(in crate::store) fn outgoing(tx: &ReadTransaction, s: &Sealer) -> Result<Vec<OutboxRecord>> {
    let ids: Vec<String> = get(tx, s, Table::Meta, OUTGOING)?.unwrap_or_default();
    let mut out = Vec::new();
    for id in ids {
        out.push(get(tx, s, Table::Outbox, id.as_bytes())?.ok_or(Error::Inconsistent)?);
    }
    out.sort_by_key(|o: &OutboxRecord| o.seq);
    Ok(out)
}

pub(in crate::store) fn unfinished(tx: &ReadTransaction, s: &Sealer) -> Result<Vec<Unfinished>> {
    let mut rows: Vec<Unfinished> = read_all(s, Table::Unfinished, &tx.open_table(definition(Table::Unfinished))?)?;
    rows.sort_by_key(|m| m.seq);
    Ok(rows)
}

pub(in crate::store) fn each_waiting(tx: &ReadTransaction, s: &Sealer, mut visit: impl FnMut(Waiting)) -> Result<()> {
    backup::each(tx, s, Table::Waiting, |row, _| {
        visit(row);
        Ok(())
    })
}

pub(in crate::store) fn totals(tx: &ReadTransaction, s: &Sealer) -> Result<Totals> {
    get(tx, s, Table::Totals, b"totals")?.ok_or(Error::Inconsistent)
}

pub(super) fn switch_counts(tx: &ReadTransaction, s: &Sealer) -> Result<(usize, usize, usize)> {
    let t = match current(tx, s)? {
        Some(t) => t,
        None => build(tx, s, unix_now(), &mut || Ok(()), |_, _| Ok(()), |_, _| Ok(()), |_, _| Ok(()))?,
    };
    let undecided = t.count(InboxState::Undecided);
    let unfinished = t.count(InboxState::New) + t.count(InboxState::Submitting) + undecided + t.count(InboxState::Open);
    Ok((t.stamp.uncertain, undecided, unfinished))
}

fn current(tx: &ReadTransaction, s: &Sealer) -> Result<Option<Totals>> {
    if !Table::INDEX.iter().all(|&t| tx.open_table(definition(t)).is_ok()) {
        return Ok(None);
    }
    let Ok(t) = totals(tx, s) else { return Ok(None) };
    Ok((t.stamp == stamp(tx, s)?).then_some(t))
}

impl Store {
    pub(crate) fn for_submit(&self, seen: &Unfinished) -> Result<Option<InboxRecord>> {
        let tx = self.db.begin_read()?;
        self.api_mode()?;
        let full: Option<InboxRecord> = get(&tx, &self.sealer, Table::Inbox, seen.key.as_str().as_bytes())?;
        let id = unfinished_id(&seen.key);
        let mut row: Option<Unfinished> = get(&tx, &self.sealer, Table::Unfinished, id.as_bytes())?;
        if row.as_ref().is_some_and(|m| m.state == InboxState::New) {
            return Err(Error::Inconsistent);
        }
        if seen.state == InboxState::New || full.as_ref().is_some_and(|m| m.state == InboxState::New) {
            let waiting: Option<Waiting> = get(&tx, &self.sealer, Table::Waiting, &seen.chat_id.0.to_le_bytes())?;
            if let Some(m) = waiting.and_then(|mut w| w.remove(&seen.seq)) {
                if row.is_some() || m.state != InboxState::New {
                    return Err(Error::Inconsistent);
                }
                row = Some(m);
            }
        }
        let pending = full.as_ref().filter(|m| m.state != InboxState::Closed);
        if pending.map(Unfinished::from) != row {
            return Err(Error::Inconsistent);
        }
        Ok(full.filter(|_| row.as_ref() == Some(seen)))
    }

    pub(crate) fn unfinished(&self) -> Result<Vec<Unfinished>> {
        self.api_mode()?;
        unfinished(&self.db.begin_read()?, &self.sealer)
    }

    pub(crate) fn is_unfinished(&self, key: &IdempotencyKey) -> Result<bool> {
        Ok(self.get::<Unfinished>(Table::Unfinished, unfinished_id(key).as_bytes())?.is_some())
    }

    pub(crate) fn submissions(&self) -> Result<(Vec<Unfinished>, Vec<Received>)> {
        let tx = self.db.begin_read()?;
        self.api_mode()?;
        let recent = totals(&tx, &self.sealer)?.received.into_values().collect();
        let mut rows = unfinished(&tx, &self.sealer)?;
        each_waiting(&tx, &self.sealer, |mut row| {
            if let Some((_, m)) = row.pop_first() {
                rows.push(m);
            }
        })?;
        rows.sort_by_key(|m| m.seq);
        Ok((rows, recent))
    }

    pub(crate) fn request_of(&self, m: &InboxRecord, id: i64) -> Result<Option<String>> {
        let refs: Refs = self.get(Table::Refs, &version_id(m.chat_id, id))?.unwrap_or_default();
        let newest = refs.messages.range(..m.seq).next_back();
        Ok(newest.or_else(|| refs.answers.first_key_value()).map(|(_, r)| r.clone()))
    }

    pub(super) fn open_index(&self, progress: Progress) -> Result<bool> {
        if let Some(t) = current(&self.db.begin_read()?, &self.sealer)? {
            self.payload.store(t.payload, Ordering::Relaxed);
            return Ok(t.stamp.sending > 0);
        }
        self.make_index(progress)
    }

    #[cfg(test)]
    pub(in crate::store) fn rebuild(&self) -> Result<bool> {
        self.make_index(&mut |_, _| true)
    }

    /// One commit: a stop on the way leaves the store as it was, and the next start begins anew.
    fn make_index(&self, progress: Progress) -> Result<bool> {
        let tx = Tx::new(begin_write(&self.db)?, &self.sealer);
        for t in Table::INDEX {
            tx.tx.delete_table(definition(t))?;
            tx.tx.open_table(definition(t))?;
        }
        let read = self.db.begin_read()?;
        let rows = |t| Ok::<_, Error>(read.open_table(definition(t))?.len()?);
        // every row for its size, then these two for what they say
        let mut total = rows(Table::Inbox)? + rows(Table::Outbox)?;
        for t in Table::records(self.bridge) {
            total += rows(t)?;
        }
        let mut done = 0;
        let mut step = || {
            done += 1;
            if progress(done, total) { Ok(()) } else { Err(Error::Stopped) }
        };
        let payload = Self::bytes(&read, self.bridge, &mut step)?;
        let now = unix_now();
        let mut totals = build(&read, &self.sealer, now, &mut step,
            |id, m| tx.put(Table::Unfinished, id, m),
            |id, row| tx.put(Table::Waiting, id, row),
            |id, refs| tx.add_references(id, refs))?;
        totals.payload = payload;
        tx.put(Table::Totals, b"totals", &totals)?;
        if !progress(total, total) {
            return Err(Error::Stopped);
        }
        self.persist(tx)?;
        self.payload.store(totals.payload, Ordering::Relaxed);
        Ok(totals.stamp.sending > 0)
    }

    /// Checks the stamp and compares a current index with a fresh build.
    pub fn compare_index(&self) -> Result<IndexCheck> {
        let tx = self.db.begin_read()?;
        compare(&tx, &self.sealer, Self::bytes(&tx, self.bridge, &mut || Ok(()))?)
    }
}

/// Reads every message and answer, and holds only what is still open. Hands on the references in portions.
fn build(
    tx: &ReadTransaction, s: &Sealer, now: i64, step: &mut dyn FnMut() -> Result<()>,
    mut message: impl FnMut(&[u8], &Unfinished) -> Result<()>,
    mut waiting: impl FnMut(&[u8], &Waiting) -> Result<()>,
    mut references: impl FnMut(&[u8], Refs) -> Result<()>,
) -> Result<Totals> {
    let mut totals = Totals::default();
    totals.stamp.version = INDEX_VERSION;
    totals.stamp.lineage = get(tx, s, Table::Meta, LINEAGE)?;
    totals.stamp.seq = get(tx, s, Table::Meta, SEQ)?.unwrap_or_default();
    let mut queues: HashMap<TelegramId, Waiting> = HashMap::new();
    let mut refs: HashMap<[u8; 16], Refs> = HashMap::new();
    let mut held = 0;
    let mut hand_on = |refs: &mut HashMap<[u8; 16], Refs>, last: bool| {
        held += 1;
        if held == PORTION || last {
            held = 0;
            for (id, part) in refs.drain() {
                references(&id, part)?;
            }
        }
        Ok::<_, Error>(())
    };
    backup::each(tx, s, Table::Inbox, |m: InboxRecord, _| {
        step()?;
        totals.message(&m, true);
        if m.received_at.is_some_and(|at| !recent(at, now)) {
            totals.received.remove(&m.seq);
        }
        if m.state == InboxState::New {
            queues.entry(m.chat_id).or_default().insert(m.seq, Unfinished::from(&m));
        } else if m.state != InboxState::Closed {
            message(unfinished_id(&m.key).as_bytes(), &Unfinished::from(&m))?;
        }
        if let (None, Some(r)) = (m.report, m.request_id) {
            refs.entry(version_id(m.chat_id, m.message_id)).or_default().messages.insert(m.seq, r);
        }
        hand_on(&mut refs, false)
    })?;
    for (chat, row) in queues {
        waiting(&chat.0.to_le_bytes(), &row)?;
    }
    backup::each(tx, s, Table::Outbox, |o: OutboxRecord, _| {
        step()?;
        totals.answer(&o, true);
        for id in sent(&o) {
            refs.entry(id).or_default().answers.insert(o.seq, o.request_id.clone());
        }
        hand_on(&mut refs, false)
    })?;
    hand_on(&mut refs, true)?;
    Ok(totals)
}

pub(super) fn compare(tx: &ReadTransaction, s: &Sealer, payload: u64) -> Result<IndexCheck> {
    let Some(mut got) = current(tx, s)? else { return Ok(IndexCheck::Rebuild) };
    let mut diff = Vec::new();
    let len = |t| tx.open_table(definition(t)).ok()?.len().ok();
    let mut messages = len(Table::Unfinished);
    let mut waiting = len(Table::Waiting);
    let mut refs = Some(0);
    let now = unix_now();
    let mut want = build(tx, s, now, &mut || Ok(()),
        |id, m| check_row(tx, s, Table::Unfinished, id, m, &mut messages),
        |id, w| check_row(tx, s, Table::Waiting, id, w, &mut waiting),
        |id, part| {
            let row: Option<Refs> = get(tx, s, Table::Refs, id).ok().flatten();
            refs = refs.filter(|_| row.is_some_and(|r| r.contains(&part))).map(|n| n + part.len());
            Ok(())
        })?;
    want.payload = payload;
    if messages != Some(0) { diff.push("unfinished"); }
    if waiting != Some(0) { diff.push("waiting"); }
    if refs.is_none() || refs != count_refs(tx, s) { diff.push("refs"); }
    got.prune(now);
    if len(Table::Totals) != Some(1) || got != want { diff.push("totals"); }
    Ok(if diff.is_empty() { IndexCheck::Ok } else { IndexCheck::Mismatch(diff) })
}

/// `None` if a row is damaged or empty.
fn count_refs(tx: &ReadTransaction, s: &Sealer) -> Option<usize> {
    let mut n = 0;
    backup::each(tx, s, Table::Refs, |r: Refs, _| {
        n += r.len();
        if r.len() == 0 { Err(Error::Inconsistent) } else { Ok(()) }
    }).ok()?;
    Some(n)
}

fn check_row<T: DeserializeOwned + PartialEq>(
    tx: &ReadTransaction, s: &Sealer, t: Table, id: &[u8], want: &T, left: &mut Option<u64>,
) -> Result<()> {
    let row: Option<T> = get(tx, s, t, id).ok().flatten();
    *left = left.filter(|_| row.as_ref() == Some(want)).and_then(|n| n.checked_sub(1));
    Ok(())
}
