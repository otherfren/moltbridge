use std::collections::{HashSet, VecDeque};

use super::*;
use crate::bridge::{AdmissionState, EventResult as E, ReportResult};
use crate::store::mode::Standing;

/// What a call is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Reports,
    UnderWay,
    Fresh,
    List,
    Admissions,
    Contacts,
    Messages,
}

/// The kinds each of the DAO's two budgets goes round. A kind gives up its turn only when it has nothing.
const CHECKS: [Kind; 3] = [Kind::Reports, Kind::UnderWay, Kind::Fresh];
const POLLS: [Kind; 4] = [Kind::List, Kind::Admissions, Kind::Contacts, Kind::Messages];

/// What a round found to do when it began.
struct Work {
    rid: String,
    bot: String,
    reports: VecDeque<b::Report>,
    events: Vec<b::Event>,
    redemptions: VecDeque<b::Redemption>,
    contacts: VecDeque<b::Contact>,
    /// Customers' files to bring before their events.
    bring: VecDeque<crate::store::mode::Bring>,
    /// Replies under way this round looked at.
    seen: HashSet<String>,
    /// The list of replies is not at its end.
    list: bool,
    started: std::time::Instant,
}

fn digest(bytes: &[u8]) -> String {
    use sha2::Digest;
    crate::store::hex(&sha2::Sha256::digest(bytes))
}

/// The largest source the messenger says is within `max`; where it says so of none, the largest it gave no size of.
pub(super) fn choose(sources: &[(crate::store::Private, Option<u64>)], max: u64) -> Option<(usize, &(crate::store::Private, Option<u64>))> {
    let all = || sources.iter().enumerate().rev();
    all().find(|(_, (_, size))| size.is_some_and(|n| n <= max)).or_else(|| all().find(|(_, (_, size))| size.is_none()))
}

fn contact_key(customer: &str) -> String {
    format!("contact {customer}")
}

fn events_key(customer: &str) -> String {
    format!("events {customer}")
}

fn upload_key(customer: &str) -> String {
    format!("upload {customer}")
}

fn report_key(action: &str) -> String {
    format!("report {action}")
}

impl<D: Dao, M: Connector> Rounds<'_, D, M> {
    /// Tells the DAO what the store owes it and carries every reply one step on. True if something went.
    pub async fn round(&mut self, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        if self.replaced { self.store.drop_waiting()?; }
        let here = self.store.bridge()?;
        // an invitation may be newer than the list a start met: one look at the list, out of the polls
        if !self.former && here.starts().0 > 0 && now >= self.early && self.poll(calls) {
            // a quarter of the polls that come in, as the look at bot and customers
            let polls = u64::from(self.told.unwrap_or(run::UNTOLD).polls_per_min.max(1));
            self.early = now.saturating_add(EARLY.max(320_u64.div_ceil(polls)));
            self.bot(&here, report).await?;
        }
        self.looks.retain(|_, (until, _)| *until + LOOK_MAX > now);
        self.odd.retain(|_, (until, _)| *until + b::WAIT_MAX > now);
        // what the DAO takes of a customer is the key's, and the key may be another by now
        if self.store.files_max().is_none() { self.files_max = None; }
        let over: Vec<_> = self.resting.iter().filter(|(_, (until, _))| *until <= now).map(|(c, _)| c.clone()).collect();
        for customer in over {
            self.resting.remove(&customer);
            self.store.rests(&customer, None);
        }
        // a kept file waits for one part of one reply the store still has
        if let Some(k) = &self.kept {
            if !self.store.deliveries()?.iter().any(|d| d.action == k.action && d.next == Some(k.part)) { self.kept = None; }
        }
        let mut due = self.store.due_without(now, &self.after, |customer| self.resting.contains_key(customer))?;
        let reports = due.reports.into_iter().filter(|r| !self.rests(&report_key(&r.action), now)).collect();
        let mut w = Work {
            rid: here.rid, bot: here.row.bot, events: Vec::new(),
            reports: self.in_turn(reports, |r| r.action.as_str(), Kind::Reports),
            redemptions: VecDeque::new(), contacts: VecDeque::new(), bring: VecDeque::new(), seen: HashSet::new(), list: true,
            started: std::time::Instant::now(),
        };
        if !self.former {
            w.events = due.events;
            // one a round: each may take minutes, and all else waits that long
            due.bring.sort_by(|x, y| x.customer.cmp(&y.customer));
            let from = due.bring.partition_point(|x| x.customer <= self.brought);
            due.bring.rotate_left(from);
            w.bring = due.bring.into_iter().take(1).collect();
            self.wanted = !w.bring.is_empty();
            let waiting = due.redemptions.into_iter().filter(|r| !self.rests(&r.op, now)).collect();
            w.redemptions = self.in_turn(waiting, |r| r.op.as_str(), Kind::Admissions);
            let waiting = due.contacts.into_iter().filter(|c| !self.rests(&contact_key(&c.customer), now)).collect();
            w.contacts = self.in_turn(waiting, |c| c.customer.as_str(), Kind::Contacts);
        }
        let mut went = false;
        let mut met = false;
        // asked before the list takes the poll, or a small budget never comes to it
        if !w.bring.is_empty() { self.files_max(calls).await?; }
        loop {
            let mut called = false;
            for checks in [true, false] {
                let ring: &[Kind] = if checks { &CHECKS } else { &POLLS };
                let from = if checks { self.turns.0 } else { self.turns.1 };
                let mut next = None;
                for i in (0..ring.len()).map(|i| (from + i) % ring.len()) {
                    if self.has(ring[i], &w, now)? {
                        next = Some(i);
                        break;
                    }
                }
                let Some(i) = next else { continue };
                if !(if checks { self.check(calls) } else { self.poll(calls) }) { continue; }
                *(if checks { &mut self.turns.0 } else { &mut self.turns.1 }) = i + 1;
                called = true;
                let done = self.one(ring[i], &mut w, now, calls, report).await;
                went |= if ring[i] == Kind::List { done? } else { self.aside(done, &mut met, report)? };
            }
            // files come in beside the two rings, on their own budget
            if !w.bring.is_empty() && !self.stopping.get() && !self.former && self.kept.is_none() {
                let (polls, files) = (calls.polls, calls.files);
                if calls.files > 0 { self.replied = false; }
                let done = self.bring(&mut w, now, calls, report).await;
                self.wanted = !w.bring.is_empty();
                went |= self.aside(done, &mut met, report)?;
                called |= (polls, files) != (calls.polls, calls.files);
            }
            if !called { return Ok(went); }
        }
    }

    /// One answer a round that does not read is that thing's own, which rests by now: the others still have their
    /// turn, as the look at the DAO before the next round may take every call of a small budget. A second one, one
    /// that names a wait, or a fault of the door itself ends the round.
    fn aside(&self, done: Result<bool, Halt>, met: &mut bool, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        match done {
            Err(Halt::Dao(b::Error::Refused(No::Other { status: 500.. }))) => done,
            Err(Halt::Dao(e)) if unclear(&e) && self.dao.rest().is_none() && !std::mem::replace(met, true) => {
                report(Event::Odd { what: "answer", why: "not understood, asked again later" });
                Ok(false)
            }
            done => done,
        }
    }

    /// The most bytes of a customer's file to bring. `None` when the DAO could not be asked now.
    async fn files_max(&mut self, calls: &mut Calls) -> Result<Option<u64>, Halt> {
        if let Some((max, _)) = self.files_max.filter(|(_, at)| at.elapsed().as_secs() < FILES_MAX_AGE) {
            return Ok(Some(max));
        }
        if !self.poll(calls) { return Ok(None); }
        let key = self.store.key_count();
        match self.dao.files_max().await {
            // an answer for a key that was replaced meanwhile says nothing of the new one
            Ok(_) if key != self.store.key_count() => Ok(None),
            Ok(max) => Ok(Some(self.heard_files_max(max))),
            // a node that does not know the call: no file is brought, and all else goes on
            Err(b::Error::Refused(no)) if !whole(&no) => Ok(None),
            Err(e) => Err(Halt::Dao(e)),
        }
    }

    pub(super) fn heard_files_max(&mut self, max: u64) -> u64 {
        let max = max.min(b::FILE_IN_MAX);
        self.files_max = Some((max, std::time::Instant::now()));
        self.store.set_files_max(max);
        max
    }

    /// One customer's file from the messenger to the DAO, so that its event can name it.
    async fn bring(&mut self, w: &mut Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let Some(max) = self.files_max(calls).await? else { return Ok(false) };
        let Some(x) = w.bring.front() else { return Ok(false) };
        if calls.files > 0 { self.brought.clone_from(&x.customer); }
        let source = match &x.was {
            Some((i, _)) => x.file.sources.get(*i).map(|s| (*i, s)),
            None => choose(&x.file.sources, max),
        };
        let never = match source {
            None => Some("too large"),
            Some((i, (reference, _))) => {
                if !self.file(calls) { return Ok(false); }
                let stopping = self.stopping.clone();
                let got = self.messenger.fetch(reference.expose(), max, &|| stopping.get()).await;
                // only the call under way ends after a stop
                if self.stopping.get() { return Ok(false); }
                let now = now.saturating_add(w.started.elapsed().as_secs());
                let got = match got {
                    // the event's bytes were fixed when the file was first brought
                    Got::Bytes(bytes) if x.was.as_ref().is_some_and(|(_, was)| *was != digest(&bytes)) => Got::NotNow { wait: REST },
                    got => got,
                };
                match got {
                    Got::Bytes(bytes) if bytes.is_empty() => Some("refused"),
                    Got::Bytes(bytes) if bytes.len() as u64 > max => Some("too large"),
                    Got::Bytes(bytes) => {
                        let file = b::File {
                            name: x.file.name.clone(), mime: x.file.mime.clone(), size: bytes.len() as u64, sha256: digest(&bytes),
                        };
                        let told = self.dao.upload(bytes).await;
                        match self.heard(&upload_key(&x.customer), told, now) {
                            Ok(()) => {
                                soft(self.store.event_file(&x.customer, &x.event, file, i), "file", report)?;
                                w.bring.pop_front();
                                return Ok(true);
                            }
                            Err(b::Error::Refused(No::TooLarge)) => {
                                // the DAO takes less than it said: asked anew before the next file
                                self.files_max = None;
                                Some("too large")
                            }
                            Err(b::Error::Refused(No::Malformed { .. })) => Some("refused"),
                            Err(e) => {
                                let (customer, event) = (x.customer.clone(), x.event.clone());
                                w.bring.pop_front();
                                let until = self.odd.get(&upload_key(&customer)).map_or(now + REST, |(until, _)| *until);
                                self.rest(&customer, until, "wait");
                                item("file", &event, e, report)?;
                                return Ok(false);
                            }
                        }
                    }
                    Got::Never(why) => Some(why),
                    Got::NotNow { wait } => {
                        let Some(x) = w.bring.pop_front() else { return Ok(false) };
                        if soft(self.store.event_file_failed(&x.customer, &x.event), "file", report)? == Some(true) {
                            report(Event::Odd { what: "file", why: "gone" });
                            return Ok(true);
                        }
                        self.rest(&x.customer, now.saturating_add(wait.max(1)), "wait");
                        return Ok(false);
                    }
                }
            }
        };
        let Some(x) = w.bring.pop_front() else { return Ok(false) };
        let Some(why) = never else { return Ok(false) };
        // Keep operator detail out of the DAO's fixed omission vocabulary.
        let reason = match why {
            "too large" => "too_large",
            "gone" => "gone",
            _ => "refused",
        };
        soft(self.store.event_file_left(&x.customer, &x.event, reason), "file", report)?;
        report(Event::Odd { what: "file", why });
        Ok(true)
    }

    /// In the order of their ids, beginning behind the one served last.
    fn in_turn<T>(&self, mut items: Vec<T>, id: impl Fn(&T) -> &str, kind: Kind) -> VecDeque<T> {
        items.sort_by(|x, y| id(x).cmp(id(y)));
        let from = self.served.get(&kind).map_or(0, |last| items.partition_point(|x| id(x) <= last.as_str()));
        let mut items = VecDeque::from(items);
        items.rotate_left(from);
        items
    }

    fn has(&self, kind: Kind, w: &Work, now: u64) -> Result<bool, Halt> {
        // a machine the DAO no longer names only reports
        if self.former && kind != Kind::Reports { return Ok(false); }
        Ok(match kind {
            Kind::Reports => !w.reports.is_empty(),
            Kind::UnderWay => self.under_way(w, now)?.is_some(),
            Kind::Fresh => self.fresh.iter().any(|action| !self.rests(action, now)),
            Kind::List => w.list,
            Kind::Admissions => !w.redemptions.is_empty(),
            Kind::Contacts => !w.contacts.is_empty(),
            Kind::Messages => !w.events.is_empty(),
        })
    }

    /// The reply to look at next: what is owed is told first, and a stopped reply waits for the DAO to call it ended.
    fn under_way(&self, w: &Work, now: u64) -> Result<Option<Standing>, Halt> {
        let local = self.store.deliveries()?.into_iter().filter(|d| {
            let waits = (d.owes && !d.stopped) || (d.next.is_some() && (self.messenger_until > now || resting(d, now)));
            !waits && !w.seen.contains(&d.action) && !self.rests(&d.action, now)
        });
        let mut local: Vec<_> = local.collect();
        // a file kept for its look has that look first, or two replies would take it from each other for ever
        if let Some(i) = self.kept.as_ref().and_then(|k| local.iter().position(|d| d.action == k.action)) {
            return Ok(Some(local.swap_remove(i)));
        }
        Ok(self.in_turn(local, |d| d.action.as_str(), Kind::UnderWay).pop_front())
    }

    async fn one(
        &mut self, kind: Kind, w: &mut Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
    ) -> Result<bool, Halt> {
        match kind {
            Kind::Reports => match w.reports.pop_front() {
                Some(r) => self.report(&w.rid, r, now, report).await,
                None => Ok(false),
            },
            Kind::UnderWay => self.look(w, now, calls, report).await,
            Kind::Fresh => self.begin(w, now, calls, report).await,
            Kind::List => self.page(w, report).await,
            Kind::Admissions => match w.redemptions.pop_front() {
                Some(r) => self.redeem(&w.rid, r, now, report).await,
                None => Ok(false),
            },
            Kind::Contacts => match w.contacts.pop_front() {
                Some(c) => self.contact(&w.rid, c, now, report).await,
                None => Ok(false),
            },
            Kind::Messages => self.messages(w, now, report).await,
        }
    }

    async fn report(&mut self, rid: &str, r: b::Report, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        self.served.insert(Kind::Reports, r.action.clone());
        let told = self.dao.report(self.signed(rid, r.clone())?).await;
        match self.heard(&report_key(&r.action), told, now) {
            Ok(told) => {
                let went = told.result != ReportResult::Unknown;
                soft(self.store.report_answer(&r, told, now), "report", report)?;
                Ok(went)
            }
            Err(b::Error::Refused(no)) => {
                let went = soft(self.store.report_refused(&r, &no, now), "report", report)?.unwrap_or(false);
                // what this machine did is told as long as the DAO hears it, and no longer
                if self.former && no == No::InvalidKey { return Err(Halt::Former); }
                if self.former && matches!(no, No::NotYourBot | No::Machine) {
                    soft(self.store.report_unheard(&r), "report", report)?;
                    report(Event::Stuck { what: "report", id: r.action.clone(), refusal: no });
                    return Ok(true);
                }
                if whole(&no) { return Err(Halt::Dao(b::Error::Refused(no))); }
                report(Event::Stuck { what: "report", id: r.action.clone(), refusal: no });
                Ok(went)
            }
            Err(e) => Err(Halt::Dao(e)),
        }
    }

    /// One batch of messages, or one message after the DAO refused a batch.
    async fn messages(&mut self, w: &mut Work, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let batch: Vec<_> = w.events.drain(..if self.single { 1 } else { w.events.len() }).collect();
        let ids: Vec<_> = batch.iter().map(|e| (e.customer.clone(), e.id())).collect();
        let mut signed = Vec::new();
        for e in batch {
            signed.push(self.signed(&w.rid, e)?);
        }
        let told = self.dao.events(signed).await;
        let mut told = told.and_then(|r| if r.len() == ids.len() { Ok(r) } else { Err(b::Error::MaybeSent) });
        if let [(customer, _)] = &ids[..] { told = self.heard(&events_key(customer), told, now); }
        let results = match told {
            Ok(results) => results,
            Err(e) => {
                let alone = ids.len() == 1;
                let theirs = unclear(&e) || matches!(&e, b::Error::Refused(no) if !whole(no));
                if theirs && alone {
                    // one that is refused alone rests, so that it does not hold up the others
                    let until = self.odd.get(&events_key(&ids[0].0)).map_or(now + REST, |(until, _)| *until);
                    self.rest(&ids[0].0, until, "wait");
                    self.after.clone_from(&ids[0].0);
                    if w.events.is_empty() { self.single = false; }
                } else if theirs {
                    // the one the DAO does not take is found alone
                    self.single = true;
                }
                item("event", if alone { &ids[0].1 } else { "" }, e, report)?;
                return Ok(false);
            }
        };
        if w.events.is_empty() { self.single = false; }
        // a file before this call may have taken long
        let now = now.saturating_add(w.started.elapsed().as_secs());
        let mut went = false;
        let mut answers = Vec::new();
        for ((customer, id), result) in ids.into_iter().zip(results) {
            self.odd.remove(&events_key(&customer));
            let rest = match result {
                E::Stored | E::Duplicate | E::Conflict | E::TooLarge | E::StaleGeneration => None,
                E::Limit { retry_after } => Some((now.saturating_add(retry_after.min(b::WAIT_MAX)), "limit")),
                E::Held { until } => Some((until.min(now.saturating_add(b::WAIT_MAX)), "held")),
                _ => Some((now + REST, "wait")),
            };
            match rest {
                Some((until, why)) => self.rest(&customer, until, why),
                None => went = true,
            }
            self.after.clone_from(&customer);
            answers.push((customer, id, result));
        }
        soft(self.store.event_answers(&answers), "event", report)?;
        Ok(went)
    }

    async fn redeem(&mut self, rid: &str, r: b::Redemption, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let (context, op) = (r.context.clone(), r.op.clone());
        self.served.insert(Kind::Admissions, op.clone());
        let mut went = false;
        let told = self.dao.redeem(self.signed(rid, r)?).await;
        let done = match self.heard(&op, told, now) {
            Ok(state) => {
                // one the members have not decided is asked about ever more rarely
                self.looked(&op, state != AdmissionState::Pending, now);
                went = state != AdmissionState::Pending;
                self.store.redemption_answer(context.expose(), &op, state)
            }
            Err(b::Error::Refused(No::WrongGen { gen })) => self.store.wrong_gen(context.expose(), &op, gen),
            Err(b::Error::Refused(No::OpReused)) => self.store.op_reused(context.expose(), &op),
            Err(e) => {
                item("redemption", &op, e, report)?;
                self.looked(&op, false, now);
                return Ok(false);
            }
        };
        soft(done, "redemption", report)?;
        Ok(went)
    }

    async fn contact(&mut self, rid: &str, c: b::Contact, now: u64, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let (customer, at_ms) = (c.customer.clone(), c.at_ms);
        self.served.insert(Kind::Contacts, customer.clone());
        let told = self.dao.contact(self.signed(rid, c)?).await;
        match self.heard(&contact_key(&customer), told, now) {
            Ok(result) => {
                let taken = soft(self.store.contact_answer(&customer, at_ms, result), "contact", report)?.is_some();
                if !taken { self.looked(&contact_key(&customer), false, now); }
                Ok(taken)
            }
            Err(e) => {
                item("contact", &customer, e, report)?;
                self.looked(&contact_key(&customer), false, now);
                Ok(false)
            }
        }
    }

    /// One page of the list: what it names waits in `fresh` until it was looked at.
    async fn page(&mut self, w: &mut Work, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        use crate::bridge::DeliveryState as S;
        let page = match self.dao.actions(&w.bot, self.actions.after.as_deref()).await {
            Ok(page) => page,
            Err(e) => {
                self.actions = Paging::default();
                self.listed.clear();
                return Err(Halt::Dao(e));
            }
        };
        let known: HashSet<_> = self.store.deliveries()?.into_iter().map(|d| d.action).chain(self.store.said_ended_known()).collect();
        for r in page.rows {
            if matches!((r.state, r.stop), (S::Waiting, None) | (S::Begun | S::Uncertain, _))
                && !known.contains(&r.action) && !self.fresh.contains(&r.action)
            {
                self.fresh.push_back(r.action.clone());
            }
            self.store.held_seen(&r);
            // whatever its state: what the list names keeps its place
            self.listed.insert(r.action);
        }
        let whole = page.next.is_none();
        if !self.actions.on(page.next, "actions", report) {
            // what the whole list no longer names waits for no look
            if whole {
                self.fresh.retain(|action| self.listed.contains(action));
                self.had.retain(|action, _| self.listed.contains(action));
                self.kept = self.kept.take().filter(|k| self.listed.contains(&k.action));
                self.store.said_ended_listed(&self.listed);
                self.store.held_listed(&self.listed);
            }
            self.listed.clear();
            self.actions = Paging::default();
            w.list = false;
        }
        Ok(false)
    }

    /// The look at a reply under way, and its next step.
    async fn look(&mut self, w: &mut Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let Some(d) = self.under_way(w, now)? else { return Ok(false) };
        w.seen.insert(d.action.clone());
        self.served.insert(Kind::UnderWay, d.action.clone());
        let went = self.carry(&d, w, now, calls, report).await;
        if let Err(Halt::Dao(e)) = &went {
            // nor does the file kept for it hold up the files of others
            if unclear(e) { self.unkeep(&d.action); }
        }
        went
    }

    async fn carry(
        &mut self, d: &Standing, w: &Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
    ) -> Result<bool, Halt> {
        let looked = std::time::Instant::now();
        let told = self.dao.action(&d.action).await;
        let v = match self.heard(&d.action, told, now) {
            Ok(v) => v,
            Err(b::Error::Refused(No::NotFound)) => {
                self.unkeep(&d.action);
                self.looked(&d.action, false, now);
                return Ok(false);
            }
            Err(e) => return Err(Halt::Dao(e)),
        };
        if self.other_machine(&v, report)? { return Ok(false); }
        let taken = soft(self.store.delivery_results(&v, now), "action", report)?.is_some();
        let moved = match self.store.deliveries()?.into_iter().find(|s| s.action == v.action) {
            Some(d) if taken => self.step(&d, &v, looked, now.saturating_add(w.started.elapsed().as_secs()), calls, report).await?,
            Some(_) => {
                self.unkeep(&v.action);
                false
            }
            None => true,
        };
        self.looked(&v.action, moved, now);
        Ok(moved)
    }

    /// The first look at a reply the list named. It leaves the queue only when the DAO answered; after a look
    /// that failed it is the last there.
    async fn begin(&mut self, w: &mut Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event)) -> Result<bool, Halt> {
        let Some(i) = self.fresh.iter().position(|action| !self.rests(action, now)) else { return Ok(false) };
        let action = self.fresh[i].clone();
        let begun = self.first(&action, w, now, calls, report).await;
        if let Err(Halt::Dao(_)) = &begun {
            self.fresh.retain(|a| *a != action);
            self.fresh.push_back(action);
        }
        begun
    }

    async fn first(
        &mut self, action: &str, w: &mut Work, now: u64, calls: &mut Calls, report: &mut impl FnMut(Event),
    ) -> Result<bool, Halt> {
        let told = self.dao.action(action).await;
        let v = match self.heard(action, told, now) {
            Ok(v) => Some(v),
            Err(b::Error::Refused(No::NotFound)) => None,
            Err(e) => return Err(Halt::Dao(e)),
        };
        self.fresh.retain(|a| a != action);
        w.seen.insert(action.into());
        let Some(v) = v else {
            self.had.remove(action);
            self.looked(action, false, now);
            return Ok(false);
        };
        if self.other_machine(&v, report)? { return Ok(false); }
        if Store::said_ended(&v) {
            // an earlier machine called it ended: shown to the operator, whose word alone ends it
            self.store.said_ended_seen(&v);
            report(Event::Odd { what: "action", why: "an earlier machine said it ended" });
            self.looked(&v.action, false, now);
            return Ok(false);
        }
        let waiting = v.state == crate::bridge::DeliveryState::Waiting && v.stop.is_none();
        let may = if waiting { self.may(&v, report)? } else { Ok(()) };
        if matches!(may, Err(NoSend::Wait(_) | NoSend::Soon)) {
            // nothing begins until that is put right or known
            self.fresh.push_back(v.action.clone());
            self.looked(&v.action, false, now);
            return Ok(false);
        }
        // nothing begins whose files cannot be had: each is fetched once and dropped, and fetched again at its turn.
        // One that is at fault itself begins without, and is refused at its turn, or the members would not read why
        if waiting && may.is_ok() && self.messenger.no_files().is_none() && !(self.whole && deliver::too_large(&v)) {
            let from = self.had.get(&v.action).copied().unwrap_or(0);
            for (i, f) in v.files.iter().enumerate().skip(from) {
                if matches!(self.fetch(&v.action, f, now, calls, report).await?, deliver::Fetched::NotNow | deliver::Fetched::NoCall) {
                    self.fresh.push_back(v.action.clone());
                    self.looked(&v.action, i > from, now);
                    return Ok(i > from);
                }
                self.had.insert(v.action.clone(), i + 1);
            }
        }
        self.had.remove(&v.action);
        let begun = soft(self.store.begin_delivery(&v, now), "action", report)?.is_some();
        self.looked(&v.action, begun, now);
        Ok(begun)
    }
}

/// The reply rests on its own. A time further off than any pause is left from a clock that was set back.
pub(crate) fn resting(d: &Standing, now: u64) -> bool {
    d.later > now && d.later - now <= b::WAIT_MAX
}
