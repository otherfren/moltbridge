//! A token or key is asked about before it is stored.

use crate::consulate;
use crate::store::Private;
use crate::telegram::{self, User};

/// Id and user name of the token's bot.
pub(super) async fn bot(api: &telegram::Api) -> Result<(i64, String), String> {
    let me = api.get_me().await.map_err(|e| e.to_string())?;
    let name = name(&me).ok_or("telegram: the bot has no readable user name")?;
    Ok((me.id.0, name))
}

pub(super) fn name(me: &User) -> Option<String> {
    let name = me.username.as_ref()?.expose();
    let fits = (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    fits.then(|| name.to_owned())
}

pub(super) async fn key(api: &consulate::Api, key: &Private) -> Result<(), String> {
    use consulate::Error::{Busy, NotSynced, Paused, RateLimited};
    match api.queue(key).await {
        // the door looks at the key before any of these
        Ok(_) | Err(Busy(_) | NotSynced(_) | Paused(_) | RateLimited(_)) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
