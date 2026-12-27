//! One line per event on stderr, `key=value`. Not `tracing`: with it a library's own events
//! could get in.

use std::fmt::{self, Display, Write as _};
use std::io::Write as _;

use crate::flow::{answers, submit};
use crate::telegram;

#[must_use]
pub(super) struct Line(String);

pub(super) fn info(event: &str) -> Line {
    Line(format!("level=info event={event}"))
}

pub(super) fn warn(event: &str) -> Line {
    Line(format!("level=warn event={event}"))
}

/// Somebody has to do something.
pub(super) fn alert(event: &str) -> Line {
    Line(format!("level=alert event={event}"))
}

impl Line {
    pub fn with(mut self, key: &str, value: impl Display) -> Line {
        let value = value.to_string();
        let plain = !value.is_empty() && value.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '=' | '\\'));
        let _ = if plain { write!(self.0, " {key}={value}") } else { write!(self.0, " {key}={value:?}") };
        self
    }

    pub fn write(self) {
        // a closed stderr must not end the bridge
        let _ = writeln!(std::io::stderr().lock(), "{}", self.0);
    }
}

impl Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(super) fn word(value: impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

pub(super) fn updates(e: &telegram::Event) -> Line {
    use telegram::Event::*;
    match e {
        Batch { received, unreadable, result } => {
            let dropped: u64 = result.dropped.iter().map(|d| d.count).sum();
            let line = if dropped > 0 { warn("updates") } else { info("updates") };
            line.with("received", received)
                .with("unreadable", unreadable)
                .with("messages", result.added)
                .with("strangers", result.refused)
                .with("admitted", result.admitted.len())
                .with("dropped", dropped)
        }
        Failed { error: error @ (telegram::Error::BadToken | telegram::Error::Conflict), pause } => {
            alert("updates_failed").with("error", error).with("retry_s", pause.as_secs())
        }
        Failed { error, pause } => warn("updates_failed").with("error", error).with("retry_s", pause.as_secs()),
        Stuck { unreadable, pause } => {
            alert("updates_stuck").with("unreadable", unreadable).with("retry_s", pause.as_secs())
        }
        Back => info("updates_back"),
    }
}

pub(super) fn teams(e: &crate::teams::Event) -> Line {
    use crate::teams::Event::*;
    match e {
        Refused(r) => warn("calls_refused").with("token", r.token).with("tenant", r.tenant).with("guest", r.guest),
        Keys { fetched: true } => info("teams_keys"),
        Keys { fetched: false } => warn("teams_keys_failed"),
        Unasked(fault) => warn("customer_not_checked").with("error", fault),
    }
}

pub(super) fn submit(e: &submit::Event) -> Line {
    use submit::Event::*;
    match e {
        Taken { key, request_id, created } => {
            info("taken").with("message", key.as_str()).with("request", request_id).with("created", created)
        }
        Answered { key } => info("answered").with("message", key.as_str()),
        Ended { key, why } => info("ended").with("message", key.as_str()).with("why", word(why)),
        Failed { call, error, pause } => warn("door_failed")
            .with("call", if *call == submit::Call::Submit { "submit" } else { "status" })
            .with("error", error)
            .with("retry_s", pause.as_secs()),
        KeyRefused { generation } => alert("key_refused").with("generation", generation),
        Rekeyed { key, generation } => info("rekeyed").with("message", key.as_str()).with("generation", generation),
        Missing { key } => warn("missing").with("message", key.as_str()),
        Undecided { key } => alert("undecided").with("message", key.as_str()),
    }
}

pub(super) fn answers(e: &answers::Event) -> Line {
    use answers::Event::*;
    match e {
        Stored { id, request_id, parts } => {
            info("stored").with("answer", id).with("request", request_id).with("parts", parts)
        }
        Sent { id, part } => info("sent").with("answer", id).with("part", part + 1),
        Confirmed { id } => info("confirmed").with("answer", id),
        Withdrawn { id } => info("withdrawn").with("answer", id),
        Uncertain { id, request_id, part } => {
            alert("uncertain").with("answer", id).with("request", request_id).with("part", part + 1)
        }
        Failed { id, request_id, error } => {
            alert("failed").with("answer", id).with("request", request_id).with("error", error)
        }
        Unclaimed { id, why } => warn("unclaimed").with("answer", id).with("why", word(why)),
        Gone { id } => warn("gone").with("answer", id),
        ReportAnswered { id, request_id } => info("report_answered").with("answer", id).with("request", request_id),
        Unreadable { entries } => warn("queue_unreadable").with("entries", entries),
        NotSent { error, pause } => warn("not_sent").with("error", error).with("retry_s", pause.as_secs()),
        DoorFailed { call, error, pause } => {
            warn("door_failed").with("call", call_name(*call)).with("error", error).with("retry_s", pause.as_secs())
        }
        KeyRefused { generation } => alert("key_refused").with("generation", generation),
    }
}

pub(super) fn call_name(call: answers::Call) -> &'static str {
    match call {
        answers::Call::Queue => "queue",
        answers::Call::Read => "read",
        answers::Call::Confirm => "confirm",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_cannot_make_a_second_field_or_line() {
        let line = info("x").with("a", "b").with("c", "d e=f\nlevel=alert").with("g", "").to_string();
        assert_eq!(line, r#"level=info event=x a=b c="d e=f\nlevel=alert" g="""#);
    }
}
