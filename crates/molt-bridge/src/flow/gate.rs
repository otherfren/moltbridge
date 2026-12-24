//! What all calls to the door share: whether it still takes the key, and the polls per
//! minute.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// One second more than the door counts, which counts whole seconds.
const WINDOW: Duration = Duration::from_secs(61);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// How a request stands. Stays below half of the budget.
    Status,
    /// The queue and what it names: results and messages.
    Queue,
}

#[derive(Debug, Default)]
struct State {
    /// The newest key the door refused.
    refused: Option<u32>,
    polls: VecDeque<(Instant, Poll)>,
    until: Option<Instant>,
}

#[derive(Debug)]
pub struct Gate {
    polls_per_minute: usize,
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

impl Gate {
    pub fn new(polls_per_minute: usize) -> Gate {
        Gate { polls_per_minute: polls_per_minute.max(1), state: Mutex::default(), changes: watch::Sender::new(0) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one poll, or says when to ask again.
    pub fn poll(&self, what: Poll, now: Instant) -> Result<(), Instant> {
        let mut s = self.lock();
        if let Some(until) = s.until.filter(|t| now < *t) {
            return Err(until);
        }
        while s.polls.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= WINDOW) {
            s.polls.pop_front();
        }
        let below_half = ((self.polls_per_minute - 1) / 2).max(1);
        let frees = |max: usize, of: &dyn Fn(Poll) -> bool| {
            let times: Vec<Instant> = s.polls.iter().filter(|(_, p)| of(*p)).map(|(at, _)| *at).collect();
            times.len().checked_sub(max).map(|over| times[over] + WINDOW)
        };
        let all = frees(self.polls_per_minute, &|_| true);
        let statuses = if what == Poll::Status { frees(below_half, &|p| p == Poll::Status) } else { None };
        if let Some(at) = all.max(statuses) {
            return Err(at);
        }
        s.polls.push_back((now, what));
        Ok(())
    }

    /// No poll before `until`.
    pub fn hold(&self, until: Instant) {
        let mut s = self.lock();
        s.until = s.until.max(Some(until));
    }

    /// The door refused the key of this generation: no call until a newer one is stored.
    /// True if that is news.
    pub fn refuse(&self, generation: u32) -> bool {
        let news = {
            let mut s = self.lock();
            let news = s.refused.is_none_or(|g| g < generation);
            s.refused = s.refused.max(Some(generation));
            news
        };
        self.changes.send_modify(|n| *n += 1);
        news
    }

    /// Whether calls with this key are pointless.
    pub fn refuses(&self, generation: u32) -> bool {
        self.lock().refused.is_some_and(|g| g >= generation)
    }

    /// An operator wants the door asked again with the same key. A hold on submits stays.
    pub fn resume(&self) {
        let mut s = self.lock();
        (s.refused, s.until) = (None, None);
        drop(s);
        self.changes.send_modify(|n| *n += 1);
    }

    /// Changes when calls stop or may go on.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn passed(g: &Gate, what: Poll, tries: usize, at: Instant) -> usize {
        (0..tries).filter(|_| g.poll(what, at).is_ok()).count()
    }

    #[test]
    fn status_calls_stay_below_half() {
        let now = Instant::now();
        let g = Gate::new(60);
        assert_eq!(passed(&g, Poll::Status, 100, now), 29);
        assert_eq!(passed(&g, Poll::Queue, 100, now), 31);
        assert_eq!(g.poll(Poll::Queue, now), Err(now + WINDOW));
        assert_eq!(passed(&g, Poll::Status, 100, now + 60 * SECOND), 0);
        assert_eq!(passed(&g, Poll::Status, 100, now + WINDOW), 29);
        for (budget, most) in [(1, 1), (2, 1), (3, 1), (4, 1), (5, 2)] {
            assert_eq!(passed(&Gate::new(budget), Poll::Status, 100, now), most, "of {budget}");
        }
    }

    #[test]
    fn the_queue_may_use_what_status_calls_leave() {
        let now = Instant::now();
        let g = Gate::new(10);
        assert_eq!(passed(&g, Poll::Queue, 8, now), 8);
        assert_eq!(passed(&g, Poll::Status, 100, now + SECOND), 2);
        assert_eq!(g.poll(Poll::Status, now + SECOND), Err(now + WINDOW));
    }

    #[test]
    fn a_hold_stops_every_poll_and_is_never_shortened() {
        let now = Instant::now();
        let g = Gate::new(60);
        g.hold(now + 9 * SECOND);
        g.hold(now + 3 * SECOND);
        assert_eq!(g.poll(Poll::Queue, now + 8 * SECOND), Err(now + 9 * SECOND));
        assert_eq!(g.poll(Poll::Status, now + 9 * SECOND), Ok(()));
    }

    #[test]
    fn a_refused_key_stays_refused_until_a_newer_one() {
        let g = Gate::new(60);
        let mut changes = g.changes();
        changes.borrow_and_update();
        assert!(!g.refuses(1));
        assert!(g.refuse(2));
        assert!(changes.has_changed().expect("open"));
        assert!(!g.refuse(2) && !g.refuse(1), "said once");
        assert!(g.refuses(1) && g.refuses(2) && !g.refuses(3));
        g.resume();
        assert!(!g.refuses(2));
        assert!(g.refuse(2), "said again");
    }
}
