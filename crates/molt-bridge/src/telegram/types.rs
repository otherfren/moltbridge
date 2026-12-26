use std::collections::BTreeMap;
use std::ops::Range;

use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::json::object;
use crate::bridge::Carried;
use crate::store::{Private, TelegramId};

/// One `getUpdates` reply, in the order received.
#[derive(Debug, Default)]
pub struct Batch {
    pub updates: Vec<Update>,
    /// Skipped, but confirmed with the rest.
    pub unreadable: usize,
    /// Last received id + 1. `None` when no id could be read.
    pub next_offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub id: i64,
    pub content: Content,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Message(Message),
    Edited(Message),
    /// The bot's own standing in a private chat: false when the user blocked it.
    Reachable { chat: TelegramId, at: i64, reachable: bool },
    /// Groups, channels and every kind of update not asked for.
    Other,
}

/// A message in a private chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub from: User,
    pub message_id: i64,
    pub date: i64,
    pub edit_date: Option<i64>,
    pub reply_to: Option<i64>,
    /// That message is the bot's.
    pub reply_to_bot: bool,
    /// Text or caption.
    pub text: Option<Private>,
    /// Kind of content besides text.
    pub omitted: Option<&'static str>,
    /// The file of that kind, if it is one the bridge brings.
    pub file: Option<Carried>,
    /// Written by Telegram's app, not by the customer.
    pub service: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub id: TelegramId,
    #[serde(default)]
    pub is_bot: bool,
    pub first_name: Private,
    pub last_name: Option<Private>,
    pub username: Option<Private>,
}

pub(crate) use crate::bridge::KINDS;

const SERVICE: &[&str] = &[
    "new_chat_members", "left_chat_member", "chat_owner_left", "chat_owner_changed", "new_chat_title", "new_chat_photo",
    "delete_chat_photo", "group_chat_created", "supergroup_chat_created", "channel_chat_created",
    "message_auto_delete_timer_changed", "migrate_to_chat_id", "migrate_from_chat_id", "pinned_message",
    "successful_payment", "refunded_payment", "users_shared", "chat_shared", "gift", "unique_gift", "gift_upgrade_sent",
    "connected_website", "write_access_allowed", "passport_data", "proximity_alert_triggered", "boost_added",
    "chat_background_set", "checklist_tasks_done", "checklist_tasks_added", "community_chat_added",
    "community_chat_joined", "community_chat_removed", "direct_message_price_changed", "forum_topic_created",
    "forum_topic_edited", "forum_topic_closed", "forum_topic_reopened", "general_forum_topic_hidden",
    "general_forum_topic_unhidden", "giveaway_created", "giveaway_completed", "managed_bot_created",
    "paid_message_price_changed", "paid_messages_waived", "poll_option_added", "poll_option_deleted",
    "suggested_post_approved", "suggested_post_approval_failed", "suggested_post_declined", "suggested_post_paid",
    "suggested_post_refunded", "ton_wallet_transfer", "video_chat_scheduled", "video_chat_started", "video_chat_ended",
    "video_chat_participants_invited", "web_app_data",
];

/// Telegram's server keeps ids and offsets as positive 32-bit numbers. A negative offset
/// would make it forget updates.
const IDS: Range<i64> = 1..i32::MAX as i64;

#[derive(Deserialize)]
struct RawId {
    update_id: i64,
}

#[derive(Deserialize)]
struct RawUpdate {
    message: Option<Box<RawValue>>,
    edited_message: Option<Box<RawValue>>,
    my_chat_member: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct RawChat {
    id: TelegramId,
    #[serde(rename = "type")]
    kind: String,
}

/// Read first: a group's message needs no more.
#[derive(Deserialize)]
struct RawPlace {
    chat: RawChat,
}

#[derive(Deserialize)]
struct RawMessage {
    message_id: i64,
    from: User,
    date: i64,
    edit_date: Option<i64>,
    reply_to_message: Option<RawReply>,
    text: Option<Private>,
    caption: Option<Private>,
    #[serde(flatten)]
    rest: BTreeMap<String, IgnoredAny>,
}

/// A file as Telegram describes it; of a photo's sizes the largest is last.
#[derive(Deserialize)]
struct RawFile {
    file_id: Private,
    file_name: Option<Private>,
    mime_type: Option<Private>,
    file_size: Option<u64>,
}

/// The kinds that are a file, with the type of one that names none.
const FILES: &[(&str, &str)] = &[
    ("animation", "video/mp4"), ("audio", "application/octet-stream"), ("document", "application/octet-stream"),
    ("photo", "image/jpeg"), ("video", "video/mp4"), ("video_note", "video/mp4"), ("voice", "audio/ogg"),
];

/// The file of a message of `kind`. Without a name it gets one from the message id.
fn carried(body: &RawValue, kind: &str, message_id: i64) -> Option<Carried> {
    let (_, mime) = FILES.iter().find(|(k, _)| *k == kind)?;
    let all: BTreeMap<String, &RawValue> = parse(body)?;
    let raw = *all.get(kind)?;
    // a photo comes in several sizes
    let files: Vec<RawFile> = match serde_json::from_str::<Vec<&RawValue>>(raw.get()) {
        Ok(sizes) => sizes.into_iter().map(parse).collect::<Option<_>>()?,
        Err(_) => vec![parse(raw)?],
    };
    let last = files.last()?;
    let fits = |s: &&Private| (1..=256).contains(&s.expose().len());
    Some(Carried {
        name: last.file_name.as_ref().filter(fits).cloned().unwrap_or_else(|| Private::new(format!("{kind}-{message_id}"))),
        mime: last.mime_type.as_ref().filter(fits).cloned().unwrap_or_else(|| Private::new(*mime)),
        sources: files.into_iter().map(|f| (f.file_id, f.file_size)).collect(),
    })
}

#[derive(Deserialize)]
struct RawReply {
    message_id: i64,
    from: Option<RawSender>,
}

#[derive(Deserialize)]
struct RawSender {
    #[serde(default)]
    is_bot: bool,
}

#[derive(Deserialize)]
struct RawMember {
    date: i64,
    new_chat_member: RawStatus,
}

#[derive(Deserialize)]
struct RawStatus {
    status: String,
}

impl Batch {
    pub(super) fn read(raw: &[&RawValue]) -> Batch {
        let mut out = Batch::default();
        for one in raw {
            let id = parse::<RawId>(one).map(|r| r.update_id).filter(|id| IDS.contains(id));
            if let Some(next) = id.and_then(|id| id.checked_add(1)) {
                out.next_offset = Some(next);
            }
            match id.zip(content(one)) {
                Some((id, content)) => out.updates.push(Update { id, content }),
                None => out.unreadable += 1,
            }
        }
        out
    }
}

fn content(raw: &RawValue) -> Option<Content> {
    let u: RawUpdate = parse(raw)?;
    let (body, wrap): (_, fn(Message) -> Content) = match (u.message, u.edited_message, u.my_chat_member) {
        (Some(m), ..) => (m, Content::Message),
        (_, Some(m), _) => (m, Content::Edited),
        (_, _, Some(m)) => return standing(&m),
        _ => return Some(Content::Other),
    };
    let RawPlace { chat } = parse(&body)?;
    if chat.kind != "private" {
        return Some(Content::Other);
    }
    let m: RawMessage = parse(&body)?;
    if m.message_id <= 0 {
        return None;
    }
    if m.from.id != chat.id || m.from.is_bot {
        return Some(Content::Other);
    }
    let mut m: Message = m.into();
    m.file = m.omitted.and_then(|kind| carried(&body, kind, m.message_id));
    Some(wrap(m))
}

fn standing(raw: &RawValue) -> Option<Content> {
    let RawPlace { chat } = parse(raw)?;
    if chat.kind != "private" {
        return Some(Content::Other);
    }
    let m: RawMember = parse(raw)?;
    match m.new_chat_member.status.as_str() {
        "member" => Some(Content::Reachable { chat: chat.id, at: m.date, reachable: true }),
        "kicked" => Some(Content::Reachable { chat: chat.id, at: m.date, reachable: false }),
        _ => Some(Content::Other),
    }
}

fn parse<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Option<T> {
    object(raw.get())
}

impl From<RawMessage> for Message {
    fn from(m: RawMessage) -> Message {
        let find = |kinds: &[&'static str]| kinds.iter().copied().find(|k| m.rest.contains_key(*k));
        let kind = find(KINDS);
        let service = m.text.is_none() && kind.is_none() && find(SERVICE).is_some();
        Message {
            omitted: if m.text.is_some() || service { None } else { Some(kind.unwrap_or("other")) },
            file: None,
            service,
            from: m.from,
            message_id: m.message_id,
            date: m.date,
            edit_date: m.edit_date,
            reply_to_bot: m.reply_to_message.as_ref().and_then(|r| r.from.as_ref()).is_some_and(|f| f.is_bot),
            reply_to: m.reply_to_message.map(|r| r.message_id),
            text: m.text.or(m.caption),
        }
    }
}
