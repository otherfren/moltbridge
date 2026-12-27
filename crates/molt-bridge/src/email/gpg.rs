//! GnuPG for the ignored tests, in a folder of its own that is gone afterwards.

use std::io::Write;
use std::process::{Command, Stdio};

pub(super) struct Gpg(tempfile::TempDir, Option<&'static str>);

/// A moment in which the keys of the tests are valid.
const NOW: &str = "1809460800";

impl Gpg {
    /// Without `faked` it goes by the clock on the wall.
    pub(super) fn new(faked: bool) -> Self {
        let under = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/tmp");
        std::fs::create_dir_all(under).expect("target/tmp");
        Self(tempfile::Builder::new().prefix("gpg").tempdir_in(under).expect("a folder"), faked.then_some(NOW))
    }

    pub(super) fn file(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.0.path().join(name);
        std::fs::write(&path, bytes).expect("a file");
        path.to_str().expect("utf-8").to_owned()
    }

    pub(super) fn try_run(&self, args: &[&str], input: &[u8]) -> (bool, String) {
        let mut child = Command::new("gpg")
            .env("GNUPGHOME", self.0.path())
            .env("LC_ALL", "C")
            .args(["--batch", "--no-tty", "--status-fd", "1"])
            .args(self.1.iter().flat_map(|now| ["--faked-system-time", now]))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("gpg");
        child.stdin.take().expect("stdin").write_all(input).expect("write");
        let out = child.wait_with_output().expect("gpg ends");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }

    pub(super) fn run(&self, args: &[&str], input: &[u8]) -> String {
        let (good, text) = self.try_run(args, input);
        assert!(good, "{args:?}: {text}");
        text
    }
}

impl Drop for Gpg {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf").env("GNUPGHOME", self.0.path()).args(["--kill", "all"]).status();
    }
}
