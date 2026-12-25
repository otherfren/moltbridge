# Development

- [Architecture and implementation plan](01_moltbridge.md): the whole of MoltBridge, most of it
  not built yet, with the changes it needs in MoltRepublic
- [Stage 1](02_stage_1_telegram.md): the rules of the Telegram bot in `crates/molt-bridge`

MoltBridge and MoltRepublic release independently; between them is the versioned Consulate API.

```sh
cargo test                      # against a fake Telegram and a fake door
scripts/check-advisories.sh     # before a release; known advisories: deny.toml
```

Tests against real nodes take the programs from the environment:

```sh
MOLTD=... DEV_RELAY=... cargo test -p molt-bridge --test real_door -- --ignored --nocapture --test-threads 1
```

`crates/molt-bridge/tests/capabilities.json` holds the agreed replies of `GET /v1/capabilities` and
how the bridge reads them. MoltRepublic keeps the same file, byte for byte, as
`crates/molt-core/tests/capabilities.json`: change both.

`dev_relay` is an example of MoltRepublic's `molt-net`. `RECORD=1` rewrites what the fake door is
compared with.
