# MoltBridge

MoltBridge is a planned headless Rust service that connects messenger bots to the
Consulate of one MoltRepublic DAO. An operator can run several independent instances.
The DAO manages customer access, bot assignments and outgoing messages.

Start with the [architecture and implementation plan](docs/01_moltbridge.md).
The plan also describes the required changes in MoltRepublic.

This repository contains the design, the encrypted local store and the network
layer in `crates/molt-bridge`. The connectors are pending; the binary does nothing yet.
The projects communicate through the versioned Consulate API and release independently.

Licensed under [GPL-3.0-or-later](COPYING).
