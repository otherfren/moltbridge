//! Tells a state that lost commits from the one that ran last. The marker lies outside the
//! data directory and follows the store's count of commits, at most a second behind.
//!
//! It notices a state with fewer commits than marked, one of another lineage, and a missing
//! marker. It cannot notice a copy with at least as many commits, such as one of the stopped
//! bridge moved elsewhere, nor a marker restored or copied along with the state.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;

use super::lock::lock;
use super::{Done, Fail};
use crate::file;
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
        if !ours(path).map_err(failed)? {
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
        let Some(text) = self.read().map_err(failed)? else { return Ok(()) };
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
    fn read(&self) -> io::Result<Option<String>> {
        let mut text = String::new();
        match File::open(&self.0).and_then(|file| file.take(256).read_to_string(&mut text)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            read => read.map(|_| Some(text)),
        }
    }

    pub fn marked(&self) -> Done<Option<Lineage>> {
        Ok(self.read().map_err(failed)?.as_deref().and_then(parse))
    }

    /// Before the first commit after the open.
    pub fn standing(&self, store: &Store) -> Done<Standing> {
        self.compare(store.lineage()?)
    }

    pub fn compare(&self, lineage: Option<Lineage>) -> Done<Standing> {
        let Some(stored) = lineage else { return Ok(Standing::New) };
        let marked = self.marked()?;
        let current = marked.is_some_and(|m| m.id == stored.id && m.commits <= stored.commits);
        Ok(if current { Standing::Current } else { Standing::Old })
    }

    /// From here on every state from before is old. The first time with the lineage the
    /// setup has stored.
    pub fn start(&self, store: &Store) -> Done<()> {
        let first = store.first_lineage()?;
        let new = match &first {
            Some(first) => first.clone(),
            None => Lineage::new()?,
        };
        // after a crash in between the store's is the old one
        self.write(&new, |m| first.as_ref().is_none_or(|first| m == first)).map_err(failed)?;
        Ok(store.start_lineage(&new)?)
    }

    pub fn update(&self, store: &Store) -> Result<(), store::Error> {
        match store.lineage()? {
            Some(lineage) => Ok(self.write(&lineage, |m| m.id == lineage.id)?),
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

    /// Over nothing, or over a marker that is `own`.
    fn write(&self, lineage: &Lineage, own: impl Fn(&Lineage) -> bool) -> io::Result<()> {
        let there = self.read()?;
        if there.as_ref().is_some_and(|text| !parse(text).is_some_and(|m| own(&m))) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the marker is not this state's"));
        }
        let text = format!("{HEAD} {} {}\n", lineage.id, lineage.commits);
        file::put(&self.0, text.as_bytes(), there.is_some())
    }
}

/// Nothing there, or a marker.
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
    Ok(head == HEAD.as_bytes())
}

fn failed(e: io::Error) -> Fail {
    Fail::io("marker file", e)
}

fn parse(text: &str) -> Option<Lineage> {
    let (id, commits) = text.strip_prefix(HEAD)?.strip_prefix(' ')?.strip_suffix('\n')?.split_once(' ')?;
    Some(Lineage { id: id.to_owned(), commits: commits.parse().ok()? })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lagging_marker_still_counts_as_current() {
        let dir = tempfile::tempdir().expect("directory");
        let marker = Marker::new(&dir.path().join("marker")).expect("marker");
        let store = Store::in_memory().expect("store");
        marker.start(&store).expect("start");
        marker.update(&store).expect("mark");
        assert_eq!(marker.standing(&store).expect("equal"), Standing::Current);
        store.create_invite(1, 2).expect("commit");
        assert_eq!(marker.standing(&store).expect("ahead"), Standing::Current);
        let earlier = store.copy().expect("copy");
        store.create_invite(2, 3).expect("commit");
        marker.update(&store).expect("mark");
        assert_eq!(marker.standing(&earlier).expect("behind"), Standing::Old);
        marker.start(&earlier).expect("accept");
        assert_eq!(marker.standing(&store).expect("other lineage"), Standing::Old);
    }
}
