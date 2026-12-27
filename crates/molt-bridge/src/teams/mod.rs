//! Microsoft Teams: Microsoft calls the bridge, and a signed token says who calls. What a call holds is read
//! without a clock, network or store in `activity` and `guest`.

mod activity;
mod api;
mod guest;
mod keys;
mod listen;
mod token;

#[cfg(test)]
mod tests;

pub use activity::{read, service, Own, Read, Refusal};
pub use api::{Api, Fault};
pub use guest::{member, Member};
pub use keys::{Keys, Pace};
pub use listen::{Event, Intake, Listener, Refused, PATH};
