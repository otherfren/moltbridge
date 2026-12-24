use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::fs::OFlags;

use super::config::beside;
use super::{Done, Fail};

/// A lock file beside `path`, held as long as the result lives. The file stays: removed, two
/// could hold one each.
pub(super) fn lock(what: &str, path: &Path) -> Done<File> {
    let failed = |e| Fail::io(format!("{what} {}", path.display()), e);
    let flags = OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let mut lock = OpenOptions::new();
    // not truncated, so a wrong path costs no content
    lock.read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(flags.bits().cast_signed());
    let lock = lock.open(beside(path, ".lock")).map_err(failed)?;
    if !lock.metadata().map_err(failed)?.is_file() {
        return Err(Fail::operator(format!("{what} {}.lock: something else is there", path.display())));
    }
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(Fail::new(format!("{what} {}: in use", path.display()))),
        Err(TryLockError::Error(e)) => Err(failed(e)),
    }
}
