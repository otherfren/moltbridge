use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{customer_id, event_id, fields, hex, put, Signed};
use crate::store::Private;

#[cfg_attr(feature = "testing", derive(Clone, PartialEq, Eq))]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Redemption {
    pub bot: String,
    pub op: String,
    pub invite: String,
    pub code: Private,
    pub context: Private,
    pub gen: u32,
}

#[cfg_attr(feature = "testing", derive(Clone))]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Contact {
    pub bot: String,
    pub customer: String,
    pub context: Private,
    pub at_ms: u64,
    pub reachable: bool,
    pub name: Private,
    pub username: Option<Private>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub bot: String,
    pub customer: String,
    pub context_id: String,
    pub gen: u32,
    pub provider_event: String,
    pub at: u64,
    pub edits: Option<String>,
    pub reply_to: Option<Target>,
    pub text: Option<Private>,
    pub omitted: Option<String>,
    pub files: Vec<File>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "to", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Event { event: String },
    Message { reference: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub name: Private,
    pub mime: Private,
    pub size: u64,
    pub sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub bot: String,
    pub action: String,
    pub at: u64,
    pub step: Step,
}

#[cfg_attr(feature = "testing", derive(Clone))]
#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Begun { parts: Vec<String> },
    Accepted { part: u32, reference: String },
    Refused { part: u32, reason: Private },
    Uncertain { part: u32, reason: Private },
    Done,
    Cancelled,
    Expired,
    CustomerLeft,
}

type Bytes = Result<Zeroizing<Vec<u8>>, &'static str>;

fn valid_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn header(rid: &str, bot: &str) -> bool {
    valid_hex(rid, 64) && valid_hex(bot, 16)
}

fn context(id: &str) -> bool {
    id.len() <= 20 && id.parse::<i64>().is_ok_and(|n| n != 0 && n.to_string() == id)
}

fn reference(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

impl Signed for Redemption {
    fn signed_bytes(&self, rid: &str) -> Bytes {
        let code = self.code.expose();
        let chat = self.context.expose();
        if !header(rid, &self.bot) || !valid_hex(&self.op, 64) || !valid_hex(&self.invite, 16)
            || !valid_hex(code, 64) || !context(chat) || self.gen == 0
        {
            return Err("invalid redemption");
        }
        let mut out = fields(&["molt-bridge-redemption-v1", rid, &self.bot, &self.op, &self.invite, code, chat]);
        put(&mut out, self.gen.to_le_bytes());
        Ok(out)
    }
}

impl Signed for Contact {
    fn signed_bytes(&self, rid: &str) -> Bytes {
        let chat = self.context.expose();
        let name = self.name.expose();
        let username = self.username.as_ref().map(Private::expose);
        if !header(rid, &self.bot) || !valid_hex(&self.customer, 16) || !context(chat)
            || name.len() > 1024 || username.is_some_and(|s| !(1..=64).contains(&s.len()))
        {
            return Err("invalid contact");
        }
        let mut out = fields(&["molt-bridge-contact-v1", rid, &self.bot, &self.customer, chat]);
        put(&mut out, self.at_ms.to_le_bytes());
        put(&mut out, [u8::from(self.reachable)]);
        put(&mut out, name);
        put(&mut out, username.unwrap_or_default());
        Ok(out)
    }
}

impl Event {
    pub fn id(&self) -> String {
        event_id(&self.bot, &self.context_id, self.gen, &self.provider_event)
    }

    pub fn digest(&self, rid: &str) -> Result<String, &'static str> {
        Ok(hex(&Sha256::digest(&self.signed_bytes(rid)?)))
    }

    fn telegram_id(&self) -> bool {
        let number = |s: &str| s.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == s);
        let mut pieces = self.provider_event.split(':');
        let (Some(kind), Some(id)) = (pieces.next(), pieces.next()) else { return false };
        if !number(id) {
            return false;
        }
        match kind {
            "m" => pieces.next().is_none() && self.edits.is_none(),
            "e" => {
                pieces.next().is_some_and(number) && pieces.next().is_some_and(number)
                    && pieces.next().is_none() && self.edits.as_ref().is_some_and(|first| {
                        *first == event_id(&self.bot, &self.context_id, self.gen, &format!("m:{id}"))
                    })
            }
            _ => false,
        }
    }
}

impl Signed for Event {
    fn signed_bytes(&self, rid: &str) -> Bytes {
        if !header(rid, &self.bot) || !valid_hex(&self.context_id, 64)
            || self.customer != customer_id(&self.bot, &self.context_id) || self.gen == 0
            || !reference(&self.provider_event) || !self.telegram_id()
        {
            return Err("invalid event id");
        }
        let (kind, target) = match &self.reply_to {
            None => (0, ""),
            Some(Target::Event { event }) if valid_hex(event, 64) => (1, event.as_str()),
            Some(Target::Message { reference: id }) if reference(id) => (2, id.as_str()),
            _ => return Err("invalid reply target"),
        };
        let text = self.text.as_ref().map(Private::expose);
        let omitted = self.omitted.as_deref();
        if text.is_some_and(|s| !(1..=65_536).contains(&s.len()))
            || omitted.is_some_and(|s| s != "other" && !KINDS.contains(&s))
            || self.files.len() > 8 || (text.is_none() && omitted.is_none() && self.files.is_empty())
        {
            return Err("invalid event content");
        }
        let mut out = fields(&["molt-bridge-event-v1", rid, &self.bot, &self.customer, &self.context_id]);
        put(&mut out, self.gen.to_le_bytes());
        put(&mut out, &self.provider_event);
        put(&mut out, self.at.to_le_bytes());
        put(&mut out, self.edits.as_deref().unwrap_or_default());
        put(&mut out, [kind]);
        put(&mut out, target);
        put(&mut out, text.unwrap_or_default());
        put(&mut out, omitted.unwrap_or_default());
        put(&mut out, (self.files.len() as u32).to_le_bytes());
        for file in &self.files {
            for s in [file.name.expose(), file.mime.expose()] {
                if !(1..=256).contains(&s.len()) {
                    return Err("invalid file description");
                }
                put(&mut out, s);
            }
            if !valid_hex(&file.sha256, 64) {
                return Err("invalid file digest");
            }
            put(&mut out, file.size.to_le_bytes());
            put(&mut out, &file.sha256);
        }
        Ok(out)
    }
}

impl Signed for Report {
    fn signed_bytes(&self, rid: &str) -> Bytes {
        if !header(rid, &self.bot) || !valid_hex(&self.action, 64) {
            return Err("invalid report");
        }
        self.bytes(rid, self.at)
    }
}

impl Report {
    #[cfg(feature = "testing")]
    pub(crate) fn content(&self) -> String {
        hex(&Sha256::digest(self.bytes("", 0).expect("checked report")))
    }

    fn bytes(&self, rid: &str, at: u64) -> Bytes {
        let mut out = fields(&["molt-bridge-report-v1", rid, &self.bot, &self.action]);
        put(&mut out, at.to_le_bytes());
        match &self.step {
            Step::Begun { parts } if (1..=1024).contains(&parts.len()) => {
                put(&mut out, [1]);
                put(&mut out, (parts.len() as u32).to_le_bytes());
                for digest in parts {
                    if !valid_hex(digest, 64) {
                        return Err("invalid part digest");
                    }
                    put(&mut out, digest);
                }
            }
            Step::Accepted { part, reference: id } if *part < 1024 && reference(id) => {
                put(&mut out, [2]);
                put(&mut out, part.to_le_bytes());
                put(&mut out, id);
            }
            Step::Refused { part, reason } | Step::Uncertain { part, reason }
                if *part < 1024 && reason.expose().len() <= 256 =>
            {
                put(&mut out, [if matches!(self.step, Step::Refused { .. }) { 3 } else { 4 }]);
                put(&mut out, part.to_le_bytes());
                put(&mut out, reason.expose());
            }
            Step::Done => put(&mut out, [5]),
            Step::Cancelled => put(&mut out, [6]),
            Step::Expired => put(&mut out, [7]),
            Step::CustomerLeft => put(&mut out, [8]),
            _ => return Err("invalid report step"),
        }
        Ok(out)
    }
}

/// The DAO's words for content that is not passed on. Telegram's parser takes them in this order:
/// an animation also sets `document`, a live photo `photo`, a venue `location`.
pub const KINDS: &[&str] = &[
    "animation", "live_photo", "venue", "audio", "document", "paid_media", "photo", "sticker", "story", "video",
    "video_note", "voice", "widget", "checklist", "contact", "dice", "game", "poll", "location", "invoice", "giveaway",
    "giveaway_winners", "rich_message",
];
