//! What the node behind the door says about its check of customers' text. It speaks for
//! itself alone, never for the DAO. Examples: `tests/capabilities.json`, the same file as
//! `crates/molt-core/tests/capabilities.json` in MoltRepublic.

use serde::Deserialize;
use serde_json::{json, Value};

use super::api::{Doubt, Error};
use crate::json::object_bytes;

const SCHEMA: u64 = 1;

/// What is not understood is `Unknown`, never `On`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    /// Agents of this node do not see a text that has not passed the check.
    On { checker: Checker, paused: bool },
    /// They do.
    Off { paused: bool },
    Unknown(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checker {
    Working,
    /// The last time no word came.
    Unavailable,
    NoRunYet,
    NotSetUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A version without the call.
    NotReported,
    UnknownSchema,
    Unreadable,
    /// Only a DAO that switched the Consulate off refuses this call so.
    SwitchedOff,
    NotSynced,
    InvalidKey,
    RateLimited,
    Busy,
    Unreachable,
    Refused,
}

#[derive(Deserialize)]
struct Schema {
    schema_version: u64,
}

#[derive(Deserialize)]
struct Report {
    scope: Scope,
    consulate: Intake,
    text_precheck: Precheck,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    LocalNode,
}

#[derive(PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Intake {
    Active,
    Paused,
}

#[derive(Deserialize)]
struct Precheck {
    supported: bool,
    configured: bool,
    withholding_enforced: bool,
    last_observed_run: LastRun,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LastRun {
    Ok,
    Unavailable,
    Unknown,
}

impl Protection {
    pub(super) fn read(status: u16, body: &[u8]) -> Protection {
        let schema = object_bytes::<Schema>(body).filter(|_| status == 200);
        match schema.map(|s| s.schema_version) {
            None => return Protection::Unknown(Why::Unreadable),
            Some(SCHEMA) => {}
            Some(_) => return Protection::Unknown(Why::UnknownSchema),
        }
        let Some(Report { scope: Scope::LocalNode, consulate, text_precheck: p }) = object_bytes(body) else {
            return Protection::Unknown(Why::Unreadable);
        };
        let paused = consulate == Intake::Paused;
        match (p.supported, p.withholding_enforced) {
            (true, true) => Protection::On { checker: Checker::of(p.configured, p.last_observed_run), paused },
            (_, false) => Protection::Off { paused },
            (false, true) => Protection::Unknown(Why::Unreadable),
        }
    }

    pub(super) fn of_error(e: &Error) -> Protection {
        Protection::Unknown(match e {
            Error::NotFound => Why::NotReported,
            Error::InvalidKey => Why::InvalidKey,
            Error::Paused(_) => Why::SwitchedOff,
            Error::NotSynced(_) => Why::NotSynced,
            Error::RateLimited(_) => Why::RateLimited,
            Error::Busy(_) => Why::Busy,
            Error::NotSent(_) | Error::MaybeSent(Doubt::Net(_)) => Why::Unreachable,
            Error::MaybeSent(Doubt::Unreadable(_)) => Why::Unreadable,
            _ => Why::Refused,
        })
    }

    /// For machines, with the line for the operator. `scope` is always this node.
    pub fn json(self) -> Value {
        let state = |paused| if paused { "paused" } else { "active" };
        let mut v = match self {
            Protection::On { checker, paused } => {
                json!({"scope": "this_node", "protection": "on", "checker": checker.word(), "consulate": state(paused)})
            }
            Protection::Off { paused } => {
                json!({"scope": "this_node", "protection": "off", "consulate": state(paused)})
            }
            Protection::Unknown(why) => json!({"scope": "this_node", "protection": "unknown", "why": why.word()}),
        };
        v["text"] = json!(self.text());
        v
    }

    pub(crate) fn temporary(self) -> bool {
        matches!(self, Protection::Unknown(
            Why::Unreachable | Why::Busy | Why::NotSynced | Why::RateLimited | Why::SwitchedOff
        ))
    }

    /// For the operator, in one line.
    pub fn text(self) -> String {
        let (said, paused) = match self {
            Protection::On { checker, paused } => (format!("protection on, {}", checker.text()), paused),
            Protection::Off { paused } => ("protection off: its agents read customers' text unchecked".into(), paused),
            Protection::Unknown(why) => (format!("protection unknown: {}", why.text()), false),
        };
        if paused { format!("{said}. The DAO takes no new requests now") } else { said }
    }
}

impl Checker {
    fn of(configured: bool, last: LastRun) -> Checker {
        match last {
            // `configured` is of the command the node starts; a checker may connect by itself
            LastRun::Ok => Checker::Working,
            _ if !configured => Checker::NotSetUp,
            LastRun::Unavailable => Checker::Unavailable,
            LastRun::Unknown => Checker::NoRunYet,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Checker::Working => "working",
            Checker::Unavailable => "unavailable",
            Checker::NoRunYet => "no_run_yet",
            Checker::NotSetUp => "not_set_up",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Checker::Working => "the checker works",
            Checker::Unavailable => "but the checker gave no answer the last time: texts wait",
            Checker::NoRunYet => "no run of the checker seen yet",
            Checker::NotSetUp => "but no checker is set up: texts wait until one connects",
        }
    }
}

impl Why {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Why::NotReported => "not_reported",
            Why::UnknownSchema => "unknown_schema",
            Why::Unreadable => "unreadable",
            Why::SwitchedOff => "paused",
            Why::NotSynced => "not_synced",
            Why::InvalidKey => "invalid_key",
            Why::RateLimited => "rate_limited",
            Why::Busy => "busy",
            Why::Unreachable => "unreachable",
            Why::Refused => "refused",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Why::NotReported => "this version of MoltRepublic does not say",
            Why::UnknownSchema => "a newer version replied than this bridge knows",
            Why::Unreadable => "unreadable reply",
            Why::SwitchedOff => "the DAO switched the Consulate off",
            Why::NotSynced => "the node is not synchronised",
            Why::InvalidKey => "API key refused",
            Why::RateLimited => "too many calls",
            Why::Busy => "the node is busy",
            Why::Unreachable => "no reply from the node",
            Why::Refused => "the node refused the call",
        }
    }
}
