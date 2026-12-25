//! From stored messages to requests at the door, until their end or their answer.

mod body;
mod decide;
mod run;

pub use decide::{Call, Event, Pace};
pub use run::Submitter;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::check_decisions;

#[cfg(test)]
pub(crate) fn round(store: std::sync::Arc<crate::store::Store>) {
    use std::sync::Arc;
    use crate::net::{Client, Dialer};
    use super::{fair::Limits, gate::Gate};

    let client = Client::new("http://127.0.0.1:4050", Dialer::loopback()).expect("client");
    let gate = Arc::new(Gate::new(60).expect("gate"));
    let api = Arc::new(crate::consulate::Api::new(client));
    let submitter = Submitter::new(api, store, gate.clone(), Limits::default(), Pace::default());
    let s = submitter.read().expect("snapshot");
    let mut submits = decide::Submits::new(Limits::default(), Pace::default());
    submits.next(&s.inbox, &s.recent, &s.active, &gate, run::now());
}
