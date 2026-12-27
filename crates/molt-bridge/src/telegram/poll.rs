use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::watch;

use super::api::{Api, Doubt, Error};
use super::inbound::inbound;
use super::types::{Content, Update};
use crate::bridge::Mark;
use crate::flow::intake::{decide, WAITING_CAP};
use crate::net::Kind;
use crate::store::{self, Cursor, IntakeResult, Store};

/// The most Telegram gives, and well below the store's replay window.
const LIMIT: u8 = 100;

/// After a week without updates the ids restart anywhere, and an old offset just above
/// them would make Telegram forget the new ones. Before that the offset is left out until
/// something arrives. That is safe: by then everything earlier is confirmed or expired,
/// and the store's replay window skips what is not. The week less a day, which the last
/// update may have been old when it came, and less an hour for a poll and the clocks.
const QUIET: Duration = Duration::from_secs((6 * 24 - 1) * 60 * 60);

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Length of one long poll.
    pub poll: Duration,
    /// First pause after a failure; doubles up to `longest`.
    pub first: Duration,
    pub longest: Duration,
    pub storage: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Pace {
            poll: Duration::from_secs(45), first: Duration::from_secs(1),
            longest: Duration::from_secs(60), storage: Duration::from_secs(10),
        }
    }
}

/// For the operator. Safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Stored. `unreadable` updates were skipped.
    Batch { received: usize, unreadable: usize, result: IntakeResult },
    Failed { error: Error, pause: Duration },
    /// The batch did not move the offset.
    Stuck { unreadable: usize, pause: Duration },
    /// Telegram answers again, with nothing new.
    Back,
}

pub struct Poller {
    api: Arc<Api>,
    store: Arc<Store>,
    pace: Pace,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl Poller {
    pub fn new(api: Arc<Api>, store: Arc<Store>, pace: Pace) -> Poller {
        let unix = || SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs() as i64);
        Poller { api, store, pace, clock: Box::new(unix) }
    }

    /// Unix seconds from elsewhere than the system.
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Poller {
        self.clock = Box::new(clock);
        self
    }

    /// Runs until `stop` is true or its sender is gone. Only the store ends it with an
    /// error; what Telegram does is reported and tried again.
    pub async fn run(
        &self, mut stop: watch::Receiver<bool>, room: impl Fn() -> bool, mut report: impl FnMut(Event),
    ) -> Result<(), store::Error> {
        let mut limit = LIMIT;
        let mut failures = 0;
        loop {
            if !room() {
                if unless(&mut stop, tokio::time::sleep(self.pace.storage)).await.is_none() {
                    return Ok(());
                }
                continue;
            }
            // read back every time: only what is committed can be confirmed
            let bridge = self.store.is_bridge();
            let cursor = if bridge {
                match self.store.mark()? {
                    Some(Mark::Telegram { offset, received_at }) => Some(Cursor { offset, received_at }),
                    Some(Mark::Teams) => return Err(store::Error::Inconsistent),
                    None => None,
                }
            } else {
                self.store.cursor()?
            };
            let fresh = |c: &Cursor| (self.clock)().abs_diff(c.received_at) <= QUIET.as_secs();
            let offset = cursor.filter(fresh).map(|c| c.offset);
            let start = Instant::now();
            let poll = self.api.get_updates(offset, limit, self.pace.poll);
            let Some(polled) = unless(&mut stop, poll).await else { return Ok(()) };
            let pause = match polled {
                Err(error) => {
                    failures += 1;
                    let pause = self.after(&error, failures, &mut limit);
                    report(Event::Failed { error, pause });
                    pause
                }
                Ok(batch) => {
                    let (received, unreadable) = (batch.updates.len() + batch.unreadable, batch.unreadable);
                    limit = limit.saturating_mul(2).min(LIMIT);
                    match batch.next_offset {
                        Some(_) if !room() => self.pace.storage,
                        Some(next) => {
                            failures = 0;
                            let cursor = Cursor { offset: next, received_at: (self.clock)() };
                            let result = if bridge {
                                self.bridge_intake(cursor, batch.updates)?
                            } else {
                                self.store.commit_intake(cursor, &decide(batch.updates), WAITING_CAP)?
                            };
                            report(Event::Batch { received, unreadable, result });
                            if offset == Some(next) { self.pace.first } else { Duration::ZERO }
                        }
                        None if received > 0 => {
                            failures += 1;
                            let pause = self.backoff(failures);
                            report(Event::Stuck { unreadable, pause });
                            pause
                        }
                        // a long poll that did not wait
                        None => {
                            if failures > 0 { report(Event::Back); }
                            failures = 0;
                            self.pace.first.saturating_sub(start.elapsed())
                        }
                    }
                }
            };
            let rest = async {
                tokio::select! {
                    () = tokio::time::sleep(pause) => {}
                    () = self.api.renewed() => {}
                }
            };
            if unless(&mut stop, rest).await.is_none() {
                return Ok(());
            }
        }
    }

    fn bridge_intake(&self, cursor: Cursor, updates: Vec<Update>) -> Result<IntakeResult, store::Error> {
        let reply = |u: &Update| matches!(&u.content, Content::Message(m) | Content::Edited(m) if m.reply_to_bot);
        let to_bot: Vec<_> = updates.iter().filter(|u| reply(u)).map(|u| u.id).collect();
        let under: Vec<_> = updates.iter().filter_map(|u| match &u.content {
            Content::Message(m) | Content::Edited(m) => Some((u.id, m.file.clone()?)),
            _ => None,
        }).collect();
        let steps = inbound(&decide(updates), &to_bot, &under, cursor.received_at).ok_or(store::Error::Illegal("step of two chats"))?;
        let mark = Mark::Telegram { offset: cursor.offset, received_at: cursor.received_at };
        let (added, refused) = self.store.bridge_intake(mark, &steps)?;
        Ok(IntakeResult { added, refused, ..IntakeResult::default() })
    }

    fn after(&self, error: &Error, failures: u32, limit: &mut u8) -> Duration {
        let Error::MaybeSent(Doubt::Net(e)) = error else {
            return match error {
                Error::RetryAfter(told) => (*told).max(self.pace.first),
                Error::BadToken => self.pace.longest,
                _ => self.backoff(failures),
            };
        };
        // a batch that is too large or too slow comes in smaller ones
        let smaller = *limit > 1 && matches!(e.kind, Kind::TooLarge | Kind::Deadline);
        if smaller {
            *limit /= 2;
        }
        if smaller && e.kind == Kind::TooLarge { Duration::ZERO } else { self.backoff(failures) }
    }

    fn backoff(&self, failures: u32) -> Duration {
        self.pace.first.saturating_mul(1 << (failures - 1).min(16)).min(self.pace.longest)
    }
}

/// `None` once `stop` is true or has no sender; the work is then dropped.
async fn unless<T>(stop: &mut watch::Receiver<bool>, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => None,
        done = work => Some(done),
    }
}
