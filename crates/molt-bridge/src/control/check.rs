//! A token or key is asked about before it is stored.

use super::{Done, Fail};
use crate::consulate;
use crate::store::{self, Private, Store};
use crate::telegram::{self, User};

/// Id and user name of the token's bot.
pub(super) async fn bot(api: &telegram::Api) -> Done<(i64, String)> {
    let me = api.get_me().await.map_err(|e| match e {
        telegram::Error::BadToken => Fail::operator(e.to_string()),
        _ => Fail::new(e.to_string()),
    })?;
    let name = name(&me).ok_or_else(|| Fail::operator("telegram: the bot has no readable user name"))?;
    Ok((me.id.0, name))
}

pub(super) fn name(me: &User) -> Option<String> {
    let name = me.username.as_ref()?.expose();
    let fits = (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    fits.then(|| name.to_owned())
}

pub(super) async fn key(api: &consulate::Api, key: &Private) -> Result<&'static str, consulate::Error> {
    use consulate::Error::{Busy, NotSynced, Paused, RateLimited};
    match api.queue(key).await {
        // the door looks at the key before any of these
        Ok(_) => Ok("key accepted"),
        Err(Busy(_)) => Ok("busy"),
        Err(NotSynced(_)) => Ok("not_synced"),
        Err(Paused(_)) => Ok("paused"),
        Err(RateLimited(_)) => Ok("rate_limited"),
        Err(e) => Err(e),
    }
}

/// Whether `new` is a key the current one had replaced, and the door refuses the current one.
/// Both are good for a while after a renewal, so an older one can have been stored last.
pub(super) async fn current_is_dead(api: &consulate::Api, store: &Store, new: &Private) -> Result<bool, store::Error> {
    let keys = store.door_keys()?;
    let Some(current) = keys.last().filter(|k| k.secret != *new && keys.iter().any(|k| k.secret == *new)) else {
        return Ok(false);
    };
    Ok(matches!(key(api, &current.secret).await, Err(consulate::Error::InvalidKey)))
}
