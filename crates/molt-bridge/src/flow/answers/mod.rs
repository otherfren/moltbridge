//! From the door's queue to the customers, and back to the door as confirmed.

mod desk;
mod fetch;
mod run;
mod send;

use std::time::Duration;

use crate::store::Unclaimed;
use crate::{consulate, telegram};

pub use run::Answers;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// First pause after a failure; doubles up to `longest`.
    pub first: Duration,
    pub longest: Duration,
    /// Between two looks at the queue when the door names no time.
    pub queue: Duration,
    /// How long an entry that cannot be read holds back the later ones of its customer, from
    /// the first failure for them on.
    pub hold: Duration,
    /// Between two messages to one customer.
    pub chat: Duration,
    /// How long a stop waits for messages on their way. What is still out then is uncertain.
    pub grace: Duration,
    /// Between two runs of the deletion.
    pub clean: Duration,
}

impl Default for Pace {
    fn default() -> Pace {
        Pace {
            first: Duration::from_secs(1),
            longest: Duration::from_secs(60),
            queue: Duration::from_secs(60),
            hold: Duration::from_secs(600),
            chat: Duration::from_secs(1),
            grace: Duration::from_secs(20),
            clean: Duration::from_secs(60),
        }
    }
}

impl Pace {
    fn backoff(&self, failures: u32) -> Duration {
        self.first.saturating_mul(1 << failures.saturating_sub(1).min(16)).min(self.longest)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Queue,
    Read,
    Confirm,
}

/// For the operator. Safe to log. `id` is that of an answer or DAO message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Stored { id: String, request_id: String, parts: usize },
    Sent { id: String, part: usize },
    Confirmed { id: String },
    /// It no longer holds, so what was not sent yet is not sent.
    Withdrawn { id: String },
    /// Alert: the part may have arrived. It is never repeated; later parts and answers
    /// wait for `Store::resolve_part`. Said again at each start until then.
    Uncertain { id: String, request_id: String, part: usize },
    /// Alert: refused for good, with all that was not sent yet.
    Failed { id: String, request_id: String, error: telegram::Error },
    /// Nobody gets it. It stays on the queue unconfirmed.
    Unclaimed { id: String, why: Unclaimed },
    /// The door listed it but no longer has its text.
    Gone { id: String },
    /// The DAO answered a delivery report.
    ReportAnswered { id: String, request_id: String },
    /// Entries of the queue that this build cannot read.
    Unreadable { entries: usize },
    /// Certainly not sent; tried again after `pause`.
    NotSent { error: telegram::Error, pause: Duration },
    /// Nothing is lost; tried again after `pause`.
    DoorFailed { call: Call, error: consulate::Error, pause: Duration },
    /// Alert, see `submit::Event::KeyRefused`.
    KeyRefused { generation: u32 },
}

#[cfg(test)]
pub(crate) fn round(store: std::sync::Arc<crate::store::Store>) {
    let now = std::time::Instant::now();
    let mut desk = desk::Desk::new(store, Pace::default());
    let view = desk.view(now, &|_| ()).expect("view");
    let gate = super::gate::Gate::new(60).expect("gate");
    desk.next(&view, &gate, now);
}
