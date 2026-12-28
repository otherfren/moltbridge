//! The binary: setup, the service, and the operator's commands over a local socket.

mod check;
mod cli;
mod commands;
mod config;
mod doctor;
mod email;
mod lock;
mod log;
mod mailkey;
mod marker;
mod mode;
mod package;
mod pgp;
mod run;
mod secret;
mod setup;
mod show;
mod socket;
mod storage;
mod teams;
mod vault;
mod waits;

pub use cli::main;

use std::fmt::Display;

use crate::store;

/// Ends the program. The text is for the operator: no secret, no customer.
#[derive(Debug)]
struct Fail {
    code: u8,
    text: String,
}

/// Trying again later may help.
const FAILED: u8 = 1;
/// The operator has to change something first. The service file does not restart on it.
const OPERATOR: u8 = 2;

impl Fail {
    fn new(text: impl Into<String>) -> Fail {
        Fail { code: FAILED, text: text.into() }
    }

    fn operator(text: impl Into<String>) -> Fail {
        Fail { code: OPERATOR, text: text.into() }
    }

    /// Only wrong content stays as it is; what cannot be read now may come back.
    fn io(what: impl Display, e: std::io::Error) -> Fail {
        let code = if store::Error::Io(e.kind().into()).is_lasting() { OPERATOR } else { FAILED };
        Fail { code, text: format!("{what}: {e}") }
    }
}

impl From<store::Error> for Fail {
    fn from(e: store::Error) -> Fail {
        match e {
            store::Error::Locked => Fail::new("The bridge is already running."),
            e if e.is_lasting() => Fail::operator(format!("store: {e}")),
            e => Fail::new(format!("store: {e}")),
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Fail {
        Fail::io("file", e)
    }
}

type Done<T> = Result<T, Fail>;

#[cfg(test)]
fn test_bridge(store: store::Store, dir: &std::path::Path) -> std::sync::Arc<commands::Bridge> {
    let path = dir.join("config.toml");
    let text = format!("door = 'http://127.0.0.1:4050'\ntor = 'off'\ndata_dir = '{}'\nkey_file = '{}'",
        dir.display(), dir.with_extension("key").display());
    std::fs::write(&path, text).expect("config");
    let config = config::Config::load(&path).expect("load");
    let bot = store.bot().expect("read").expect("bot");
    std::sync::Arc::new(run::bridge(config, store, bot).expect("bridge"))
}

#[cfg(test)]
pub(crate) async fn views(store: store::Store, dir: &std::path::Path) -> (serde_json::Value, serde_json::Value) {
    let bridge = test_bridge(store, dir);
    (bridge.clone().answer(commands::Request::Status {}).await, bridge.answer(commands::Request::Customers {}).await)
}

#[cfg(test)]
pub(crate) async fn time_status(store: store::Store, dir: &std::path::Path) -> std::time::Duration {
    let bridge = test_bridge(store, dir);
    let start = std::time::Instant::now();
    let reply = bridge.answer(commands::Request::Status {}).await;
    assert_eq!(reply["ok"], true);
    start.elapsed()
}
