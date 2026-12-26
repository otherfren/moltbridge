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
    /// The look before a part says whose bot it is now: under another machine nothing leaves and nothing begins.
    pub(super) fn other_machine(&mut self, v: &ActionView, report: &mut impl FnMut(Event)) -> bool {
        let own = self.key.public();
        if v.machine.as_ref().is_some_and(|named| named.as_deref() != Some(own.as_str())) {
            self.former = true;
            self.store.unlisted();
            report(Event::Odd { what: "bot", why: "another machine is named" });
        }
        self.former
    }

    /// `v` is the DAO's word of this moment: no part leaves on an older one.
    pub(super) async fn step(&mut self, d: &Standing, v: &ActionView, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        // a view without the beginning is no leave, for an end either
        if d.owes || d.stopped || d.idle || v.state != S::Begun || v.parts.is_none() { return Ok(false); }
        if d.complete {
            return Ok(soft(self.store.end_delivery(&d.action, Step::Done, now), "end", report)?.is_some());
        }
        let Some(part) = d.next.filter(|n| v.stop.is_none() && v.next == Some(*n) && self.messenger_until <= now
            && !self.stopping.get()) else {
            return Ok(false);
        };
        if d.file {
            // told for each file, so the members read why it did not arrive
            if soft(self.store.refuse_file(v, part, "files not supported", now), "part", report)?.is_none() { return Ok(false); }
            report(Event::Part { action: d.action.clone(), part, result: "refused" });
            return Ok(true);
        }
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
