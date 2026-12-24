use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::json::{object, object_bytes};
use crate::store::Private;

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

/// Text of an answer or message. Its `json` is not for the customer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// Confirms it.
    pub id: String,
    pub text: Option<Private>,
    pub has_json: bool,
    /// Answers of the same request that no longer hold.
    pub replaces: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestResult {
    pub request: RequestStatus,
    /// While the status is `Answered` and the content is not deleted.
    pub answer: Option<Answer>,
}

/// A message of the DAO's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaoMessage {
    pub id: String,
    /// The request it follows up.
    pub about: Option<String>,
    pub text: Option<Private>,
    pub has_json: bool,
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
struct RawAnswer<'a> {
    answer_id: Option<String>,
    text: Option<Private>,
    #[serde(borrow)]
    json: Option<&'a RawValue>,
    #[serde(default)]
    replaces: Vec<String>,
}

#[derive(Deserialize)]
struct RawMessage<'a> {
    id: String,
    about: Option<String>,
    text: Option<Private>,
    #[serde(borrow)]
    json: Option<&'a RawValue>,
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
        let r: RawStatus = object_bytes(body)?;
        is_id(&r.id).then_some(RequestStatus {
            id: r.id,
            status: r.status,
            received_at: r.received_at,
            poll_after: r.poll_after_seconds.map(Duration::from_secs),
            expired: r.expired,
        })
    }
}

impl RequestResult {
    pub(super) fn read(body: &[u8]) -> Option<RequestResult> {
        let a: RawAnswer = object_bytes(body)?;
        let request = RequestStatus::read(body)?;
        if request.status != Status::Answered || request.expired {
            return Some(RequestResult { request, answer: None });
        }
        let id = a.answer_id.filter(|id| is_id(id))?;
        let fits = (a.text.is_some() || a.json.is_some()) && a.replaces.iter().all(|id| is_id(id));
        let answer = Answer { id, text: a.text, has_json: a.json.is_some(), replaces: a.replaces };
        fits.then_some(RequestResult { request, answer: Some(answer) })
    }
}

impl DaoMessage {
    pub(super) fn read(body: &[u8]) -> Option<DaoMessage> {
        let m: RawMessage = object_bytes(body)?;
        let fits = (m.text.is_some() || m.json.is_some()) && [Some(&m.id), m.about.as_ref()].into_iter().flatten().all(|id| is_id(id));
        fits.then_some(DaoMessage { id: m.id, about: m.about, text: m.text, has_json: m.json.is_some() })
    }
}

impl Queue {
    pub(super) fn read(body: &[u8]) -> Option<Queue> {
        let raw: RawQueue = object_bytes(body)?;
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
        let e: RawEntry = object(raw.get())?;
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
