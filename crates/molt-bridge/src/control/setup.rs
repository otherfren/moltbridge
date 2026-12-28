use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use super::config::Config;
use super::marker::{Marker, Standing};
use super::{check, run, secret, Done, Fail};
use serde_json::{json, Value};

use crate::store::{create_key_file, Bot, Private, Store};
use crate::consulate::{Protection, Why};
use crate::{consulate, telegram};

/// Creates nothing before both secrets are checked. Again on an existing store it renews them.
pub(super) fn setup(config: &Config, token_file: Option<&Path>, key_file: Option<&Path>) -> Done<Value> {
    if config.teams.is_some() { return Err(Fail::operator("A Teams bot runs in the bridge mode only: setup --bridge.")); }
    if config.email.is_some() { return Err(Fail::operator("An email bot runs in the bridge mode only: setup --bridge.")); }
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
        marker.check_unclaimed(existing.as_ref())?;
    }
    let token = secret::read("Bot token", token_file)?;
    let key = secret::read("API key", key_file)?;

    let telegram = telegram::Api::new(config.telegram_client().map_err(Fail::operator)?, token.clone());
    let telegram = telegram.map_err(|e| Fail::new(e.to_string()))?;
    let door = consulate::Api::new(config.door_client().map_err(Fail::operator)?);
    let ((id, name), current_dead) = run::unless_ended(async {
        let bot = check::bot(&telegram).await.map_err(|e| e.text)?;
        check::key(&door, &key).await.map_err(|e| e.to_string())?;
        let dead = match &existing {
            Some(store) => check::current_is_dead(&door, store, &key).await.map_err(|e| e.to_string())?,
            None => false,
        };
        Ok::<_, String>((bot, dead))
    })?
    .map_err(Fail::new)?;

    let mut claim = None;
    if unclaimed {
        make_parent(&config.key_file)?;
        make_parent(&config.marker_file)?;
        // only now links into them lead anywhere
        config.check_places()?;
        claim = Some(marker.lock()?);
        Marker::new(&config.marker_file)?.check_unclaimed(existing.as_ref())?;
    }
    let store = match existing {
        Some(store) => store,
        None => {
            if !config.key_file.exists() {
                create_key_file(&config.key_file)?;
            }
            Store::create(&config.data_dir, &config.key_file)?
        }
    };
    finish(&store, &marker, &Bot { id, token }, &name, &key, current_dead)?;
    drop(claim);
    // stored either way: this only tells the operator
    let node = run::unless_ended(door.protection(&key)).unwrap_or(Protection::Unknown(Why::Unreachable));
    Ok(json!({"ok": true, "done": format!("Bot @{name} and API key checked and stored."), "node": node.json()}))
}

/// After a crash in here setup can be repeated.
fn finish(store: &Store, marker: &Marker, bot: &Bot, name: &str, key: &Private, current_dead: bool) -> Done<()> {
    store.set_up(bot, name, key, current_dead)?;
    match store.lineage()? {
        None => marker.start(store),
        Some(_) => Ok(marker.update(store)?),
    }
}

pub(super) fn make_parent(file: &Path) -> Done<()> {
    let parent = file.parent().unwrap_or(Path::new("/"));
    let made = DirBuilder::new().recursive(true).mode(0o700).create(parent);
    made.map_err(|e| Fail::io(parent.display(), e))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    fn finish_in(dir: &Path, crash: Option<(u64, bool)>) -> Done<Standing> {
        let store = Store::open(&dir.join("data"), &dir.join("key"))?;
        let marker = Marker::new(&dir.join("marker"))?;
        if store.lineage()?.is_none() {
            marker.check_unclaimed(Some(&store))?;
        }
        if let Some((commit, after)) = crash {
            store.abort_at(commit, after);
        }
        let (bot, key) = (Bot { id: 42, token: Private::new("42:x") }, Private::new("mrk_0123456789abcdef_x"));
        finish(&store, &marker, &bot, "name", &key, false)?;
        marker.standing(&store)
    }

    #[test]
    #[ignore = "child process of the test below"]
    fn child() {
        let var = |name| std::env::var(name).expect("set by the parent");
        let at = (var("MB_AT").parse().expect("number"), var("MB_AFTER") == "true");
        let _ = finish_in(Path::new(&var("MB_DIR")), Some(at));
        panic!("no crash");
    }

    #[test]
    fn a_setup_that_crashed_can_be_repeated() {
        for (commit, after) in [(1, false), (1, true), (2, false), (2, true)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            create_key_file(&tmp.path().join("key")).expect("key");
            drop(Store::create(&tmp.path().join("data"), &tmp.path().join("key")).expect("store"));
            let mut child = Command::new(std::env::current_exe().expect("exe"));
            child.args(["--exact", "control::setup::tests::child", "--ignored"]).env("MB_DIR", tmp.path());
            let out = child.env("MB_AT", commit.to_string()).env("MB_AFTER", after.to_string()).output().expect("child");
            let signal = std::os::unix::process::ExitStatusExt::signal(&out.status);
            assert_eq!(signal, Some(6), "{commit} {after}: {}", String::from_utf8_lossy(&out.stdout));
            assert_eq!(tmp.path().join("marker").exists(), commit == 2);
            let standing = finish_in(tmp.path(), None).unwrap_or_else(|e| panic!("{commit} {after}: {}", e.text));
            assert_eq!(standing, Standing::Current);
            // another one's marker is refused as before
            if commit == 1 && !after {
                fs::remove_dir_all(tmp.path().join("data")).expect("remove");
                drop(Store::create(&tmp.path().join("data"), &tmp.path().join("key")).expect("store"));
                assert!(finish_in(tmp.path(), None).expect_err("refused").text.contains("another state"));
            }
        }
    }

    #[test]
    fn a_marker_replaces_nothing_but_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| tmp.path().join(name);
        create_key_file(&path("key")).expect("key");
        let store = Store::create(&path("data"), &path("key")).expect("store");
        let marker = Marker::new(&path("marker")).expect("marker");
        marker.check_unclaimed(Some(&store)).expect("free");
        // another setup makes its key there after that check
        create_key_file(&path("marker")).expect("key");
        let theirs = fs::read(path("marker")).expect("key");
        let (bot, key) = (Bot { id: 42, token: Private::new("42:x") }, Private::new("mrk_0123456789abcdef_x"));
        let finish = || finish(&store, &marker, &bot, "name", &key, false);
        assert!(finish().is_err());
        assert_eq!(fs::read(path("marker")).expect("kept"), theirs);
        fs::remove_file(path("marker")).expect("remove");
        finish().expect("repeated");
        marker.update(&store).expect("its own");

        let another = "molt-bridge state 0123456789abcdef 5\n";
        for theirs in [&theirs[..], another.as_bytes(), b""] {
            fs::write(path("marker"), theirs).expect("write");
            assert!(marker.update(&store).is_err());
            assert_eq!(fs::read(path("marker")).expect("kept"), theirs);
        }
        let left = fs::read_dir(tmp.path()).expect("dir").count();
        assert_eq!(left, 3, "data, key and marker");
    }
}
