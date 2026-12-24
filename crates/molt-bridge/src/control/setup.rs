use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use super::config::Config;
use super::marker::{Marker, Standing};
use super::{check, run, secret, Done, Fail};
use crate::store::{create_key_file, Bot, Store};
use crate::{consulate, telegram};

/// Creates nothing before both secrets are checked. Again on an existing store it renews them.
pub(super) fn setup(config: &Config, token_file: Option<&Path>, key_file: Option<&Path>) -> Done<String> {
    let existing = run::open(config)?;
    let marker = Marker::new(&config.marker_file)?;
    if let Some(store) = &existing {
        if marker.standing(store)? == Standing::Old {
            return Err(run::restored());
        }
    }
    let unclaimed = match &existing {
        Some(store) => store.lineage()?.is_none(),
        None => true,
    };
    if unclaimed {
        marker.check_unclaimed()?;
    }
    let token = secret::read("Bot token", token_file)?;
    let key = secret::read("API key", key_file)?;

    let telegram = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, token.clone());
    let telegram = telegram.map_err(|e| Fail::new(e.to_string()))?;
    let door = consulate::Api::new(config.door_client().map_err(Fail::operator)?);
    let ((id, name), current_dead) = run::unless_ended(async {
        let bot = check::bot(&telegram).await?;
        check::key(&door, &key).await.map_err(|e| e.to_string())?;
        let dead = match &existing {
            Some(store) => check::current_is_dead(&door, store, &key).await.map_err(|e| e.to_string())?,
            None => false,
        };
        Ok::<_, String>((bot, dead))
    })?
    .map_err(Fail::new)?;

    let store = match existing {
        Some(store) => store,
        None => {
            make_parent(&config.key_file)?;
            make_parent(&config.marker_file)?;
            // only now links into them lead anywhere
            config.check_places()?;
            Marker::new(&config.marker_file)?.check_unclaimed()?;
            if !config.key_file.exists() {
                create_key_file(&config.key_file)?;
            }
            Store::create(&config.data_dir, &config.key_file)?
        }
    };
    store.set_up(&Bot { id, token }, &name, &key, current_dead)?;
    match store.lineage()? {
        None => marker.start(&store)?,
        Some(_) => marker.update(&store)?,
    }
    Ok(format!("Bot @{name} and API key checked and stored."))
}

fn make_parent(file: &Path) -> Done<()> {
    let parent = file.parent().unwrap_or(Path::new("/"));
    let made = DirBuilder::new().recursive(true).mode(0o700).create(parent);
    made.map_err(|e| Fail::io(parent.display(), e))
}
