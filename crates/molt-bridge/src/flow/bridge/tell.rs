use super::*;
use crate::bridge::{AdmissionState, EventResult as E, ReportResult};

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// Tells the DAO what the store owes it. True if something went.
    pub async fn tell(&mut self, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let rid = self.store.bridge()?.rid;
        let due = self.store.due(now, &self.after)?;
        let mut went = false;

        self.looks.retain(|_, (until, _)| *until + LOOK_MAX > now);
        self.odd = !self.odd;
        self.fill(calls);
        // the look at the replies keeps one poll; a single one goes to each side in turn
        let keep = u32::from(calls.polls > 1 || self.odd);

        // reports first: they are counted apart, and nothing else may keep them back
        for r in due.reports {
            if !self.check(calls) { break; }
            match self.dao.report(self.signed(&rid, r.clone())?).await {
                Ok(told) => {
                    went |= told.result != ReportResult::Unknown;
                    soft(self.store.report_answer(&r, told, now), "report", report)?;
                }
                Err(b::Error::Refused(no)) => {
                    went |= soft(self.store.report_refused(&r, &no, now), "report", report)?.unwrap_or(false);
                    if whole(&no) { return Err(Halt::Dao(b::Error::Refused(no))); }
                    report(Event::Stuck { what: "report", id: r.action.clone(), refusal: no });
                }
                Err(e) => return Err(Halt::Dao(e)),
            }
        }

        if self.former { return Ok(went); }
        self.resting.retain(|_, until| *until > now);
        let mut events: Vec<_> = due.events.into_iter().filter(|e| !self.resting.contains_key(&e.customer)).collect();
        while !events.is_empty() {
            if calls.polls <= keep || !self.poll(calls) { break; }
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
                    item("event", if alone { &ids[0].1 } else { "" }, e, report)?;
                    // one that is refused alone rests, so that it does not hold up the others
                    if alone { self.resting.insert(ids[0].0.clone(), now + REST); }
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


        // admissions and contacts take at most half of the polls left: the look at the replies comes after them
        let mut share = calls.polls.saturating_sub(keep).div_ceil(2);
        for r in due.redemptions {
            if self.rests(&r.op, now) { continue; }
            if share == 0 || !self.poll(calls) { break; }
            share -= 1;
            let (context, op) = (r.context.clone(), r.op.clone());
            let done = match self.dao.redeem(self.signed(&rid, r)?).await {
                Ok(state) => {
                    // one the members have not decided is asked about ever more rarely
                    self.looked(&op, state != AdmissionState::Pending, now);
                    went |= state != AdmissionState::Pending;
                    self.store.redemption_answer(context.expose(), &op, state)
                }
                Err(b::Error::Refused(No::WrongGen { gen })) => self.store.wrong_gen(context.expose(), &op, gen),
                Err(b::Error::Refused(No::OpReused)) => self.store.op_reused(context.expose(), &op),
                Err(e) => {
                    item("redemption", &op, e, report)?;
                    self.looked(&op, false, now);
                    continue;
                }
            };
            soft(done, "redemption", report)?;
        }

        for c in due.contacts {
            let key = format!("contact {}", c.customer);
            if self.rests(&key, now) { continue; }
            if share == 0 || !self.poll(calls) { break; }
            share -= 1;
            let (customer, at_ms) = (c.customer.clone(), c.at_ms);
            match self.dao.contact(self.signed(&rid, c)?).await {
                Ok(result) => went |= soft(self.store.contact_answer(&customer, at_ms, result), "contact", report)?.is_some(),
                Err(e) => {
                    item("contact", &customer, e, report)?;
                    self.looked(&key, false, now);
                }
            }
        }
        Ok(went)
    }
}
