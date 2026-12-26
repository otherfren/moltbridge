use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::*;
use crate::flow::unless;

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Between rounds that moved nothing.
    pub idle: Duration,
    /// Between looks at the bot's row and the customers.
    pub sync: Duration,
    /// First pause after a round that ended early; doubles up to `longest`.
    pub first: Duration,
    pub longest: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Pace {
            idle: Duration::from_secs(2), sync: Duration::from_secs(30),
            first: Duration::from_secs(1), longest: Duration::from_secs(60),
        }
    }
}

/// Calls allowed until the DAO names its budgets.
const UNTOLD: Budgets = Budgets { polls_per_min: 6, checks_per_min: 6 };

/// Calls saved up, at most half a minute's worth, so that a burst never passes the DAO's count.
struct Saved {
    calls: Calls,
    at: Instant,
    parts: (f64, f64),
}

impl Saved {
    fn fill(&mut self, b: Budgets, now: Instant) {
        let minutes = now.saturating_duration_since(self.at).as_secs_f64() / 60.0;
        self.at = now;
        let add = |have: &mut u32, part: &mut f64, per_min: u32| {
            *part += minutes * f64::from(per_min);
            let whole = part.floor();
            *part -= whole;
            *have = have.saturating_add(whole as u32).min((per_min / 2).max(1));
        };
        add(&mut self.calls.polls, &mut self.parts.0, b.polls_per_min);
        add(&mut self.calls.checks, &mut self.parts.1, b.checks_per_min);
    }
}

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// Runs until `stop` is true or its sender is gone. Only the store ends it with an error.
    pub async fn run(
        &mut self, mut stop: watch::Receiver<bool>, pace: Pace, clock: impl Fn() -> u64, mut report: impl FnMut(Event),
    ) -> Result<(), store::Error> {
        let mut budgets = UNTOLD;
        let start = Instant::now();
        let mut saved = Saved { calls: Calls { polls: 2, checks: 2 }, at: start, parts: (0.0, 0.0) };
        let mut synced: Option<Instant> = None;
        let mut failures = 0u32;
        loop {
            saved.fill(budgets, Instant::now());
            let stopping = self.stopping.clone();
            let ended = {
            let round = async {
                if synced.is_none_or(|at| at.elapsed() >= pace.sync) {
                    if let Some(told) = self.sync(&mut saved.calls, &mut report).await? {
                        if synced.is_none() {
                            // a bridge that starts made no call in the last minute
                            saved.calls = Calls { polls: told.polls_per_min / 2, checks: told.checks_per_min / 2 };
                        }
                        budgets = told;
                        synced = Some(Instant::now());
                    }
                }
                if synced.is_none() { return Ok(false); }
                let told = self.tell(clock(), &mut saved.calls, &mut report).await?;
                let went = self.deliver(clock(), &mut saved.calls, &mut report).await?;
                Ok::<_, Halt>(told || went)
            };
            // a part on its way is not cut off: the round is told to stop and ends by itself
            let mut round = std::pin::pin!(round);
            loop {
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop), if !stopping.get() => stopping.set(true),
                    ended = &mut round => break ended,
                }
            }
            };
            if stopping.get() { return ended.map(|_| ()).or_else(|halt| match halt {
                Halt::Store(e) => Err(e),
                _ => Ok(()),
            }); }
            let pause = match ended {
                Ok(went) => {
                    if failures > 0 { report(Event::Resumed); }
                    failures = 0;
                    // one poll every round: at most half the budget goes to rounds that find nothing
                    let least = Duration::from_secs_f64(120.0 / f64::from(budgets.polls_per_min.max(1)));
                    if went && saved.calls.polls > 0 && saved.calls.checks > 0 { Duration::ZERO } else { pace.idle.max(least) }
                }
                Err(Halt::Store(e)) => return Err(e),
                Err(halt) => {
                    failures += 1;
                    let pause = pace.first.saturating_mul(1 << (failures - 1).min(16)).min(pace.longest);
                    report(Event::Halted { why: halt.to_string(), pause });
                    pause
                }
            };
            if unless(&mut stop, tokio::time::sleep(pause)).await.is_none() { return Ok(()); }
        }
    }
}
