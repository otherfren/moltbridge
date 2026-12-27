//! The Vault of a MoltRepublic node, over its MCP port: one JSON object a line, on this machine only.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

use super::{show, Done, Fail, OPERATOR};
use crate::store::Private;

/// For one answer. A deposit is sealed and stored before it comes.
const ANSWER: Duration = Duration::from_secs(60);
/// Room for a whole Vault text, twice escaped, so no copy of it is left behind by growing.
const ROOM: usize = 512 * 1024;
const MOST: usize = 8 * 1024 * 1024;

pub(super) struct Node {
    at: SocketAddr,
    token: Private,
}

/// What the node has of the two deposits.
#[derive(Default)]
pub(super) struct Handed {
    /// The votes it named.
    pub votes: Vec<u64>,
    /// One more may be there.
    pub unanswered: bool,
}

impl Handed {
    /// Whether the last of the two can be there.
    pub(super) fn maybe_both(&self) -> bool {
        self.votes.len() + usize::from(self.unanswered) == 2
    }
}

/// The DAO the node has open.
pub(super) struct Dao {
    pub name: String,
    founded: u64,
}

#[derive(Serialize)]
struct Ask<'a, P> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: P,
}

#[derive(Deserialize)]
struct Reply {
    id: Option<u64>,
    result: Option<ToolResult>,
    error: Option<Refused>,
}

#[derive(Deserialize)]
struct Refused {
    message: Private,
}

#[derive(Deserialize)]
struct ToolResult {
    #[serde(default, rename = "isError")]
    is_error: bool,
    #[serde(default)]
    content: Vec<Content>,
}

#[derive(Deserialize)]
struct Content {
    text: Private,
}

#[derive(Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
enum Said {
    Status {
        #[serde(default)]
        name: String,
        #[serde(default)]
        founded_ts: u64,
        #[serde(default)]
        vault_enable: String,
        #[serde(default)]
        open_proposals: u64,
        #[serde(default)]
        open_proposals_max: u64,
    },
    Proposed { id: u64 },
    VaultText { text: Private },
    VaultPending { have: u32, need: u32 },
}

/// Only the way to this machine itself: the token and the main key take it unencrypted.
pub(super) fn address(text: &str) -> Done<SocketAddr> {
    let at = text.parse::<SocketAddr>().ok().filter(|a| a.ip().is_loopback());
    at.ok_or_else(|| Fail::operator("--node: the node's MCP port on this machine, as 127.0.0.1:PORT."))
}

/// Not repeated if it is something else, which could be a secret.
pub(super) fn deposit_id(text: &str) -> Done<()> {
    let good = text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if good { Ok(()) } else { Err(Fail::operator("--secret: the 64 letters and digits of the deposit's id.")) }
}

impl Node {
    pub(super) fn new(at: SocketAddr, token: Private) -> Node {
        Node { at, token }
    }

    /// Fails unless a deposit can be made now.
    pub(super) async fn dao(&self) -> Done<Dao> {
        self.open().await?.dao().await
    }

    /// Puts the deposits up for a vote, in this order, if the node still has the same DAO open.
    /// `handed` tells how far it came, also when this is broken off.
    pub(super) async fn deposit(&self, of: &Dao, deposits: [(&str, &str, &Private); 2], handed: &mut Handed) -> Done<()> {
        #[derive(Serialize)]
        struct Deposit<'a> {
            name: &'a str,
            kind: &'a str,
            text: &'a str,
        }
        let mut session = self.open().await?;
        if session.dao().await?.founded != of.founded {
            return Err(Fail::operator("The node has another DAO open now."));
        }
        for (name, kind, text) in deposits {
            let args = Deposit { name, kind, text: text.expose() };
            handed.unanswered = true;
            let said = session.tool("vault_seal", args, text).await;
            // the node's own no; all else leaves it open
            handed.unanswered = !matches!(&said, Err(e) if e.code == OPERATOR);
            match said.map_err(|e| Fail::new(e.text))? {
                Said::Proposed { id } => handed.votes.push(id),
                _ => return Err(strange()),
            }
            handed.unanswered = false;
        }
        Ok(())
    }

    /// Waits as long as the holders need. `told` hears how many have answered.
    pub(super) async fn read(&self, id: &str, mut told: impl FnMut(u32, u32)) -> Done<Private> {
        #[derive(Serialize)]
        struct Read<'a> {
            secret_id: &'a str,
        }
        let (mut last, mut pause) = (None, 1);
        loop {
            // a session of its own each time: the wait can take a day
            match self.open().await?.tool("vault_read", Read { secret_id: id }, &self.token).await? {
                Said::VaultText { text } => return Ok(text),
                Said::VaultPending { have, need } => {
                    if last.replace((have, need)) != Some((have, need)) {
                        told(have, need);
                    }
                }
                _ => return Err(strange()),
            }
            sleep(Duration::from_secs(pause)).await;
            pause = (pause * 2).min(30);
        }
    }

    async fn open(&self) -> Done<Session> {
        #[derive(Serialize)]
        struct Hello<'a> {
            token: &'a str,
        }
        let stream = in_time(async { TcpStream::connect(self.at).await.map_err(|e| Fail::io("node", e)) }).await?;
        let mut session = Session { stream, asked: 0 };
        session.ask("initialize", Hello { token: self.token.expose() }, &self.token).await?;
        Ok(session)
    }
}

struct Session {
    stream: TcpStream,
    asked: u64,
}

impl Session {
    async fn dao(&mut self) -> Done<Dao> {
        let none = Private::new("");
        let Said::Status { name, founded_ts, vault_enable, open_proposals, open_proposals_max } =
            self.tool("status", serde_json::Map::new(), &none).await?
        else {
            return Err(strange());
        };
        match vault_enable.as_str() {
            "on" => {}
            "offer" => {
                return Err(Fail::operator(
                    "The Vault of this DAO is off. Propose set_features with vault added to its features, then start again.",
                ))
            }
            "bounds" | "needs_newer_republic" => {
                return Err(Fail::operator(format!("{}\nTo go on without one: --backup FILE in place of --node.", super::pgp::NO_VAULT)))
            }
            _ => return Err(Fail::operator("The node does not say whether this DAO has a Vault.")),
        }
        if open_proposals_max > 0 && open_proposals.saturating_add(2) > open_proposals_max {
            return Err(Fail::operator("This seat has too many open proposals for two more."));
        }
        Ok(Dao { name: show::harmless(&name), founded: founded_ts })
    }

    async fn tool<A: Serialize>(&mut self, name: &str, arguments: A, secret: &Private) -> Done<Said> {
        #[derive(Serialize)]
        struct Call<'a, A> {
            name: &'a str,
            arguments: A,
        }
        let result = self.ask("tools/call", Call { name, arguments }, secret).await?;
        let [Content { text }] = &result.content[..] else { return Err(strange()) };
        if result.is_error {
            return Err(Fail::operator(format!("node: {}", quoted(text, secret))));
        }
        serde_json::from_str(text.expose()).map_err(|_| strange())
    }

    /// `secret` is what an error must not repeat.
    async fn ask<P: Serialize>(&mut self, method: &str, params: P, secret: &Private) -> Done<ToolResult> {
        self.asked += 1;
        let mut line = Zeroizing::new(Vec::with_capacity(ROOM));
        let ask = Ask { jsonrpc: "2.0", id: self.asked, method, params };
        serde_json::to_writer(&mut *line, &ask).map_err(|_| Fail::new("node: not sent"))?;
        line.push(b'\n');
        let answer = in_time(self.exchange(&line)).await?;
        let reply: Reply = serde_json::from_slice(&answer).map_err(|_| strange())?;
        match reply {
            Reply { error: Some(e), .. } => Err(Fail::operator(format!("node: {}", quoted(&e.message, secret)))),
            Reply { id, result: Some(result), .. } if id == Some(self.asked) => Ok(result),
            _ => Err(strange()),
        }
    }

    async fn exchange(&mut self, line: &[u8]) -> Done<Zeroizing<Vec<u8>>> {
        let failed = |e| Fail::new(format!("node: {e}"));
        self.stream.write_all(line).await.map_err(failed)?;
        let mut answer = Zeroizing::new(Vec::with_capacity(ROOM));
        while answer.last() != Some(&b'\n') {
            if answer.len() > MOST {
                return Err(strange());
            }
            if self.stream.read_buf(&mut *answer).await.map_err(failed)? == 0 {
                return Err(Fail::new("node: hung up"));
            }
        }
        Ok(answer)
    }
}

async fn in_time<T>(work: impl Future<Output = Done<T>>) -> Done<T> {
    timeout(ANSWER, work).await.unwrap_or_else(|_| Err(Fail::new("node: no answer")))
}

fn strange() -> Fail {
    Fail::new("node: an answer that is not from a MoltRepublic node of this kind")
}

/// The node's words, unless they repeat a piece of `secret` or look like a key.
fn quoted(words: &Private, secret: &Private) -> String {
    const PIECE: usize = 12;
    let words = words.expose();
    let (hidden, whole) = (secret.expose().as_bytes(), !secret.expose().is_empty() && words.contains(secret.expose()));
    let within = words.as_bytes().windows(PIECE).any(|w| hidden.windows(PIECE).any(|s| s == w));
    if whole || within || words.contains("-----") {
        return "an error that repeats a secret".into();
    }
    show::harmless(&words.chars().take(200).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_the_node_never_repeat_a_secret() {
        let secret = Private::new("-----BEGIN\n\nabcdefghijklmnopqrstuvwxyz0123456789\n");
        let said = |words: &str| quoted(&Private::new(words), &secret);
        assert_eq!(said("vault: not\u{1b} the reader"), "vault: not? the reader");
        for bad in ["got ijklmnopqrst here", "-----BEGIN", "x\nabcdefghijkl"] {
            assert_eq!(said(bad), "an error that repeats a secret", "{bad}");
        }
        assert_eq!(quoted(&Private::new("bad key tok"), &Private::new("tok")), "an error that repeats a secret");
        assert_eq!(quoted(&Private::new("no"), &Private::new("")), "no");
        assert_eq!(said(&"x".repeat(900)).len(), 200);
    }

    #[test]
    fn only_loopback_is_a_node() {
        assert!(["127.0.0.1:1", "127.8.0.1:4040", "[::1]:4040"].iter().all(|a| address(a).is_ok()));
        assert!(["0.0.0.0:1", "192.0.2.1:1", "[::ffff:192.0.2.1]:1", "localhost:1", "", "127.0.0.1"].iter().all(|a| address(a).is_err()));
    }
}
