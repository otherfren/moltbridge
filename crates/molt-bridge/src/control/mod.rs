//! The binary: setup, the service, and the operator's commands over a local socket.

mod check;
mod cli;
mod commands;
mod config;
mod lock;
mod log;
mod marker;
mod run;
mod secret;
mod setup;
mod show;
mod socket;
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

type Done<T> = Result<T, Fail>;
