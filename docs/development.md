# Development

- [Architecture and implementation plan](01_moltbridge.md): the whole of MoltBridge, most of it
  not built yet, with the changes it needs in MoltRepublic
- [Stage 1](02_stage_1_telegram.md): the rules of the Telegram bot in `crates/molt-bridge`
- [Stage 1.1](04_stage_1_1.md): what its operation gets next, as designed
- [Roadmap](03_roadmap.md): what comes after stage 1, and what is done

MoltBridge and MoltRepublic release independently. They share the versioned Consulate API.
The regular suite uses a fake Telegram and a fake door. It needs loopback and Unix sockets.

```sh
cargo test --locked
scripts/check-advisories.sh     # before a release; known advisories: deny.toml
```

`crates/molt-bridge/tests/capabilities.json` holds the agreed replies of `GET /v1/capabilities` and
how the bridge reads them. MoltRepublic keeps the same file, byte for byte, as
`crates/molt-core/tests/capabilities.json`: change both.

## Real nodes

Run all eight tests before a release and after a Consulate contract change.
Each needs executable files at `MOLTD` and `DEV_RELAY`. When set, `MOLT_CHECK` must
name a readable script and `python3` must be executable on `PATH` (`python3 -I`).

| Test | MOLTD and DEV_RELAY | MOLT_CHECK | Duration |
|---|---|---|---|
| `the_real_door_says_what_was_recorded` | required | optional | 6 min |
| `the_real_door_alone_and_after_the_retention` | required | optional | 80 min |
| `a_bridge_lives_with_a_real_dao` | required | optional | 1 hour |
| `no_agent_reads_a_customer_before_the_check` | required | required | 15 min |
| `a_model_that_is_down_lets_nothing_through` | required | required | 2 hours |
| `a_verdict_outlives_a_killed_node` | required | required | 30 min |
| `many_texts_of_another_client_do_not_crowd_out_customers` | required | required | 15 min |
| `the_bridge_says_how_a_real_node_checks` | required, newer than v0.2.1 | required | 15 min |

From the MoltBridge root with an adjacent `moltrepublic` checkout, build and run all eight.

```sh
(cd ../moltrepublic && cargo build -p molt-app && cargo build -p molt-net --example dev_relay)
export MOLTD="$PWD/../moltrepublic/target/debug/moltd"
export DEV_RELAY="$PWD/../moltrepublic/target/debug/examples/dev_relay"
export MOLT_CHECK="$PWD/../moltrepublic/scripts/molt-check.py"
cargo test --locked -p molt-bridge --test real_door -- --ignored --nocapture --test-threads 1
```

To run just one, use its exact name.

```sh
cargo test --locked -p molt-bridge --test real_door -- --ignored --nocapture --exact the_real_door_says_what_was_recorded
```

Leave `RECORD` unset to review differences first. `RECORD=1` replaces the recorded replies
used by the regular suite.

## Recorded runs

| Bridge revision | MoltRepublic revision | Tests | Duration | Result |
|---|---|---|---|---|
| `ff176a7` | v0.2.1 release build | `the_real_door_says_what_was_recorded` | 4 min 33 s | passed |
| `f776f3c` | `90555961`, debug build | `the_bridge_says_how_a_real_node_checks` | 9 min 23 s | passed |
| `f776f3c` | v0.2.1 release build | `the_real_door_says_what_was_recorded` | 5 min 20 s | passed |
| `f776f3c` | v0.2.1 release build | `the_real_door_alone_and_after_the_retention` | 74 min 38 s | passed |
| `f776f3c` | v0.2.1 release build | `a_bridge_lives_with_a_real_dao` | 45 min 5 s | passed |
| `f776f3c` | v0.2.1 release build | `no_agent_reads_a_customer_before_the_check` | 12 min 16 s | passed |
| `f776f3c` | v0.2.1 release build | `a_model_that_is_down_lets_nothing_through` | 79 min 18 s | passed |
| `f776f3c` | v0.2.1 release build | `a_verdict_outlives_a_killed_node` | 29 min 18 s | passed |
| `f776f3c` | v0.2.1 release build | `many_texts_of_another_client_do_not_crowd_out_customers` | 10 min 11 s | passed |
| `bbf582f` | v0.2.1 release build | `a_bridge_lives_with_a_real_dao` | 44 min 3 s | passed |

## An older program

Before a release, `OLD_BRIDGE=/path/to/molt-bridge cargo test --locked -p molt-bridge --test operator
-- --ignored an_older_program` upgrades a store of the version before, goes back and upgrades again.

## The service file

`cargo test --locked -p molt-bridge --test operator -- --ignored the_service_outlasts` runs it under
`systemctl --user`, without what only root's systemd can do: two minutes without Telegram and DAO,
then a damaged store until systemd gives up.

## Load runs

`cargo test --locked --release -p molt-bridge --lib -- --ignored --nocapture storage_load` fills a
store on disk to `MOLT_LOAD_MB` (default 1024), closes, deletes and refills. Set `MOLT_LOAD_CLOSED=1`
to close all but the last 50 messages. Both runs time a normal open and an open that rebuilds the index.

Shared machine:

| Stored | File / payload, largest | Open | `status` | Peak memory |
|---|---|---|---|---|
| 100 MB | 2.01 | 3.7 s | 1.6 s | 122 MB |
| 1024 MB | 1.96 | 33 s | 9.4 s | 999 MB |
