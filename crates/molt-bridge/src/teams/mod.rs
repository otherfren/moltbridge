//! Microsoft Teams: Microsoft calls the bridge, and a signed token says who calls. What a call holds is read
//! without a clock, network or store in `activity` and `guest`. What the DAO voted leaves through `outbound`.

mod activity;
mod api;
mod certificate;
mod files;
mod guest;
mod keys;
mod listen;
mod outbound;
mod token;

#[cfg(test)]
mod tests;

pub use activity::{read, service, Own, Read, Refusal};
pub use api::{Api, Fault};
pub(crate) use api::Credential;
pub(crate) use certificate::Certificate;
pub use guest::{member, Member};
pub use keys::{Keys, Pace};
pub use listen::{Event, Intake, Listener, Refused, PATH};
pub use outbound::{Connector, Message, PART_MAX};
pub use keys::PATH as KEYS_PATH;

/// Microsoft's three hosts: for the bot's token, for its messages, and for the keys that sign Microsoft's calls.
pub const LOGIN_AT: &str = "https://login.microsoftonline.com";
/// The only host that is ever shown the bot's chat token.
pub const SERVICE_AT: &str = "https://smba.trafficmanager.net";
pub const KEYS_AT: &str = "https://login.botframework.com";
