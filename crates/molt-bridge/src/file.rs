use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{renameat_with, OFlags, RenameFlags, CWD};

/// The same name with `more` at its end.
pub(crate) fn beside(path: &Path, more: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(more);
    name.into()
}

/// A file with mode 0600, there as a whole or not at all. Without `replace` whatever lies
/// there stays, and this fails.
pub(crate) fn put(path: &Path, content: &[u8], replace: bool) -> io::Result<()> {
    put_made(path, replace, |mut file, _| file.write_all(content))
}

/// The same with what `make` writes, through the open file or its name for now.
pub(crate) fn put_made<T, E: From<io::Error>>(
    path: &Path,
    replace: bool,
    make: impl FnOnce(&File, &Path) -> Result<T, E>,
) -> Result<T, E> {
    // nobody else's, whatever lies there
    let mut random = [0u8; 8];
    getrandom::getrandom(&mut random).map_err(io::Error::other)?;
    let new = beside(path, &format!(".{:016x}.new", u64::from_ne_bytes(random)));
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    let put = || {
        let made = make(&file, &new)?;
        file.sync_all()?;
        // no link: a crash before the other name is gone would leave two
        let flags = if replace { RenameFlags::empty() } else { RenameFlags::NOREPLACE };
        renameat_with(CWD, &new, CWD, path, flags).map_err(io::Error::from)?;
        Ok(made)
    };
    let made = put().inspect_err(|_: &E| drop(fs::remove_file(&new)))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()?;
    Ok(made)
}

/// Opens or makes a lock file. One of ours is empty: nothing is ever written to it.
pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    let flags = OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let mut lock = OpenOptions::new();
    lock.read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(flags.bits().cast_signed());
    let lock = lock.open(path)?;
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.len() > 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "something else is there"));
    }
    Ok(lock)
}
