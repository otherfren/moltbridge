//! Tells a restored or copied state from the one that ran last. The marker lies outside the
//! data directory and follows the store's count of commits, at most a second behind.
//!
//! It cannot notice a marker that was restored or copied along with the data directory, such
//! as by a snapshot of the whole machine, nor that a copy with its own marker runs elsewhere.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;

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
    /// Refuses a place inside the data directory: it would be restored with it.
    pub fn new(path: &Path, data_dir: &Path) -> Done<Marker> {
        let place = |p: &Path| fs::canonicalize(p).map_err(|e| Fail::new(format!("marker file: {}", e)));
        let parent = path.parent().unwrap_or(Path::new("/"));
        if place(parent)?.starts_with(place(data_dir)?) {
            return Err(Fail::operator("The marker file must lie outside the data directory."));
        }
        Ok(Marker(path.to_owned()))
    }

    /// Before the first commit after the open.
    pub fn standing(&self, store: &Store) -> Done<Standing> {
        let Some(stored) = store.lineage()? else { return Ok(Standing::New) };
        let marked = match File::open(&self.0) {
            Ok(file) => {
                let mut text = String::new();
                file.take(256).read_to_string(&mut text).map_err(|e| Fail::new(format!("marker file: {}", e)))?;
                parse(&text)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(Fail::new(format!("marker file: {}", e))),
        };
        let current = marked.is_some_and(|m| m.id == stored.id && m.commits <= stored.commits);
        Ok(if current { Standing::Current } else { Standing::Old })
    }

    /// From here on every state from before is old.
    pub fn start(&self, store: &Store) -> Done<()> {
        let new = Lineage::new()?;
        // after a crash in between the store's is the old one
        self.write(&new).map_err(|e| Fail::new(format!("marker file: {}", e)))?;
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
        let mut new = self.0.clone().into_os_string();
        new.push(".new");
        let new = PathBuf::from(new);
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
        writeln!(file, "{HEAD} {} {}", lineage.id, lineage.commits)?;
        file.sync_all()?;
        fs::rename(&new, &self.0)?;
        File::open(self.0.parent().unwrap_or(Path::new("/")))?.sync_all()
    }
}

fn parse(text: &str) -> Option<Lineage> {
    let (id, commits) = text.strip_prefix(HEAD)?.strip_prefix(' ')?.strip_suffix('\n')?.split_once(' ')?;
    Some(Lineage { id: id.to_owned(), commits: commits.parse().ok()? })
}
