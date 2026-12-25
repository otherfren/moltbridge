//! What all calls to the door share: whether it still takes the key, and the polls per
//! minute.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// One second more than the door counts, which counts whole seconds.
const WINDOW: Duration = Duration::from_secs(61);
/// The door may only not know the key yet.
const KEY_RETRY: Duration = Duration::from_secs(300);
/// The door names an hour, but members can end a pause any time.
pub const PAUSED_MAX: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// How a request stands. Stays below half of the budget.
    Status,
    /// The queue and what it names: results and messages.
    Queue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Free,
    /// Until then, or until something changes.
    Wait(Option<Instant>),
}

#[derive(Clone, Copy, Debug)]
struct Refused {
    generation: u32,
    until: Instant,
    /// Of the refusals so far.
    number: u64,
    /// One call is trying again.
    probed: bool,
}

/// Leave to make one call; its answer tells what the door thinks of the key.
#[derive(Debug)]
pub struct Pass<'a> {
    pub gate: &'a Gate,
    pub generation: u32,
    /// Refusals before the call.
    call: u64,
    probe: bool,
}

/// With fewer no status call would be left below half.
const POLLS_MIN: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("polls per minute: {0}, at least {POLLS_MIN} are needed")]
pub struct TooFewPolls(pub usize);

#[derive(Debug, Default)]
struct State {
    /// The newest key the door refused, and when to try it again.
    refused: Option<Refused>,
    refusals: u64,
    /// The key of the last refusal.
    newest: u32,
    polls: VecDeque<(Instant, Poll)>,
    /// When whoever was told to wait may ask again. A place is kept for one window from then.
    claims: Vec<(Poll, Instant)>,
    until: Option<Instant>,
    /// The time the door named after too many calls.
    limited: Option<Instant>,
}

impl State {
    fn access(&self, generation: u32, now: Instant) -> Access {
        match self.refused.filter(|r| r.generation >= generation) {
            Some(r) if now < r.until => Access::Wait(Some(r.until)),
            Some(r) if r.probed => Access::Wait(None),
            _ => Access::Free,
        }
    }
}

#[derive(Debug)]
pub struct Gate {
    polls_per_minute: usize,
    key_retry: Duration,
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

impl Pass<'_> {
    /// The door refused the key: no call with it or an older one for some minutes. True if
    /// that is news.
    pub fn refused(&self, now: Instant) -> bool {
        let mut s = self.gate.lock();
        // a call from before says no more than the refusal does
        if s.refusals > self.call && s.newest >= self.generation {
            return false;
        }
        let news = s.refused.is_none_or(|r| r.generation < self.generation);
        s.refusals += 1;
        s.newest = self.generation;
        let until = now + self.gate.key_retry;
        s.refused = Some(Refused { generation: self.generation, until, number: s.refusals, probed: false });
        drop(s);
        self.gate.changes.send_modify(|n| *n += 1);
        news
    }

    /// The door took a call with the key of this generation.
    pub fn accepted(&self, generation: u32) {
        let mut s = self.gate.lock();
        if s.refused.is_some_and(|r| r.generation <= generation && r.number <= self.call) {
            s.refused = None;
            drop(s);
            self.gate.changes.send_modify(|n| *n += 1);
        }
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        let mut s = self.gate.lock();
        let mine = s.refused.as_mut().filter(|r| self.probe && r.probed && r.number == self.call);
        if let Some(r) = mine {
            r.probed = false;
            drop(s);
            self.gate.changes.send_modify(|n| *n += 1);
        }
    }
}

impl Gate {
    pub fn new(polls_per_minute: usize) -> Result<Gate, TooFewPolls> {
        if polls_per_minute < POLLS_MIN {
            return Err(TooFewPolls(polls_per_minute));
        }
        Ok(Gate { polls_per_minute, key_retry: KEY_RETRY, state: Mutex::default(), changes: watch::Sender::new(0) })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one poll, or says when to ask again. While the other kind waits, the last
    /// place is not given to the same kind twice in a row.
    pub fn poll(&self, what: Poll, now: Instant) -> Result<(), Instant> {
        let mut s = self.lock();
        if let Some(until) = s.until.filter(|t| now < *t) {
            return Err(until);
        }
        while s.polls.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= WINDOW) {
            s.polls.pop_front();
        }
        let below_half = (self.polls_per_minute - 1) / 2;
        let frees = |max: usize, of: &dyn Fn(Poll) -> bool| {
            let times: Vec<Instant> = s.polls.iter().filter(|(_, p)| of(*p)).map(|(at, _)| *at).collect();
            times.len().checked_sub(max).map(|over| times[over] + WINDOW)
        };
        let all = frees(self.polls_per_minute, &|_| true);
        let statuses = if what == Poll::Status { frees(below_half, &|p| p == Poll::Status) } else { None };
        let kept = s.claims.iter().find(|(p, at)| *p != what && *at <= now && now < *at + WINDOW);
        let kept = kept.filter(|_| s.polls.back().is_some_and(|(_, last)| *last == what));
        let turn = kept.and_then(|(_, at)| frees(self.polls_per_minute - 1, &|_| true).map(|t| t.min(*at + WINDOW)));
        let wait = all.max(statuses).max(turn);
        s.claims.retain(|(p, _)| *p != what);
        if let Some(at) = wait {
            s.claims.push((what, at));
            return Err(at);
        }
        s.polls.push_back((now, what));
        Ok(())
    }

    /// Counts one poll that can be done without; false while it would take the last place.
    /// It does not heed `hold`: it finds out what the others wait for.
    pub fn spare(&self, now: Instant) -> bool {
        let mut s = self.lock();
        let used = s.polls.iter().filter(|(at, _)| now.saturating_duration_since(*at) < WINDOW).count();
        let free = s.limited.is_none_or(|t| now >= t) && s.claims.iter().all(|(_, at)| now >= *at + WINDOW);
        if !free || used + 1 >= self.polls_per_minute {
            return false;
        }
        s.polls.push_back((now, Poll::Queue));
        true
    }

    /// No poll of any kind before `until`: the door counts too many.
    pub fn limited(&self, until: Instant) {
        self.hold(until);
        let mut s = self.lock();
        s.limited = s.limited.max(Some(until));
    }

    /// No `poll` before `until`.
    pub fn hold(&self, until: Instant) {
        let mut s = self.lock();
        s.until = s.until.max(Some(until));
    }

    pub fn access(&self, generation: u32, now: Instant) -> Access {
        self.lock().access(generation, now)
    }

    /// For the operator: the door refused the key and is not asked before then.
    pub fn refused_until(&self, generation: u32, now: Instant) -> Option<Instant> {
        self.lock().refused.filter(|r| r.generation >= generation && now < r.until).map(|r| r.until)
    }

    /// Before each call with the newest key. `None` as long as `access` says to wait. After
    /// a refusal one pass at a time is given, until a call with it is taken.
    pub fn enter(&self, generation: u32, now: Instant) -> Option<Pass<'_>> {
        let mut s = self.lock();
        if s.access(generation, now) != Access::Free {
            return None;
        }
        let call = s.refusals;
        // not reached with a newer key than the refused one
        let tried = s.refused.as_mut().filter(|r| r.generation >= generation);
        let probe = tried.map(|r| r.probed = true).is_some();
        Some(Pass { gate: self, generation, call, probe })
    }

    /// Another pause after a refusal.
    pub fn with_key_retry(self, pause: Duration) -> Gate {
        Gate { key_retry: pause, ..self }
    }

    /// An operator wants the door asked again with the same key. A hold on submits stays.
    pub fn resume(&self) {
        let mut s = self.lock();
        (s.refused, s.until, s.limited) = (None, None, None);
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

    fn gate(polls: usize) -> Gate {
        Gate::new(polls).expect("enough")
    }

    fn passed(g: &Gate, what: Poll, tries: usize, at: Instant) -> usize {
        (0..tries).filter(|_| g.poll(what, at).is_ok()).count()
    }

    #[test]
    fn status_calls_stay_below_half() {
        let now = Instant::now();
        let g = gate(60);
        assert_eq!(passed(&g, Poll::Status, 100, now), 29);
        assert_eq!(passed(&g, Poll::Queue, 100, now), 31);
        assert_eq!(g.poll(Poll::Queue, now), Err(now + WINDOW));
        assert_eq!(passed(&g, Poll::Status, 100, now + 60 * SECOND), 0);
        assert_eq!(passed(&g, Poll::Status, 100, now + WINDOW), 29);
        for (budget, most) in [(3, 1), (4, 1), (5, 2), (6, 2), (7, 3)] {
            assert_eq!(passed(&gate(budget), Poll::Status, 100, now), most, "of {budget}");
        }
    }

    #[test]
    fn what_can_be_done_without_takes_no_place_another_needs() {
        let now = Instant::now();
        let g = gate(5);
        assert_eq!((0..9).filter(|_| g.spare(now)).count(), 4);
        assert_eq!(g.poll(Poll::Queue, now), Ok(()));
        assert!(g.poll(Poll::Queue, now).is_err());
        // that one waits, and comes first
        assert!(!g.spare(now + WINDOW));
        assert_eq!(g.poll(Poll::Queue, now + WINDOW), Ok(()));
        assert!(g.spare(now + WINDOW));
        let held = gate(5);
        held.hold(now + SECOND);
        assert!(held.poll(Poll::Queue, now).is_err());
        assert!(held.spare(now), "the operator is told why the others wait");
        held.limited(now + SECOND);
        assert!(held.poll(Poll::Queue, now).is_err() && !held.spare(now));
        assert!(held.spare(now + SECOND));
    }

    #[test]
    fn a_budget_without_a_status_call_below_half_is_refused() {
        for polls in 0..3 {
            let e = Gate::new(polls).expect_err("too few");
            assert_eq!(e.to_string(), format!("polls per minute: {polls}, at least 3 are needed"));
        }
    }

    /// Whoever asks first: both get something in every window.
    #[test]
    fn neither_kind_can_use_up_what_the_other_waits_for() {
        for budget in [3, 10, 60] {
            for (greedy, meek) in [(Poll::Queue, Poll::Status), (Poll::Status, Poll::Queue)] {
                let mut now = Instant::now();
                let g = gate(budget);
                passed(&g, greedy, 100, now);
                passed(&g, Poll::Queue, 100, now);
                assert!(g.poll(meek, now).is_err());
                for window in 0..5 {
                    now += WINDOW;
                    passed(&g, greedy, 100, now);
                    // it was busy with a call of its own when its time came
                    let late = now + 20 * SECOND;
                    passed(&g, greedy, 100, late);
                    assert_eq!(g.poll(meek, late), Ok(()), "{meek:?} of {budget}, window {window}");
                    assert!(g.poll(meek, late).is_err() || greedy == Poll::Status);
                    now = late;
                    passed(&g, Poll::Queue, 100, now);
                    let _ = g.poll(meek, now);
                }
            }
        }
    }

    #[test]
    fn single_places_go_by_turns() {
        let start = Instant::now();
        let g = gate(6);
        // one place gets free every ten seconds
        for i in 0..6 {
            g.poll(if i % 3 == 0 { Poll::Status } else { Poll::Queue }, start + i * 10 * SECOND).expect("free");
        }
        let mut served = Vec::new();
        for s in 55..180 {
            let now = start + s * SECOND;
            for what in [Poll::Queue, Poll::Status] {
                if g.poll(what, now).is_ok() {
                    served.push(what);
                }
            }
        }
        let statuses = served.iter().filter(|p| **p == Poll::Status).count();
        assert!(served.len() >= 11, "{served:?}");
        assert!(statuses >= 3 && served.len() - statuses >= 6, "{served:?}");
    }

    #[test]
    fn a_free_place_goes_at_once_to_whoever_was_not_last() {
        let now = Instant::now();
        let g = gate(3);
        for (at, what) in [(0, Poll::Status), (1, Poll::Queue), (2, Poll::Queue)] {
            g.poll(what, now + at * SECOND).expect("free");
        }
        assert_eq!(g.poll(Poll::Queue, now + 3 * SECOND), Err(now + WINDOW));
        assert_eq!(g.poll(Poll::Status, now + 3 * SECOND), Err(now + WINDOW));
        assert_eq!(g.poll(Poll::Status, now + WINDOW), Ok(()), "though the queue waits as well");
    }

    #[test]
    fn a_place_kept_for_one_who_never_comes_is_given_back() {
        let now = Instant::now();
        let g = gate(3);
        assert_eq!(passed(&g, Poll::Queue, 9, now), 3);
        assert_eq!(g.poll(Poll::Status, now), Err(now + WINDOW));
        assert_eq!(passed(&g, Poll::Queue, 9, now + WINDOW), 2);
        let Err(again) = g.poll(Poll::Queue, now + WINDOW) else { panic!("the last one is kept") };
        assert!(again <= now + 2 * WINDOW);
        assert_eq!(passed(&g, Poll::Queue, 9, again), 3, "as if nobody waited");
    }

    #[test]
    fn the_queue_may_use_what_status_calls_leave() {
        let now = Instant::now();
        let g = gate(10);
        assert_eq!(passed(&g, Poll::Queue, 8, now), 8);
        assert_eq!(passed(&g, Poll::Status, 100, now + SECOND), 2);
        assert_eq!(g.poll(Poll::Status, now + SECOND), Err(now + WINDOW));
    }

    #[test]
    fn a_hold_stops_every_poll_and_is_never_shortened() {
        let now = Instant::now();
        let g = gate(60);
        g.hold(now + 9 * SECOND);
        g.hold(now + 3 * SECOND);
        assert_eq!(g.poll(Poll::Queue, now + 8 * SECOND), Err(now + 9 * SECOND));
        assert_eq!(g.poll(Poll::Status, now + 9 * SECOND), Ok(()));
    }

    #[test]
    fn a_refused_key_rests_for_five_minutes_or_until_a_newer_one() {
        let now = Instant::now();
        let g = gate(60);
        let mut changes = g.changes();
        changes.borrow_and_update();
        let enter = |generation, now| g.enter(generation, now).expect("free");
        assert_eq!(g.access(1, now), Access::Free);
        assert!(enter(2, now).refused(now));
        assert!(changes.has_changed().expect("open"));
        let again = now + 300 * SECOND;
        for generation in [1, 2] {
            assert_eq!(g.access(generation, now), Access::Wait(Some(again)));
            assert!(g.enter(generation, now).is_none());
        }
        assert_eq!(g.access(3, now), Access::Free, "a newer one is tried at once");
        assert_eq!(g.access(2, again), Access::Free);
        assert!(!enter(2, again).refused(again), "said once");
        assert_eq!(g.access(2, again), Access::Wait(Some(again + 300 * SECOND)));
        g.resume();
        assert_eq!(g.access(2, now), Access::Free);
        assert!(enter(2, now).refused(now), "said again");
        enter(3, now).accepted(1);
        assert!(g.enter(2, now).is_none(), "an older one says nothing");
        enter(3, now).accepted(3);
        assert!(enter(2, now).refused(now), "it was good in between");
    }

    #[test]
    fn one_call_alone_tries_a_refused_key() {
        let now = Instant::now();
        let g = gate(60);
        g.enter(1, now).expect("free").refused(now);
        let again = now + KEY_RETRY;
        let mut changes = g.changes();
        let probe = g.enter(1, again).expect("the first");
        assert!(g.enter(1, again).is_none(), "the second");
        assert_eq!(g.access(1, again), Access::Wait(None));
        changes.borrow_and_update();
        drop(probe);
        assert!(changes.has_changed().expect("open"), "it said nothing about the key");
        let probe = g.enter(1, again).expect("so another may");
        changes.borrow_and_update();
        probe.accepted(1);
        assert!(changes.has_changed().expect("open"));
        assert!(g.enter(1, again).is_some() && g.enter(1, again).is_some());
    }

    #[test]
    fn a_late_answer_says_nothing_about_a_newer_refusal() {
        let now = Instant::now();
        let g = gate(60);
        let (early, late, other) = (g.enter(1, now), g.enter(1, now), g.enter(1, now));
        assert!(early.expect("free").refused(now));
        late.expect("free").accepted(1);
        assert_eq!(g.access(1, now), Access::Wait(Some(now + KEY_RETRY)));
        assert!(!other.expect("free").refused(now + 9 * SECOND));
        assert_eq!(g.access(1, now), Access::Wait(Some(now + KEY_RETRY)), "nor prolongs it");
    }
}
