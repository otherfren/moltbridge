use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;

use super::multipart;
use super::types::{Batch, User};
use crate::json::{object, object_bytes};
use crate::net::{self, Client, Limits, Outcome, Reply, Request};
use crate::store::{Private, TelegramId};

/// Telegram ends a long poll after 50 s by itself.
const POLL_MAX: Duration = Duration::from_secs(49);
const CONNECT: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(20);
const SMALL_REPLY: usize = 1 << 20;
const BATCH_REPLY: usize = 8 << 20;
/// A file of 20 MB at a megabit a second.
const FILE: Duration = Duration::from_secs(160);
/// When Telegram says 429 without a time.
const RETRY_DEFAULT: Duration = Duration::from_secs(5);

/// What is told of Telegram's words: the rest could quote a message.
const DESCRIPTIONS: &[&str] = &[
    "file is too big", "chat not found", "message is too long", "message text is empty", "text must be encoded in UTF-8",
    "PEER_ID_INVALID",
];

/// Never carries the token, nor words of Telegram that this build does not know.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("telegram: too many requests, retry after {} s", .0.as_secs())]
    RetryAfter(Duration),
    #[error("telegram: blocked by the customer")]
    Blocked,
    #[error("telegram: another poller or a webhook is active")]
    Conflict,
    #[error("telegram: token refused")]
    BadToken,
    #[error("telegram: rejected with {status}: {description}")]
    Rejected { status: u16, description: &'static str },
    #[error("telegram: not sent, {0}")]
    NotSent(net::Error),
    #[error("telegram: maybe sent, {0}")]
    MaybeSent(Doubt),
}

/// Why it is not known whether Telegram acted.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Doubt {
    #[error("{0}")]
    Net(net::Error),
    #[error("server error {0}")]
    Server(u16),
    #[error("unreadable reply with status {0}")]
    Unreadable(u16),
}

pub struct Api {
    http: Client,
    token: Mutex<Private>,
    renewed: tokio::sync::Notify,
}

impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Api({:?})", self.http)
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    ok: bool,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error_code: Option<i64>,
    description: Option<String>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

#[derive(Deserialize)]
struct FileTold {
    file_path: Option<Private>,
}

/// What came of asking for a customer's file.
#[derive(Debug, PartialEq, Eq)]
pub enum Download {
    Bytes(Vec<u8>),
    TooLarge,
    /// Telegram has it no more, or names a place the bridge does not go to.
    Gone,
    /// Worth another try, after this long if Telegram said so.
    Failed(Option<Duration>),
}

/// A place below Telegram's file root: plain names between single slashes, nothing that leads elsewhere.
fn below(path: &str) -> bool {
    let name = |s: &str| !s.is_empty() && s != "." && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    path.len() <= 512 && path.split('/').all(name)
}

#[derive(Deserialize)]
struct SentMessage {
    message_id: i64,
}

impl Api {
    /// `BadToken` for a token that would not fit into a path.
    pub fn new(http: Client, token: Private) -> Result<Api, Error> {
        fits(&token)?;
        Ok(Api { http, token: Mutex::new(token), renewed: tokio::sync::Notify::new() })
    }

    /// Takes effect with the next call. The caller checks that it is the same bot's.
    pub fn set_token(&self, token: Private) -> Result<(), Error> {
        fits(&token)?;
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = token;
        self.renewed.notify_one();
        Ok(())
    }

    /// Ends once a token was set since the last time this ended: a pause for a refused token need not be waited out.
    pub async fn renewed(&self) {
        self.renewed.notified().await;
    }

    /// See [`Client::last_reply`].
    pub fn last_reply(&self) -> Option<(Instant, i64)> {
        self.http.last_reply()
    }

    pub async fn get_me(&self) -> Result<User, Error> {
        self.call("getMe", None, limits(Duration::ZERO, SMALL_REPLY), |raw| object(raw.get())).await
    }

    /// Confirms every update below `offset`.
    pub async fn get_updates(&self, offset: Option<i64>, limit: u8, wait: Duration) -> Result<Batch, Error> {
        let wait = wait.min(POLL_MAX);
        let mut body = json!({
            "limit": limit,
            "timeout": wait.as_secs(),
            "allowed_updates": ["message", "edited_message", "my_chat_member"],
        });
        if let Some(offset) = offset {
            body["offset"] = json!(offset);
        }
        let read = |raw: &RawValue| serde_json::from_str::<Vec<&RawValue>>(raw.get()).ok().map(|v| Batch::read(&v));
        self.call("getUpdates", Some(body), limits(wait, BATCH_REPLY), read).await
    }

    /// Plain text. Returns the message id.
    pub async fn send_message(&self, chat: TelegramId, text: &str) -> Result<i64, Error> {
        self.send_reply(chat, text, None).await
    }

    /// The same, shown as a reply to `to` while that message exists.
    pub async fn send_reply(&self, chat: TelegramId, text: &str, to: Option<i64>) -> Result<i64, Error> {
        let mut body = json!({
            "chat_id": chat.0,
            "text": text,
            "link_preview_options": {"is_disabled": true},
        });
        if let Some(id) = to {
            body["reply_parameters"] = json!({"message_id": id, "allow_sending_without_reply": true});
        }
        let read = |raw: &RawValue| object::<SentMessage>(raw.get()).map(|m| m.message_id);
        let sent = self.call("sendMessage", Some(body), limits(Duration::ZERO, SMALL_REPLY), read).await;
        sent.map_err(|e| match e {
            Error::Rejected { status: 403, .. } => Error::Blocked,
            e => e,
        })
    }

    /// A file under `name`, without a caption. Returns the message id.
    pub async fn send_document(&self, chat: TelegramId, name: &str, mime: &str, bytes: Vec<u8>, to: Option<i64>) -> Result<i64, Error> {
        let mut fields = vec![("chat_id", chat.0.to_string())];
        if let Some(id) = to {
            fields.push(("reply_parameters", json!({"message_id": id, "allow_sending_without_reply": true}).to_string()));
        }
        let unsent = |kind| Error::NotSent(net::Error { host: String::new(), kind });
        let boundary = multipart::boundary(&fields, &bytes).ok_or_else(|| unsent(net::Kind::Random))?;
        let body = multipart::body(&boundary, &fields, "document", name, mime, bytes);
        let path = format!("/bot{}/sendDocument", self.token.lock().unwrap_or_else(PoisonError::into_inner).expose());
        let request = Request::post_as(path, &format!("multipart/form-data; boundary={boundary}"), body);
        let read = |raw: &RawValue| object::<SentMessage>(raw.get()).map(|m| m.message_id);
        let sent = match self.http.exchange(&request, limits(FILE, SMALL_REPLY)).await {
            Outcome::NotSent(e) => Err(Error::NotSent(e)),
            Outcome::MaybeSent(e) => Err(Error::MaybeSent(Doubt::Net(e))),
            Outcome::Reply(reply) => judge(&reply, read),
        };
        sent.map_err(|e| match e {
            Error::Rejected { status: 403, .. } => Error::Blocked,
            e => e,
        })
    }

    /// A customer's file by Telegram's id of it, cut off at `max` bytes whatever Telegram said of its size.
    /// It takes two calls: the second does not begin once `stopped` says so.
    pub async fn download(&self, file_id: &str, max: u64, stopped: &dyn Fn() -> bool) -> Download {
        let read = |raw: &RawValue| object::<FileTold>(raw.get());
        let told = self.call("getFile", Some(json!({"file_id": file_id})), limits(Duration::ZERO, SMALL_REPLY), read).await;
        let path = match told {
            Ok(FileTold { file_path: Some(path) }) if below(path.expose()) => path,
            Ok(_) => return Download::Gone,
            Err(Error::Rejected { description: "file is too big", .. }) => return Download::TooLarge,
            Err(Error::Rejected { .. } | Error::Blocked) => return Download::Gone,
            Err(Error::RetryAfter(wait)) => return Download::Failed(Some(wait)),
            Err(_) => return Download::Failed(None),
        };
        if stopped() { return Download::Failed(None); }
        // the address holds the token: it is built here and shown nowhere
        let path = format!("/file/bot{}/{}", self.token.lock().unwrap_or_else(PoisonError::into_inner).expose(), path.expose());
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        match self.http.exchange(&Request::get(path).whole(max), limits(FILE, SMALL_REPLY)).await {
            Outcome::Reply(reply) if reply.status == 200 => Download::Bytes(reply.body),
            // a redirect is not followed
            Outcome::Reply(reply) if matches!(reply.status, 300..=399 | 400 | 404 | 410) => Download::Gone,
            Outcome::Reply(reply) => Download::Failed(reply.retry_after),
            Outcome::MaybeSent(e) if e.kind == net::Kind::TooLarge => Download::TooLarge,
            Outcome::NotSent(_) | Outcome::MaybeSent(_) => Download::Failed(None),
        }
    }

    async fn call<T>(
        &self,
        method: &str,
        body: Option<serde_json::Value>,
        limits: Limits,
        read: impl FnOnce(&RawValue) -> Option<T>,
    ) -> Result<T, Error> {
        let path = format!("/bot{}/{method}", self.token.lock().unwrap_or_else(PoisonError::into_inner).expose());
        let request = match body {
            Some(body) => Request::post(path, body.to_string()),
            None => Request::get(path),
        };
        match self.http.exchange(&request, limits).await {
            Outcome::NotSent(e) => Err(Error::NotSent(e)),
            Outcome::MaybeSent(e) => Err(Error::MaybeSent(Doubt::Net(e))),
            Outcome::Reply(reply) => judge(&reply, read),
        }
    }
}

fn fits(token: &Private) -> Result<(), Error> {
    let fits = token.expose().split_once(':').is_some_and(|(id, secret)| {
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        !id.is_empty() && !secret.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && secret.bytes().all(word)
    });
    fits.then_some(()).ok_or(Error::BadToken)
}

fn judge<T>(reply: &Reply, read: impl FnOnce(&RawValue) -> Option<T>) -> Result<T, Error> {
    let status = reply.status;
    if status >= 500 {
        return Err(Error::MaybeSent(Doubt::Server(status)));
    }
    let unreadable = Error::MaybeSent(Doubt::Unreadable(status));
    let Some(e) = object_bytes::<Envelope>(&reply.body) else { return Err(unreadable) };
    // anything short of a whole, consistent refusal may hide a message that went out
    if !e.ok && (e.error_code != Some(status.into()) || e.result.is_some()) {
        return Err(unreadable);
    }
    Err(match (status, e.ok) {
        (200..=299, true) => return e.result.and_then(read).ok_or(unreadable),
        (429, false) => {
            let told = e.parameters.and_then(|p| p.retry_after).map(Duration::from_secs);
            Error::RetryAfter(told.or(reply.retry_after).unwrap_or(RETRY_DEFAULT))
        }
        (409, false) => Error::Conflict,
        (401 | 404, false) => Error::BadToken,
        (400..=499, false) => Error::Rejected { status, description: known(&e.description.unwrap_or_default()) },
        _ => unreadable,
    })
}

fn known(description: &str) -> &'static str {
    let reason = description.split_once(": ").map_or(description, |(_, reason)| reason);
    DESCRIPTIONS.iter().find(|d| **d == reason).copied().unwrap_or("other reason")
}

fn limits(wait: Duration, reply: usize) -> Limits {
    Limits { connect: CONNECT, total: CONNECT + wait + ANSWER, reply }
}
