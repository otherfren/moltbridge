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
    /// The organisation the messenger proves; Telegram has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<Private>,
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
    /// Of [`WHYS`], only beside `omitted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_why: Option<String>,
    pub files: Vec<File>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "to", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Event { event: String },
    Message { reference: String },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub name: Private,
    pub mime: Private,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub bot: String,
    pub action: String,
    pub at: u64,
    pub step: Step,
}

#[derive(Clone, Deserialize, Serialize)]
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

/// In its one spelling, lower case.
pub fn is_guid(v: &str) -> bool {
    v.split('-').map(str::len).eq([8, 4, 4, 4, 12]) && v.split('-').all(|s| valid_hex(s, s.len()))
}

pub fn is_guid_pair(v: &str) -> bool {
    v.split_once('/').is_some_and(|(a, b)| is_guid(a) && is_guid(b))
}

/// As the node takes it for `email`.
pub fn is_address(v: &str) -> bool {
    v.len() <= 254 && v.bytes().all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase())
        && v.split_once('@').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('@'))
}

/// A chat id in its one spelling: another would be another context.
fn context(provider: &str, id: &str) -> bool {
    match provider {
        "telegram" => id.len() <= 20 && id.parse::<i64>().is_ok_and(|n| n != 0 && n.to_string() == id),
        "teams" => is_guid_pair(id),
        "email" => is_address(id),
        _ => false,
    }
}

fn reference(s: &str) -> bool {
    (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

impl Signed for Redemption {
    fn signed_as(&self, provider: &str, rid: &str) -> Bytes {
        let code = self.code.expose();
        let chat = self.context.expose();
        if !header(rid, &self.bot) || !valid_hex(&self.op, 64) || !valid_hex(&self.invite, 16)
            || !valid_hex(code, 64) || !context(provider, chat) || self.gen == 0
        {
            return Err("invalid redemption");
        }
        let mut out = fields(&["molt-bridge-redemption-v1", rid, &self.bot, &self.op, &self.invite, code, chat]);
        put(&mut out, self.gen.to_le_bytes());
        Ok(out)
    }
}

impl Signed for Contact {
    fn signed_as(&self, provider: &str, rid: &str) -> Bytes {
        let chat = self.context.expose();
        let name = self.name.expose();
        let username = self.username.as_ref().map(Private::expose);
        let home = self.home.as_ref().map(Private::expose);
        if !header(rid, &self.bot) || !valid_hex(&self.customer, 16) || !context(provider, chat)
            || name.len() > 1024 || username.is_some_and(|s| !(1..=320).contains(&s.len()))
            || home.is_some_and(|s| !(1..=128).contains(&s.len()) || !s.bytes().all(|b| b == b' ' || b.is_ascii_graphic()))
        {
            return Err("invalid contact");
        }
        let mut out = fields(&["molt-bridge-contact-v1", rid, &self.bot, &self.customer, chat]);
        put(&mut out, self.at_ms.to_le_bytes());
        put(&mut out, [u8::from(self.reachable)]);
        put(&mut out, name);
        put(&mut out, username.unwrap_or_default());
        if let Some(home) = home {
            put(&mut out, "home");
            put(&mut out, home);
        }
        Ok(out)
    }
}

impl Event {
    pub fn id(&self) -> String {
        event_id(&self.bot, &self.context_id, self.gen, &self.provider_event)
    }

    pub fn digest(&self, provider: &str, rid: &str) -> Result<String, &'static str> {
        Ok(hex(&Sha256::digest(&self.signed_as(provider, rid)?)))
    }

    /// Whether the id is one of `provider`'s, and `edits` the first version of the message it names.
    fn provider_id(&self, provider: &str) -> bool {
        let small = |s: &str| s.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == s);
        let number = |s: &str| s.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == s);
        let pieces: Vec<&str> = self.provider_event.split(':').collect();
        let first = match (provider, pieces.as_slice()) {
            ("telegram", ["m", id]) if small(id) => None,
            ("telegram", ["e", id, date, update]) if small(id) && small(date) && small(update) => Some(id),
            ("teams", ["m", id]) if number(id) => None,
            ("teams", ["e", id, time]) if number(id) && number(time) => Some(id),
            ("email", ["m", hash]) if valid_hex(hash, 64) => None,
            _ => return false,
        };
        self.edits == first.map(|id| event_id(&self.bot, &self.context_id, self.gen, &format!("m:{id}")))
    }
}

impl Signed for Event {
    fn signed_as(&self, provider: &str, rid: &str) -> Bytes {
        if !header(rid, &self.bot) || !valid_hex(&self.context_id, 64)
            || self.customer != customer_id(&self.bot, &self.context_id) || self.gen == 0
            || !reference(&self.provider_event) || !self.provider_id(provider)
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
            || omitted.is_some_and(|s| !KINDS.contains(&s) && !OTHER_KINDS.contains(&s))
            || (omitted == Some("deleted")
                && (self.edits.is_none() || text.is_some() || !self.files.is_empty() || self.omitted_why.is_some()))
            || self.omitted_why.as_deref().is_some_and(|why| omitted.is_none() || !WHYS.contains(&why))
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
        if let Some(why) = &self.omitted_why {
            put(&mut out, "omitted_why");
            put(&mut out, why);
        }
        Ok(out)
    }
}

impl Signed for Report {
    fn signed_as(&self, _: &str, rid: &str) -> Bytes {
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

/// The words no parser of Telegram's finds: a card of Teams, an edit that deletes, the rest.
pub const OTHER_KINDS: &[&str] = &["card", "deleted", "other"];

/// Why a bridge left a file out: over a limit, not at the messenger any more, not taken.
pub const WHYS: &[&str] = &["too_large", "gone", "refused"];
