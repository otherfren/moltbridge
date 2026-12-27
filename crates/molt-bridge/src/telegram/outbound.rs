//! Telegram as the way out of the bridge mode.

use super::api::{Api, Download, Error};
use crate::bridge::File;
use crate::flow::bridge::{Got, Messenger, Sent};
use crate::store::TelegramId;

/// Seconds before the next try after a failure that names none.
const AGAIN: u64 = 5;

impl Messenger for Api {
    async fn send(&self, context: &str, text: &str, answers: Option<&str>) -> Sent {
        let Ok(chat) = context.parse::<i64>() else { return Sent::Refused { reason: "no chat", left: false } };
        sent(self.send_reply(TelegramId(chat), text, answers.and_then(message)).await)
    }

    async fn send_file(&self, context: &str, file: &File, bytes: Vec<u8>, answers: Option<&str>) -> Sent {
        let Ok(chat) = context.parse::<i64>() else { return Sent::Refused { reason: "no chat", left: false } };
        let to = answers.and_then(message);
        sent(self.send_document(TelegramId(chat), file.name.expose(), file.mime.expose(), bytes, to).await)
    }

    async fn fetch(&self, reference: &str, max: u64, stopped: &dyn Fn() -> bool) -> Got {
        match self.download(reference, max, stopped).await {
            Download::Bytes(bytes) => Got::Bytes(bytes),
            Download::TooLarge => Got::Never("too large"),
            Download::Gone => Got::Never("gone"),
            Download::Failed(wait) => Got::NotNow { wait: wait.map_or(AGAIN, |w| w.as_secs().clamp(1, 3600)) },
        }
    }
}

fn sent(told: Result<i64, Error>) -> Sent {
    match told {
        Ok(id) => Sent::Accepted { reference: id.to_string() },
        Err(Error::Blocked) => Sent::Refused { reason: "blocked", left: true },
        Err(Error::Rejected { description, .. }) => Sent::Refused { reason: description, left: false },
        Err(Error::RetryAfter(told)) => Sent::NotSent { wait: told.as_secs().clamp(1, 3600) },
        Err(Error::NotSent(_) | Error::BadToken | Error::Conflict) => Sent::NotSent { wait: AGAIN },
        Err(Error::MaybeSent(_)) => Sent::Uncertain { reason: "no answer" },
    }
}

/// The message an event id of the bridge mode names: `m:<message>` or `e:<message>:..`.
fn message(event: &str) -> Option<i64> {
    let mut pieces = event.split(':');
    matches!(pieces.next(), Some("m" | "e")).then(|| pieces.next()?.parse().ok()).flatten()
}
