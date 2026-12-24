//! Secrets come from a file, a pipe or a prompt without echo.

use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Read};
use std::path::Path;

use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use zeroize::Zeroizing;

use super::{Done, Fail};
use crate::store::{check_private, Private};

const MAX: u64 = 4096;

/// One line of `file`, else of stdin. A file must be private; a pipe, as in `<(..)`, is
/// taken as it is.
pub(super) fn read(what: &str, file: Option<&Path>) -> Done<Private> {
    let failed = |e: io::Error| Fail::io(what, e);
    let mut line = Zeroizing::new(String::with_capacity(MAX as usize));
    match file {
        Some(path) => {
            let file = File::open(path).map_err(failed)?;
            let meta = file.metadata().map_err(failed)?;
            if meta.is_file() {
                check_private(path, &meta).map_err(|why| Fail::operator(format!("{what}: {}: {why}", path.display())))?;
            }
            io::BufReader::new(file.take(MAX)).read_line(&mut line).map_err(failed)?;
        }
        None if io::stdin().is_terminal() => {
            let quiet = Quiet::new().map_err(failed)?;
            eprint!("{what}: ");
            let typed = typed(io::stdin().lock(), &mut line);
            drop(quiet);
            eprintln!();
            typed.map_err(failed)?;
        }
        None => drop(io::stdin().lock().take(MAX).read_line(&mut line).map_err(failed)?),
    }
    match line.trim() {
        "" => Err(Fail::new(format!("{what}: nothing was given"))),
        secret => Ok(Private::new(secret)),
    }
}

/// The keys a terminal would otherwise act on itself. No secret has other than plain ASCII.
fn typed(input: impl BufRead, line: &mut String) -> io::Result<()> {
    for byte in input.bytes() {
        match byte? {
            b'\r' | b'\n' | 4 => return Ok(()),
            3 | 28 => return Err(io::ErrorKind::Interrupted.into()),
            8 | 127 => drop(line.pop()),
            21 => line.clear(),
            b if (b' '..127).contains(&b) && line.len() < MAX as usize => line.push(char::from(b)),
            _ => {}
        }
    }
    Ok(())
}

/// While it lives the terminal shows nothing, and passes Ctrl-C on as a key: as a signal it
/// would end the program with the terminal still silent.
struct Quiet(Termios);

impl Quiet {
    fn new() -> io::Result<Quiet> {
        let before = tcgetattr(io::stdin())?;
        let mut quiet = before.clone();
        quiet.local_modes.remove(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ICANON | LocalModes::ISIG);
        quiet.special_codes[SpecialCodeIndex::VMIN] = 1;
        quiet.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(io::stdin(), OptionalActions::Flush, &quiet)?;
        Ok(Quiet(before))
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}
