//! Secrets come from a file, a pipe or a prompt without echo.

use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;

use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, Termios};
use zeroize::Zeroizing;

use super::{Done, Fail};
use crate::store::Private;

const MAX: u64 = 4096;

/// One line of `file`, else of stdin.
pub(super) fn read(what: &str, file: Option<&Path>) -> Done<Private> {
    let failed = |e: io::Error| Fail::new(format!("{what}: {}", e));
    let mut line = Zeroizing::new(String::with_capacity(MAX as usize));
    match file {
        Some(path) => {
            let file = File::open(path).map_err(failed)?;
            io::BufReader::new(file.take(MAX)).read_line(&mut line).map_err(failed)?;
        }
        None => {
            let stdin = io::stdin();
            let _quiet = if stdin.is_terminal() {
                eprint!("{what}: ");
                let _ = io::stderr().flush();
                Some(Quiet::new().map_err(failed)?)
            } else {
                None
            };
            stdin.lock().take(MAX).read_line(&mut line).map_err(failed)?;
        }
    }
    match line.trim() {
        "" => Err(Fail::new(format!("{what}: nothing was given"))),
        secret => Ok(Private::new(secret)),
    }
}

/// No echo while it lives.
struct Quiet(Termios);

impl Quiet {
    fn new() -> io::Result<Quiet> {
        let before = tcgetattr(io::stdin())?;
        let mut quiet = before.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        quiet.local_modes.insert(LocalModes::ECHONL);
        tcsetattr(io::stdin(), OptionalActions::Flush, &quiet)?;
        Ok(Quiet(before))
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}
