//! The way out to a chat in Teams: every part of a voted reply is one message without formatting.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use super::api::{Api, Fault, Posted};
use super::service;
use crate::bridge::{ActionView, Place};
use crate::flow::bridge::{self as flow, Attempt, Got, NoSend, Piece, Sent, Stopping};
use crate::json::object_bytes;
use crate::net::Reply;
use crate::store::{Private, Store};

/// UTF-16 units of one message: 40 KB, and Microsoft advises to stay below 80 with everything around it.
pub const PART_MAX: usize = 20_000;

const SECRET: &str = "Microsoft refused the client secret - set a new one with new-token";
const TOKEN: &str = "Microsoft refused the bot's token - is the bot still registered?";
const BANNED: &str = "an administrator turned the bot off";
const AWAY: &str = "Microsoft cannot be reached";
const NO_CHAT: &str = "chat not known here until the customer writes again";
const NO_FILES: &str = "files not supported";
const UNSURE: &str = "no clear answer from Teams";
const STORE: &str = "the store cannot be read";

/// Seconds before the next try when Microsoft names none.
const AGAIN: u64 = 60;

/// Something is wrong that is no single customer's.
#[derive(Clone, Copy)]
struct Trouble {
    since: Instant,
    why: &'static str,
    /// Nothing is tried before then: it is the operator's to put right.
    until: Option<Instant>,
}

pub struct Connector {
    store: Arc<Store>,
    api: Arc<Api>,
    trouble: Mutex<Option<Trouble>>,
    /// How long a refused secret or token rests, and a bot turned off.
    pause: Duration,
}

pub struct Message {
    place: Place,
    json: Vec<u8>,
}

impl Connector {
    pub fn new(store: Arc<Store>, api: Arc<Api>) -> Connector {
        Connector { store, api, trouble: Mutex::default(), pause: Duration::from_secs(900) }
    }

    pub fn renew_secret(&self, new: Private) {
        self.api.renew_secret(new);
        *self.state() = None;
    }

    /// What keeps messages from leaving, and since when.
    pub fn trouble(&self) -> Option<(Duration, &'static str)> {
        self.state().map(|t| (t.since.elapsed(), t.why))
    }

    fn state(&self) -> MutexGuard<'_, Option<Trouble>> {
        self.trouble.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self, why: &'static str, rest: bool) {
        let mut t = self.state();
        let since = t.filter(|t| t.why == why).map_or_else(Instant::now, |t| t.since);
        *t = Some(Trouble { since, why, until: rest.then(|| Instant::now() + self.pause) });
    }

    fn place(&self, context: &str) -> Result<Place, NoSend> {
        if let Some(t) = self.state().filter(|t| t.until.is_some_and(|until| until > Instant::now())) {
            return Err(NoSend::Wait(t.why));
        }
        let place = self.store.place_at(context).map_err(|_| NoSend::Wait(STORE))?;
        match place.filter(|p| service(p.service.expose()).is_some()) {
            Some(place) => Ok(place),
            None if self.store.chat_in_check(context).map_err(|_| NoSend::Wait(STORE))? => Err(NoSend::Soon),
            None => Err(NoSend::Refuse(NO_CHAT)),
        }
    }

    fn judge(&self, reply: &Reply) -> Sent {
        #[derive(Deserialize)]
        struct Taken { id: String }
        #[derive(Deserialize)]
        struct Refusal { error: Code }
        #[derive(Deserialize)]
        struct Code { code: String }

        let refused = |reason, left| Sent::Refused { reason, left };
        let said = match reply.status {
            200 | 201 => match object_bytes::<Taken>(&reply.body) {
                Some(t) if (1..=256).contains(&t.id.len()) && t.id.bytes().all(|b| b.is_ascii_graphic()) => Sent::Accepted { reference: t.id },
                _ => return Sent::Uncertain { reason: UNSURE },
            },
            429 => return not_sent(reply.retry_after),
            403 => match object_bytes::<Refusal>(&reply.body).as_ref().map_or("", |r| r.error.code.as_str()) {
                "ConversationBlockedByUser" | "MessageWritesBlocked" => refused("blocked", true),
                "BotNotInConversationRoster" | "ForbiddenOperationException" => refused("the app was removed", true),
                "BotDisabledByAdmin" => {
                    self.note(BANNED, true);
                    return not_sent(None);
                }
                _ => refused("Teams refused it", false),
            },
            400 | 404 | 413 => refused("Teams refused it", false),
            // Microsoft advises to repeat most of these, and names no key against a second message
            _ => return Sent::Uncertain { reason: UNSURE },
        };
        *self.state() = None;
        said
    }
}

fn not_sent(told: Option<Duration>) -> Sent {
    Sent::NotSent { wait: told.map_or(AGAIN, |w| w.as_secs().clamp(1, 3600)) }
}

/// The message an event id names: `m:<message>` or `e:<message>:..`.
fn message(event: &str) -> Option<&str> {
    let mut pieces = event.split(':');
    matches!(pieces.next(), Some("m" | "e")).then(|| pieces.next()).flatten()
}

impl flow::Connector for Connector {
    type Ready = Message;

    fn check(&self, context: &str, _: &ActionView) -> Result<(), NoSend> {
        self.place(context).map(|_| ())
    }

    async fn fetch(&self, reference: &str, max: u64, stopped: &dyn Fn() -> bool) -> Got {
        if stopped() { return Got::NotNow { wait: 0 }; }
        super::files::download(&self.api, reference, max, stopped).await
    }

    fn no_files(&self) -> Option<&'static str> { Some(NO_FILES) }

    fn ready(&self, a: Attempt) -> Result<Message, NoSend> {
        let text = match a.piece {
            Piece::Text(text) => text,
            Piece::File { .. } => return Err(NoSend::Refuse(NO_FILES)),
            Piece::Whole { .. } => return Err(NoSend::Refuse("not one message")),
        };
        let place = self.place(a.context.expose())?;
        let mut json = json!({"type": "message", "textFormat": "plain", "text": text.expose()});
        if let Some(id) = a.answers.as_deref().and_then(message) { json["replyToId"] = id.into(); }
        Ok(Message { place, json: json.to_string().into_bytes() })
    }

    async fn send(&self, m: Message, stop: &Stopping) -> Sent {
        match self.api.post(&m.place, &m.json, stop.asked()).await {
            Posted::Reply(reply) => self.judge(&reply),
            Posted::Lost => Sent::Uncertain { reason: UNSURE },
            Posted::Stopped => Sent::NotSent { wait: 0 },
            Posted::Not(Fault::Certificate) => {
                self.note("Microsoft login failed - check the certificate and renew with new-token", true);
                not_sent(None)
            }
            Posted::Not(Fault::Secret) => {
                self.note(SECRET, true);
                not_sent(None)
            }
            Posted::Not(Fault::Status(401, _)) => {
                self.note(TOKEN, true);
                not_sent(None)
            }
            Posted::Not(Fault::Status(_, wait)) => {
                self.note(AWAY, false);
                not_sent(wait)
            }
            Posted::Not(Fault::Net) => {
                self.note(AWAY, false);
                not_sent(None)
            }
        }
    }
}

#[cfg(test)]
mod tests;
