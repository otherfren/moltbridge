use std::fs::{File, TryLockError};
use std::path::Path;

use super::{Done, Fail};
use crate::file::{beside, open_lock};

/// A lock file beside `path`, held as long as the result lives. The file stays: removed, two
/// could hold one each.
pub(super) fn lock(what: &str, path: &Path) -> Done<File> {
    let failed = |e| Fail::io(format!("{what} {}.lock", path.display()), e);
    let lock = open_lock(&beside(path, ".lock")).map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(Fail::new(format!("{what} {}: in use", path.display()))),
        Err(TryLockError::Error(e)) => Err(failed(e)),
    }
}
