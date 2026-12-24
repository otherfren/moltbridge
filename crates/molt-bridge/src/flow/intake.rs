//! From Telegram updates to store steps.

use crate::store::{IntakeOp, IntakeStep, NewMessage, Private, Profile, WaitingCap};
use crate::telegram::{Content, Message, Update, User};

pub const WAITING_CAP: WaitingCap = WaitingCap { messages: 100, bytes: 1 << 20 };

/// Who is a customer is not asked here: the store ignores every step of a stranger.
pub fn decide(updates: Vec<Update>) -> Vec<IntakeStep> {
    updates.into_iter().filter_map(step).collect()
}

fn step(Update { id, content }: Update) -> Option<IntakeStep> {
    let mut ops = Vec::new();
    let at = match content {
        Content::Message(m) if !m.service => {
            let (user_id, at) = (m.from.id, m.date);
            // nobody can write to a bot they block; the update that said so may be lost
            ops.push(IntakeOp::Returned(user_id));
            ops.push(IntakeOp::Profile { user_id, profile: profile(&m.from) });
            match start(&m) {
                None => ops.push(request(id, m)),
                Some("") => {}
                Some(code) => ops.push(IntakeOp::Redeem {
                    user_id,
                    code: Private::new(code),
                    at,
                    profile: profile(&m.from),
                }),
            }
            at
        }
        Content::Edited(m) if !m.service => {
            let at = m.edit_date.unwrap_or(m.date);
            ops.push(IntakeOp::Profile { user_id: m.from.id, profile: profile(&m.from) });
            if start(&m).is_none() {
                ops.push(request(id, m));
            }
            at
        }
        Content::Reachable { chat, at, reachable } => {
            ops.push(if reachable { IntakeOp::Returned(chat) } else { IntakeOp::Left(chat) });
            at
        }
        Content::Message(_) | Content::Edited(_) | Content::Other => return None,
    };
    Some(IntakeStep { update_id: id, at, ops })
}

/// The code of `/start CODE`, empty for a bare `/start`. Anything longer is a message.
fn start(m: &Message) -> Option<&str> {
    let text = m.text.as_ref().filter(|_| m.omitted.is_none())?.expose();
    let mut words = text.split_whitespace();
    let command = words.next()?;
    if command != "/start" && !command.starts_with("/start@") {
        return None;
    }
    let code = words.next().unwrap_or("");
    // what a t.me link can carry
    let fits = code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    (fits && words.next().is_none()).then_some(code)
}

fn profile(user: &User) -> Profile {
    Profile {
        first_name: user.first_name.clone(),
        last_name: user.last_name.clone(),
        username: user.username.clone(),
    }
}

fn request(update_id: i64, m: Message) -> IntakeOp {
    IntakeOp::Message(NewMessage {
        update_id,
        chat_id: m.from.id,
        message_id: m.message_id,
        date: m.date,
        edit_date: m.edit_date,
        reply_to: m.reply_to,
        text: m.text,
        omitted: m.omitted.map(str::to_owned),
    })
}
