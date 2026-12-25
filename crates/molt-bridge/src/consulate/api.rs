use std::time::{Duration, Instant};

use serde::Deserialize;

use super::node::{Protection, Why};
use super::types::{is_id, Accepted, DaoMessage, Queue, RequestResult, RequestStatus};
use crate::json::object_bytes;
use crate::net::{self, Client, Kind, Limits, Outcome, Reply, Request};
use crate::store::Private;

/// The guide's codes. Whoever holds the port could echo the call as one.
const CODES: &[&str] = &[
    "bad_request", "invalid_key", "forbidden", "not_found", "conflict", "too_large", "rate_limited", "limit_open",
    "not_synced", "paused", "busy",
];

/// Never carries the key, nor anything the door wrote.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("door: call refused as malformed")]
    BadRequest,
    #[error("door: API key refused")]
    InvalidKey,
    #[error("door: call refused, not addressed as a local client")]
    Forbidden,
    #[error("door: not found")]
    NotFound,
    #[error("door: idempotency key used for other content")]
    Conflict,
    #[error("door: too large")]
    TooLarge,
    #[error("door: too many open requests")]
    LimitOpen,
    #[error("door: too many calls, retry after {} s", .0.as_secs())]
    RateLimited(Duration),
    #[error("door: not synchronised, retry after {} s", .0.as_secs())]
    NotSynced(Duration),
    #[error("door: paused, retry after {} s", .0.as_secs())]
    Paused(Duration),
    #[error("door: busy, retry after {} s", .0.as_secs())]
    Busy(Duration),
    /// One of the guide's codes with another status than its own, or `other`.
    #[error("door: refused with {status} {code}")]
    Unknown { status: u16, code: &'static str, retry_after: Option<Duration> },
    #[error("door: not sent, {0}")]
    NotSent(net::Error),
    #[error("door: maybe sent, {0}")]
    MaybeSent(Doubt),
}

/// Why it is not known whether the door acted.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Doubt {
    #[error("{0}")]
    Net(net::Error),
    #[error("unreadable reply with status {0}")]
    Unreadable(u16),
}

/// The key comes with each call: a body is repeated with the one it was first sent with.
#[derive(Debug)]
pub struct Api {
    http: Client,
}

/// Below the 30 s after which the door calls a slow body malformed.
const LIMITS: Limits =
    Limits { connect: Duration::from_secs(5), total: Duration::from_secs(20), reply: 1 << 20 };

/// An operator waits for it.
const PROTECTION: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
struct Refusal {
    error: String,
    retry_after_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct Confirmed {
    id: String,
}

impl Api {
    pub fn new(http: Client) -> Api {
        Api { http }
    }

    /// See [`Client::last_reply`].
    pub fn last_reply(&self) -> Option<(Instant, i64)> {
        self.http.last_reply()
    }

    /// `body` goes out byte for byte.
    pub async fn submit(&self, key: &Private, body: &Private) -> Result<Accepted, Error> {
        let reply = self.call(key, Request::post("/v1/requests", body.expose())).await?;
        let created = reply.status == 201;
        let request = RequestStatus::read(&reply.body).filter(|_| created || reply.status == 200);
        Ok(Accepted { request: request.ok_or(unreadable(&reply))?, created })
    }

    pub async fn status(&self, key: &Private, request_id: &str) -> Result<RequestStatus, Error> {
        let reply = self.call(key, Request::get(format!("/v1/requests/{}/status", fit(request_id)?))).await?;
        let status = RequestStatus::read(&reply.body).filter(|s| reply.status == 200 && s.id == request_id);
        status.ok_or(unreadable(&reply))
    }

    pub async fn result(&self, key: &Private, request_id: &str) -> Result<RequestResult, Error> {
        let reply = self.call(key, Request::get(format!("/v1/requests/{}/result", fit(request_id)?))).await?;
        let result = RequestResult::read(&reply.body).filter(|r| reply.status == 200 && r.request.id == request_id);
        result.ok_or(unreadable(&reply))
    }

    pub async fn message(&self, key: &Private, id: &str) -> Result<DaoMessage, Error> {
        let reply = self.call(key, Request::get(format!("/v1/messages/{}", fit(id)?))).await?;
        let message = DaoMessage::read(&reply.body).filter(|m| reply.status == 200 && m.id == id);
        message.ok_or(unreadable(&reply))
    }

    pub async fn queue(&self, key: &Private) -> Result<Queue, Error> {
        let reply = self.call(key, Request::get("/v1/queue")).await?;
        Queue::read(&reply.body).filter(|_| reply.status == 200).ok_or(unreadable(&reply))
    }

    /// `id` is an `answer_id` or a message id. Confirming twice does no harm.
    pub async fn confirm(&self, key: &Private, id: &str) -> Result<(), Error> {
        let reply = self.call(key, Request::post(format!("/v1/queue/{}/confirm", fit(id)?), "")).await?;
        let confirmed = object_bytes::<Confirmed>(&reply.body).filter(|c| reply.status == 200 && c.id == id);
        confirmed.map(|_| ()).ok_or(unreadable(&reply))
    }

    /// How this one node treats customers' text. Whatever goes wrong reads as unknown.
    pub async fn protection(&self, key: &Private) -> Protection {
        let call = self.call(key, Request::get("/v1/capabilities"));
        match tokio::time::timeout(PROTECTION, call).await {
            Ok(Ok(reply)) => Protection::read(reply.status, &reply.body),
            Ok(Err(e)) => Protection::of_error(&e),
            Err(_) => Protection::Unknown(Why::Unreachable),
        }
    }

    /// Any reply that is no error.
    async fn call(&self, key: &Private, request: Request) -> Result<Reply, Error> {
        match self.http.exchange(&request.bearer(key.expose()), LIMITS).await {
            // the paths are ours, so it is the key that fits no header
            Outcome::NotSent(e) if e.kind == Kind::Request => Err(Error::InvalidKey),
            Outcome::NotSent(e) => Err(Error::NotSent(e)),
            Outcome::MaybeSent(e) => Err(Error::MaybeSent(Doubt::Net(e))),
            Outcome::Reply(reply) if reply.status >= 400 => Err(refused(&reply)),
            Outcome::Reply(reply) => Ok(reply),
        }
    }
}

/// An id that would change the path names nothing at the door.
fn fit(id: &str) -> Result<&str, Error> {
    is_id(id).then_some(id).ok_or(Error::NotFound)
}

fn unreadable(reply: &Reply) -> Error {
    Error::MaybeSent(Doubt::Unreadable(reply.status))
}

fn refused(reply: &Reply) -> Error {
    let Some(r) = object_bytes::<Refusal>(&reply.body) else { return unreadable(reply) };
    let told = r.retry_after_seconds.map(Duration::from_secs).or(reply.retry_after);
    let after = |default| told.unwrap_or(Duration::from_secs(default));
    match (reply.status, r.error.as_str()) {
        (400, "bad_request") => Error::BadRequest,
        (401, "invalid_key") => Error::InvalidKey,
        (403, "forbidden") => Error::Forbidden,
        (404, "not_found") => Error::NotFound,
        (409, "conflict") => Error::Conflict,
        (413, "too_large") => Error::TooLarge,
        (429, "limit_open") => Error::LimitOpen,
        (429, "rate_limited") => Error::RateLimited(after(60)),
        (503, "not_synced") => Error::NotSynced(after(60)),
        (503, "paused") => Error::Paused(after(3600)),
        (503, "busy") => Error::Busy(after(10)),
        (status, code) => Error::Unknown { status, code: known(code), retry_after: told },
    }
}

fn known(code: &str) -> &'static str {
    CODES.iter().find(|c| **c == code).copied().unwrap_or("other")
}
