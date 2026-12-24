//! Secrets come from a file, a pipe or a prompt without echo.

use std::fs::File;
use std::io::{self, BufRead, IsTerminal};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use zeroize::Zeroizing;

use super::{run, Done, Fail};
use crate::store::{check_private, Private};

const MAX: u64 = 4096;

/// One line of `file`, else of stdin. A file must be private; a pipe, as in `<(..)`, is
/// taken as it is; a terminal is asked.
pub(super) fn read(what: &'static str, file: Option<&Path>) -> Done<Private> {
    let failed = |e: io::Error| Fail::io(what, e);
    let line = match file {
        Some(path) => {
            let file = File::open(path).map_err(failed)?;
            let meta = file.metadata().map_err(failed)?;
            let refused = |why| Fail::operator(format!("{what}: {}: {why}", path.display()));
            if file.is_terminal() {
                ask(what, Some(file))?
            } else if meta.is_file() || meta.file_type().is_fifo() {
                if meta.is_file() {
                    check_private(path, &meta).map_err(refused)?;
                }
                first_line(io::BufReader::new(file)).map_err(failed)?
            } else {
                return Err(refused("neither a file nor a pipe"));
            }
        }
        None if io::stdin().is_terminal() => ask(what, None)?,
        None => first_line(io::stdin().lock()).map_err(failed)?,
    };
    match line.trim() {
        "" => Err(Fail::new(format!("{what}: nothing was given"))),
        secret => Ok(Private::new(secret)),
    }
}

fn empty() -> Zeroizing<String> {
    Zeroizing::new(String::with_capacity(MAX as usize))
}

fn first_line(from: impl BufRead) -> io::Result<Zeroizing<String>> {
    let mut line = empty();
    from.take(MAX).read_line(&mut line)?;
    Ok(line)
}

/// At `terminal`, else at stdin.
fn ask(what: &'static str, terminal: Option<File>) -> Done<Zeroizing<String>> {
    let failed = |e: io::Error| Fail::io(what, e);
    let typed = run::unless_ended(async {
        let own = match &terminal {
            Some(t) => t.as_fd().try_clone_to_owned()?,
            None => io::stdin().as_fd().try_clone_to_owned()?,
        };
        let _quiet = Quiet::new(own)?;
        eprint!("{what}: ");
        // the read cannot be cancelled; if a signal ends the wait, the program ends
        let read = tokio::task::spawn_blocking(move || match terminal {
            Some(t) => typed(io::BufReader::new(t)),
            None => typed(io::stdin().lock()),
        });
        read.await.map_err(io::Error::other)?
    });
    eprintln!();
    typed?.map_err(failed)
}

/// The keys a terminal would otherwise act on itself. No secret has other than plain ASCII.
fn typed(input: impl BufRead) -> io::Result<Zeroizing<String>> {
    let mut line = empty();
    for byte in input.bytes() {
        match byte? {
            b'\r' | b'\n' | 4 => return Ok(line),
            3 | 28 => return Err(io::ErrorKind::Interrupted.into()),
            8 | 127 => drop(line.pop()),
            21 => line.clear(),
            b if (b' '..127).contains(&b) && line.len() < MAX as usize => line.push(char::from(b)),
            _ => {}
        }
    }
    Ok(line)
}

/// While it lives the terminal shows nothing, and passes Ctrl-C on as a key: as a signal it
/// would end the program with the terminal still silent.
struct Quiet(OwnedFd, Termios);

impl Quiet {
    fn new(terminal: OwnedFd) -> io::Result<Quiet> {
        let before = tcgetattr(&terminal)?;
        let mut quiet = before.clone();
        quiet.local_modes.remove(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ICANON | LocalModes::ISIG);
        quiet.special_codes[SpecialCodeIndex::VMIN] = 1;
        quiet.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&terminal, OptionalActions::Flush, &quiet)?;
        Ok(Quiet(terminal, before))
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let _ = tcsetattr(&self.0, OptionalActions::Now, &self.1);
    }
}
