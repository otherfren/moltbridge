//! Three methods of the Bot API: https://core.telegram.org/bots/api

mod api;
mod poll;
pub mod split;
mod types;

pub use api::{Api, Doubt, Error};
pub use poll::{Event, Pace, Poller};
pub use types::{Batch, Content, Message, Update, User};
