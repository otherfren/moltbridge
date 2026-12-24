//! Why calls are not made right now.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Wait {
    /// What waits, such as `submit`.
    pub what: &'static str,
    pub reason: String,
    since: Instant,
    pub until: Instant,
    /// At Telegram, else at the door.
    telegram: bool,
}

#[derive(Debug, Default)]
pub(super) struct Waits(Mutex<Vec<Wait>>);

/// When each side last replied.
#[derive(Clone, Copy, Debug)]
pub(super) struct Replied {
    pub telegram: Option<Instant>,
    pub door: Option<Instant>,
}

impl Waits {
    pub fn telegram(&self, what: &'static str, reason: impl ToString, pause: Duration) {
        self.set(what, reason.to_string(), pause, true);
    }

    pub fn door(&self, what: &'static str, reason: impl ToString, pause: Duration) {
        self.set(what, reason.to_string(), pause, false);
    }

    fn set(&self, what: &'static str, reason: String, pause: Duration, telegram: bool) {
        self.clear(what);
        let since = Instant::now();
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.push(Wait { what, reason, since, until: since + pause, telegram });
    }

    pub fn clear(&self, what: &str) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|w| w.what != what);
    }

    /// Once the pause is over a wait lasts until the other side has replied to anything:
    /// what fails again comes back.
    pub fn current(&self, replied: Replied, now: Instant) -> Vec<Wait> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|w| {
            let last = if w.telegram { replied.telegram } else { replied.door };
            now < w.until || last.is_none_or(|at| at <= w.since)
        });
        all.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_with_its_pause_and_a_reply() {
        let w = Waits::default();
        let before = Instant::now();
        w.door("queue", "door: busy", Duration::from_secs(10));
        w.telegram("updates", "telegram: token refused", Duration::from_secs(10));
        let what = |door: Option<Instant>, after| -> Vec<&'static str> {
            let replied = Replied { telegram: Some(before), door };
            w.current(replied, before + Duration::from_secs(after)).iter().map(|w| w.what).collect()
        };
        let later = Some(before + Duration::from_secs(20));
        assert_eq!(what(later, 5), ["queue", "updates"], "the pause holds whatever else is replied");
        assert_eq!(what(None, 30), ["queue", "updates"], "still no reply");
        assert_eq!(what(later, 30), ["updates"]);
        w.clear("updates");
        assert!(what(None, 5).is_empty());
    }
}
