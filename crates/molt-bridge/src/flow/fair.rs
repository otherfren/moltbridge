//! Whose message goes to the door next.

use std::collections::HashMap;
use std::time::Duration;

use crate::store::{TelegramId, NOBODY};

/// Open requests one customer may have.
const OPEN_EACH: usize = 2;
const MINUTE: i64 = 60;
const HOUR: i64 = 3600;

/// The limits of the API key as the DAO set them. The door does not tell them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub open: usize,
    pub per_minute: usize,
    pub per_hour: usize,
    pub polls_per_minute: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("open requests: {0}, at least 2 are needed")]
pub struct TooFewOpen(pub usize);

impl Limits {
    /// For the setup: with a single open place no delivery report could ever go.
    pub fn check(&self) -> Result<(), TooFewOpen> {
        if self.open < 2 {
            return Err(TooFewOpen(self.open));
        }
        Ok(())
    }
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { open: 5, per_minute: 5, per_hour: 20, polls_per_minute: 60 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Not sent yet; `held` while its customer is not active.
    New { held: bool },
    /// Sent with an unknown outcome; `ready` to be sent again.
    Submitting { ready: bool },
    /// Counts against the open requests.
    Open,
    Done,
}

#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub customer: TelegramId,
    pub place: Place,
    /// When the door took it, Unix seconds.
    pub received_at: Option<i64>,
}

/// Who was served when. Forgotten by a restart, which costs nobody more than one turn.
#[derive(Debug, Default)]
pub struct Turns {
    last: HashMap<TelegramId, u64>,
    count: u64,
}

impl Turns {
    pub fn served(&mut self, customer: TelegramId) {
        self.count += 1;
        self.last.insert(customer, self.count);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Index of the item to send.
    Go(usize),
    /// Nothing before this time has passed, or before something else changes.
    Wait(Option<Duration>),
}

/// `items` in arrival order. Only the oldest message of a customer that the door has not
/// taken can go, so a later one always finds the request ids of the earlier ones. Delivery
/// reports are one more customer, who comes last.
pub fn next(items: &[Item], turns: &Turns, limits: &Limits, now: i64) -> Next {
    let mut heads: Vec<(TelegramId, usize)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let waiting = matches!(item.place, Place::New { .. } | Place::Submitting { .. });
        if waiting && !heads.iter().any(|(c, _)| *c == item.customer) {
            heads.push((item.customer, i));
        }
    }
    heads.sort_by_key(|(c, i)| (*c == NOBODY, turns.last.get(c).copied().unwrap_or(0), *i));
    let mut soonest: Option<i64> = None;
    for (customer, i) in heads {
        match items[i].place {
            Place::Submitting { ready: true } => return Next::Go(i),
            Place::New { held: false } => match room(items, customer, limits, now) {
                Ok(()) => return Next::Go(i),
                Err(None) => {}
                Err(Some(secs)) => soonest = Some(soonest.map_or(secs, |s| s.min(secs))),
            },
            _ => {}
        }
    }
    Next::Wait(soonest.map(|s| Duration::from_secs(s.unsigned_abs())))
}

/// Whether one more request of the customer keeps every limit; else the seconds until it
/// may, `None` when only the end of a request makes room.
fn room(items: &[Item], customer: TelegramId, limits: &Limits, now: i64) -> Result<(), Option<i64>> {
    let theirs = || items.iter().filter(move |i| i.customer == customer);
    let open = |i: &&Item| matches!(i.place, Place::Open | Place::Submitting { .. });
    // members may take days to close a report, so it never takes the last place
    let (most, each) = if customer == NOBODY { (limits.open.saturating_sub(1), 1) } else { (limits.open, OPEN_EACH) };
    if items.iter().filter(open).count() >= most || theirs().filter(open).count() >= each {
        return Err(None);
    }
    let waits = [
        full_for(items.iter(), limits.per_minute, MINUTE, now),
        full_for(items.iter(), limits.per_hour, HOUR, now),
        full_for(theirs(), (limits.per_hour / 4).max(1), HOUR, now),
    ];
    match waits.into_iter().flatten().max() {
        Some(secs) => Err(Some(secs)),
        None => Ok(()),
    }
}

/// Seconds until fewer than `max` of the items were taken within `span`, as the door counts.
fn full_for<'a>(items: impl Iterator<Item = &'a Item>, max: usize, span: i64, now: i64) -> Option<i64> {
    // one with an unknown outcome may be taken any moment
    let at = |i: &Item| if matches!(i.place, Place::Submitting { .. }) { Some(now) } else { i.received_at };
    let mut times: Vec<i64> = items.filter_map(at).filter(|at| now - at < span).collect();
    times.sort_unstable();
    let over = times.len().checked_sub(max)?;
    Some(times.get(over).map_or(span, |at| at + span - now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NOBODY;

    const NOW: i64 = 1_790_000_000;
    const WIDE: Limits = Limits { open: 100, per_minute: 100, per_hour: 400, polls_per_minute: 60 };
    const NEW: Place = Place::New { held: false };

    fn item(customer: i64, place: Place) -> Item {
        Item { customer: TelegramId(customer), place, received_at: None }
    }

    fn taken(customer: i64, place: Place, ago: i64) -> Item {
        Item { received_at: Some(NOW - ago), ..item(customer, place) }
    }

    fn pick(items: &[Item], limits: &Limits) -> Next {
        next(items, &Turns::default(), limits, NOW)
    }

    /// Sends and closes until nothing goes any more; the customers in order.
    fn order(items: &mut [Item], limits: &Limits) -> Vec<i64> {
        let mut turns = Turns::default();
        let mut out = Vec::new();
        while let Next::Go(i) = next(items, &turns, limits, NOW) {
            turns.served(items[i].customer);
            out.push(items[i].customer.0);
            items[i] = taken(items[i].customer.0, Place::Done, 0);
        }
        out
    }

    fn wait(secs: u64) -> Next {
        Next::Wait(Some(Duration::from_secs(secs)))
    }

    #[test]
    fn customers_take_turns_whatever_they_have_waiting() {
        let mut items: Vec<Item> = [1, 1, 1, 1, 2, 3, 2].map(|c| item(c, NEW)).into();
        assert_eq!(order(&mut items, &WIDE), [1, 2, 3, 1, 2, 1, 1]);
    }

    #[test]
    fn only_the_oldest_of_a_customer_goes() {
        let items = [item(1, Place::Submitting { ready: false }), item(1, NEW), item(2, NEW)];
        assert_eq!(pick(&items, &WIDE), Next::Go(2));
        assert_eq!(pick(&items[..2], &WIDE), Next::Wait(None));
        let ready = [item(1, Place::Done), item(1, Place::Submitting { ready: true }), item(1, NEW)];
        assert_eq!(pick(&ready, &WIDE), Next::Go(1));
    }

    #[test]
    fn a_customer_has_at_most_two_open() {
        let mut items = vec![item(1, Place::Open), item(1, Place::Open), item(1, NEW), item(2, NEW)];
        assert_eq!(pick(&items, &WIDE), Next::Go(3));
        items[3].place = Place::Done;
        assert_eq!(pick(&items, &WIDE), Next::Wait(None));
        items[0].place = Place::Done;
        assert_eq!(pick(&items, &WIDE), Next::Go(2));
    }

    #[test]
    fn a_flood_gets_a_quarter_of_the_hour() {
        let mut items: Vec<Item> = (0..50).map(|_| item(1, NEW)).collect();
        items.push(item(2, NEW));
        let hourly = Limits { per_minute: 100, ..Limits::default() };
        assert_eq!(order(&mut items, &hourly), [1, 2, 1, 1, 1, 1]);
        assert_eq!(pick(&items, &hourly), wait(3600));
        // however small the budget, everybody gets something
        let small = Limits { per_hour: 3, ..hourly };
        assert_eq!(pick(&[taken(1, Place::Done, 10), item(1, NEW)], &small), wait(3590));
        assert_eq!(pick(&[item(1, NEW)], &small), Next::Go(0));
    }

    #[test]
    fn the_limits_of_the_key_hold_for_all_together() {
        let open: Vec<Item> = (1..=5).map(|c| taken(c, Place::Open, 1000)).chain([item(9, NEW)]).collect();
        assert_eq!(pick(&open, &Limits::default()), Next::Wait(None));
        assert_eq!(pick(&open[1..], &Limits::default()), Next::Go(4));
        let minute: Vec<Item> = (1..=5).map(|c| taken(c, Place::Done, 10 * c)).chain([item(9, NEW)]).collect();
        assert_eq!(pick(&minute, &Limits::default()), wait(10));
        assert_eq!(pick(&minute[..4], &Limits::default()), Next::Wait(None));
        let hour: Vec<Item> = (1..=20).map(|c| taken(c, Place::Done, 100 * c)).chain([item(99, NEW)]).collect();
        assert_eq!(pick(&hour, &Limits::default()), wait(1600));
        assert_eq!(pick(&hour[1..], &Limits::default()), Next::Go(19));
    }

    #[test]
    fn an_unknown_outcome_counts_but_may_always_be_repeated() {
        let one = Limits { open: 1, ..WIDE };
        let items = [item(1, Place::Submitting { ready: false }), item(2, NEW)];
        assert_eq!(pick(&items, &one), Next::Wait(None));
        let hourly = Limits { per_hour: 1, ..WIDE };
        assert_eq!(pick(&items, &hourly), wait(3600));
        let full = [item(2, Place::Open), item(1, Place::Submitting { ready: true })];
        assert_eq!(pick(&full, &one), Next::Go(1));
    }

    #[test]
    fn a_customer_who_is_not_active_waits_alone() {
        let items = [item(1, Place::New { held: true }), item(1, NEW), item(2, NEW)];
        assert_eq!(pick(&items, &WIDE), Next::Go(2));
    }

    const REPORT: i64 = NOBODY.0;

    #[test]
    fn a_report_goes_when_no_customer_can() {
        let mut items = [item(REPORT, NEW), item(1, NEW), item(2, NEW), item(1, NEW)];
        assert_eq!(order(&mut items, &WIDE), [1, 2, 1, REPORT]);
        // a customer who waits for their own turn holds up nothing
        let own = [taken(1, Place::Open, 9), taken(1, Place::Open, 9), item(1, NEW), item(REPORT, NEW)];
        assert_eq!(pick(&own, &WIDE), Next::Go(3));
        let repeat = [item(REPORT, Place::Submitting { ready: true }), item(1, NEW)];
        assert_eq!(pick(&repeat, &WIDE), Next::Go(1));
        assert_eq!(pick(&repeat[..1], &WIDE), Next::Go(0));
    }

    #[test]
    fn reports_leave_room_for_customers() {
        let open = |c| taken(c, Place::Open, 600);
        assert_eq!(pick(&[open(REPORT), item(REPORT, NEW)], &WIDE), Next::Wait(None), "one at a time");
        let limits = Limits::default();
        assert_eq!(pick(&[open(1), open(2), open(3), item(REPORT, NEW)], &limits), Next::Go(3));
        let four = [open(1), open(2), open(3), open(4), item(REPORT, NEW)];
        assert_eq!(pick(&four, &limits), Next::Wait(None), "the last place is a customer's");
        assert_eq!(pick(&[item(REPORT, NEW)], &Limits { open: 1, ..limits }), Next::Wait(None), "whatever it costs");
        assert_eq!((limits.check(), Limits { open: 2, ..limits }.check()), (Ok(()), Ok(())));
        for open in [0, 1] {
            assert_eq!(Limits { open, ..limits }.check(), Err(TooFewOpen(open)));
        }
        let hour: Vec<Item> = (0..5).map(|i| taken(REPORT, Place::Done, 600 + i)).chain([item(REPORT, NEW)]).collect();
        assert_eq!(pick(&hour, &limits), wait(2996), "a quarter of the hour");
    }
}
