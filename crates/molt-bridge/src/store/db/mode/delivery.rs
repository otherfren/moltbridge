use sha2::{Digest, Sha256};

use super::*;
use crate::bridge::{ActionView, BridgeRefusal as No, DeliveryState as D, PartResult, ReportResult, ReportTold, Signed, Step, Stop};
use crate::store::hex;

#[derive(Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) action: String,
    customer: String,
    gen: u32,
    parts: Vec<Part>,
    reports: Vec<Report>,
    next: usize,
    stored: usize, // furthest acknowledgement, even while replaying
    since: Option<u64>,
    stopped: Option<String>,
    ended: bool,
    /// Under a stop that never goes away: nothing more is sent.
    #[serde(default)]
    over: bool,
    /// The DAO has a `begun` of this reply.
    #[serde(default)]
    known: bool,
    /// Seats that hold what comes before the next part, of how many it takes.
    #[serde(default)]
    seats: Option<(u32, u32)>,
    /// The end is of this bridge's own making, not the operator's.
    #[serde(default)]
    settled: bool,
    /// Ended at the DAO: only results still to be told are left, then the row goes.
    #[serde(default)]
    closing: bool,
}

/// How a reply under way stands.
pub struct Standing {
    pub action: String,
    pub customer: String,
    /// A report waits to be told.
    pub owes: bool,
    /// Stopped for the operator.
    pub stopped: bool,
    /// Nothing more of it is sent or ended from here.
    pub idle: bool,
    /// The part to send next, once every part before has a firm result.
    pub next: Option<u32>,
    pub complete: bool,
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
    fn from_result(result: &PartResult) -> Self {
        match result {
            PartResult::Accepted { .. } => Self::Accepted,
            PartResult::Refused { .. } => Self::Refused,
            PartResult::Uncertain { .. } => Self::Uncertain,
        }
    }

    fn firm(self) -> bool {
        matches!(self, Self::Accepted | Self::Refused)
    }
}

/// The most parts a `begun` may name at the DAO.
const PARTS_MAX: usize = 63;

fn digest(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn ready(tx: &Tx, b: &Bridge, v: &ActionView, now: u64) -> Result<Private> {
    let p: Person = tx.get(Table::People, v.customer.as_bytes())?.ok_or(ORDER)?;
    if v.bot != b.row.bot || b.row.state != BotState::On || p.row.generation != v.gen || !p.active(now)
        || v.stop.is_some() || v.until.is_none_or(|t| v.parts.is_none() && t <= now) || !v.files.is_empty()
        || p.contact.is_some_and(|c| !c.reachable)
    {
        return Err(ORDER);
    }
    p.row.context.ok_or(ORDER)
}

/// A stop that never goes away.
fn lasting(stop: Option<Stop>) -> bool {
    matches!(stop, Some(Stop::Displaced | Stop::GenerationOver))
}

const DOUBTS_MAX: usize = 4096;

/// An earlier machine said it ended, and the beginning that counts is not that machine's.
fn said_ended(v: &ActionView) -> bool {
    v.state == D::Uncertain && v.stop == Some(Stop::Uncertain) && v.next.is_none()
        && !v.results.values().any(|r| matches!(r, PartResult::Uncertain { .. }))
}

fn part_of(r: &Report) -> Option<u32> {
    match r.step {
        Step::Accepted { part, .. } | Step::Refused { part, .. } | Step::Uncertain { part, .. } => Some(part),
        _ => None,
    }
}

impl Delivery {
    pub(super) fn due(mut self, due: &mut Due) {
        if let Some(word) = self.stopped {
            due.stopped.push((self.action, word));
            return;
        }
        if let (Some((have, need)), false) = (self.seats, self.ended) { due.seats.push((self.action.clone(), have, need)); }
        if let Some(part) = self.uncertain() { due.uncertain.push((self.action, part)); }
        due.owed += self.reports.len().saturating_sub(self.next);
        if self.next < self.reports.len() { due.reports.push(self.reports.swap_remove(self.next)); }
    }

    fn head(&self) -> Option<&Report> {
        self.reports.get(self.next)
    }

    fn load(tx: &Tx, action: &str) -> Result<Self> {
        tx.get(Table::Deliveries, action.as_bytes())?.ok_or(ORDER)
    }

    fn save(&self, tx: &Tx) -> Result<()> {
        tx.put(Table::Deliveries, self.action.as_bytes(), self)
    }

    fn check_head(&self, b: &Bridge, report: &Report) -> Result<()> {
        if self.stopped.is_some() { return Err(ORDER); }
        let head = self.head().ok_or(ORDER)?;
        if head.signed_bytes(&b.rid).map_err(|_| ORDER)? != report.signed_bytes(&b.rid).map_err(|_| ORDER)? {
            return Err(ORDER);
        }
        Ok(())
    }

    fn report(&mut self, b: &Bridge, step: Step, at: u64) -> Result<()> {
        let r = Report { bot: b.row.bot.clone(), action: self.action.clone(), step, at };
        r.signed_bytes(&b.rid).map_err(|_| ORDER)?;
        self.reports.push(r);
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
        if p.mark != from || self.ended || ((self.stopped.is_some() || self.closing) && from != Mark::Sending) {
            return Err(ORDER);
        }
        p.mark = mark;
        self.report(b, step, at)
    }

    /// The DAO holds a `begun` of this reply.
    fn known(&self) -> bool {
        self.known || self.stored > 0
    }

    fn heard(&mut self, stop: Option<Stop>) {
        self.seats = match stop {
            Some(Stop::Seats { have, need }) => Some((have, need)),
            _ => None,
        };
    }

    /// The time of the `begun` on this disk; none for a reply taken over.
    fn begun_at(&self) -> Option<u64> {
        self.reports.first().filter(|r| matches!(r.step, Step::Begun { .. })).map(|r| r.at)
    }

    /// Another `begun` than the one on this disk counts at the DAO.
    fn foreign(&self, b: &Bridge, v: &ActionView) -> bool {
        self.begun_at().is_some_and(|at| v.begun.as_ref().is_some_and(|by| by.machine != b.row.pk || by.at != at))
    }

    /// The `begun` that counts is named and is the one on this disk, or the reply was taken over.
    fn its_own(&self, b: &Bridge, v: &ActionView) -> bool {
        self.begun_at().is_none_or(|at| v.begun.as_ref().is_some_and(|by| by.machine == b.row.pk && by.at == at))
    }

    fn unsent(&self) -> bool {
        self.parts.iter().all(|p| p.mark == Mark::Waiting)
    }

    fn sending(&self) -> bool {
        self.parts.iter().any(|p| p.mark == Mark::Sending)
    }

    /// A lasting stop was heard of: no part is sent any more, and a reply the DAO holds as begun is ended.
    fn give_up(&mut self, tx: &Tx, b: &Bridge, at: u64) -> Result<()> {
        self.over = true;
        self.settle(tx, b, at)
    }

    /// The end follows what is still to be told, once no part is under way.
    fn settle(&mut self, tx: &Tx, b: &Bridge, at: u64) -> Result<()> {
        if !self.over || self.closing || self.ended || self.stopped.is_some() || !self.known() || self.sending() { return Ok(()); }
        let p: Option<Person> = tx.get(Table::People, self.customer.as_bytes())?;
        let left = p.and_then(|p| p.contact).is_some_and(|c| !c.reachable);
        self.ended = true;
        self.settled = true;
        self.report(b, if left { Step::CustomerLeft } else { Step::Cancelled }, at)
    }

    fn uncertain(&self) -> Option<u32> {
        if self.ended || self.closing { return None; }
        self.parts.iter().position(|p| p.mark == Mark::Uncertain).map(|i| i as u32)
    }

    fn take_results(&mut self, v: &ActionView) -> Result<()> {
        if self.ended || self.stopped.is_some() || self.head().is_some() || !self.matches(v)
            || v.results.len() > self.parts.len() || self.parts[v.results.len()..].iter().any(|p| p.mark != Mark::Waiting)
        {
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

impl Bridge {
    /// The place of the doubt whose end `report` is.
    fn doubt_told(&self, report: &Report) -> Result<Option<usize>> {
        let Some(i) = self.doubts.iter().position(|d| d.action == report.action) else { return Ok(None) };
        let same = self.doubts[i].report.as_ref().map(|r| r.signed_bytes(&self.rid)).transpose().map_err(|_| ORDER)?
            == Some(report.signed_bytes(&self.rid).map_err(|_| ORDER)?);
        if same { Ok(Some(i)) } else { Err(ORDER) }
    }
}

impl Store {
    pub fn begin_delivery(&self, v: &ActionView, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            if v.bot != b.row.bot || decode::<32>(&v.action).is_none() || !v.files.is_empty()
                || tx.get::<Delivery>(Table::Deliveries, v.action.as_bytes())?.is_some()
                || b.doubts.iter().any(|d| d.action == v.action)
            {
                return Err(ORDER);
            }
            let doubt = v.state == D::Uncertain;
            let conflict = v.stop == Some(Stop::Contradicts);
            // begun at the DAO and never to go on: taken only to be ended
            let over = lasting(v.stop) && v.parts.is_some();
            if doubt && !conflict && !over && v.stop != Some(Stop::Uncertain) { return Err(ORDER); }
            if !doubt && !over { ready(tx, b, v, at)?; }
            let texts = v.text.as_ref().map(|t| b.parts(t.expose())).transpose()?.unwrap_or_default();
            let mut digests: Vec<_> = texts.iter().map(|t| digest(t)).collect();
            if let Some(parts) = &v.parts {
                if (doubt || over) && v.text.is_none() {
                    digests.clone_from(parts);
                } else if parts != &digests {
                    return Err(Error::Illegal("parts differ - check delivery"));
                }
                if !matches!(v.state, D::Begun | D::Uncertain) { return Err(ORDER); }
            } else if v.state != D::Waiting || !v.results.is_empty() {
                return Err(ORDER);
            }
            let n = v.results.len();
            let next = (v.parts.is_some() && n < digests.len()).then_some(n as u32);
            let reported = v.results.values().any(|r| matches!(r, PartResult::Uncertain { .. }));
            if !(1..=1024).contains(&digests.len()) || n > digests.len()
                || v.results.keys().copied().ne(0..n as u32)
                || ((!doubt || v.next.is_some()) && v.next != next)
                || (reported && !doubt) || (doubt && !reported && !conflict && !over)
            {
                return Err(ORDER);
            }
            let mut d = Delivery {
                action: v.action.clone(), customer: v.customer.clone(), gen: v.gen, ended: false,
                parts: Vec::new(), reports: Vec::new(), next: 0, stored: 0, since: None,
                stopped: (conflict && !over).then(|| "contradicts".into()), over: false, known: v.parts.is_some(), seats: None, settled: false, closing: false,
            };
            for (i, digest) in digests.iter().enumerate() {
                let mark = v.results.get(&(i as u32)).map_or(Mark::Waiting, Mark::from_result);
                d.parts.push(Part { digest: digest.clone(), text: texts.get(i).map(|t| Private::new(*t)), mark });
            }
            // while a reply waits for the operator no other of the customer begins, whatever this node knows
            if !over && (b.doubts.iter().any(|other| other.customer == v.customer)
                || tx.all::<Delivery>(Table::Deliveries)?.iter().any(|other| other.customer == v.customer
                    && (other.stopped.is_some() || (v.parts.is_none()
                        && other.head().is_some_and(|r| matches!(r.step, Step::Begun { .. }))))))
            {
                return Err(ORDER);
            }
            if v.parts.is_none() && digests.len() > PARTS_MAX {
                // the DAO takes no `begun` of so many parts: nothing leaves, and the end is told
                for p in &mut d.parts { p.text = None; }
                (d.ended, d.settled) = (true, true);
                d.report(b, Step::Cancelled, at)?;
            } else if v.parts.is_none() {
                d.report(b, Step::Begun { parts: digests }, at)?;
            } else if v.state == D::Begun {
                // begun under this key by a store that is lost: the next part may have been sent
                d.parts.get_mut(n).ok_or(ORDER)?.mark = Mark::Uncertain;
                d.report(b, Step::Uncertain { part: n as u32, reason: Private::new("store lost") }, at)?;
            }
            if over { d.give_up(tx, b, at)?; }
            if !d.valid(b) { return Err(ORDER); }
            d.save(tx)
        })
    }

    pub fn delivery_results(&self, v: &ActionView, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, &v.action)?;
            if v.bot != b.row.bot || v.customer != d.customer || v.gen != d.gen { return Err(ORDER); }
            if d.closing { return Ok(()); }
            let cancelling = d.head().is_some_and(|r| matches!(r.step, Step::Cancelled));
            let ended = matches!(v.state, D::Done | D::Cancelled | D::Expired | D::CustomerLeft);
            // with nothing of its own to tell, an end made elsewhere is taken as well
            if (d.stopped.is_some() || cancelling || d.head().is_none()) && (ended || v.stop == Some(Stop::Ended)) {
                // a part under way gets its result first; a node that has not heard of `begun` cannot call it ended
                if d.sending() || (v.parts.is_none() && d.known()) { return Ok(()); }
                // what a part came to is still told; the report the DAO refused is not
                let refused = usize::from(d.stopped.as_deref().is_some_and(|word| !matches!(word, "contradicts" | "said_ended")));
                let mut owed = d.reports.split_off(d.next);
                owed.drain(..refused.min(owed.len()));
                owed.retain(|r| part_of(r).is_some());
                if owed.is_empty() {
                    return tx.remove(Table::Deliveries, d.action.as_bytes());
                }
                d.reports.extend(owed);
                (d.stored, d.since, d.stopped, d.seats) = (d.next, None, None, None);
                (d.ended, d.settled, d.over, d.closing) = (false, false, true, true);
                return d.save(tx);
            }
            d.known |= v.parts.is_some();
            d.heard(v.stop);
            // the node waits for the beginning itself: it is asked again
            if v.state == D::Begun && v.parts.is_none() && matches!(v.stop, Some(Stop::Seats { .. })) {
                return d.save(tx);
            }
            // neither sent nor ended by this copy
            let foreign = d.foreign(b, v);
            if foreign && d.ended && d.settled && d.stopped.is_none() && d.stored < d.reports.len() {
                // its own end, not told yet, would end what the other copy delivers
                d.reports.pop();
                (d.ended, d.settled) = (false, false);
            }
            if foreign && d.stopped.is_none() && !d.ended {
                d.stopped = Some("contradicts".into());
                d.since = None;
                return d.save(tx);
            }
            // no leave for the first part in time: it never leaves
            let late = d.unsent() && v.state == D::Begun && v.results.is_empty() && v.until.is_some_and(|t| t <= at);
            if lasting(v.stop) || (late && d.stopped.is_none()) {
                d.give_up(tx, b, at)?;
                return d.save(tx);
            }
            if v.state == D::Uncertain && v.stop == Some(Stop::Contradicts) && !cancelling {
                // a refusal keeps its word: it says which report goes
                if d.stopped.is_none() {
                    d.stopped = Some("contradicts".into());
                    d.since = None;
                }
                return d.save(tx);
            }
            if said_ended(v) {
                // no leave to send or to end: the operator's word ends it
                if d.stopped.is_none() && !d.ended && !d.sending() {
                    d.stopped = Some("said_ended".into());
                    d.since = None;
                }
                return d.save(tx);
            }
            if v.state == D::Uncertain && v.stop == Some(Stop::Uncertain) && v.next.is_none() {
                if !d.matches(v) || d.stopped.is_some() || d.ended || v.results.len() > d.parts.len()
                    || v.results.keys().copied().ne(0..v.results.len() as u32)
                    || !v.results.values().any(|r| matches!(r, PartResult::Uncertain { .. }))
                {
                    return Err(ORDER);
                }
                for (p, result) in d.parts.iter_mut().zip(v.results.values()) {
                    if p.mark == Mark::Waiting || p.mark == Mark::Uncertain {
                        p.mark = Mark::from_result(result);
                    }
                }
                return d.save(tx);
            }
            if !matches!(v.state, D::Begun | D::Done) { return Err(ORDER); }
            // results are taken once its own reports are told
            if v.state == D::Begun && d.head().is_some() { return d.save(tx); }
            d.take_results(v)?;
            if v.state == D::Done {
                if v.next.is_some() || v.results.len() != d.parts.len() { return Err(ORDER); }
                tx.remove(Table::Deliveries, d.action.as_bytes())
            } else {
                d.save(tx)
            }
        })
    }

    /// The customer's context at the messenger, and the text.
    pub fn send_part(&self, v: &ActionView, part: u32, now: u64) -> Result<(Private, Private)> {
        self.change_bridge(|tx, b| {
            let chat = ready(tx, b, v, now)?;
            let mut d = Delivery::load(tx, &v.action)?;
            if v.next != Some(part) || v.state != D::Begun || v.results.len() != part as usize {
                return Err(ORDER);
            }
            d.take_results(v)?;
            let late = d.unsent() && v.until.is_none_or(|t| t <= now);
            if d.over || late || !d.its_own(b, v) || d.uncertain().is_some() || tx.all::<Delivery>(Table::Deliveries)?.iter()
                .any(|other| other.customer == d.customer && other.stopped.is_some())
            {
                return Err(ORDER);
            }
            if d.parts.iter().any(|p| p.text.is_none()) {
                let texts = b.parts(v.text.as_ref().ok_or(ORDER)?.expose())?;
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
            d.seats = None;
            d.save(tx)?;
            Ok((chat, text))
        })
    }

    pub fn part_result(&self, action: &str, step: Step, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            d.result(b, step, at, Mark::Sending)?;
            d.settle(tx, b, at)?;
            d.save(tx)
        })
    }

    /// The messenger refused the part because the customer takes nothing more: the reply ends with it.
    pub fn part_refused_left(&self, action: &str, part: u32, reason: Private, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            d.result(b, Step::Refused { part, reason }, at, Mark::Sending)?;
            d.settle(tx, b, at)?;
            if d.stopped.is_none() && !d.ended && !d.closing {
                d.ended = true;
                d.report(b, Step::CustomerLeft, at)?;
            }
            d.save(tx)
        })
    }

    /// The messenger refused it for now and surely did not send it.
    pub fn part_not_sent(&self, action: &str, part: u32, at: u64) -> Result<()> {
        self.change_bridge(|tx, b| {
            let mut d = Delivery::load(tx, action)?;
            let p = d.parts.get_mut(part as usize).filter(|p| p.mark == Mark::Sending).ok_or(ORDER)?;
            p.mark = Mark::Waiting;
            d.settle(tx, b, at)?;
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
            if d.stopped.is_some() || d.ended || d.closing || d.parts.iter().any(|p| p.mark == Mark::Sending) {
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

    /// A reply with no delivery here that an earlier machine called ended: kept for the operator, with no text and no part.
    pub fn doubt(&self, v: &ActionView) -> Result<()> {
        self.change_bridge(|tx, b| {
            if v.bot != b.row.bot || decode::<32>(&v.action).is_none() || decode::<8>(&v.customer).is_none()
                || !said_ended(v) || tx.get::<Delivery>(Table::Deliveries, v.action.as_bytes())?.is_some()
            {
                return Err(ORDER);
            }
            if b.doubts.iter().any(|d| d.action == v.action) { return Ok(()); }
            if b.doubts.len() >= DOUBTS_MAX { return Err(ORDER); }
            b.doubts.push(Doubt { action: v.action.clone(), customer: v.customer.clone(), report: None, since: None });
            tx.put(Table::Bridge, ID, b)
        })
    }

    /// Whether `v` is such a view: `doubt` keeps it where no delivery is here.
    pub fn said_ended(v: &ActionView) -> bool {
        said_ended(v)
    }

    pub fn doubts(&self) -> Result<Vec<String>> {
        Ok(self.bridge()?.doubts.into_iter().map(|d| d.action).collect())
    }

    /// What the DAO's whole list no longer names has ended there.
    pub fn doubts_listed(&self, listed: &std::collections::HashSet<String>) -> Result<()> {
        self.change_bridge(|tx, b| {
            let before = b.doubts.len();
            // the operator's word waits for the DAO's answer, whatever this node lists
            b.doubts.retain(|d| d.report.is_some() || listed.contains(&d.action));
            if b.doubts.len() == before { return Ok(()); }
            tx.put(Table::Bridge, ID, b)
        })
    }

    pub fn drop_delivery(&self, action: &str) -> Result<()> {
        self.change_bridge(|tx, b| {
            if let Some(i) = b.doubts.iter().position(|d| d.action == action) {
                if b.doubts[i].report.is_some() { return Err(ORDER); }
                let r = Report { bot: b.row.bot.clone(), action: action.into(), step: Step::Cancelled, at: crate::store::unix_now().max(0) as u64 };
                r.signed_bytes(&b.rid).map_err(|_| ORDER)?;
                b.doubts[i].report = Some(r);
                return tx.put(Table::Bridge, ID, b);
            }
            let mut d = Delivery::load(tx, action)?;
            // nothing this machine says of it is heard
            if d.stopped.as_deref() == Some("not_heard") { return tx.remove(Table::Deliveries, d.action.as_bytes()); }
            if d.stopped.take().is_none() || d.parts.iter().any(|p| p.mark == Mark::Sending) { return Err(ORDER); }
            d.reports.truncate(d.next);
            d.stored = d.next;
            (d.ended, d.settled) = (true, false);
            d.report(b, Step::Cancelled, crate::store::unix_now().max(0) as u64)?;
            d.save(tx)
        })
    }

    /// The DAO takes this reply's reports from the bot's present machine only: it stops for the operator.
    pub fn report_unheard(&self, report: &Report) -> Result<()> {
        self.change_bridge(|tx, b| {
            if let Some(i) = b.doubt_told(report)? {
                b.doubts.remove(i);
                return tx.put(Table::Bridge, ID, b);
            }
            let mut d = Delivery::load(tx, &report.action)?;
            d.check_head(b, report)?;
            if d.closing { return tx.remove(Table::Deliveries, d.action.as_bytes()); }
            d.stopped = Some("not_heard".into());
            d.since = None;
            d.save(tx)
        })
    }

    pub fn report_refused(&self, report: &Report, refusal: &No, now: u64) -> Result<bool> {
        self.change_bridge(|tx, b| {
            if let Some(i) = b.doubt_told(report)? {
                // a word the DAO will never take is not said again; a node that is behind has an hour, as for every report
                let behind = matches!(refusal, No::NotFound | No::NotBegun | No::PartBefore { .. });
                let never = matches!(refusal, No::Conflict | No::Malformed { .. } | No::Stopped { .. } | No::BadRequest
                    | No::TooLarge) || (behind && now.saturating_sub(*b.doubts[i].since.get_or_insert(now)) >= 3600);
                if never {
                    b.doubts.remove(i);
                } else if !behind && b.doubts[i].since.take().is_none() {
                    return Ok(false);
                }
                tx.put(Table::Bridge, ID, b)?;
                return Ok(never);
            }
            let mut d = Delivery::load(tx, &report.action)?;
            d.check_head(b, report)?;
            if d.closing {
                // a node that is behind may still come to know it: an hour as for every report
                let behind = matches!(refusal, No::NotFound | No::NotBegun | No::PartBefore { .. });
                let never = matches!(refusal, No::Conflict | No::Malformed { .. } | No::Stopped { .. } | No::BadRequest
                    | No::TooLarge) || (behind && now.saturating_sub(*d.since.get_or_insert(now)) >= 3600);
                if never {
                    tx.remove(Table::Deliveries, d.action.as_bytes())?;
                } else if behind || (matches!(refusal, No::NoBridge | No::NotSynced) && d.since.take().is_some()) {
                    d.save(tx)?;
                }
                return Ok(never);
            }
            let initial = !d.known() && matches!(report.step, Step::Begun { .. });
            if initial && matches!(refusal, No::Stopped { stop: Stop::Uncertain }) {
                // an earlier machine called it ended before this beginning came: the operator ends it
                d.stopped = Some("said_ended".into());
                d.since = None;
                d.save(tx)?;
                return Ok(true);
            }
            if let (No::Stopped { stop }, false) = (refusal, initial) {
                if lasting(Some(*stop)) && matches!(report.step, Step::Begun { .. }) {
                    d.over = true;
                    d.save(tx)?;
                }
            }
            let refusal = match refusal {
                No::Stopped { .. } if !initial && matches!(report.step, Step::Begun { .. }) => &No::NotBegun,
                other => other,
            };
            let stop = match refusal {
                No::Stopped { stop: Stop::Ended } => None,
                No::Conflict if initial => {
                    b.conflicts += 1;
                    tx.put(Table::Bridge, ID, b)?;
                    None
                }
                No::Stopped { stop: Stop::Displaced | Stop::GenerationOver } if initial => None,
                No::Conflict => Some("conflict"),
                No::Malformed { .. } => Some("malformed"),
                No::Stopped { stop: Stop::Displaced } => Some("displaced"),
                No::Stopped { stop: Stop::GenerationOver } => Some("generation_over"),
                No::NotBegun | No::PartBefore { .. } if initial => return Ok(false),
                No::NotFound | No::NotBegun | No::PartBefore { .. } => {
                    let before = (d.since, d.next);
                    if now.saturating_sub(*d.since.get_or_insert(now)) < 3600 {
                        if let Some(i) = d.reports[..d.next].iter().position(|r| match refusal {
                            No::NotBegun => matches!(r.step, Step::Begun { .. }),
                            No::PartBefore { part } => part_of(r) == Some(*part),
                            _ => false,
                        }) {
                            d.next = i;
                        }
                        if before != (d.since, d.next) { d.save(tx)?; }
                        return Ok(false);
                    }
                    match refusal {
                        No::NotFound if matches!(report.step, Step::Cancelled) => Some("not_found"),
                        No::NotFound => None,
                        No::NotBegun => Some("not_begun"),
                        _ => Some("part_before"),
                    }
                }
                No::NoBridge | No::NotSynced if d.since.take().is_some() => {
                    d.save(tx)?;
                    return Ok(false);
                }
                _ => return Ok(false),
            };
            if let Some(word) = stop {
                d.stopped = Some(word.into());
                d.since = None;
                d.save(tx)?;
                Ok(false)
            } else {
                tx.remove(Table::Deliveries, d.action.as_bytes())?;
                Ok(true)
            }
        })
    }

    /// Whether the row went.
    pub fn report_answer(&self, report: &Report, told: ReportTold, at: u64) -> Result<bool> {
        self.change_bridge(|tx, b| {
            if let Some(i) = b.doubt_told(report)? {
                if told.result == ReportResult::Unknown { return Ok(false); }
                b.doubts.remove(i);
                tx.put(Table::Bridge, ID, b)?;
                return Ok(true);
            }
            let mut d = Delivery::load(tx, &report.action)?;
            d.check_head(b, report)?;
            // a word of tomorrow: not stored yet, asked again
            if told.result == ReportResult::Unknown {
                if d.closing { return Ok(false); }
                d.heard(told.stop);
                if lasting(told.stop) { d.give_up(tx, b, at)?; }
                d.save(tx)?;
                return Ok(false);
            }
            d.next += 1;
            if d.next > d.stored {
                d.stored = d.next;
                d.since = None;
            }
            if d.closing {
                if d.head().is_some() { d.save(tx)?; } else { tx.remove(Table::Deliveries, d.action.as_bytes())?; }
                return Ok(d.head().is_none());
            }
            d.known = true;
            d.heard(told.stop);
            if lasting(told.stop) { d.over = true; }
            let idle = d.head().is_none() && !d.sending();
            if told.result == ReportResult::Contradicts && matches!(report.step, Step::Begun { .. }) {
                d.stopped = Some("contradicts".into());
                d.since = None;
            } else if idle && d.ended {
                tx.remove(Table::Deliveries, d.action.as_bytes())?;
                return Ok(true);
            } else {
                d.settle(tx, b, at)?;
            }
            d.save(tx)?;
            Ok(false)
        })
    }

    /// Every reply under way, for the round that carries them on.
    pub fn deliveries(&self) -> Result<Vec<Standing>> {
        self.bridge_mode()?;
        let mut out = Vec::new();
        each(&self.db.begin_read()?, &self.sealer, Table::Deliveries, |d: Delivery, _| {
            let firm = d.parts.iter().take_while(|p| p.mark.firm()).count();
            out.push(Standing {
                owes: d.head().is_some(),
                stopped: d.stopped.is_some(),
                idle: d.closing || d.ended || d.over,
                next: d.parts.get(firm).filter(|p| p.mark == Mark::Waiting).map(|_| firm as u32),
                complete: firm == d.parts.len(),
                action: d.action,
                customer: d.customer,
            });
            Ok(())
        })?;
        Ok(out)
    }

    pub(in crate::store::db) fn interrupted_deliveries(&self) -> Result<()> {
        self.change_bridge(|tx, b| {
            // the hour of a node that is behind counts while the bridge runs
            if b.doubts.iter_mut().filter_map(|d| d.since.take()).count() > 0 {
                tx.put(Table::Bridge, ID, b)?;
            }
            for mut d in tx.all::<Delivery>(Table::Deliveries)? {
                let reset = d.since.take().is_some();
                if let Some(i) = d.parts.iter().position(|p| p.mark == Mark::Sending) {
                    let step = Step::Uncertain { part: i as u32, reason: Private::new("interrupted") };
                    let at = crate::store::unix_now().max(0) as u64;
                    d.result(b, step, at, Mark::Sending)?;
                    d.settle(tx, b, at)?;
                    d.save(tx)?;
                } else if reset {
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
            && self.next <= self.stored && self.stored <= self.reports.len()
            && (!self.closing || (!self.ended && self.stopped.is_none() && self.over && self.seats.is_none()
                && self.head().is_some() && self.reports[self.next..].iter().all(|r| part_of(r).is_some())))
            && (!self.ended || self.stored < self.reports.len())
            && self.stopped.as_deref().is_none_or(|word| self.since.is_none() && (matches!(word, "contradicts" | "said_ended")
                || (self.head().is_some() && matches!(word, "conflict" | "malformed" | "displaced" | "generation_over"
                    | "not_begun" | "part_before" | "not_found" | "not_heard"))))
            && self.reports.windows(2).all(|pair| match (part_of(&pair[0]), part_of(&pair[1])) {
                (Some(a), Some(b)) => a < b || (a == b && matches!(pair[0].step, Step::Uncertain { .. })
                    && !matches!(pair[1].step, Step::Uncertain { .. })),
                _ => true,
            })
            && self.reports.iter().enumerate().all(|(i, r)| r.bot == b.row.bot && r.action == self.action
                && r.signed_bytes(&b.rid).is_ok() && match &r.step {
                    Step::Begun { parts } => i == 0 && parts.iter().eq(self.parts.iter().map(|p| &p.digest)),
                    Step::Accepted { part, .. } => self.parts.get(*part as usize).is_some_and(|p| p.mark == Mark::Accepted),
                    Step::Refused { part, .. } => self.parts.get(*part as usize).is_some_and(|p| p.mark.firm()),
                    Step::Uncertain { part, .. } => (*part as usize) < self.parts.len(),
                    _ => self.ended && i+1 == self.reports.len(),
                })
            && self.ended == self.reports.last().is_some_and(|r| matches!(r.step,
                Step::Done | Step::Expired | Step::Cancelled | Step::CustomerLeft))
    }
}
