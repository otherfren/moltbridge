# MoltBridge

MoltBridge is a planned headless Rust service that connects messenger bots to the
Consulate of one MoltRepublic DAO. An operator can run several independent instances.
The DAO manages customer access, bot assignments and outgoing messages.

Start with the [architecture and implementation plan](docs/01_moltbridge.md).
The plan also describes the required changes in MoltRepublic.

This repository contains the design, the encrypted local store, the network layer and
the Telegram intake in `crates/molt-bridge`. The binary does nothing yet.
Before a release: `scripts/check-advisories.sh` (known advisories: `deny.toml`).
The projects communicate through the versioned Consulate API and release independently.

Licensed under [GPL-3.0-or-later](COPYING).
