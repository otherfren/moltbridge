# MoltBridge

MoltBridge is a headless Rust service that connects messenger bots to the
Consulate of one MoltRepublic DAO. An operator can run several independent instances.
The DAO manages customer access, bot assignments and outgoing messages.

Start with the [architecture and implementation plan](docs/01_moltbridge.md).
The plan also describes the required changes in MoltRepublic.

Stage 1, one Telegram bot for one DAO, is in `crates/molt-bridge`. It runs against real
MoltRepublic nodes and was tried with the real Telegram over Tor. Connect customers only with
a MoltRepublic newer than v0.2.0, which checks their texts before AI agents read them.
To set it up step by step, the DAO's side included: [Setting up a Telegram bot](docs/setup_telegram.md).
Before a release: `scripts/check-advisories.sh` (known advisories: `deny.toml`).
Tests against real nodes take the programs from the environment:
`MOLTD=... DEV_RELAY=... cargo test -p molt-bridge --test real_door -- --ignored --nocapture --test-threads 1`
(`dev_relay` is an example of MoltRepublic's `molt-net`); `RECORD=1` rewrites what the fake door is compared with.
The projects communicate through the versioned Consulate API and release independently.

## Usage

You need a bot token from @BotFather, an API key of the DAO, and the DAO's Consulate door on
the same machine. Copy [the example config](scripts/molt-bridge.example.toml) to
`/etc/molt-bridge/config.toml` and adapt it; `--config FILE` names another one.

```sh
molt-bridge setup            # asks for token and key, checks both, creates key file and store
molt-bridge run              # until SIGTERM or Ctrl-C
```

As a service: [`scripts/molt-bridge.service`](scripts/molt-bridge.service), with setup run as
its user first.

```sh
sudo useradd --system --shell /usr/sbin/nologin molt-bridge
sudo install -d -m 700 -o molt-bridge -g molt-bridge /var/lib/molt-bridge /var/lib/molt-bridge-key
sudo -u molt-bridge molt-bridge setup
sudo systemctl enable --now molt-bridge
sudo -u molt-bridge molt-bridge status
```

| Command, while it runs | |
|---|---|
| `status` | counts, waits and why, what needs a decision |
| `invite --valid 7d` | prints a link that admits one customer |
| `customers` | names, ids and what waits; the only command that names anyone |
| `block ID`, `unblock ID` | holds a customer's messages and answers |
| `remove ID` | deletes a customer; refused, and nothing changed, while something is unfinished, so `block` them first |
| `remove ID --discard` | also gives up their messages and answers not sent yet, and says how many; the DAO is told of the answers, one after the other as it answers, and `remove` works after that |
| `resolve ANSWER PART sent\|failed` | says whether an uncertain part arrived |
| `settle ANSWER` | ends a failed answer shown as `untold`, without the DAO being told |
| `decide MESSAGE KEYS again\|close` | sends an undecided message again, or closes it |
| `new-key`, `new-token` | checks a renewed API key or bot token and stores it; one at a time |

`status` shows the values for these: `uncertain ANSWER part 1 of 2`, `undecided MESSAGE 1-2`.
`1-2` says that the message went with the first API key and would now go with the second, so
the DAO may get it twice; `1-1` is a harmless repeat. A command for a part or keys that no
longer apply is refused.

A block does not stop a message already on its way: the door may have it, so it is repeated
until the door says so, and may reach the DAO only after the block. `status` counts these.

`--json` prints one line for machines. Token and key come from a prompt, from stdin (one line
each, the token first) or from `--token-file` and `--api-key-file`, never from arguments.
Such a file must be yours with mode 0600; a pipe is taken as it is, a terminal is asked.
Exit codes: 0 done, 1 failed, 2 the operator has to change something first.

**Trust the host.** The door proves nothing about itself: the API key and the customers'
messages go to whatever listens on its port. While the DAO is not running, any account on the
machine could listen there. So run the bridge only where you trust every account and process.

**Backup.** Back up `data_dir` while the bridge is stopped, and the key file somewhere else.
Leave `marker_file` out: it notices a state with fewer commits than it recorded, one of another
setup, and its own absence. Such a state can repeat messages and requests, so it starts only
with `molt-bridge run --accept-restored-state`. Not noticed: a copy with all the commits, such
as of the stopped bridge, used with the same marker; a marker restored or copied together with
the state, as by a snapshot of the machine. Never run two copies. Every bridge needs a marker
of its own: `setup` refuses one that exists.

**Key file as a systemd credential.** Add
`LoadCredential=store.key:/etc/molt-bridge/store.key` (or `LoadCredentialEncrypted=`) to the
service, and set `key_file = "/run/credentials/molt-bridge.service/store.key"` with
`marker_file` in a directory the service may write. Only the service can read the key then,
so `setup` and `--accept-restored-state` have to run inside it as well.

Licensed under [GPL-3.0-or-later](COPYING).
