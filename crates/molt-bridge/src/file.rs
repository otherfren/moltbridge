use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{renameat_with, RenameFlags, CWD};

/// The same name with `more` at its end.
pub(crate) fn beside(path: &Path, more: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(more);
    name.into()
}

/// A file with mode 0600, there as a whole or not at all. Without `replace` whatever lies
/// there stays, and this fails.
pub(crate) fn put(path: &Path, content: &[u8], replace: bool) -> io::Result<()> {
    // nobody else's, whatever lies there
    let mut random = [0u8; 8];
    getrandom::getrandom(&mut random).map_err(io::Error::other)?;
    let new = beside(path, &format!(".{:016x}.new", u64::from_ne_bytes(random)));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    let mut put = || {
        file.write_all(content)?;
        file.sync_all()?;
        // no link: a crash before the other name is gone would leave two
        let flags = if replace { RenameFlags::empty() } else { RenameFlags::NOREPLACE };
        Ok(renameat_with(CWD, &new, CWD, path, flags)?)
    };
    put().inspect_err(|_: &io::Error| drop(fs::remove_file(&new)))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()
}
