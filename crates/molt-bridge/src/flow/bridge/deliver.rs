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
        let bot = self.store.bridge()?.row.bot;
        let mut went = false;
        let local = self.store.deliveries()?;
        let known: HashSet<_> = local.iter().map(|d| d.action.clone()).collect();
        self.looks.retain(|_, (until, _)| *until + LOOK_MAX > now);

        for d in local {
            // what is owed is told first; a stopped reply waits for the DAO to call it ended
            if (d.owes && !d.stopped) || self.rests(&d.action, now) || (d.next.is_some() && self.messenger_until > now) {
                continue;
            }
            if !self.check(calls) { return Ok(went); }
            let v = match self.dao.action(&d.action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => continue,
                Err(e) => return Err(Halt::Dao(e)),
            };
            let taken = soft(self.store.delivery_results(&v, now), "action", report)?.is_some();
            let moved = match self.store.deliveries()?.into_iter().find(|s| s.action == v.action) {
                Some(d) if taken => self.step(&d, &v, now, report).await?,
                Some(_) => false,
                None => true,
            };
            self.looked(&v.action, moved, now);
            went |= moved;
        }

        let mut after = None;
        let mut fresh = Vec::new();
        while self.poll(calls) {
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
            if self.rests(&row.action, now) { continue; }
            if !self.check(calls) { return Ok(went); }
            let v = match self.dao.action(&row.action).await {
                Ok(v) => v,
                Err(b::Error::Refused(No::NotFound)) => continue,
                Err(e) => return Err(Halt::Dao(e)),
            };
            let begun = soft(self.store.begin_delivery(&v, now), "action", report)?.is_some();
            self.looked(&v.action, begun, now);
            went |= begun;
        }
        Ok(went)
    }

    fn rests(&self, action: &str, now: u64) -> bool {
        self.looks.get(action).is_some_and(|(until, _)| *until > now)
    }

    /// A reply that did not move is looked at again after a pause that doubles.
    fn looked(&mut self, action: &str, moved: bool, now: u64) {
        if moved {
            self.looks.remove(action);
        } else {
            let pause = self.looks.get(action).map_or(LOOK_FIRST, |(_, pause)| (pause * 2).min(LOOK_MAX));
            self.looks.insert(action.into(), (now + pause, pause));
        }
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
