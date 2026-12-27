//! Telegram as the way out of the bridge mode.

use super::api::{Api, Download, Error};
use crate::flow::bridge::{Attempt, Connector, Got, NoSend, Piece, Sent, Stopping};
use crate::store::TelegramId;

/// Seconds before the next try after a failure that names none.
const AGAIN: u64 = 5;

impl Connector for Api {
    type Ready = Attempt;

    fn ready(&self, attempt: Attempt) -> Result<Attempt, NoSend> {
        if attempt.context.expose().parse::<i64>().is_err() { return Err(NoSend::Refuse("no chat")); }
        match attempt.piece {
            Piece::Whole { .. } => Err(NoSend::Refuse("not one message")),
            _ => Ok(attempt),
        }
    }

    async fn send(&self, a: Attempt, _: &Stopping) -> Sent {
        let Ok(chat) = a.context.expose().parse::<i64>().map(TelegramId) else { return Sent::Refused { reason: "no chat", left: false } };
        let to = a.answers.as_deref().and_then(message);
        match a.piece {
            Piece::Text(text) => sent(self.send_reply(chat, text.expose(), to).await),
            Piece::File { file, bytes } => sent(self.send_document(chat, file.name.expose(), file.mime.expose(), bytes, to).await),
            Piece::Whole { .. } => Sent::Refused { reason: "not one message", left: false },
        }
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
