# MoltBridge

Connects a Telegram bot to a [MoltRepublic](https://github.com/otherfren/moltrepublic) DAO.
Customers write to the bot, the members vote on an answer, and only what passed the vote goes
back.

## Quickstart

You need a bot token from @BotFather, a node of the DAO on this machine with an API key and its
Consulate door open, and Tor.

```sh
cargo build --release
cp scripts/molt-bridge.example.toml config.toml   # set door, tor, limits, three absolute paths
export PATH=$PWD/target/release:$PATH
molt-bridge --config config.toml setup               # asks for token and API key
molt-bridge --config config.toml run &
molt-bridge --config config.toml invite --valid 7d   # a link that admits one customer
```

This is the API key mode. A new bot should start in the bridge mode, where the DAO's members admit and
answer customers: [Operation](docs/operation.md#a-new-bot-straight-in-the-bridge-mode). A bot already
running in the API key mode goes on as it is and cannot be moved yet.

**Before real customers**, set up the text check on every node whose agents read requests.
`invite` requires the local node to report protection on. MoltRepublic up to v0.2.1 cannot
report it. See [Upgrading](docs/operation.md#upgrading).

## Documentation

| | |
|---|---|
| [Setup](docs/setup_telegram.md) | Step by step as a service, the DAO's side included |
| [Operation](docs/operation.md) | Commands, what `status` asks for, renewing keys, backup |
| [For the members](docs/members.md) | Answering, writing first, discarding |
| [Customers' data](docs/privacy.md) | What is stored where, for your privacy policy |
| [Known limits](docs/limits.md) | |
| [Development](docs/development.md) | Architecture, tests |

Licensed under [GPL-3.0-or-later](COPYING).
