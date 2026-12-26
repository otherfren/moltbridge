use std::collections::HashSet;

use super::*;
use crate::bridge::{ActionView, DeliveryState as S, Step};
use crate::store::mode::Standing;
use crate::store::Private;

/// What became of one part at the messenger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// With the messenger's id of the message.
    Accepted { reference: String },
    /// Taken and refused for good. `left`: the customer no longer takes messages of the bot.
    Refused { reason: &'static str, left: bool },
    /// Surely not sent; no try before `wait` seconds are over.
    NotSent { wait: u64 },
    Uncertain { reason: &'static str },
}

/// The one way out to customers.
#[allow(async_fn_in_trait)]
pub trait Messenger {
    /// `answers`: the messenger's id of the customer's message this text replies to.
    async fn send(&self, context: &str, text: &str, answers: Option<&str>) -> Sent;
}

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// Carries every reply one step on: begins it, sends its next part, or ends it. True if something went.
    pub async fn deliver(&mut self, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        if self.former { return Ok(false); }
        let bot = self.store.bridge()?.row.bot;
        let started = std::time::Instant::now();
        let mut went = false;
        let local = self.store.deliveries()?;
        let known: HashSet<_> = local.iter().map(|d| d.action.clone()).collect();

        // the list first: what it names waits here until it was looked at
        while self.poll(calls) {
            let page = match self.dao.actions(&bot, self.actions.after.as_deref()).await {
                Ok(page) => page,
                Err(e) => {
                    self.actions = Paging::default();
                    return Err(Halt::Dao(e));
                }
            };
            for r in page.rows {
                if matches!((r.state, r.stop), (S::Waiting, None) | (S::Begun | S::Uncertain, _)) && !self.fresh.contains(&r.action) {
                    self.fresh.push_back(r.action);
                }
            }
            if !self.actions.on(page.next, "actions", report) {
                self.actions = Paging::default();
                break;
            }
        }
        self.fresh.retain(|action| !known.contains(action));

        // replies not begun here get half of the looks, a single one in turn with the others
        self.fill(calls);
        let theirs = match (self.fresh.is_empty(), calls.checks) {
            (true, _) => 0,
            (false, 1) => u32::from(self.odd),
            (false, n) => n / 2,
        };
        for d in local {
            // what is owed is told first; a stopped reply waits for the DAO to call it ended
            if (d.owes && !d.stopped) || self.rests(&d.action, now) || (d.next.is_some() && self.messenger_until > now) {
                continue;
            }
            if calls.checks <= theirs || !self.check(calls) { break; }
            let v = match self.dao.action(&d.action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => {
                    self.looked(&d.action, false, now);
                    continue;
                }
                Err(e) => return Err(Halt::Dao(e)),
            };
            if self.other_machine(&v, report) { return Ok(went); }
            let taken = soft(self.store.delivery_results(&v, now), "action", report)?.is_some();
            let moved = match self.store.deliveries()?.into_iter().find(|s| s.action == v.action) {
                Some(d) if taken => self.step(&d, &v, now.saturating_add(started.elapsed().as_secs()), report).await?,
                Some(_) => false,
                None => true,
            };
            self.looked(&v.action, moved, now);
            went |= moved;
        }

        for _ in 0..self.fresh.len() {
            let Some(action) = self.fresh.pop_front() else { break };
            if self.rests(&action, now) { continue; }
            if !self.check(calls) {
                self.fresh.push_front(action);
                break;
            }
            let v = match self.dao.action(&action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => {
                    self.looked(&action, false, now);
                    continue;
                }
                Err(e) => return Err(Halt::Dao(e)),
            };
            if self.other_machine(&v, report) { return Ok(went); }
            let begun = soft(self.store.begin_delivery(&v, now), "action", report)?.is_some();
            self.looked(&v.action, begun, now);
            went |= begun;
        }
        Ok(went)
    }

    /// The look before a part says whose bot it is now: under another machine nothing leaves and nothing begins.
    fn other_machine(&mut self, v: &ActionView, report: &mut impl FnMut(Event)) -> bool {
        let own = self.key.public();
        if v.machine.as_ref().is_some_and(|named| named.as_deref() != Some(own.as_str())) {
            self.former = true;
            report(Event::Odd { what: "bot", why: "another machine is named" });
        }
        self.former
    }

    /// `v` is the DAO's word of this moment: no part leaves on an older one.
    async fn step(&mut self, d: &Standing, v: &ActionView, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        if d.owes || d.stopped || d.idle || v.state != S::Begun { return Ok(false); }
        if d.complete {
            return Ok(soft(self.store.end_delivery(&d.action, Step::Done, now), "end", report)?.is_some());
        }
        let Some(part) = d.next.filter(|n| v.stop.is_none() && v.next == Some(*n) && self.messenger_until <= now
            && !self.stopping.get()) else {
            return Ok(false);
        };
        let Some((context, text)) = soft(self.store.send_part(v, part, now), "part", report)? else { return Ok(false) };
        let answers = v.answers.last().filter(|_| part == 0);
        let asked = std::time::Instant::now();
        let sent = self.messenger.send(context.expose(), text.expose(), answers.map(String::as_str)).await;
        // `now` is the time of the look; the answer may have been long in coming
        let at = now.saturating_add(asked.elapsed().as_secs());
        let result = match sent {
            Sent::Accepted { reference } => {
                self.store.part_result(&d.action, Step::Accepted { part, reference }, at)?;
                "accepted"
            }
            Sent::Refused { reason, left: true } => {
                self.store.part_refused_left(&d.action, part, Private::new(reason), at)?;
                "refused"
            }
            Sent::Refused { reason, left: false } => {
                self.store.part_result(&d.action, Step::Refused { part, reason: Private::new(reason) }, at)?;
                "refused"
            }
            Sent::Uncertain { reason } => {
                self.store.part_result(&d.action, Step::Uncertain { part, reason: Private::new(reason) }, at)?;
                "uncertain"
            }
            Sent::NotSent { wait } => {
                self.store.part_not_sent(&d.action, part, at)?;
                // a second more for the parts of seconds not counted
                self.messenger_until = at.saturating_add(wait).saturating_add(1);
                "not_sent"
            }
        };
        report(Event::Part { action: d.action.clone(), part, result });
        Ok(result != "not_sent")
    }
}
