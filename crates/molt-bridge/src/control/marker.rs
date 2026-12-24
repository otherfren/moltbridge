//! Tells a state that lost commits from the one that ran last. The marker lies outside the
//! data directory and follows the store's count of commits, at most a second behind.
//!
//! It notices a state with fewer commits than marked, one of another lineage, and a missing
//! marker. It cannot notice a copy with at least as many commits, such as one of the stopped
//! bridge moved elsewhere, nor a marker restored or copied along with the state.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;

use super::config::beside;
use super::lock::lock;
use super::{Done, Fail};
use crate::flow::unless;
use crate::store::{self, Lineage, Store};

const HEAD: &str = "molt-bridge state";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// The setup did not get to its end.
    New,
    Current,
    Old,
}

#[derive(Debug)]
pub(super) struct Marker(PathBuf);

impl Marker {
    /// Refuses a place where something else is. The config has checked where it lies.
    pub fn new(path: &Path) -> Done<Marker> {
        if !ours(path).map_err(|e| Fail::io("marker file", e))? {
            return Err(Fail::operator(format!("marker file: {} is something else", path.display())));
        }
        Ok(Marker(path.to_owned()))
    }

    /// Hold it from the last check until the first marker is written.
    pub fn lock(&self) -> Done<File> {
        lock("marker file", &self.0)
    }

    /// For a state without a lineage. A marker that exists is another one's, unless an
    /// interrupted setup of this state wrote it.
    pub fn check_unclaimed(&self, store: Option<&Store>) -> Done<()> {
        let Some(text) = self.read()? else { return Ok(()) };
        let first = store.map(Store::first_lineage).transpose()?.flatten();
        if first.is_some() && parse(&text) == first {
            return Ok(());
        }
        Err(Fail::operator(format!(
            "marker file: {} belongs to another state. Name another file, or delete it if that state is gone.",
            self.0.display(),
        )))
    }

    /// `None` if there is nothing.
    fn read(&self) -> Done<Option<String>> {
        let mut text = String::new();
        match File::open(&self.0).and_then(|file| file.take(256).read_to_string(&mut text)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Fail::io("marker file", e)),
            Ok(_) => Ok(Some(text).filter(|t| !t.is_empty())),
        }
    }

    /// Before the first commit after the open.
    pub fn standing(&self, store: &Store) -> Done<Standing> {
        let Some(stored) = store.lineage()? else { return Ok(Standing::New) };
        let marked = self.read()?.as_deref().and_then(parse);
        let current = marked.is_some_and(|m| m.id == stored.id && m.commits <= stored.commits);
        Ok(if current { Standing::Current } else { Standing::Old })
    }

    /// From here on every state from before is old. The first time with the lineage the
    /// setup has stored.
    pub fn start(&self, store: &Store) -> Done<()> {
        let new = match store.first_lineage()? {
            Some(first) => first,
            None => Lineage::new()?,
        };
        // after a crash in between the store's is the old one
        self.write(&new).map_err(|e| Fail::io("marker file", e))?;
        Ok(store.start_lineage(&new)?)
    }

    pub fn update(&self, store: &Store) -> Result<(), store::Error> {
        match store.lineage()? {
            Some(lineage) => Ok(self.write(&lineage)?),
            None => Ok(()),
        }
    }

    pub async fn follow(&self, store: &Store, mut stop: watch::Receiver<bool>) -> Result<(), store::Error> {
        let mut commits = store.commits();
        loop {
            commits.borrow_and_update();
            self.update(store)?;
            let next = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = commits.changed().await;
            };
            if unless(&mut stop, next).await.is_none() {
                return Ok(());
            }
        }
    }

    fn write(&self, lineage: &Lineage) -> io::Result<()> {
        // nobody else's, whatever lies there
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).map_err(io::Error::other)?;
        let new = beside(&self.0, &format!(".{:016x}.new", u64::from_ne_bytes(random)));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        let mut put = || {
            writeln!(file, "{HEAD} {} {}", lineage.id, lineage.commits)?;
            file.sync_all()?;
            fs::rename(&new, &self.0)
        };
        put().inspect_err(|_| drop(fs::remove_file(&new)))?;
        File::open(self.0.parent().unwrap_or(Path::new("/")))?.sync_all()
    }
}

/// Nothing there, nothing in it, or a marker.
fn ours(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        meta => meta?,
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let mut head = Vec::new();
    File::open(path)?.take(HEAD.len() as u64).read_to_end(&mut head)?;
    Ok(head.is_empty() || head == HEAD.as_bytes())
}

fn parse(text: &str) -> Option<Lineage> {
    let (id, commits) = text.strip_prefix(HEAD)?.strip_prefix(' ')?.strip_suffix('\n')?.split_once(' ')?;
    Some(Lineage { id: id.to_owned(), commits: commits.parse().ok()? })
}
