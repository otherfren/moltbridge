use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::api::{Api, Doubt, Error};
use crate::flow::intake::{decide, WAITING_CAP};
use crate::net::Kind;
use crate::store::{self, IntakeResult, Store};

/// The most Telegram gives, and well below the store's replay window.
const LIMIT: u8 = 100;

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Length of one long poll.
    pub poll: Duration,
    /// First pause after a failure; doubles up to `longest`.
    pub first: Duration,
    pub longest: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Pace { poll: Duration::from_secs(45), first: Duration::from_secs(1), longest: Duration::from_secs(60) }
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
}

pub struct Poller {
    api: Arc<Api>,
    store: Arc<Store>,
    pace: Pace,
}

impl Poller {
    pub fn new(api: Arc<Api>, store: Arc<Store>, pace: Pace) -> Poller {
        Poller { api, store, pace }
    }

    /// Runs until `stop` is true or its sender is gone. Only the store ends it with an
    /// error; what Telegram does is reported and tried again.
    pub async fn run(&self, mut stop: watch::Receiver<bool>, mut report: impl FnMut(Event)) -> Result<(), store::Error> {
        let mut limit = LIMIT;
        let mut failures = 0;
        loop {
            // read back every time: only what is committed can be confirmed
            let offset = self.store.offset()?;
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
                        Some(next) => {
                            failures = 0;
                            let result = self.store.commit_intake(next, &decide(batch.updates), WAITING_CAP)?;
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
                            failures = 0;
                            self.pace.first.saturating_sub(start.elapsed())
                        }
                    }
                }
            };
            if unless(&mut stop, tokio::time::sleep(pause)).await.is_none() {
                return Ok(());
            }
        }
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
