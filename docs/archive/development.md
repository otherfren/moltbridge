# Development

- [Architecture and implementation plan](01_moltbridge.md): the whole of MoltBridge, built in part,
  with the changes it needs in MoltRepublic
- [Stage 1](02_stage_1_telegram.md): the rules of the Telegram bot in `crates/molt-bridge`
- [Stage 1.1](04_stage_1_1.md): how its operation works, as designed
- [Bridge mode](06_bridge_mode.md) and its [files](07_files.md): the rules of what runs;
  [what is open](../02_bridge_mode_open.md)
- [Roadmap](../03_roadmap.md): what is not done yet
- [Archive](./): finished plans and the guides

MoltBridge and MoltRepublic release independently. They share the versioned Consulate API.
The regular suite uses a fake Telegram and a fake door. It needs loopback and Unix sockets.

```sh
cargo test --locked
scripts/check-advisories.sh     # before a release; known advisories: deny.toml
```

`crates/molt-bridge/tests/capabilities.json` holds the agreed replies of `GET /v1/capabilities` and
how the bridge reads them. MoltRepublic keeps the same file, byte for byte, as
`crates/molt-core/tests/capabilities.json`: change both. The same holds for `bridge_vectors_v1.json`,
the hashed and signed bytes, and `bridge_calls_v1.json`, the calls of a bridge.

## Real nodes

Run all sixteen tests before a release and after a Consulate contract change.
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
| `a_teams_bot_lives_with_a_real_dao` | required, v0.2.2 or newer | optional | 15 min |
| `an_email_bot_lives_with_a_real_dao` | required, v0.2.2 or newer | optional | 4 min |
| `a_telegram_and_an_email_bot_of_one_dao_stay_apart` | required, v0.2.3 or newer | optional | 7 min |
| `two_telegram_bots_of_one_dao_stay_apart` | required, v0.2.3 or newer | optional | 9 min |
| `colleagues_of_a_voted_list_need_no_code` | required, newer than v0.2.2 | optional | 2 min |
| `a_bot_moves_into_the_daos_care` | required, v0.2.3 or newer | optional | 8 min |
| `a_move_survives_a_kill_at_each_step` | required, v0.2.3 or newer | optional | 8 min |
| `a_move_goes_back_with_the_backup` | required, v0.2.3 or newer | optional | 8 min |

From the MoltBridge root with an adjacent `moltrepublic` checkout, build and run all sixteen.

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

For a run by hand or by script, the simulated Telegram is a program too: `cargo run --features testing --example
fake_telegram -- --port N` prints its address for `telegram =` in the bridge's config, takes commands as JSON lines
and prints what the bot sent. Its commands are at the top of `crates/molt-bridge/examples/fake_telegram.rs`.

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
| `500c715` | v0.2.2 release build | `a_teams_bot_lives_with_a_real_dao` | 11 min 18 s | passed; a colleague was let in 10 s after the code, somebody refused before after 303 s |
| `500c715` | `42ccae42`, debug build that calls itself 0.2.3 | `colleagues_of_a_voted_list_need_no_code` | 1 min 38 s | passed; two colleagues let in 7 s after the start of the vote |
| `7b21531` with these tests | v0.2.3 release build | `a_bot_moves_into_the_daos_care` | 7 min 25 s | passed; the DAO had three listed customers a minute after the vote on the bot |
| the same | v0.2.3 release build | `a_move_survives_a_kill_at_each_step` | 2 min 59 s | passed |
| `6a93a98` | v0.2.2 release build | `an_email_bot_lives_with_a_real_dao` | 3 min 9 s | passed; the mail server was simulated |
| `ea1cb9a` | v0.2.3 | `an_email_bot_lives_with_a_real_dao` | 3 min 12 s | passed with a simulated mail server |
| `11c886a` | v0.2.3 | `a_telegram_and_an_email_bot_of_one_dao_stay_apart` | 6 min 14 s | passed |
| `11c886a` | v0.2.3 | `two_telegram_bots_of_one_dao_stay_apart` | 8 min 3 s | failed when the test looked up a customer after the bot ended |
| `11c886a` with the customer check before the bot ends | v0.2.3 | `two_telegram_bots_of_one_dao_stay_apart` | 8 min 13 s | passed |
| `11c886a` | v0.2.3 | `a_move_goes_back_with_the_backup` | 7 min 9 s | passed, including a second switch after the restore |
| `11c886a` | v0.2.3 | `an_email_bot_lives_with_a_real_dao` | 3 min 1 s | passed with a simulated mail server |
| `11c886a` | v0.2.3 | `a_teams_bot_lives_with_a_real_dao` | 11 min 14 s | passed |
| `11c886a` | v0.2.3 | `a_bot_moves_into_the_daos_care` | 8 min 2 s | failed when the first reply vote after the switch waited 120 s for other members' data |
| `11c886a` | v0.2.3 | `a_bot_moves_into_the_daos_care` | 6 min 33 s | passed on a fresh DAO with the same code |

## An older program

Before a release, `OLD_BRIDGE=/path/to/molt-bridge cargo test --locked -p molt-bridge --test operator
-- --ignored an_older_program` upgrades a store of the version before, goes back and upgrades again.

With `BRIDGE` the tests of `operator` run a finished program. Name a copy outside `target`, as `cargo test` builds its own over the one there.
This runs all of them, the ignored ones included; they need `OLD_BRIDGE`, a systemd user session, `bwrap` and a static program built without `testing`.

```sh
BRIDGE=/path/to/copy OLD_BRIDGE=/path/to/older cargo test --locked -p molt-bridge --test operator -- --include-ignored
```

## GnuPG

What the bridge signs and the keys it makes, held against `gpg` in a folder of its own under `target/tmp`. Last run with GnuPG 2.4.7.

```sh
cargo test --locked -p molt-bridge --lib --test pgp -- --ignored gnupg
```

## The service file

`cargo test --locked -p molt-bridge --test operator -- --ignored the_service_outlasts` runs it under
`systemctl --user`, without what only root's systemd can do: two minutes without Telegram and DAO,
then a damaged store until systemd gives up.

## Platforms

`scripts/build-release.sh` builds for `x86_64-` and `aarch64-unknown-linux-musl`: static, linked by the toolchain's `rust-lld`.
The programs need no C compiler, but building does: cargo links build scripts and macros for this machine with `cc`.

The script takes the compiler of `rust-toolchain.toml` and drops the caller's settings for cargo, rustc, tar and gzip. It refuses to build when a
cargo config above the checkout or in cargo's home sets profiles, patches, paths or variables. Still the builder's duty: a clean checkout of the commit,
and an unchanged toolchain and `~/.cargo/registry/src`. Another version of tar or gzip can pack other archives; the programs stay the same.

| | Tried | Not tried |
|---|---|---|
| x86_64, musl | the whole suite: `cargo test --locked --target x86_64-unknown-linux-musl`. The packed program: the tests of `operator`, the service file among them; `an_older_program` last at `4cc1cf9` | a long run |
| ARM64, musl | it builds; `file` says static, `readelf` 64 KB alignment, so 16 KB pages fit | never started: no ARM64 machine and no emulator here |
| [Container](setup_container.md) | its places with `bwrap`: read-only root, two volumes, uid 65532, the bridge as first process. Setup, a message, stop, kill, backup, restore, lost key, lost marker | image, engine, network, the unit for Podman, the Compose file: no engine here |
| Two instances on one host | `two_instances_in_the_same_directories_stay_apart` | |

```sh
BRIDGE="$PWD/dist/amd64/molt-bridge" cargo test --locked -p molt-bridge --test operator -- --ignored the_layout
ENGINE=podman scripts/test-container.sh   # or docker
```

musl against glibc, `storage_load` with 100 MB, two runs each on a shared machine with load 14 to 17:

| | glibc | musl |
|---|---|---|
| CPU time of the whole run | 13.0, 13.4 s | 19.9, 19.2 s |
| `status` | 47, 35 ms | 138, 103 ms |
| Peak memory: filling, making the index | 26, 41 MB | 31, 50 MB |

musl's allocator costs about half as much CPU again and a fifth more memory. One bot does not come near either, so one static file
serves the service and the container.

## Load runs

`cargo test --locked --release -p molt-bridge --lib -- --ignored --nocapture storage_load` fills a
store on disk to `MOLT_LOAD_MB` (default 1024), closes, deletes and refills. Set `MOLT_LOAD_CLOSED=1`
to close all but the last 50 messages. Both runs time a normal open and an open that rebuilds the index.

Runs of `bbf582f` on a shared machine, load 16 to 20; 1 GB closed is of `5a341e7`, load 20 to 29, [in full](load_1_1.md).
Making the index has since become cheaper in memory: [before and after](load_1_1.md#making-the-index-before-and-after). File / payload is after the refill; the largest is of the first fill.

| Stored | Unfinished | File / payload, largest | Open | after a kill | with a new index | `status` | Peak memory |
|---|---|---|---|---|---|---|---|
| 10 MB, closed | 50 | 3.01, 4.32 | 0.7 ms | 16 ms | 0.2 s | 3 ms | 29 MB |
| 100 MB, closed | 50 | 2.76, 4.34 | 42 ms | 11 ms | 3.8 s | 90 ms | 67 MB |
| 100 MB | 23,945 | 1.75, 2.29 | 0.5 ms | 7 ms | 0.6 s | 30 ms | 41 MB |
| 1024 MB, closed, `fsync` off | 50 | 2.73, 4.40 | 0.4 ms | 170 ms | 105 s | 208 ms | 446 MB |
| 1024 MB | 252,233 | 1.72, 2.33 | 4 ms | 6 ms | 10 s | 1.2 s | 167 MB |

The 167 MB of the last row come from making the index anew: a second run, with a load up to 35, peaked at 25 MB filling, 32 MB running and
166 MB making the index, which took 26 s. `status` reads an entry for each unfinished message, so it grows with them: 0.7 to 1.2 s
in three runs at 1 GB. 10 GB has not been measured.
