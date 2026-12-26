use super::*;
use crate::bridge::{AdmissionState, EventResult as E, ReportResult};

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// Tells the DAO what the store owes it. True if something went.
    pub async fn tell(&mut self, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let rid = self.store.bridge()?.rid;
        let due = self.store.due(now, &self.after)?;
        let mut went = false;

        for r in due.redemptions {
            if !self.poll(calls) { return Ok(went); }
            let (context, op) = (r.context.clone(), r.op.clone());
            let done = match self.dao.redeem(self.signed(&rid, r)?).await {
                Ok(state) => {
                    went |= state != AdmissionState::Pending;
                    self.store.redemption_answer(context.expose(), &op, state)
                }
                Err(b::Error::Refused(No::WrongGen { gen })) => self.store.wrong_gen(context.expose(), &op, gen),
                Err(b::Error::Refused(No::OpReused)) => self.store.op_reused(context.expose(), &op),
                Err(e) => {
                    item("redemption", e, report)?;
                    continue;
                }
            };
            soft(done, "redemption", report)?;
        }

        for c in due.contacts {
            if !self.poll(calls) { return Ok(went); }
            let (customer, at_ms) = (c.customer.clone(), c.at_ms);
            match self.dao.contact(self.signed(&rid, c)?).await {
                Ok(result) => went |= soft(self.store.contact_answer(&customer, at_ms, result), "contact", report)?.is_some(),
                Err(e) => item("contact", e, report)?,
            }
        }

        self.resting.retain(|_, until| *until > now);
        let mut events: Vec<_> = due.events.into_iter().filter(|e| !self.resting.contains_key(&e.customer)).collect();
        while !events.is_empty() {
            if !self.poll(calls) { return Ok(went); }
            let batch: Vec<_> = events.drain(..if self.single { 1 } else { events.len() }).collect();
            let ids: Vec<_> = batch.iter().map(|e| (e.customer.clone(), e.id())).collect();
            let mut signed = Vec::new();
            for e in batch {
                signed.push(self.signed(&rid, e)?);
            }
            let results = match self.dao.events(signed).await {
                Ok(results) if results.len() == ids.len() => results,
                Ok(_) => return Err(Halt::Dao(b::Error::MaybeSent)),
                Err(e) => {
                    let alone = ids.len() == 1;
                    item("event", e, report)?;
                    // the one the DAO does not take is found alone
                    if !alone { self.single = true; }
                    continue;
                }
            };
            if events.is_empty() { self.single = false; }
            let mut answers = Vec::new();
            for ((customer, id), result) in ids.into_iter().zip(results) {
                let rest = match result {
                    E::Stored | E::Duplicate | E::Conflict | E::TooLarge | E::StaleGeneration => None,
                    E::Limit { retry_after } => Some(now.saturating_add(retry_after)),
                    E::Held { until } => Some(until),
                    _ => Some(now + REST),
                };
                match rest {
                    Some(until) => { self.resting.insert(customer.clone(), until); }
                    None => went = true,
                }
                self.after.clone_from(&customer);
                answers.push((customer, id, result));
            }
            soft(self.store.event_answers(&answers), "event", report)?;
        }

        for r in due.reports {
            if !self.check(calls) { return Ok(went); }
            match self.dao.report(self.signed(&rid, r.clone())?).await {
                Ok(told) => {
                    went |= told.result != ReportResult::Unknown;
                    soft(self.store.report_answer(&r, told, now), "report", report)?;
                }
                Err(b::Error::Refused(no)) => {
                    went |= soft(self.store.report_refused(&r, &no, now), "report", report)?.unwrap_or(false);
                    if whole(&no) { return Err(Halt::Dao(b::Error::Refused(no))); }
                    report(Event::Stuck { what: "report", refusal: no });
                }
                Err(e) => return Err(Halt::Dao(e)),
            }
        }
        Ok(went)
    }
}
