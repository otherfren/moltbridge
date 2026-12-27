//! Microsoft Teams: what a call holds is read without a clock, network or store.

mod activity;
mod guest;

pub use activity::{read, service, Own, Read, Refusal};
pub use guest::{member, Member};
