use std::collections::VecDeque;
use sha2::{Digest, Sha256};

use super::*;
use crate::bridge::{ActionView, BridgeRefusal as No, DeliveryState as D, PartResult, ReportResult, Signed, Step, Stop};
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
    if v.bot != b.row.bot || b.row.state != BotState::On || p.row.generation != v.gen || !p.active(now)
        || v.stop.is_some() || v.until.is_none_or(|t| v.parts.is_none() && t <= now) || !v.files.is_empty()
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

    fn check_head(&self, b: &Bridge, report: &Report) -> Result<()> {
        let head = self.reports.front().ok_or(ORDER)?;
        if head.signed_bytes(&b.rid).map_err(|_| ORDER)? != report.signed_bytes(&b.rid).map_err(|_| ORDER)? {
            return Err(ORDER);
        }
        Ok(())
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

    pub(super) fn uncertain(&self) -> Option<u32> {
        if self.ended { return None; }
        self.parts.iter().position(|p| p.mark == Mark::Uncertain).map(|i| i as u32)
    }

    fn take_results(&mut self, v: &ActionView) -> Result<()> {
        if self.ended || !self.reports.is_empty() || !self.matches(v) || v.results.len() > self.parts.len() {
            return Err(ORDER);
        }
        for (i, p) in self.parts.iter_mut().take(v.results.len()).enumerate() {
            if p.mark == Mark::Sending { return Err(ORDER); }
            match v.results.get(&(i as u32)) {
                Some(PartResult::Accepted { .. }) => p.mark = Mark::Accepted,
                Some(PartResult::Refused { .. }) if p.mark != Mark::Accepted => p.mark = Mark::Refused,
                Some(PartResult::Refused { .. }) => {}
                _ => return Err(ORDER),
            }
        }
        Ok(())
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
            let doubt = v.state == D::Uncertain;
            if doubt && v.stop != Some(Stop::Uncertain) { return Err(ORDER); }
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
            let reported = v.results.values().any(|r| matches!(r, PartResult::Uncertain { .. }));
            if !(1..=1024).contains(&digests.len()) || n > digests.len()
                || v.results.keys().copied().ne(0..n as u32)
                || v.next != (v.parts.is_some() && n < digests.len()).then_some(n as u32)
                || (reported && !doubt) || (doubt && !reported && v.next.is_none())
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
                    None if doubt && !reported && i == n => Mark::Uncertain,
                    None => Mark::Waiting,
                };
                d.parts.push(Part { digest: digest.clone(), text: texts.get(i).map(|t| Private::new(*t)), mark });
            }
            if v.parts.is_none() {
                if tx.all::<Delivery>(Table::Deliveries)?.iter().any(|other| other.customer == v.customer
                    && other.reports.front().is_some_and(|r| matches!(r.step, Step::Begun { .. })))
                {
                    return Err(ORDER);
                }
                d.report(b, Step::Begun { parts: digests }, at)?;
            }
            if !d.valid(b) { return Err(ORDER); }
            d.save(tx)
        })
    }

    pub fn delivery_results(&self, v: &ActionView) -> Result<()> {
        self.change_bridge(|tx, b| {
            if v.bot != b.row.bot || !matches!(v.state, D::Begun | D::Done) { return Err(ORDER); }
            let mut d = Delivery::load(tx, &v.action)?;
            d.take_results(v)?;
            if v.state == D::Done {
                if v.next.is_some() || v.results.len() != d.parts.len() { return Err(ORDER); }
                tx.remove(Table::Deliveries, d.action.as_bytes())
            } else {
                d.save(tx)
            }
        })
    }

    pub fn send_part(&self, v: &ActionView, part: u32, now: u64) -> Result<(TelegramId, Private)> {
        self.change_bridge(|tx, b| {
            let chat = ready(tx, b, v, now)?;
            let mut d = Delivery::load(tx, &v.action)?;
            if v.next != Some(part) || v.state != D::Begun || v.results.len() != part as usize {
                return Err(ORDER);
            }
            d.take_results(v)?;
            if d.uncertain().is_some() { return Err(ORDER); }
            if d.parts.iter().any(|p| p.text.is_none()) {
                let texts = split(v.text.as_ref().ok_or(ORDER)?.expose());
                if texts.len() != d.parts.len() || texts.iter().zip(&d.parts).any(|(t, p)| digest(t) != p.digest) {
                    return Err(Error::Illegal("parts differ - check delivery"));
                }
                for (p, text) in d.parts.iter_mut().zip(texts) {
                    p.text = Some(Private::new(text));
                }
            }
            let p = d.parts.get_mut(part as usize).filter(|p| p.mark == Mark::Waiting).ok_or(ORDER)?;
            let text = p.text.clone().ok_or(ORDER)?;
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

    pub fn begun_refused(&self, report: &Report, refusal: &No) -> Result<()> {
        self.change_bridge(|tx, b| {
            if !matches!(report.step, Step::Begun { .. }) { return Err(ORDER); }
            let d = Delivery::load(tx, &report.action)?;
            d.check_head(b, report)?;
            match refusal {
                No::Conflict => {
                    b.conflicts += 1;
                    tx.put(Table::Bridge, ID, b)?;
                }
                // a row that waits out of turn would block the reply before it
                No::NotFound | No::Stopped { stop: Stop::Earlier } => {}
                No::Stopped { stop: Stop::Ended | Stop::Displaced | Stop::GenerationOver } => {}
                _ => return Ok(()),
            }
            tx.remove(Table::Deliveries, d.action.as_bytes())
        })
    }

    pub fn report_answer(&self, report: &Report, _result: ReportResult) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, &report.action)?;
            d.check_head(b, report)?;
            d.reports.pop_front();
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
