use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::{fields, hex, put};

pub fn context_id(secret: &[u8; 32], provider: &str, account: &str, context: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length");
    mac.update(&fields(&[provider, account, context]));
    hex(&mac.finalize().into_bytes())
}

pub fn context_commitment(secret: &[u8; 32]) -> String {
    let mut bytes = fields(&["molt-bridge-context-secret-v1"]);
    put(&mut bytes, secret);
    hex(&Sha256::digest(&bytes))
}

pub fn customer_id(bot: &str, context_id: &str) -> String {
    let bytes = fields(&["molt-bridge-customer-v1", bot, context_id]);
    hex(&Sha256::digest(&bytes)[..8])
}

/// 32 hex digits for the `Message-ID` of a mail.
pub fn message_id(secret: &[u8; 32], bot: &str, action: &str, part: u32) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length");
    let mut bytes = fields(&["molt-bridge-message-id-v1", bot, action]);
    put(&mut bytes, part.to_le_bytes());
    mac.update(&bytes);
    hex(&mac.finalize().into_bytes()[..16])
}

pub fn event_id(bot: &str, context_id: &str, gen: u32, provider_event: &str) -> String {
    let mut bytes = fields(&["molt-bridge-event-id-v1", bot, context_id]);
    put(&mut bytes, gen.to_le_bytes());
    put(&mut bytes, provider_event);
    hex(&Sha256::digest(&bytes))
}

pub fn code_hash(code: &[u8; 32]) -> String {
    hex(&Sha256::digest(code))
}

/// The one part of a reply that a messenger sends as one message, files included.
pub fn whole_part(text: Option<&str>, files: &[&str]) -> String {
    let mut bytes = fields(&["molt-bridge-whole-part-v1", text.unwrap_or_default()]);
    put(&mut bytes, (files.len() as u32).to_le_bytes());
    for sha256 in files {
        put(&mut bytes, sha256);
    }
    hex(&Sha256::digest(&bytes))
}
