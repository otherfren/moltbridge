# MoltBridge

Connects a Telegram bot to a [MoltRepublic](https://github.com/otherfren/moltrepublic) DAO.
Customers write to the bot, the members vote on an answer, and only what passed the vote goes
back.

## Quickstart

You need MoltRepublic v0.2.2 at every seat, a node of the DAO on this machine with its Consulate door
open, a bot token from @BotFather, and Tor. The members vote the bot and its key; the
[setup guide](docs/archive/setup_telegram.md) has every step.

```sh
cargo build --release
cp scripts/molt-bridge.example.toml config.toml   # set door, tor, three absolute paths
export PATH=$PWD/target/release:$PATH
molt-bridge --config config.toml identity         # the machine key the members vote into the bot
molt-bridge --config config.toml setup --bridge --token-file TOKENFILE --api-key-file KEYFILE
molt-bridge --config config.toml run
```

A bot set up before v0.2.2 runs in the [API key mode](docs/archive/setup_telegram.md#a-bot-in-the-api-key-mode)
and goes on as it is.

**Before real customers**, set up the check of their text on every node whose agents read
requests: [step 7](docs/archive/setup_telegram.md#7-the-check-of-customers-text).

## Documentation

| | |
|---|---|
| [Setup](docs/archive/setup_telegram.md) | Step by step as a service, the DAO's side included |
| [Operation](docs/archive/operation.md) | Commands, what `status` asks for, renewing keys, backup |
| [For the members](docs/archive/members.md) | Answering, writing first, discarding |
| [Customers' data](docs/archive/privacy.md) | What is stored where, for your privacy policy |
| [Known limits](docs/archive/limits.md) | |
| [Development](docs/archive/development.md) | Architecture, tests |

Licensed under [GPL-3.0-or-later](COPYING).
