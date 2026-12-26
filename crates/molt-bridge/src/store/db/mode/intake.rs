use sha2::{Digest, Sha256};

use super::*;
use crate::bridge::{AdmissionState as A, ContactResult, EventResult as E, Signed, Target};
use crate::flow::intake::WAITING_CAP;
use crate::store::{hex, Cursor, IntakeOp, IntakeStep, Profile};
use super::super::text_len;

impl Store {
    /// `to_bot` contains the update ids of replies to the bot.
    pub fn bridge_intake(&self, cursor: Cursor, steps: &[IntakeStep], to_bot: &[i64]) -> Result<()> {
        self.change_bridge(|tx, b| tx.intake(cursor, steps, |step| {
            let chat_of = |op: &IntakeOp| match op {
                IntakeOp::Message(m) => m.chat_id,
                IntakeOp::Left(id) | IntakeOp::Returned(id) => *id,
                IntakeOp::Profile { user_id, .. } | IntakeOp::Redeem { user_id, .. } => *user_id,
            };
            let Some(chat) = step.ops.first().map(chat_of) else { return Ok(()) };
            if chat.0 == 0 || step.ops.iter().any(|op| chat_of(op) != chat) { return Err(ORDER); }
            let context = chat.0.to_string();
            let cid = b.context(&context)?;
            let id = b::customer_id(&b.row.bot, &cid);
            let at = u64::try_from(step.at).unwrap_or_default();
            let ms = if at == 0 { cursor.received_at.max(0) as u64 } else { at }.saturating_mul(1000);
            let bot_reply = to_bot.contains(&step.update_id);
            let messages = step.ops.iter().filter_map(|op| match op {
                IntakeOp::Message(m) => Some(m),
                _ => None,
            });
            if let Some(mut pending) = tx.get::<Pending>(Table::Pending, id.as_bytes())? {
                update(&mut pending.contact, step, ms)?;
                for m in messages {
                    let bytes = pending.messages.iter().map(|(m, _)| text_len(&m.text)).sum::<usize>();
                    if pending.messages.len() < 10 && bytes + text_len(&m.text) <= 65536 {
                        pending.messages.push((m.clone(), bot_reply));
                    }
                }
                return tx.put(Table::Pending, id.as_bytes(), &pending);
            }
            let mut last = 0;
            if let Some(mut p) = tx.get::<Person>(Table::People, id.as_bytes())? {
                if p.row.state == CustomerState::Active {
                    p.row.context = Some(Private::new(&context));
                    // without a name yet, only a profile makes a contact: an empty name would replace the DAO's
                    if p.contact.is_some() || step.ops.iter().any(|op| matches!(op, IntakeOp::Profile { .. })) {
                        let new = p.contact.is_none();
                        let c = p.contact.get_or_insert_with(|| contact(b, &id, &context, 0));
                        if update(c, step, ms)? || new {
                            if new { c.at_ms = ms; }
                            p.told = false;
                        }
                    }
                    for m in messages {
                        p.enqueue(tx, b, m, bot_reply)?;
                    }
                    return p.save(tx);
                }
                if p.row.state != CustomerState::Ended { return Ok(()); }
                last = p.row.generation;
            }
            let Some(IntakeOp::Redeem { code, profile, .. }) = step.ops.last() else { return Ok(()) };
            let Some(raw) = decode::<32>(code.expose()) else { return Ok(()) };
            let hash = b::code_hash(&raw);
            let Some(i) = b.row.invites.iter().find(|i| i.until > at && i.code.expose() == hash) else {
                return Ok(());
            };
            let Some(gen) = last.checked_add(1) else { return Ok(()) };
            let mut redemption = Redemption {
                bot: b.row.bot.clone(), op: String::new(), invite: i.invite.clone(),
                context: Private::new(&context), code: code.clone(), gen,
            };
            redemption.op = operation(&redemption, &cid, &hash, step.update_id);
            let mut c = contact(b, &id, &context, ms);
            set_profile(&mut c, profile);
            tx.put(Table::Pending, id.as_bytes(), &Pending {
                redemption, update_id: step.update_id, submitted: false, contact: c, messages: Vec::new(),
            })
        }))
    }

    pub fn take_customers(&self, rows: &[CustomerRow]) -> Result<()> {
        self.change_bridge(|tx, b| {
            if rows.len() > b::PAGE_MAX { return Err(ORDER); }
            for row in rows {
                person(tx, b, row)?.save(tx)?;
            }
            Ok(())
        })
    }

    pub fn wrong_gen(&self, chat: TelegramId, op: &str, gen: u32) -> Result<()> {
        self.change_bridge(|tx, b| {
            let cid = b.context(&chat.0.to_string())?;
            let id = b::customer_id(&b.row.bot, &cid);
            let Some(mut p) = tx.get::<Pending>(Table::Pending, id.as_bytes())? else { return Ok(()) };
            if p.redemption.op != op { return Ok(()); }
            if gen == 0 || p.redemption.gen == gen { return Err(ORDER); }
            p.redemption.gen = gen;
            let hash = b::code_hash(&decode(p.redemption.code.expose()).ok_or(Error::Inconsistent)?);
            p.redemption.op = operation(&p.redemption, &cid, &hash, p.update_id);
            p.submitted = false;
            tx.put(Table::Pending, id.as_bytes(), &p)
        })
    }

    pub fn op_reused(&self, chat: TelegramId, op: &str) -> Result<()> {
        self.change_bridge(|tx, b| {
            let cid = b.context(&chat.0.to_string())?;
            let id = b::customer_id(&b.row.bot, &cid);
            if tx.get::<Pending>(Table::Pending, id.as_bytes())?.is_some_and(|p| p.redemption.op == op) {
                tx.remove(Table::Pending, id.as_bytes())?;
                b.conflicts += 1;
                tx.put(Table::Bridge, ID, b)?;
            }
            Ok(())
        })
    }

    pub fn redemption_answer(&self, chat: TelegramId, op: &str, state: A) -> Result<()> {
        self.change_bridge(|tx, b| {
            let context = chat.0.to_string();
            let cid = b.context(&context)?;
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
                    customer: id, context_id: Some(cid), context: None, generation,
                    state: CustomerState::Active, held_until: None,
                })?,
            };
            p.row.context = Some(Private::new(context));
            p.contact = Some(pending.contact);
            p.told = false;
            for (m, reply) in pending.messages {
                p.enqueue(tx, b, &m, reply)?;
            }
            p.save(tx)
        })
    }

    pub fn contact_answer(&self, customer: &str, at_ms: u64, result: ContactResult) -> Result<()> {
        self.change_bridge(|tx, _| {
            let mut p: Person = tx.get(Table::People, customer.as_bytes())?.ok_or(ORDER)?;
            let c = p.contact.as_mut().filter(|c| c.at_ms == at_ms).ok_or(ORDER)?;
            if p.told { return Err(ORDER); }
            match result {
                ContactResult::Stored => p.told = true,
                ContactResult::Outdated { at_ms } => c.at_ms = next(c.at_ms, at_ms.saturating_add(1))?,
            }
            p.save(tx)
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
                match result {
                    E::Stored | E::Duplicate | E::Conflict => {}
                    E::StaleGeneration | E::TooLarge => p.dropped += 1,
                    _ => continue,
                }
                p.waiting.remove(0);
                tx.remove(Table::Events, id.as_bytes())?;
                p.save(tx)?;
            }
            Ok(())
        })
    }
}

pub(super) fn operation(r: &Redemption, cid: &str, hash: &str, update: i64) -> String {
    let mut bytes = b::fields(&[&r.bot, cid, &r.invite, hash]);
    b::put(&mut bytes, r.gen.to_le_bytes());
    b::put(&mut bytes, update.to_le_bytes());
    hex(&Sha256::digest(&bytes))
}

fn person(tx: &Tx, b: &Bridge, row: &CustomerRow) -> Result<Person> {
    let old: Option<Person> = tx.get(Table::People, row.customer.as_bytes())?;
    let mut next = row.clone();
    if let Some(p) = &old {
        next.context_id = next.context_id.or_else(|| p.row.context_id.clone());
        next.context = next.context.or_else(|| p.row.context.clone());
    }
    if let Some(chat) = &next.context {
        let cid = b.context(chat.expose())?;
        if next.context_id.as_ref().is_some_and(|id| *id != cid) { return Err(ORDER); }
        next.context_id = Some(cid);
    }
    if next.generation == 0 || next.context_id.as_ref().is_none_or(|cid| {
        decode::<32>(cid).is_none() || b::customer_id(&b.row.bot, cid) != row.customer
    }) {
        return Err(ORDER);
    }
    let Some(mut p) = old else {
        return Ok(Person { row: next, contact: None, told: false, waiting: Vec::new(), dropped: 0 });
    };
    if row.generation < p.row.generation || (row.generation == p.row.generation && row.state == CustomerState::Active
        && matches!(p.row.state, CustomerState::Blocked | CustomerState::Ended))
    {
        return Err(ORDER);
    }
    if row.generation != p.row.generation || matches!(row.state, CustomerState::Blocked | CustomerState::Ended) {
        p.dropped += p.waiting.len() as u64;
        for (id, _) in p.waiting.drain(..) {
            tx.remove(Table::Events, id.as_bytes())?;
        }
    }
    if row.state == CustomerState::Ended {
        p.contact = None;
        p.told = false;
        next.context = None;
    }
    p.row = next;
    Ok(p)
}

fn contact(b: &Bridge, id: &str, chat: &str, at_ms: u64) -> Contact {
    Contact {
        bot: b.row.bot.clone(), customer: id.into(), context: Private::new(chat), at_ms,
        reachable: true, name: Private::new(""), username: None,
    }
}

fn set_profile(c: &mut Contact, profile: &Profile) {
    let first = profile.first_name.expose();
    c.name = match profile.last_name.as_ref().map(Private::expose) {
        Some(last) if !last.is_empty() => Private::new(format!("{first} {last}")),
        _ => profile.first_name.clone(),
    };
    c.username = profile.username.clone().filter(|u| !u.expose().is_empty());
}

fn next(last: u64, at: u64) -> Result<u64> {
    Ok(at.max(last.checked_add(1).ok_or(ORDER)?))
}

fn update(c: &mut Contact, step: &IntakeStep, ms: u64) -> Result<bool> {
    let (reachable, name, username) = (c.reachable, c.name.clone(), c.username.clone());
    for op in &step.ops {
        match op {
            IntakeOp::Left(_) => c.reachable = false,
            IntakeOp::Returned(_) => c.reachable = true,
            IntakeOp::Profile { profile, .. } => set_profile(c, profile),
            _ => {}
        }
    }
    if reachable == c.reachable && name == c.name && username == c.username { return Ok(false); }
    c.at_ms = next(c.at_ms, ms)?;
    Ok(true)
}

impl Person {
    fn enqueue(&mut self, tx: &Tx, b: &Bridge, m: &NewMessage, bot_reply: bool) -> Result<()> {
        let cid = self.row.context_id.as_ref().ok_or(Error::Inconsistent)?;
        let target = |n| b::event_id(&b.row.bot, cid, self.row.generation, &format!("m:{n}"));
        let provider_event = match m.edit_date {
            Some(at) => format!("e:{}:{at}:{}", m.message_id, m.update_id),
            None => format!("m:{}", m.message_id),
        };
        let e = Event {
            bot: b.row.bot.clone(), customer: self.row.customer.clone(), context_id: cid.clone(), gen: self.row.generation,
            provider_event, at: m.edit_date.unwrap_or(m.date).max(0) as u64,
            edits: m.edit_date.map(|_| target(m.message_id)),
            reply_to: m.reply_to.map(|n| if bot_reply { Target::Message { reference: n.to_string() } }
                else { Target::Event { event: target(n) } }),
            text: m.text.clone(), files: Vec::new(),
            omitted: m.omitted.as_deref().map(|kind| {
                if crate::telegram::KINDS.contains(&kind) { kind.into() } else { "other".into() }
            }),
        };
        let id = e.id();
        if self.waiting.iter().any(|(old, _)| old == &id) { return Ok(()); }
        let bytes = text_len(&m.text);
        if self.waiting.len() >= WAITING_CAP.messages
            || self.waiting.iter().map(|(_, n)| n).sum::<usize>() + bytes > WAITING_CAP.bytes
            || e.signed_bytes(&b.rid).is_err()
        {
            self.dropped += 1;
            return Ok(());
        }
        tx.put(Table::Events, id.as_bytes(), &e)?;
        self.waiting.push((id, bytes));
        Ok(())
    }
}
