use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;

/// Any status a later version adds is `Other`: not finished, ask again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Open,
    CancelRequested,
    Answered,
    Discarded,
    Withdrawn,
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestStatus {
    pub id: String,
    pub status: Status,
    /// Unix seconds. Missing once the content is deleted.
    pub received_at: Option<i64>,
    pub poll_after: Option<Duration>,
    /// The content is deleted, an unread answer included.
    pub expired: bool,
}

/// What the door says to a submit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    pub request: RequestStatus,
    /// False for a request it already had.
    pub created: bool,
}

/// An answer or message the client has not confirmed. Ids are checked for their form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// `answer_id` confirms it.
    Answer { request_id: String, answer_id: String, available_until: Option<i64> },
    /// `about` names the request it follows up.
    Message { id: String, about: Option<String>, available_until: Option<i64> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queue {
    /// Oldest decision first.
    pub entries: Vec<Entry>,
    /// Entries this build cannot read. They must not be confirmed.
    pub unknown: usize,
    pub poll_after: Option<Duration>,
}

#[derive(Deserialize)]
struct RawStatus {
    id: String,
    status: Status,
    received_at: Option<i64>,
    poll_after_seconds: Option<u64>,
    #[serde(default)]
    expired: bool,
}

#[derive(Deserialize)]
struct RawQueue<'a> {
    #[serde(borrow)]
    entries: Vec<&'a RawValue>,
    poll_after_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    answer_id: Option<String>,
    about: Option<String>,
    available_until: Option<i64>,
}

/// 64 lowercase hex digits.
pub(super) fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl RequestStatus {
    pub(super) fn read(body: &[u8]) -> Option<RequestStatus> {
        let r: RawStatus = serde_json::from_slice(body).ok()?;
        is_id(&r.id).then_some(RequestStatus {
            id: r.id,
            status: r.status,
            received_at: r.received_at,
            poll_after: r.poll_after_seconds.map(Duration::from_secs),
            expired: r.expired,
        })
    }
}

impl Queue {
    pub(super) fn read(body: &[u8]) -> Option<Queue> {
        let raw: RawQueue = serde_json::from_slice(body).ok()?;
        let entries: Vec<Entry> = raw.entries.iter().filter_map(|e| Entry::read(e)).collect();
        Some(Queue {
            unknown: raw.entries.len() - entries.len(),
            entries,
            poll_after: raw.poll_after_seconds.map(Duration::from_secs),
        })
    }
}

impl Entry {
    fn read(raw: &RawValue) -> Option<Entry> {
        let e: RawEntry = serde_json::from_str(raw.get()).ok()?;
        let available_until = e.available_until;
        let ids = [Some(&e.id), e.answer_id.as_ref(), e.about.as_ref()];
        if !ids.into_iter().flatten().all(|id| is_id(id)) {
            return None;
        }
        match e.kind.as_str() {
            "answer" => Some(Entry::Answer { request_id: e.id, answer_id: e.answer_id?, available_until }),
            "message" => Some(Entry::Message { id: e.id, about: e.about, available_until }),
            _ => None,
        }
    }
}
