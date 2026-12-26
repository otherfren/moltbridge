//! Three methods of the Bot API: https://core.telegram.org/bots/api

mod api;
mod poll;
pub mod split;
mod types;

pub use api::{Api, Doubt, Error};
pub use poll::{Event, Pace, Poller};
pub(crate) use types::KINDS;
pub use types::{Batch, Content, Message, Update, User};

#[test]
fn bridge_omitted_words_match_the_parser() {
    let v: serde_json::Value = serde_json::from_str(include_str!("../../tests/bridge_vectors_v1.json")).expect("vectors");
    let mut kinds = KINDS.to_vec();
    kinds.push("other");
    kinds.sort_unstable();
    assert_eq!(v["omitted_words"], serde_json::json!(kinds));
}
