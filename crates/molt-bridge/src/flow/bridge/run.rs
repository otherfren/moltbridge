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
    /// The time the DAO counts calls over.
    pub minute: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Pace {
            idle: Duration::from_secs(2), sync: Duration::from_secs(30),
            first: Duration::from_secs(1), longest: Duration::from_secs(60), minute: Duration::from_secs(60),
        }
    }
}

/// Calls allowed until the DAO names its budgets.
const UNTOLD: Budgets = Budgets { polls_per_min: 8, checks_per_min: 8 };

/// Calls saved up. A quarter of a minute's count may wait and three quarters come in a minute, so no
/// minute, wherever it begins, sees more than the DAO's count.
struct Saved {
    calls: Calls,
    at: Instant,
    parts: (f64, f64),
}

impl Saved {
    /// A bridge that starts may have used its count a moment ago: it begins with the two calls of a sync.
    fn new(at: Instant) -> Saved {
        Saved { calls: Calls { polls: 2, checks: 0 }, at, parts: (0.0, 0.0) }
    }

    fn fill(&mut self, b: Budgets, now: Instant, minute: Duration) {
        let minutes = now.saturating_duration_since(self.at).as_secs_f64() / minute.as_secs_f64();
        self.at = now;
        let add = |have: &mut u32, part: &mut f64, per_min: u32| {
            *part += minutes * f64::from(per_min) * 0.75;
            let whole = part.floor();
            *part -= whole;
            *have = have.saturating_add(whole as u32).min((per_min / 4).max(1));
        };
        add(&mut self.calls.polls, &mut self.parts.0, b.polls_per_min);
        add(&mut self.calls.checks, &mut self.parts.1, b.checks_per_min);
    }
}

impl<D: Dao, M: Messenger> Rounds<'_, D, M> {
    /// Runs until `stop` is true or its sender is gone. The store ends it with an error, and another DAO.
    pub async fn run(
        &mut self, mut stop: watch::Receiver<bool>, pace: Pace, clock: impl Fn() -> u64, mut report: impl FnMut(Event),
    ) -> Result<(), Halt> {
        let mut saved = Saved::new(Instant::now());
        let mut synced: Option<Instant> = None;
        let mut failures = 0u32;
        loop {
            saved.fill(self.told.unwrap_or(UNTOLD), Instant::now(), pace.minute);
            let stopping = self.stopping.clone();
            let ended = {
                let round = async {
                    // after a round that ended early the DAO is asked first whether it is there
                    if failures > 0 || synced.is_none_or(|at| at.elapsed() >= pace.sync) {
                        match self.sync(&mut saved.calls, &mut report).await? {
                            Some(_) => synced = Some(Instant::now()),
                            None => return Ok(None),
                        }
                    }
                    let told = self.tell(clock(), &mut saved.calls, &mut report).await?;
                    let went = self.deliver(clock(), &mut saved.calls, &mut report).await?;
                    Ok::<_, Halt>(Some(told || went))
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
            let budgets = self.told.unwrap_or(UNTOLD);
            // one poll every round: at most half of what comes in goes to rounds that find nothing
            let least = pace.minute.mul_f64(8.0 / 3.0 / f64::from(budgets.polls_per_min.max(1)));
            let pause = match ended {
                Err(halt @ (Halt::Store(_) | Halt::OtherDao | Halt::NoKey)) => return Err(halt),
                _ if stopping.get() => return Ok(()),
                Ok(Some(went)) => {
                    if failures > 0 { report(Event::Resumed); }
                    failures = 0;
                    if went && saved.calls.polls > 0 && saved.calls.checks > 0 { Duration::ZERO } else { pace.idle.max(least) }
                }
                // the customers are not read to their end yet, and the calls ran out
                Ok(None) => pace.idle.max(least),
                Err(halt) => {
                    failures += 1;
                    let pause = pace.first.saturating_mul(1 << (failures - 1).min(16)).min(pace.longest);
                    let pause = pause.max(self.dao.rest().unwrap_or_default());
                    report(Event::Halted { why: halt.to_string(), pause });
                    pause
                }
            };
            if unless(&mut stop, tokio::time::sleep(pause)).await.is_none() { return Ok(()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_minute_sees_more_calls_than_the_dao_counts() {
        for n in [4u32, 60, 61, 600] {
            let b = Budgets { polls_per_min: n, checks_per_min: n };
            let start = Instant::now();
            let mut saved = Saved::new(start);
            let mut at = Vec::new();
            // every call is made as soon as it may be, but for two minutes of rest
            for tick in 0..6000u64 {
                saved.fill(b, start + Duration::from_millis(tick * 100), Duration::from_secs(60));
                if (2400..3600).contains(&tick) { continue; }
                while saved.calls.poll() {
                    at.push(tick);
                }
            }
            let most = (0..at.len()).map(|i| at[i..].iter().take_while(|t| **t < at[i] + 600).count()).max();
            assert!(most.expect("calls") <= n as usize, "{n}: {most:?}");
            assert!(at.len() >= 5 * n as usize, "{n}: {}", at.len());
        }
    }
}
