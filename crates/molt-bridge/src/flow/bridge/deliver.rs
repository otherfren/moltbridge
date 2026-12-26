use std::collections::HashSet;

use super::*;
use crate::bridge::{ActionView, DeliveryState as S, Step, Stop};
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
        let bot = self.store.bridge()?.row.bot;
        let mut went = false;
        let local = self.store.deliveries()?;
        let known: HashSet<_> = local.iter().map(|d| d.action.clone()).collect();
        self.seats.retain(|action, _| known.contains(action));

        for d in local {
            // what is owed is told first; a stopped reply waits for the DAO to call it ended
            if (d.owes && !d.stopped) || self.seats.get(&d.action).is_some_and(|(until, _)| *until > now) { continue; }
            if !calls.check() { return Ok(went); }
            let v = match self.dao.action(&d.action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => continue,
                Err(e) => return Err(Halt::Dao(e)),
            };
            if soft(self.store.delivery_results(&v, now), "action", report)?.is_none() { continue; }
            self.waits(&v, now);
            let Some(d) = self.store.deliveries()?.into_iter().find(|s| s.action == v.action) else {
                went = true;
                continue;
            };
            went |= self.step(&d, &v, now, report).await?;
        }

        let mut after = None;
        let mut fresh = Vec::new();
        while calls.poll() {
            let page = self.dao.actions(&bot, after.as_deref()).await.map_err(Halt::Dao)?;
            fresh.extend(page.rows.into_iter().filter(|r| !known.contains(&r.action)
                && matches!((r.state, r.stop), (S::Waiting, None) | (S::Begun | S::Uncertain, _))));
            match page.next {
                Some(next) if after.as_ref().is_none_or(|a| next > *a) => after = Some(next),
                Some(_) => {
                    report(Event::Odd { what: "actions", why: "page repeats" });
                    break;
                }
                None => break,
            }
        }
        for row in fresh {
            if !calls.check() { return Ok(went); }
            let v = match self.dao.action(&row.action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => continue,
                Err(e) => return Err(Halt::Dao(e)),
            };
            went |= soft(self.store.begin_delivery(&v, now), "action", report)?.is_some();
        }
        Ok(went)
    }

    fn waits(&mut self, v: &ActionView, now: u64) {
        if let Some(Stop::Seats { .. }) = v.stop {
            let pause = self.seats.get(&v.action).map_or(SEATS_FIRST, |(_, pause)| (pause * 2).min(SEATS_MAX));
            self.seats.insert(v.action.clone(), (now + pause, pause));
        } else {
            self.seats.remove(&v.action);
        }
    }

    /// `v` is the DAO's word of this moment: no part leaves on an older one.
    async fn step(&mut self, d: &Standing, v: &ActionView, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        if d.owes || d.stopped || d.idle || v.state != S::Begun { return Ok(false); }
        if d.complete {
            return Ok(soft(self.store.end_delivery(&d.action, Step::Done, now), "end", report)?.is_some());
        }
        let Some(part) = d.next.filter(|n| v.stop.is_none() && v.next == Some(*n) && self.messenger_until <= now) else {
            return Ok(false);
        };
        let Some((context, text)) = soft(self.store.send_part(v, part, now), "part", report)? else { return Ok(false) };
        let answers = v.answers.last().filter(|_| part == 0);
        let sent = self.messenger.send(context.expose(), text.expose(), answers.map(String::as_str)).await;
        let at = now;
        let result = match sent {
            Sent::Accepted { reference } => {
                self.store.part_result(&d.action, Step::Accepted { part, reference }, at)?;
                "accepted"
            }
            Sent::Refused { reason, left } => {
                self.store.part_result(&d.action, Step::Refused { part, reason: Private::new(reason) }, at)?;
                if left {
                    soft(self.store.end_delivery(&d.action, Step::CustomerLeft, at), "end", report)?;
                }
                "refused"
            }
            Sent::Uncertain { reason } => {
                self.store.part_result(&d.action, Step::Uncertain { part, reason: Private::new(reason) }, at)?;
                "uncertain"
            }
            Sent::NotSent { wait } => {
                self.store.part_not_sent(&d.action, part, at)?;
                self.messenger_until = now.saturating_add(wait);
                "not_sent"
            }
        };
        report(Event::Part { action: d.action.clone(), part, result });
        Ok(result != "not_sent")
    }
}
