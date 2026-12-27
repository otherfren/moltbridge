//! Telegram's updates as the bridge mode takes them.

use crate::bridge::{Carried, Inbound, InboundOp, Incoming, ReplyTo, KINDS};
use crate::store::{IntakeOp, IntakeStep, NewMessage, Private, TelegramId};

/// The file of an update's message.
pub type Under = (i64, Carried);

/// `to_bot` holds the update ids of replies to the bot. `None`: a step is not of one private chat.
pub fn inbound(steps: &[IntakeStep], to_bot: &[i64], under: &[Under], received_at: i64) -> Option<Vec<Inbound>> {
    let mut out = Vec::new();
    for step in steps {
        let chat_of = |op: &IntakeOp| match op {
            IntakeOp::Message(m) => m.chat_id,
            IntakeOp::Left(id) | IntakeOp::Returned(id) => *id,
            IntakeOp::Profile { user_id, .. } | IntakeOp::Redeem { user_id, .. } => *user_id,
        };
        let Some(chat) = step.ops.first().map(chat_of) else { continue };
        if chat.0 == 0 || step.ops.iter().any(|op| chat_of(op) != chat) {
            return None;
        }
        let at = u64::try_from(step.at).unwrap_or_default();
        let ours = to_bot.contains(&step.update_id);
        out.push(Inbound {
            id: step.update_id.to_string(),
            context: context(chat),
            at,
            contact_ms: if at == 0 { received_at.max(0) as u64 } else { at }.saturating_mul(1000),
            ops: step.ops.iter().map(|op| match op {
                IntakeOp::Profile { profile, .. } => {
                    let (name, username) = profile.named();
                    InboundOp::Contact { name, username }
                }
                IntakeOp::Left(_) => InboundOp::Left,
                IntakeOp::Returned(_) => InboundOp::Returned,
                IntakeOp::Redeem { code, profile, .. } => {
                    let (name, username) = profile.named();
                    InboundOp::Redeem { code: code.clone(), name, username }
                }
                IntakeOp::Message(m) => {
                    let under = under.iter().find(|(update, ..)| *update == step.update_id);
                    InboundOp::Message(incoming(m, ours, under))
                }
            }).collect(),
        });
    }
    Some(out)
}

pub fn context(chat: TelegramId) -> Private {
    Private::new(chat.0.to_string())
}

fn incoming(m: &NewMessage, ours: bool, under: Option<&Under>) -> Incoming {
    Incoming {
        event: match m.edit_date {
            Some(at) => format!("e:{}:{at}:{}", m.message_id, m.update_id),
            None => format!("m:{}", m.message_id),
        },
        edits: m.edit_date.map(|_| format!("m:{}", m.message_id)),
        reply_to: m.reply_to.map(|n| if ours { ReplyTo::Ours(n.to_string()) } else { ReplyTo::Theirs(format!("m:{n}")) }),
        at: m.edit_date.unwrap_or(m.date).max(0) as u64,
        text: m.text.clone(),
        omitted: m.omitted.as_deref().map(|kind| if KINDS.contains(&kind) { kind.into() } else { "other".into() }),
        // an edit brings no file, also where it exchanged the file: the word for its kind says so
        file: under.map(|(_, file)| file.clone()).filter(|_| m.edit_date.is_none()),
    }
}
