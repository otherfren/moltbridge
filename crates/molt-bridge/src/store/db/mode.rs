mod delivery;
mod intake;

use redb::{ReadableDatabase, ReadableTableMetadata};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::bridge::{self as b, decode, BotRow, BotState, Contact, CustomerRow, CustomerState, Event, Redemption, Report};
use crate::store::{Bot, NewMessage, Private, TelegramId};
use super::{backup::each, definition, index::get, schema_value, Error, Result, Store, Table, Tx, BOT, SCHEMA, SCHEMA_KEY};
use delivery::Delivery;

const ID: &[u8] = b"bridge";
const ORDER: Error = Error::Illegal("unexpected bridge step");

#[derive(Serialize, Deserialize)]
pub struct Bridge {
    pub rid: String,
    pub row: BotRow,
    conflicts: u64,
}

#[derive(Serialize, Deserialize)]
struct Person {
    row: CustomerRow,
    contact: Option<Contact>,
    told: bool,
    waiting: Vec<(String, usize)>,
    dropped: u64,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    redemption: Redemption,
    update_id: i64,
    submitted: bool,
    contact: Contact,
    messages: Vec<(NewMessage, bool)>,
}

#[derive(Default)]
pub struct Due {
    pub redemptions: Vec<Redemption>,
    pub contacts: Vec<Contact>,
    pub events: Vec<Event>,
    pub reports: Vec<Report>,
    pub stopped: Vec<(String, String)>,
    pub uncertain: Vec<(String, u32)>,
    /// Begun replies that wait for seats: action, have, need.
    pub seats: Vec<(String, u32, u32)>,
    pub conflicts: u64,
    pub dropped: u64,
}

impl Bridge {
    fn valid(&self, bot: &Bot) -> bool {
        self.row.provider == "telegram" && self.row.account == bot.id.to_string()
            && decode::<32>(&self.rid).is_some() && decode::<8>(&self.row.bot).is_some()
            && self.secret().is_ok() && self.row.invites.iter().all(|i| {
                decode::<8>(&i.invite).is_some() && decode::<32>(i.code.expose()).is_some()
            })
    }

    fn secret(&self) -> Result<Zeroizing<[u8; 32]>> {
        self.row.secret.as_ref().and_then(|s| decode(s.expose())).map(Zeroizing::new).ok_or(Error::Inconsistent)
    }

    fn context(&self, chat: &str) -> Result<String> {
        let secret = self.secret()?;
        Ok(b::context_id(&secret, "telegram", &self.row.account, chat))
    }
}

impl Person {
    fn active(&self, now: u64) -> bool {
        self.row.state == CustomerState::Active && self.row.held_until.is_none_or(|t| t <= now)
    }

    fn save(&self, tx: &Tx) -> Result<()> {
        tx.put(Table::People, self.row.customer.as_bytes(), self)
    }
}

impl Store {
    pub fn begin_bridge(&mut self, rid: &str, row: BotRow) -> Result<()> {
        self.api_mode()?;
        let b = Bridge { rid: rid.into(), row, conflicts: 0 };
        self.write(|tx| {
            let bot: Bot = tx.get(Table::Meta, BOT)?.ok_or(ORDER)?;
            if !b.valid(&bot) || self.machine_key()?.is_none_or(|k| k.public() != b.row.pk) {
                return Err(Error::Illegal("invalid bridge"));
            }
            for t in [Table::Waiting, Table::Unfinished, Table::Shelf] {
                if !tx.tx.open_table(definition(t))?.is_empty()? {
                    return Err(Error::Illegal("finish API key work first"));
                }
            }
            if !tx.outgoing()?.is_empty() {
                return Err(Error::Illegal("finish outgoing answers first"));
            }
            for t in Table::BRIDGE {
                tx.tx.open_table(definition(t))?;
            }
            let schema = schema_value(tx.sealer, SCHEMA)?;
            tx.tx.open_table(definition(Table::Meta))?.insert(SCHEMA_KEY, schema.as_slice())?;
            tx.put(Table::Bridge, ID, &b)
        })?;
        self.bridge = true;
        Ok(())
    }

    fn bridge_mode(&self) -> Result<()> {
        if self.bridge { Ok(()) } else { Err(Error::Illegal("requires bridge mode")) }
    }

    pub fn bridge(&self) -> Result<Bridge> {
        self.bridge_mode()?;
        get(&self.db.begin_read()?, &self.sealer, Table::Bridge, ID)?.ok_or(Error::Inconsistent)
    }

    fn change_bridge<T>(&self, f: impl FnOnce(&Tx, &mut Bridge) -> Result<T>) -> Result<T> {
        self.bridge_mode()?;
        self.transaction(false, |tx| f(tx, &mut tx.get(Table::Bridge, ID)?.ok_or(Error::Inconsistent)?))
    }

    pub fn set_bridge(&self, rid: &str, row: BotRow) -> Result<()> {
        self.change_bridge(|tx, old| {
            let b = Bridge { rid: rid.into(), row, conflicts: old.conflicts };
            if old.rid != rid || old.row.bot != b.row.bot || old.row.secret != b.row.secret || old.row.pk != b.row.pk
                || !b.valid(&tx.need(Table::Meta, BOT, "bot")?)
                || (old.row.state == BotState::Ended && b.row.state != BotState::Ended)
            {
                return Err(ORDER);
            }
            tx.put(Table::Bridge, ID, &b)
        })
    }

    /// Pass the last customer served to rotate the next batch.
    pub fn due(&self, now: u64, after: &str) -> Result<Due> {
        self.bridge_mode()?;
        let tx = self.db.begin_read()?;
        let s = &self.sealer;
        let b: Bridge = get(&tx, s, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
        let mut due = Due { conflicts: b.conflicts, ..Due::default() };
        each(&tx, s, Table::Deliveries, |d: Delivery, _| {
            d.due(&mut due);
            Ok(())
        })?;
        if b.row.state == BotState::On {
            each(&tx, s, Table::Pending, |p: Pending, _| {
                due.redemptions.push(p.redemption);
                Ok(())
            })?;
        }
        let mut heads = Vec::new();
        each(&tx, s, Table::People, |p: Person, _| {
            due.dropped += p.dropped;
            if b.row.state == BotState::On {
                if p.active(now) {
                    if let Some((id, _)) = p.waiting.into_iter().next() {
                        heads.push((p.row.customer, id));
                    }
                }
                if !p.told && matches!(p.row.state, CustomerState::Active | CustomerState::Blocked) {
                    due.contacts.extend(p.contact);
                }
            }
            Ok(())
        })?;
        heads.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let turn = heads.partition_point(|(c, _)| c.as_str() <= after);
        heads.rotate_left(turn);
        for (_, id) in heads.into_iter().take(b::EVENTS_MAX) {
            due.events.push(get(&tx, s, Table::Events, id.as_bytes())?.ok_or(Error::Inconsistent)?);
        }
        Ok(due)
    }
}

pub(super) fn check(tx: &redb::ReadTransaction, s: &super::Sealer) -> Result<()> {
    use std::collections::HashMap;
    use crate::bridge::Signed;
    use crate::flow::intake::WAITING_CAP;
    use super::text_len;

    let bad = Error::Inconsistent;
    let bot: Bot = get(tx, s, Table::Meta, BOT)?.ok_or(Error::Inconsistent)?;
    let b: Bridge = get(tx, s, Table::Bridge, ID)?.ok_or(Error::Inconsistent)?;
    let seed: Zeroizing<[u8; 32]> = get(tx, s, Table::Meta, crate::store::operator::MACHINE)?
        .ok_or(Error::Inconsistent)?;
    if tx.open_table(definition(Table::Bridge))?.len()? != 1 || !b.valid(&bot)
        || b::MachineKey::from_seed(&seed).public() != b.row.pk
    {
        return Err(bad);
    }
    let contact = |c: &Contact| -> Result<()> {
        if c.bot != b.row.bot || c.signed_bytes(&b.rid).is_err()
            || c.customer != b::customer_id(&c.bot, &b.context(c.context.expose())?)
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    };
    let mut waiting = HashMap::new();
    each(tx, s, Table::People, |p: Person, key| {
        let r = p.row;
        let cid = r.context_id.ok_or(Error::Inconsistent)?;
        if key != s.record_key(Table::People, r.customer.as_bytes()) || r.generation == 0
            || decode::<32>(&cid).is_none() || b::customer_id(&b.row.bot, &cid) != r.customer
            || p.waiting.len() > WAITING_CAP.messages || (p.told && p.contact.is_none())
            || (!p.waiting.is_empty() && matches!(r.state, CustomerState::Blocked | CustomerState::Ended))
        {
            return Err(Error::Inconsistent);
        }
        if let Some(chat) = &r.context {
            if b.context(chat.expose())? != cid { return Err(Error::Inconsistent); }
        }
        if let Some(c) = p.contact {
            contact(&c)?;
            if c.customer != r.customer || Some(c.context) != r.context { return Err(Error::Inconsistent); }
        }
        let mut room = WAITING_CAP.bytes;
        for (id, bytes) in p.waiting {
            room = room.checked_sub(bytes).ok_or(Error::Inconsistent)?;
            if waiting.insert(id, (r.customer.clone(), r.generation, bytes)).is_some() { return Err(Error::Inconsistent); }
        }
        Ok(())
    })?;
    each(tx, s, Table::Events, |e: Event, key| {
        let id = e.id();
        if key != s.record_key(Table::Events, id.as_bytes()) || e.bot != b.row.bot
            || e.signed_bytes(&b.rid).is_err() || waiting.remove(&id) != Some((e.customer, e.gen, text_len(&e.text)))
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    if !waiting.is_empty() { return Err(bad); }
    each(tx, s, Table::Pending, |p: Pending, key| {
        let r = p.redemption;
        contact(&p.contact)?;
        let cid = b.context(r.context.expose())?;
        let hash = b::code_hash(&decode(r.code.expose()).ok_or(Error::Inconsistent)?);
        if r.op != intake::operation(&r, &cid, &hash, p.update_id) { return Err(Error::Inconsistent); }
        if key != s.record_key(Table::Pending, p.contact.customer.as_bytes()) || r.bot != b.row.bot
            || r.context != p.contact.context || r.signed_bytes(&b.rid).is_err() || p.messages.len() > 10
            || p.messages.iter().map(|(m, _)| text_len(&m.text)).sum::<usize>() > 65536
            || p.messages.iter().any(|(m, _)| m.chat_id.0.to_string() != r.context.expose())
        {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })?;
    each(tx, s, Table::Deliveries, |d: Delivery, key| {
        if key != s.record_key(Table::Deliveries, d.action.as_bytes()) || !d.valid(&b) {
            return Err(Error::Inconsistent);
        }
        Ok(())
    })
}
