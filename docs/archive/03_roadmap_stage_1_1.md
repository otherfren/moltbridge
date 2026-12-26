# Roadmap of stage 1.1

Status: BUILT 2026-12-26, taken out of the [roadmap](../03_roadmap.md). Design: [stage 1.1](04_stage_1_1.md). Boxes without a tick are open in the roadmap or in the [release list](../release_1_1.md).

## 2. Stage 1.1 · Operating a single Telegram bot

### 1.1-A · Make the test environment reproducible

See the [development guide](../development.md), [test setup](../../crates/molt-bridge/tests/real_door/lab.rs) and [integration tests](../../crates/molt-bridge/tests/real_door.rs).

- [x] Document prerequisites for each of the eight long-running tests. All need `MOLTD` and `DEV_RELAY`. Five also need `MOLT_CHECK` pointing to `molt-check.py`.
- [x] Check the programs before starting. Set a deadline for the relay address even if the process never writes a line. Stop and reap child processes on failure.
- [x] Run the regular suite with locked dependencies for each change. Local socket tests require loopback and Unix sockets.
- [ ] Run the long tests separately before releases and after changes to the Consulate contract. Record both revisions, selected tests, durations and results. Review differences before updating recorded replies.

Example for adjacent checkouts with the debug binaries already built:

```bash
cargo test --locked
export MOLTD="$PWD/../moltrepublic/target/debug/moltd"
export DEV_RELAY="$PWD/../moltrepublic/target/debug/examples/dev_relay"
export MOLT_CHECK="$PWD/../moltrepublic/scripts/molt-check.py"
cargo test --locked -p molt-bridge --test real_door -- --ignored --nocapture --test-threads 1
```

**Acceptance.** A silent relay causes a clear failure within the deadline. The error names any missing program. Record a complete run against the supported MoltRepublic version. The regular suite alone cannot establish compatibility.

### 1.1-B · Check the DAO before the first invitation

[setup.rs](../../crates/molt-bridge/src/control/setup.rs) checks the bot and API key. The [key check](../../crates/molt-bridge/src/control/check.rs) reads the queue. This tells the operator little about the release of customer text or the state of other nodes.

- [x] Agree with MoltRepublic on what a local node can reliably report. Distinguish support for the check, enforcement of withholding and current availability of the checker.
- [x] Show the scope of each result. A successful local check cannot speak for every agent in the DAO. Until a DAO-wide report exists, document verification on each reading node in the [setup guide](../setup_telegram.md).
- [x] Design `molt-bridge doctor` to check configuration, file permissions, paths, transport, bot identity, Consulate and text checks. Allow offline local checks. Never send a test message to a customer.
- [x] Announce the effect on existing installations before upgrade. Distinguish a missing feature, an unreachable DAO and an unavailable model.

| Observation | Proposed behavior with real customers |
|---|---|
| Old version exposes unchecked text | Block new invitations and submission of new customer text. Explain how to upgrade. |
| Protection unknown | Require evidence before enabling customer traffic. Identify the missing evidence and affected nodes. |
| Text stays withheld while the model is down | Report the backlog, keep text withheld and observe storage limits. |
| Verified operation resumes | Process accepted messages under existing ordering and retry rules. |

**Acceptance.** Use synthetic profiles and messages to verify what an agent can read before and after release, after an edit and during a model outage. Include names and JSON fields. The DAO must enforce the restriction on its own read paths.

### 1.1-C · Bound storage and expose backlogs

[Intake](../../crates/molt-bridge/src/flow/intake.rs) limits each customer to 100 waiting messages or 1 MiB. These counters cover only part of the database footprint.

- [x] Measure logical payload size, database size and free filesystem space separately in the [store](../../crates/molt-bridge/src/store/db.rs). Reserve room for transactions, delivery reports and finishing pending work.
- [ ] Load-test the proposed 10 GB per instance, warning at 80% and 10% free disk reserve. Allow smaller budgets on small disks.
- [x] Check the reserve before accepting a Telegram batch. Pause polling on global storage pressure. Advance the offset only after durable processing. Count drops from individual customer queue limits separately.
- [x] Extend `status --json` with the age of the oldest waiting message, space used, remaining reserve, pause reason and newly dropped messages. Preserve existing fields.
- [x] Log transitions into and out of warning states. Explain how to respond before Telegram's 24-hour retention window closes.

**Acceptance.** Test two active customers under a small budget and inject a write failure. While global capacity remains, one flooding customer cannot stall the other. A restart preserves acknowledged data. Once enough space is available, polling resumes without manual offset changes.

### 1.1-D · Separate backup verification from recovery

Today the operator stops the service to back up the store. The [marker](../../crates/molt-bridge/src/control/marker.rs) detects many older states but cannot detect a matching marker restored with the data. See the [operating guide](../operation.md).

- [x] Initially support `backup` with the service stopped. Take an exclusive lock, write to a new destination and mark the archive complete only after verification. Exclude the key and marker.
- [x] Run `restore --verify` on an isolated copy. Check format, readability with a separately supplied key, related records and pending deliveries. Leave live files and the marker untouched.
- [x] Before activation show counts of pending, uncertain and potentially repeated operations. Keep explicit acceptance of an older state as a separate decision.
- [x] Document recovery after losing the host, including separate key storage. Explain the limits of recovery without the key.

**Acceptance.** Cover correct and incorrect keys, a truncated archive, an older state, a missing marker and a running instance. Verification opens no network connection. Record potential duplicate deliveries during a recovery drill.

### 1.1-E · Manage invitations

- [x] Assign a public management ID separate from the secret redemption code. Preserve the current output format for scripts.
- [x] List active invitations and expiry times with `invites`. Revoke an open invitation with `revoke-invite ID`. Display the link only at creation.
- [x] Resolve revocation and redemption atomically in the store. Revoking a redeemed invitation must leave the existing customer relationship intact.
- [x] Support old invitations until expiry or explicitly mark them invalid before migration.

**Acceptance.** Two simultaneous redemptions admit at most one customer. If revocation wins, the link stays invalid after restart. Lists and logs omit the code.

### 1.1-F · Release the Telegram service

- [ ] Rehearse installation on a fresh Linux system with the [example configuration](../../scripts/molt-bridge.example.toml) and [systemd unit](../../scripts/molt-bridge.service).
- [ ] Use a dedicated test bot and test DAO to exercise invitation, message, vote, answer, edit, block and key renewal. Use only synthetic customer data.
- [ ] Stop Tor, the DAO and the model separately. Record the visible warning, backlog and recovery for each outage.
- [ ] Run [check-advisories.sh](../../scripts/check-advisories.sh), reassess exceptions in [deny.toml](../../deny.toml) and record the result with the release.
- [ ] Publish release notes, checksums, upgrade instructions and a tested rollback procedure with the Linux binary.

**Release criteria.** Verify every item in 1.1 or document its remaining limitations, impact and operating decision. Unresolved exposure of customer text or loss of accepted data blocks release to real customers.

## 7. First work packages in implementation order

| Package | Scope for review | Dependency |
|---|---|---|
| 01 | Complete test instructions, bound relay startup and test failure | Ready |
| 02 | Add local diagnostics and status fields for wait time and storage | Ready |
| 03 | Agree on the meaning of per-node text checks and example replies with MoltRepublic | Both projects |
| 04 | Add storage reserve, controlled pause and recovery | Measurements from 02 |
| 05 | List and revoke invitations | Independent of 03 and 04 |
| 06 | Implement offline backup and isolated verification | Tests pinning current marker behavior |
| 07 | Implement compatibility checks and admission of real customers | Contract from 03 |
| 08 | Verify the Linux release with a test DAO, recovery drill and documented limits | 01 through 07 |

Each package includes the code, a reproducible failure case, a passing test and the corresponding operating instructions. Check off the relevant item only after acceptance.
