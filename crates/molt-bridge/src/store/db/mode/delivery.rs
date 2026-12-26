use std::collections::VecDeque;
use sha2::{Digest, Sha256};

use super::*;
use crate::bridge::{ActionView, DeliveryState as D, PartResult, ReportResult, Signed, Step, Stop};
use crate::store::hex;
use crate::telegram::split::split;

#[derive(Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) action: String,
    customer: String,
    gen: u32,
    parts: Vec<Part>,
    pub(super) reports: VecDeque<Report>,
    ended: bool,
}

#[derive(Serialize, Deserialize)]
struct Part {
    text: Option<Private>,
    digest: String,
    mark: Mark,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
enum Mark {
    Waiting, Sending, Accepted, Refused, Uncertain,
}

impl Mark {
    fn firm(self) -> bool {
        matches!(self, Self::Accepted | Self::Refused)
    }
}

fn digest(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn ready(tx: &Tx, b: &Bridge, v: &ActionView, now: u64) -> Result<TelegramId> {
    let p: Person = tx.get(Table::People, v.customer.as_bytes())?.ok_or(ORDER)?;
    if v.bot != b.row.bot || b.row.state != BotState::On || p.row.gen != v.gen || !p.active(now)
        || v.stop.is_some() || v.until.is_none_or(|t| t <= now) || !v.files.is_empty() || v.contradicted
        || p.contact.is_some_and(|c| !c.reachable)
    {
        return Err(ORDER);
    }
    let chat = p.row.context.ok_or(ORDER)?.expose().parse::<i64>().map_err(|_| ORDER)?;
    if chat == 0 { return Err(ORDER); }
    Ok(TelegramId(chat))
}

impl Delivery {
    fn load(tx: &Tx, action: &str) -> Result<Self> {
        tx.get(Table::Deliveries, action.as_bytes())?.ok_or(ORDER)
    }

    fn save(&self, tx: &Tx) -> Result<()> {
        tx.put(Table::Deliveries, self.action.as_bytes(), self)
    }

    fn report(&mut self, b: &Bridge, step: Step, at: u64) -> Result<()> {
        let r = Report { bot: b.row.bot.clone(), action: self.action.clone(), step, at };
        r.signed_bytes(&b.rid).map_err(|_| ORDER)?;
        self.reports.push_back(r);
        Ok(())
    }

    fn result(&mut self, b: &Bridge, step: Step, at: u64, from: Mark) -> Result<()> {
        let (part, mark) = match &step {
            Step::Accepted { part, .. } => (*part, Mark::Accepted),
            Step::Refused { part, .. } => (*part, Mark::Refused),
            Step::Uncertain { part, .. } if from == Mark::Sending => (*part, Mark::Uncertain),
            _ => return Err(ORDER),
        };
        let p = self.parts.get_mut(part as usize).ok_or(ORDER)?;
        if p.mark != from || self.ended { return Err(ORDER); }
        p.mark = mark;
        self.report(b, step, at)
    }

    fn matches(&self, v: &ActionView) -> bool {
        v.customer == self.customer && v.gen == self.gen && v.parts.as_ref().is_some_and(|parts| {
            parts.iter().eq(self.parts.iter().map(|p| &p.digest))
        })
    }
}

impl Store {
    pub fn begin_delivery(&self, v: &ActionView, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            if v.bot != b.row.bot || decode::<32>(&v.action).is_none() || !v.files.is_empty()
                || tx.get::<Delivery>(Table::Deliveries, v.action.as_bytes())?.is_some()
            {
                return Err(ORDER);
            }
            let doubt = v.state == D::Uncertain && v.stop == Some(Stop::Uncertain);
            if !doubt { ready(tx, b, v, at)?; }
            let texts = v.text.as_ref().map(|t| split(t.expose())).unwrap_or_default();
            let mut digests: Vec<_> = texts.iter().map(|t| digest(t)).collect();
            if let Some(parts) = &v.parts {
                if doubt && v.text.is_none() {
                    digests.clone_from(parts);
                } else if parts != &digests {
                    return Err(Error::Illegal("parts differ - check delivery"));
                }
                if !matches!(v.state, D::Begun | D::Uncertain) { return Err(ORDER); }
            } else if v.state != D::Waiting || !v.results.is_empty() {
                return Err(ORDER);
            }
            let n = v.results.len();
            if !(1..=1024).contains(&digests.len()) || n > digests.len()
                || v.results.keys().copied().ne(0..n as u32)
                || v.next != (v.parts.is_some() && n < digests.len()).then_some(n as u32)
                || doubt != v.results.values().any(|r| matches!(r, PartResult::Uncertain { .. }))
            {
                return Err(ORDER);
            }
            let mut d = Delivery {
                action: v.action.clone(), customer: v.customer.clone(), gen: v.gen, ended: false,
                parts: Vec::new(), reports: VecDeque::new(),
            };
            for (i, digest) in digests.iter().enumerate() {
                let mark = match v.results.get(&(i as u32)) {
                    Some(PartResult::Accepted { .. }) => Mark::Accepted,
                    Some(PartResult::Refused { .. }) => Mark::Refused,
                    Some(PartResult::Uncertain { .. }) => Mark::Uncertain,
                    None => Mark::Waiting,
                };
                d.parts.push(Part { digest: digest.clone(), text: texts.get(i).map(|t| Private::new(*t)), mark });
            }
            if v.parts.is_none() {
                d.report(b, Step::Begun { parts: digests }, at)?;
            }
            if !d.valid(b) { return Err(ORDER); }
            d.save(tx)
        })
    }

    pub fn send_part(&self, v: &ActionView, part: u32, now: u64) -> Result<(TelegramId, Private)> {
        self.change_bridge(|tx, b| {
            let chat = ready(tx, b, v, now)?;
            let mut d = Delivery::load(tx, &v.action)?;
            if d.ended || !d.reports.is_empty() || !d.matches(v) || v.next != Some(part) || v.state != D::Begun
                || v.results.len() != part as usize || d.parts.iter().any(|p| p.mark == Mark::Uncertain)
            {
                return Err(ORDER);
            }
            for (i, p) in d.parts.iter().take(part as usize).enumerate() {
                if !p.mark.firm() || !matches!(v.results.get(&(i as u32)),
                    Some(PartResult::Accepted { .. } | PartResult::Refused { .. }))
                {
                    return Err(ORDER);
                }
            }
            let p = d.parts.get_mut(part as usize).filter(|p| p.mark == Mark::Waiting).ok_or(ORDER)?;
            let text = split(v.text.as_ref().ok_or(ORDER)?.expose());
            if !text.iter().map(|t| digest(t)).eq(v.parts.iter().flatten().cloned()) {
                return Err(Error::Illegal("parts differ - check delivery"));
            }
            let text = match &p.text {
                Some(t) => t.clone(),
                None => Private::new(*text.get(part as usize).ok_or(ORDER)?),
            };
            p.mark = Mark::Sending;
            d.save(tx)?;
            Ok((chat, text))
        })
    }

    pub fn part_result(&self, action: &str, step: Step, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            d.result(b, step, at, Mark::Sending)?;
            d.save(tx)
        })
    }

    /// The messenger refused it for now and surely did not send it.
    pub fn part_not_sent(&self, action: &str, part: u32) -> Result<()> {
        self.change_bridge(|tx, _| {
            let mut d = Delivery::load(tx, action)?;
            let p = d.parts.get_mut(part as usize).filter(|p| p.mark == Mark::Sending).ok_or(ORDER)?;
            p.mark = Mark::Waiting;
            d.save(tx)
        })
    }

    pub fn resolve_delivery(&self, action: &str, step: Step, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            d.result(b, step, at, Mark::Uncertain)?;
            d.save(tx)
        })
    }

    pub fn end_delivery(&self, action: &str, step: Step, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            if d.ended || d.parts.iter().any(|p| p.mark == Mark::Sending) {
                return Err(ORDER);
            }
            match step {
                Step::Done if d.parts.iter().all(|p| p.mark.firm()) => {}
                Step::Cancelled | Step::CustomerLeft => {}
                _ => return Err(ORDER),
            }
            d.ended = true;
            d.report(b, step, at)?;
            d.save(tx)
        })
    }

    pub fn report_answer(&self, report: &Report, _result: ReportResult) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, &report.action)?;
            let head = d.reports.pop_front().ok_or(ORDER)?;
            if head.signed_bytes(&b.rid).map_err(|_| ORDER)? != report.signed_bytes(&b.rid).map_err(|_| ORDER)? {
                return Err(ORDER);
            }
            // Even a contradiction is stored by the DAO.
            if d.ended && d.reports.is_empty() {
                tx.remove(Table::Deliveries, d.action.as_bytes())
            } else {
                d.save(tx)
            }
        })
    }

    pub(in crate::store::db) fn interrupted_deliveries(&self) -> Result<()> {
        self.change_bridge(|tx, b| {
            for mut d in tx.all::<Delivery>(Table::Deliveries)? {
                if let Some(i) = d.parts.iter().position(|p| p.mark == Mark::Sending) {
                    let step = Step::Uncertain { part: i as u32, reason: Private::new("interrupted") };
                    d.result(b, step, crate::store::unix_now().max(0) as u64, Mark::Sending)?;
                    d.save(tx)?;
                }
            }
            Ok(())
        })
    }
}

impl Delivery {
    pub(super) fn valid(&self, b: &Bridge) -> bool {
        decode::<32>(&self.action).is_some() && decode::<8>(&self.customer).is_some() && self.gen > 0
            && (1..=1024).contains(&self.parts.len())
            && self.parts.iter().all(|p| decode::<32>(&p.digest).is_some()
                && p.text.as_ref().is_none_or(|t| digest(t.expose()) == p.digest))
            && self.parts.iter().filter(|p| p.mark == Mark::Sending).count() <= 1
            && self.reports.iter().all(|r| r.bot == b.row.bot && r.action == self.action
                && r.signed_bytes(&b.rid).is_ok() && match &r.step {
                    Step::Begun { parts } => parts.iter().eq(self.parts.iter().map(|p| &p.digest)),
                    Step::Accepted { part, .. } => self.parts.get(*part as usize).is_some_and(|p| p.mark == Mark::Accepted),
                    Step::Refused { part, .. } => self.parts.get(*part as usize).is_some_and(|p| p.mark == Mark::Refused),
                    Step::Uncertain { part, .. } => (*part as usize) < self.parts.len(),
                    _ => self.ended,
                })
            && self.ended == self.reports.back().is_some_and(|r| matches!(r.step,
                Step::Done | Step::Expired | Step::Cancelled | Step::CustomerLeft))
    }
}
