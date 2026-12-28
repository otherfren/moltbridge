use sha2::{Digest, Sha256};

use super::*;
use crate::bridge::{AdmissionState as A, ContactResult, EventResult as E, Inbound, InboundOp, ReplyTo, Signed, Target};
use crate::flow::intake::WAITING_CAP;
use crate::store::hex;
use super::super::text_len;

/// Times the messenger is asked for a file before the event goes without it.
const FILE_TRIES: u8 = 5;

impl Store {
    /// Counts the messages taken in, and those of chats that are no customer's.
    pub fn bridge_intake(&self, mark: Mark, steps: &[Inbound]) -> Result<(usize, usize)> {
        self.change_bridge(|tx, b| {
            let (mut taken, mut strangers) = (0, 0);
            let before = (b.starts_seq, b.blocked_dropped);
            for step in steps {
                let this = (step.id.clone(), step.at);
                if b.seen.contains(&this) { continue; }
                b.seen.push(this);
                let (kept, all) = take(tx, b, step)?;
                taken += kept;
                strangers += all - kept;
            }
            // whoever calls for nothing leaves no trace
            if mark == Mark::Teams && !tx.has_news.get() && before == (b.starts_seq, b.blocked_dropped) { return Ok((taken, strangers)); }
            let extra = b.seen.len().saturating_sub(SEEN_MAX);
            b.seen.drain(..extra);
            b.mark = Some(mark);
            tx.put(Table::Bridge, ID, b)?;
            Ok((taken, strangers))
        })
    }

    /// The rows not taken are counted: one of them does not hold back the others.
    pub fn take_customers(&self, rows: &[CustomerRow]) -> Result<usize> {
        self.take_customers_after(rows, 0)
    }

    /// A page of a list of customers begun after `mark` was read: it judges what blocked customers wrote up to there.
    pub fn take_customers_after(&self, rows: &[CustomerRow], mark: u64) -> Result<usize> {
        self.change_bridge(|tx, b| {
            if rows.len() > b::PAGE_MAX { return Err(ORDER); }
            let (mut left, mut judged) = (0, false);
            for row in rows {
                match person(tx, b, row) {
                    Ok(mut p) => {
                        // let in, all they wrote goes on in its order, and the DAO judges each event anyway;
                        // still blocked, only what this list can know of goes; ended, nothing of theirs is kept
                        let active = p.row.state == CustomerState::Active;
                        let ended = p.row.state == CustomerState::Ended;
                        let (theirs, others): (Vec<_>, Vec<_>) = std::mem::take(&mut b.blocked).into_iter()
                            .partition(|w| w.customer == row.customer && (active || ended || w.seq <= mark));
                        b.blocked = others;
                        judged |= !theirs.is_empty();
                        if let (true, Some(first)) = (active && p.row.context_id.is_none(), theirs.first()) {
                            p.row.context_id = Some(b.context(first.context.expose())?);
                            p.row.context = Some(first.context.clone());
                        }
                        // the list can say it before the answer to the code does
                        let waits = tx.get::<Pending>(Table::Pending, row.customer.as_bytes())?;
                        if let Some(w) = waits.filter(|w| w.redemption.gen <= p.row.generation) {
                            if active && w.redemption.gen == p.row.generation {
                                tx.remove(Table::Pending, row.customer.as_bytes())?;
                                p.let_in(tx, b, w)?;
                            } else if w.redemption.gen < p.row.generation || ended || p.row.state == CustomerState::Blocked {
                                tx.remove(Table::Pending, row.customer.as_bytes())?;
                                p.dropped += w.dropped + w.messages.len() as u64;
                            }
                        }
                        if active {
                            for w in &theirs {
                                p.enqueue(tx, b, &w.message)?;
                            }
                        } else {
                            b.blocked_dropped += theirs.len() as u64;
                        }
                        p.first_contact(b);
                        p.save(tx)?;
                    }
                    Err(Error::Illegal(_)) => left += 1,
                    Err(e) => return Err(e),
                }
            }
            if judged { tx.put(Table::Bridge, ID, b)?; }
            Ok(left)
        })
    }

    pub fn wrong_gen(&self, context: &str, op: &str, gen: u32) -> Result<()> {
        self.change_bridge(|tx, b| {
            let cid = b.context(context)?;
            let id = b::customer_id(&b.row.bot, &cid);
            let Some(mut p) = tx.get::<Pending>(Table::Pending, id.as_bytes())? else { return Ok(()) };
            if p.redemption.op != op { return Ok(()); }
            if gen == 0 || p.redemption.gen == gen { return Err(ORDER); }
            p.redemption.gen = gen;
            let hash = b::code_hash(&decode(p.redemption.code.expose()).ok_or(Error::Inconsistent)?);
            p.redemption.op = operation(b, &p.redemption, &cid, &hash, &p.step).ok_or(Error::Inconsistent)?;
            p.submitted = false;
            tx.put(Table::Pending, id.as_bytes(), &p)
        })
    }

    pub fn op_reused(&self, context: &str, op: &str) -> Result<()> {
        self.change_bridge(|tx, b| {
            let cid = b.context(context)?;
            let id = b::customer_id(&b.row.bot, &cid);
            if tx.get::<Pending>(Table::Pending, id.as_bytes())?.is_some_and(|p| p.redemption.op == op) {
                tx.remove(Table::Pending, id.as_bytes())?;
                b.conflicts += 1;
                tx.put(Table::Bridge, ID, b)?;
            }
            Ok(())
        })
    }

    /// The operator's word that a customer can be written to again: a bot that only sends hears it from nobody else.
    pub fn reachable(&self, customer: &str, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            if b.reads() { return Err(Error::Illegal("the messenger tells it by itself")); }
            let p = tx.get::<Person>(Table::People, customer.as_bytes())?.filter(|p| p.row.state != CustomerState::Ended);
            let mut p = p.ok_or(Error::Illegal("unknown customer"))?;
            let c = p.contact.as_mut().filter(|c| !c.reachable).ok_or(Error::Illegal("nothing says that they cannot be reached"))?;
            c.at_ms = next(c.at_ms, at.saturating_mul(1000));
            c.reachable = true;
            p.told = false;
            p.save(tx)
        })
    }

    /// The messenger did not say whose chat it is: it gives way when there is no room for another one.
    pub fn no_answer(&self, u: &Unchecked) -> Result<()> {
        self.change_bridge(|tx, b| {
            let id = b::customer_id(&b.row.bot, &b.context(u.context.expose())?);
            let Some(mut p) = tx.get::<Person>(Table::People, id.as_bytes())? else { return Ok(()) };
            let Some(m) = p.moved.iter_mut().find(|m| m.is(u) && !m.asked) else { return Ok(()) };
            m.asked = true;
            p.save(tx)
        })
    }

    /// What the messenger said of somebody `unchecked` gave: their name and address, or `None` for a guest, who
    /// leaves nothing, and for a chat that is not the customer's. The code stays good. False if they are not waiting
    /// any more, or the invitation is over at `now`.
    pub fn checked(&self, u: &Unchecked, who: Option<(Private, Private)>, now: u64) -> Result<bool> {
        self.change_bridge(|tx, b| {
            let id = b::customer_id(&b.row.bot, &b.context(u.context.expose())?);
            let waits = tx.get::<Pending>(Table::Pending, id.as_bytes())?
                .filter(|p| p.unchecked && p.redemption.op == u.op && p.place.as_ref() == Some(&u.place));
            let Some(mut p) = waits else {
                let Some(mut p) = tx.get::<Person>(Table::People, id.as_bytes())? else { return Ok(false) };
                let Some(at) = p.moved.iter().position(|m| m.is(u)) else { return Ok(false) };
                let m = p.moved.remove(at);
                let late = who.is_some() && m.lapsed(now);
                match who.filter(|_| !late) {
                    Some(who) => p.move_to(tx, b, m, who)?,
                    None => p.dropped += m.messages.len() as u64,
                }
                p.save(tx)?;
                return Ok(!late);
            };
            if who.is_some() && lapsed(b, &p, now) {
                tx.remove(Table::Pending, id.as_bytes())?;
                return Ok(false);
            }
            let Some((name, username)) = who else {
                tx.remove(Table::Pending, id.as_bytes())?;
                return Ok(true);
            };
            if !name.expose().is_empty() { p.contact.name = name; }
            p.contact.username = Some(username);
            p.contact.signed_as(&b.row.provider, &b.rid).map_err(|_| ORDER)?;
            p.unchecked = false;
            tx.put(Table::Pending, id.as_bytes(), &p)?;
            Ok(true)
        })
    }

    pub fn redemption_answer(&self, context: &str, op: &str, state: A) -> Result<()> {
        self.change_bridge(|tx, b| {
            let cid = b.context(context)?;
            let id = b::customer_id(&b.row.bot, &cid);
            let Some(mut pending) = tx.get::<Pending>(Table::Pending, id.as_bytes())? else { return Ok(()) };
            if pending.redemption.op != op { return Ok(()); }
            if state == A::Pending {
                pending.submitted = true;
                return tx.put(Table::Pending, id.as_bytes(), &pending);
            }
            tx.remove(Table::Pending, id.as_bytes())?;
            let A::Admitted { generation } = state else { return Ok(()) };
            let mut p = match tx.get::<Person>(Table::People, id.as_bytes())? {
                Some(p) if p.row.generation >= generation => {
                    if p.row.generation != generation || p.row.state != CustomerState::Active { return Ok(()); }
                    p
                }
                _ => person(tx, b, &CustomerRow {
                    customer: id, context_id: Some(cid.clone()), context: None, generation,
                    state: CustomerState::Active, held_until: None,
                })?,
            };
            p.let_in(tx, b, pending)?;
            p.save(tx)
        })
    }

    pub fn contact_answer(&self, customer: &str, at_ms: u64, result: ContactResult) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut p: Person = tx.get(Table::People, customer.as_bytes())?.ok_or(ORDER)?;
            let c = p.contact.as_mut().filter(|c| c.at_ms == at_ms).ok_or(ORDER)?;
            if p.told { return Err(ORDER); }
            match result {
                ContactResult::Stored => p.told = true,
                // the DAO knows more of them than this bridge, which only repeated what the DAO said
                ContactResult::Outdated { .. } if b.row.provider == "email" && c.at_ms == FIRST => p.told = true,
                ContactResult::Outdated { at_ms } if at_ms > ahead() => return Err(Error::Illegal("time far ahead")),
                ContactResult::Outdated { at_ms } => c.at_ms = next(c.at_ms, at_ms + 1),
            }
            p.save(tx)
        })
    }

    /// The DAO has the file of a waiting event: the event names it from now on, in place of the word for its kind.
    /// `source`: which of the messenger's sources it is.
    pub fn event_file(&self, customer: &str, event: &str, file: b::File, source: usize) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut p: Person = tx.get(Table::People, customer.as_bytes())?.ok_or(ORDER)?;
            let held = p.files.get_mut(event).filter(|h| !h.brought).ok_or(ORDER)?;
            if held.was.as_ref().is_some_and(|was| *was != (source, file.sha256.clone())) {
                return Err(Error::Illegal("not the bytes brought before"));
            }
            held.was = Some((source, file.sha256.clone()));
            held.brought = true;
            let mut e: Event = tx.get(Table::Events, event.as_bytes())?.ok_or(Error::Inconsistent)?;
            // Teams can also have a card or an inline picture beside the file.
            if e.omitted.as_ref() == Some(&held.kind) { e.omitted = None; }
            e.files = vec![file];
            if e.signed_as(&b.row.provider, &b.rid).is_err() { return Err(ORDER); }
            tx.put(Table::Events, event.as_bytes(), &e)?;
            p.save(tx)
        })
    }

    /// The file of a waiting event is not brought: the event goes with the word for its kind and the why, for good.
    pub fn event_file_left(&self, customer: &str, event: &str, why: &str) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut p: Person = tx.get(Table::People, customer.as_bytes())?.ok_or(ORDER)?;
            let held = p.files.remove(event).filter(|h| !h.brought).ok_or(ORDER)?;
            let e = without_file(tx, event, &held.kind, Some(why))?;
            if e.signed_as(&b.row.provider, &b.rid).is_err() { return Err(ORDER); }
            p.save(tx)
        })
    }

    /// The messenger did not give the file this time. True once it was asked often enough: the event then
    /// goes without it as `gone`, by the same commit.
    pub fn event_file_failed(&self, customer: &str, event: &str) -> Result<bool> {
        self.change_bridge(|tx, b| {
            let mut p: Person = tx.get(Table::People, customer.as_bytes())?.ok_or(ORDER)?;
            let held = p.files.get_mut(event).filter(|h| !h.brought).ok_or(ORDER)?;
            held.tries = held.tries.saturating_add(1);
            let enough = held.tries >= FILE_TRIES;
            if enough {
                let kind = p.files.remove(event).ok_or(Error::Inconsistent)?.kind;
                if without_file(tx, event, &kind, Some("gone"))?.signed_as(&b.row.provider, &b.rid).is_err() { return Err(ORDER); }
            }
            p.save(tx)?;
            Ok(enough)
        })
    }

    pub fn event_answers(&self, answers: &[(String, String, E)]) -> Result<()> {
        self.change_bridge(|tx, _| {
            if !(1..=b::EVENTS_MAX).contains(&answers.len()) { return Err(ORDER); }
            for (customer, id, result) in answers {
                let Some(mut p) = tx.get::<Person>(Table::People, customer.as_bytes())? else { continue };
                match p.waiting.iter().position(|(event, _)| event == id) {
                    None => continue,
                    Some(0) => {}
                    Some(_) => return Err(ORDER),
                }
                let brought = p.files.get(id).is_some_and(|h| h.brought);
                match result {
                    E::Stored | E::Duplicate | E::Conflict => {}
                    // the DAO kept the file an hour and no longer has it: it is brought again
                    E::FileMissing if brought => {
                        let held = p.files.get_mut(id).ok_or(Error::Inconsistent)?;
                        held.brought = false;
                        without_file(tx, id, &held.kind, None)?;
                        p.save(tx)?;
                        continue;
                    }
                    // text and file are too much for this customer: the event goes without the file
                    E::TooLarge if brought => {
                        let held = p.files.remove(id).ok_or(Error::Inconsistent)?;
                        without_file(tx, id, &held.kind, Some("too_large"))?;
                        p.save(tx)?;
                        continue;
                    }
                    E::StaleGeneration | E::TooLarge => p.dropped += 1,
                    _ => continue,
                }
                p.waiting.remove(0);
                p.files.remove(id);
                tx.remove(Table::Events, id.as_bytes())?;
                p.save(tx)?;
            }
            Ok(())
        })
    }
}

/// The event as it goes when its file does not: the word for the kind beside its text.
fn without_file(tx: &Tx, id: &str, kind: &str, why: Option<&str>) -> Result<Event> {
    let mut e: Event = tx.get(Table::Events, id.as_bytes())?.ok_or(Error::Inconsistent)?;
    // FileMissing retries the upload. A different attachment is still missing after it succeeds.
    if why.is_some() || e.omitted.is_none() { e.omitted = Some(kind.into()); }
    e.omitted_why = why.map(Into::into);
    e.files.clear();
    tx.put(Table::Events, id.as_bytes(), &e)?;
    Ok(e)
}

/// `None`: the step id is not one of the bot's messenger.
pub(super) fn operation(b: &Bridge, r: &Redemption, cid: &str, hash: &str, step: &str) -> Option<String> {
    let mut bytes = b::fields(&[&r.bot, cid, &r.invite, hash]);
    b::put(&mut bytes, r.gen.to_le_bytes());
    match b.row.provider.as_str() {
        // the update id as the number it is
        "telegram" => b::put(&mut bytes, step.parse::<i64>().ok()?.to_le_bytes()),
        "teams" => b::put(&mut bytes, step),
        _ => return None,
    }
    Some(hex(&Sha256::digest(&bytes)))
}

/// How many of the step's messages were kept, and how many it had.
fn take(tx: &Tx, b: &mut Bridge, step: &Inbound) -> Result<(usize, usize)> {
    let context = step.context.expose();
    let all = step.ops.iter().filter(|op| matches!(op, InboundOp::Message(_))).count();
    if step.ops.is_empty() { return Ok((0, 0)); }
    let cid = b.context(context)?;
    let id = b::customer_id(&b.row.bot, &cid);
    let (at, ms) = (step.at, step.contact_ms);
    let messages = step.ops.iter().filter_map(|op| match op {
        InboundOp::Message(m) => Some(m),
        _ => None,
    });
    let place = step.ops.iter().find_map(|op| match op {
        InboundOp::Place(p) => Some(p),
        _ => None,
    });
    let known = tx.get::<Person>(Table::People, id.as_bytes())?;
    let mut waits = tx.get::<Pending>(Table::Pending, id.as_bytes())?;
    let over = waits.take_if(|w| lapsed(b, w, now())).is_some();
    let elsewhere = |old: &Option<Place>| place.is_some_and(|new| {
        old.as_ref().is_none_or(|old| old.conversation.expose() != new.conversation.expose())
    });
    if let Some(mut pending) = waits {
        if elsewhere(&pending.place) {
            match step.ops.last() {
                // whoever has the code may say where they write from; nothing of the first chat goes along,
                // and with another operation no answer about it counts
                Some(InboundOp::Redeem { code, name, username })
                    if pending.unchecked && code.expose() == pending.redemption.code.expose() =>
                {
                    pending.dropped += pending.messages.drain(..).len() as u64;
                    pending.step = step.id.clone();
                    let hash = b::code_hash(&decode(code.expose()).ok_or(ORDER)?);
                    pending.redemption.op = operation(b, &pending.redemption, &cid, &hash, &step.id).ok_or(ORDER)?;
                    pending.contact = contact(b, &id, context, ms);
                    (pending.contact.name, pending.contact.username) = (name.clone(), username.clone());
                    pending.place = place.cloned();
                }
                _ => pending.dropped += all as u64,
            }
            tx.put(Table::Pending, id.as_bytes(), &pending)?;
            return Ok((0, all));
        }
        update(&mut pending.contact, step, ms);
        pending.place = place.cloned().or(pending.place);
        let before = pending.messages.len();
        // the same code once more is no message
        let again = matches!(step.ops.last(), Some(InboundOp::Redeem { .. }));
        for m in messages.filter(|_| !again) {
            if !keep_early(&mut pending.messages, m) { pending.dropped += 1; }
        }
        tx.put(Table::Pending, id.as_bytes(), &pending)?;
        return Ok((pending.messages.len() - before, all));
    }
    if over { tx.remove(Table::Pending, id.as_bytes())?; }
    let mut last = 0;
    if let Some(mut p) = known {
        // found by the customer id, which is made of the context id: a row that names another is not this chat's
        if p.row.context_id.as_ref().is_some_and(|known| *known != cid) { return Err(Error::Inconsistent); }
        if p.row.state == CustomerState::Active {
            p.row.context_id = Some(cid.clone());
            p.row.context = Some(Private::new(context));
            if let Some(new) = place.filter(|_| elsewhere(&p.place)) {
                let kept = p.wait_elsewhere(step, new);
                p.save(tx)?;
                return Ok((kept, all));
            }
            p.place = place.cloned().or(p.place);
            // without a name yet, only a profile makes a contact: an empty name would replace the DAO's
            if p.contact.is_some() || step.ops.iter().any(|op| matches!(op, InboundOp::Contact { .. })) {
                let new = p.contact.is_none();
                let c = p.contact.get_or_insert_with(|| contact(b, &id, context, 0));
                if update(c, step, ms) || new {
                    if new { c.at_ms = ms; }
                    p.told = false;
                }
            }
            for m in messages {
                p.enqueue(tx, b, m)?;
            }
            p.save(tx)?;
            return Ok((all, all));
        }
        if p.row.state == CustomerState::Blocked {
            // the block may be lifted and the list older than that: a list begun after this decides
            let mut kept = 0;
            for m in messages {
                if elsewhere(&p.place) {
                    b.blocked_dropped += 1;
                    continue;
                }
                let (n, bytes) = b.blocked.iter().filter(|w| w.customer == id)
                    .fold((0, 0), |(n, bytes), w| (n + 1, bytes + text_len(&w.message.text)));
                if n >= BLOCKED_ONE.0 || bytes + text_len(&m.text) > BLOCKED_ONE.1 {
                    b.blocked_dropped += 1;
                    continue;
                }
                if b.blocked.len() >= BLOCKED_MAX {
                    b.blocked.remove(0);
                    b.blocked_dropped += 1;
                }
                b.starts_seq += 1;
                b.blocked.push(Wait { seq: b.starts_seq, customer: id.clone(), context: Private::new(context), message: m.clone() });
                kept += 1;
            }
            return Ok((kept, all));
        }
        if p.row.state != CustomerState::Ended { return Ok((0, all)); }
        last = p.row.generation;
    }
    let Some(InboundOp::Redeem { code, name, username }) = step.ops.last() else { return Ok((0, all)) };
    if decode::<32>(code.expose()).is_none() { return Ok((0, all)); }
    let start = Start {
        seq: 0, customer: id, context: Private::new(context), code: code.clone(), name: name.clone(),
        username: username.clone(), step: step.id.clone(), at, ms, place: place.cloned(),
    };
    // one start a sender, the newest
    b.starts.retain(|s| s.customer != start.customer);
    if !pend(tx, b, &start, last)? {
        // the invitation may be newer than the list: the start waits for a list fetched after it
        if b.starts.len() >= STARTS_MAX {
            b.starts.remove(0);
            b.starts_dropped += 1;
        }
        b.starts_seq += 1;
        b.starts.push(Start { seq: b.starts_seq, ..start });
    }
    Ok((0, all))
}

fn keep_early(kept: &mut Vec<Incoming>, m: &Incoming) -> bool {
    let room = kept.len() < EARLY.0 && early(kept) + text_len(&m.text) <= EARLY.1;
    if room { kept.push(m.clone()); }
    room
}

/// Whether they were still to be checked when their invitation ended or left the list.
pub(super) fn lapsed(b: &Bridge, p: &Pending, now: u64) -> bool {
    p.unchecked && !b.row.invites.iter().any(|i| i.invite == p.redemption.invite && i.until > now)
}

/// A start that waited, against the list of now: a pending person if an open invitation has its code.
pub(super) fn judge(tx: &Tx, b: &Bridge, start: &Start) -> Result<()> {
    if tx.get::<Pending>(Table::Pending, start.customer.as_bytes())?.is_some_and(|p| !lapsed(b, &p, now())) { return Ok(()); }
    let last = match tx.get::<Person>(Table::People, start.customer.as_bytes())? {
        Some(p) if p.row.state == CustomerState::Ended => p.row.generation,
        Some(_) => return Ok(()),
        None => 0,
    };
    pend(tx, b, start, last).map(|_| ())
}

/// False if no open invitation of the list has the start's code.
fn pend(tx: &Tx, b: &Bridge, start: &Start, last: u32) -> Result<bool> {
    let Some(raw) = decode::<32>(start.code.expose()) else { return Ok(false) };
    let hash = b::code_hash(&raw);
    let Some(i) = b.row.invites.iter().find(|i| i.until > start.at && i.code.expose() == hash) else { return Ok(false) };
    // nothing to wait for: the customer had every generation there is
    let Some(gen) = last.checked_add(1) else { return Ok(true) };
    let context = start.context.expose();
    let mut redemption = Redemption {
        bot: b.row.bot.clone(), op: String::new(), invite: i.invite.clone(),
        context: Private::new(context), code: start.code.clone(), gen,
    };
    redemption.op = operation(b, &redemption, &b.context(context)?, &hash, &start.step).ok_or(ORDER)?;
    let mut c = contact(b, &start.customer, context, start.ms);
    (c.name, c.username) = (start.name.clone(), start.username.clone());
    tx.put(Table::Pending, start.customer.as_bytes(), &Pending {
        redemption, step: start.step.clone(), submitted: false, contact: c, messages: Vec::new(),
        place: start.place.clone(), unchecked: b.row.provider == "teams", dropped: 0,
    })?;
    Ok(true)
}

/// The row as it would be kept; what it must not be is refused here, with or without a store.
pub(super) fn settle(b: &Bridge, old: Option<&Person>, row: &CustomerRow) -> Result<CustomerRow> {
    let mut next = row.clone();
    if let Some(p) = old {
        next.context_id = next.context_id.or_else(|| p.row.context_id.clone());
        next.context = next.context.or_else(|| p.row.context.clone());
    }
    if let Some(chat) = &next.context {
        let cid = b.context(chat.expose())?;
        if next.context_id.as_ref().is_some_and(|id| *id != cid) { return Err(ORDER); }
        next.context_id = Some(cid);
    }
    // without a context id the customer was imported: its chat is known once it writes
    if next.generation == 0 || next.context_id.as_ref().is_some_and(|cid| {
        decode::<32>(cid).is_none() || b::customer_id(&b.row.bot, cid) != row.customer
    }) {
        return Err(ORDER);
    }
    Ok(next)
}

pub(super) fn person(tx: &Tx, b: &Bridge, row: &CustomerRow) -> Result<Person> {
    let old: Option<Person> = tx.get(Table::People, row.customer.as_bytes())?;
    let mut next = settle(b, old.as_ref(), row)?;
    let Some(mut p) = old else {
        return Ok(Person { row: next, contact: None, told: false, waiting: Vec::new(), dropped: 0, files: Default::default(), place: None, moved: Vec::new() });
    };
    if row.generation < p.row.generation || (row.generation == p.row.generation && row.state == CustomerState::Active
        && matches!(p.row.state, CustomerState::Blocked | CustomerState::Ended))
    {
        return Err(ORDER);
    }
    if row.generation != p.row.generation || matches!(row.state, CustomerState::Blocked | CustomerState::Ended) {
        p.dropped += p.waiting.len() as u64;
        p.files.clear();
        for (id, _) in p.waiting.drain(..) {
            tx.remove(Table::Events, id.as_bytes())?;
        }
    }
    if row.generation != p.row.generation || row.state != CustomerState::Active {
        p.dropped += p.moved.drain(..).map(|m| m.messages.len() as u64).sum::<u64>();
    }
    if row.state == CustomerState::Ended {
        p.contact = None;
        p.told = false;
        p.place = None;
        next.context = None;
    }
    p.row = next;
    Ok(p)
}

pub(super) fn contact(b: &Bridge, id: &str, chat: &str, at_ms: u64) -> Contact {
    Contact {
        bot: b.row.bot.clone(), customer: id.into(), context: Private::new(chat), at_ms,
        reachable: true, name: Private::new(""), username: None, home: None,
    }
}

/// The time of a contact made of the DAO's own words: older than any that somebody saw.
const FIRST: u64 = 1;

fn now() -> u64 {
    crate::store::unix_now().max(0) as u64
}

/// Later than any contact's time can be: a day from now, in milliseconds.
fn ahead() -> u64 {
    (now() + 86_400) * 1000
}

/// The time of a contact that changed at `at`. Never an error, or one customer's contact would end the intake.
fn next(last: u64, at: u64) -> u64 {
    if last > ahead() { at } else { at.max(last + 1) }
}

/// The messenger takes nothing more for the customer.
pub(super) fn unreachable(tx: &Tx, customer: &str, at: u64) -> Result<()> {
    let Some(mut p) = tx.get::<Person>(Table::People, customer.as_bytes())? else { return Ok(()) };
    let Some(c) = p.contact.as_mut().filter(|c| c.reachable) else { return Ok(()) };
    c.at_ms = next(c.at_ms, at.saturating_mul(1000));
    c.reachable = false;
    p.told = false;
    p.save(tx)
}

fn update(c: &mut Contact, step: &Inbound, ms: u64) -> bool {
    let (reachable, name, username) = (c.reachable, c.name.clone(), c.username.clone());
    for op in &step.ops {
        match op {
            InboundOp::Left => c.reachable = false,
            InboundOp::Returned => c.reachable = true,
            // the word that they are back can be lost; only calls of Teams name a place
            InboundOp::Message(m) if m.edits.is_none() && ms > c.at_ms && matches!(step.ops[0], InboundOp::Place(_)) => c.reachable = true,
            InboundOp::Contact { name, username } => (c.name, c.username) = (name.clone(), username.clone()),
            _ => {}
        }
    }
    if reachable == c.reachable && name == c.name && username == c.username { return false; }
    c.at_ms = next(c.at_ms, ms);
    true
}

impl Person {
    /// The members name an email customer by the address, and nobody has written yet: the contact is what they said.
    /// In Telegram one comes with a profile or not at all.
    fn first_contact(&mut self, b: &Bridge) {
        if b.row.provider != "email" || self.contact.is_some() || self.row.state == CustomerState::Ended { return; }
        let Some(chat) = &self.row.context else { return };
        self.contact = Some(contact(b, &self.row.customer, chat.expose(), FIRST));
        self.told = false;
    }

    /// What waited for the DAO's answer to the code.
    fn let_in(&mut self, tx: &Tx, b: &Bridge, w: Pending) -> Result<()> {
        self.row.context_id = Some(b.context(w.redemption.context.expose())?);
        self.row.context = Some(w.redemption.context);
        self.dropped += w.dropped;
        if let (true, Some(place)) = (w.unchecked, w.place.clone()) {
            self.moved.push(Moved { op: w.redemption.op, place, since: now(), messages: w.messages,
                reachable: (!w.contact.reachable).then_some((false, w.contact.at_ms)), asked: false });
            return Ok(());
        }
        self.contact = Some(w.contact);
        self.place = w.place;
        self.told = false;
        for m in &w.messages {
            self.enqueue(tx, b, m)?;
        }
        Ok(())
    }

    /// Without what waited too long.
    pub(super) fn drop_late(&mut self, now: u64) {
        let (late, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.moved).into_iter().partition(|m| m.lapsed(now));
        self.dropped += late.iter().map(|m| m.messages.len() as u64).sum::<u64>();
        self.moved = open;
    }

    /// How many of its messages were kept.
    fn wait_elsewhere(&mut self, step: &Inbound, place: &Place) -> usize {
        self.drop_late(now());
        let known = self.moved.iter().position(|m| m.place.conversation.expose() == place.conversation.expose());
        let messages = step.ops.iter().filter_map(|op| if let InboundOp::Message(m) = op { Some(m) } else { None });
        if known.is_none() && self.moved.len() >= MOVED_MAX {
            let Some(old) = self.moved.iter().position(|m| m.asked) else {
                self.dropped += messages.count() as u64;
                return 0;
            };
            self.dropped += self.moved.remove(old).messages.len() as u64;
        }
        let at = known.unwrap_or(self.moved.len());
        if known.is_none() {
            self.moved.push(Moved { op: step.id.clone(), place: place.clone(), since: now(), messages: Vec::new(), reachable: None, asked: false });
        }
        let moved = &mut self.moved[at];
        moved.place = place.clone();
        let mut kept = 0;
        for m in messages {
            if keep_early(&mut moved.messages, m) { kept += 1; } else { self.dropped += 1; }
        }
        for op in &step.ops {
            match op {
                InboundOp::Left => moved.reachable = Some((false, step.contact_ms)),
                InboundOp::Returned => moved.reachable = Some((true, step.contact_ms)),
                InboundOp::Message(m) if m.edits.is_none() && moved.reachable.is_none_or(|(_, at)| at < step.contact_ms) => {
                    moved.reachable = Some((true, step.contact_ms));
                }
                _ => {}
            }
        }
        kept
    }

    /// The messenger said the chat is theirs.
    fn move_to(&mut self, tx: &Tx, b: &Bridge, m: Moved, who: (Private, Private)) -> Result<()> {
        self.place = Some(m.place);
        // an empty name would replace the DAO's
        if let (None, Some(chat), false) = (&self.contact, &self.row.context, who.0.expose().is_empty()) {
            let mut c = contact(b, &self.row.customer, chat.expose(), now() * 1000);
            (c.name, c.username) = (who.0, Some(who.1));
            c.signed_as(&b.row.provider, &b.rid).map_err(|_| ORDER)?;
            self.contact = Some(c);
            self.told = false;
        }
        if let (Some(c), Some((reachable, ms))) = (self.contact.as_mut(), m.reachable) {
            if c.reachable != reachable && (!reachable || ms > c.at_ms) {
                (c.reachable, c.at_ms) = (reachable, next(c.at_ms, ms));
                self.told = false;
            }
        }
        for m in &m.messages {
            self.enqueue(tx, b, m)?;
        }
        Ok(())
    }

    fn enqueue(&mut self, tx: &Tx, b: &Bridge, m: &Incoming) -> Result<()> {
        let cid = self.row.context_id.as_ref().ok_or(Error::Inconsistent)?;
        let target = |event: &str| b::event_id(&b.row.bot, cid, self.row.generation, event);
        let e = Event {
            bot: b.row.bot.clone(), customer: self.row.customer.clone(), context_id: cid.clone(), gen: self.row.generation,
            provider_event: m.event.clone(), at: m.at,
            edits: m.edits.as_deref().map(target),
            reply_to: m.reply_to.as_ref().map(|to| match to {
                ReplyTo::Ours(reference) => Target::Message { reference: reference.clone() },
                ReplyTo::Theirs(event) => Target::Event { event: target(event) },
            }),
            text: m.text.clone(), files: Vec::new(), omitted: m.omitted.clone(), omitted_why: None,
        };
        let id = e.id();
        if self.waiting.iter().any(|(old, _)| old == &id) { return Ok(()); }
        let bytes = text_len(&m.text);
        if self.waiting.len() >= WAITING_CAP.messages
            || self.waiting.iter().map(|(_, n)| n).sum::<usize>() + bytes > WAITING_CAP.bytes
            || e.signed_as(&b.row.provider, &b.rid).is_err()
        {
            self.dropped += 1;
            return Ok(());
        }
        tx.put(Table::Events, id.as_bytes(), &e)?;
        let kind = if b.row.provider == "teams" { Some("document".into()) } else { m.omitted.clone() };
        if let (Some(file), Some(kind)) = (m.file.clone().filter(|f| f.valid_for(&b.row.provider)), kind) {
            self.files.insert(id.clone(), Held { file, kind, brought: false, tries: 0, was: None });
        }
        self.waiting.push((id, bytes));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_that_waited_a_day_takes_no_new_message_with_it() {
        let place = Place { conversation: Private::new("a:1"), service: Private::new("s") };
        let words = |event: &str| Incoming { event: event.into(), edits: None, reply_to: None, at: 1, text: Some(Private::new("x")), omitted: None, file: None };
        let old = Moved { op: "old".into(), place: place.clone(), since: 1, messages: vec![words("m:1")], reachable: None, asked: false };
        let row = CustomerRow { customer: "c".into(), context_id: None, context: None, generation: 1, state: CustomerState::Active, held_until: None };
        let mut p = Person { row, contact: None, told: false, waiting: Vec::new(), dropped: 0, files: Default::default(), place: None, moved: vec![old] };
        let step = Inbound { id: "new".into(), context: Private::new("t/p"), at: 1, contact_ms: 1, ops: vec![InboundOp::Message(words("m:2"))] };
        assert_eq!(p.wait_elsewhere(&step, &place), 1);
        assert_eq!((p.moved.len(), p.moved[0].op.as_str(), p.moved[0].messages.len(), p.dropped), (1, "new", 1, 1));
    }

    #[test]
    fn a_contacts_time_goes_on_from_the_last_and_leaves_one_far_ahead() {
        assert_eq!((next(4000, 5000), next(5000, 5000), next(6000, 5000)), (5000, 5001, 6001));
        // kept by an earlier version: it holds up neither the intake nor what is told next
        assert_eq!((next(u64::MAX, 5000), next(u64::MAX - 1, 5000)), (5000, 5000));
    }
}
