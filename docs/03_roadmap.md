# MoltBridge development roadmap after Stage 1

25 December 2026 · Baseline `7aa9854` · Proposed implementation plan

**The next goal is reliable operation of one Telegram bot for one DAO.** Before inviting the first customer, the operator should be able to check the installation, detect outages in time to respond and verify a backup without sending anything. Supporting several bots and bridges will require new contracts with MoltRepublic.

## 1. Starting point and sequence

[Stage 1](02_stage_1_telegram.md) describes the Telegram flow in use today. The [architecture plan](01_moltbridge.md) describes the long-term design. This roadmap orders the work and proposes release criteria. New commands, limits and protocol features below are proposals.

| Stage | Outcome | Release criteria |
|---|---|---|
| 1.1 | One Telegram bot under operator supervision | Text checks verified, outages visible, recovery rehearsed |
| 2 | Customer relationships and bots managed by the Consulate | Versioned contract and tested migration of existing installations |
| 3 | Controlled takeover by a second bridge | Exclusive authority, state reconciliation and Vault release verified |
| 4 | More messengers | Common interface tested with Telegram and Matrix |
| 5 | Platforms and distribution | Installation, upgrade and load tests for each supported platform |

Today one instance connects one bot to a local Consulate door with one API key. It supports private text chats, single-use invitations, customer management, encrypted storage, Tor, delivery reports and manual resolution of uncertain sends. The service and CLI are available. The [operating limits](limits.md) apply until the relevant changes ship.

### Rules for every stage

- Send only answers the DAO approved. Even during an outage the bridge writes no answer of its own.
- After an uncertain Telegram send, hold the affected part until someone resolves it. Preserve that hold across takeover.
- When Tor is required, wait if the proxy fails. Apply the same transport policy to diagnostics and new connectors.
- Keep message text, names, invitation links, tokens and keys out of status, test reports and routine logs. Show customer details only through explicit administrative commands.
- For every persistent state change, test an old store and an interrupted upgrade. Document how to roll back.

## 2. Stage 1.1 · Operating a single Telegram bot

### 1.1-A · Make the test environment reproducible

See the [development guide](development.md), [test setup](../crates/molt-bridge/tests/real_door/lab.rs) and [integration tests](../crates/molt-bridge/tests/real_door.rs).

- [x] Document prerequisites for each of the seven long-running tests. All need `MOLTD` and `DEV_RELAY`. Four also need `MOLT_CHECK` pointing to `molt-check.py`.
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

[setup.rs](../crates/molt-bridge/src/control/setup.rs) checks the bot and API key. The [key check](../crates/molt-bridge/src/control/check.rs) reads the queue. This tells the operator little about the release of customer text or the state of other nodes.

- [x] Agree with MoltRepublic on what a local node can reliably report. Distinguish support for the check, enforcement of withholding and current availability of the checker.
- [x] Show the scope of each result. A successful local check cannot speak for every agent in the DAO. Until a DAO-wide report exists, document verification on each reading node in the [setup guide](setup_telegram.md).
- [ ] Design `molt-bridge doctor` to check configuration, file permissions, paths, transport, bot identity, Consulate and text checks. Allow offline local checks. Never send a test message to a customer.
- [ ] Announce the effect on existing installations before upgrade. Distinguish a missing feature, an unreachable DAO and an unavailable model.

| Observation | Proposed behavior with real customers |
|---|---|
| Old version exposes unchecked text | Block new invitations and submission of new customer text. Explain how to upgrade. |
| Protection unknown | Require evidence before enabling customer traffic. Identify the missing evidence and affected nodes. |
| Text stays withheld while the model is down | Report the backlog, keep text withheld and observe storage limits. |
| Verified operation resumes | Process accepted messages under existing ordering and retry rules. |

**Acceptance.** Use synthetic profiles and messages to verify what an agent can read before and after release, after an edit and during a model outage. Include names and JSON fields. The DAO must enforce the restriction on its own read paths.

### 1.1-C · Bound storage and expose backlogs

[Intake](../crates/molt-bridge/src/flow/intake.rs) limits each customer to 100 waiting messages or 1 MiB. These counters cover only part of the database footprint.

- [ ] Measure logical payload size, database size and free filesystem space separately in the [store](../crates/molt-bridge/src/store/db.rs). Reserve room for transactions, delivery reports and finishing pending work.
- [ ] Load-test the proposed 10 GB per instance, warning at 80% and 10% free disk reserve. Allow smaller budgets on small disks.
- [ ] Check the reserve before accepting a Telegram batch. Pause polling on global storage pressure. Advance the offset only after durable processing. Count drops from individual customer queue limits separately.
- [ ] Extend `status --json` with the age of the oldest waiting message, space used, remaining reserve, pause reason and newly dropped messages. Preserve existing fields.
- [ ] Log transitions into and out of warning states. Explain how to respond before Telegram's 24-hour retention window closes.

**Acceptance.** Test two active customers under a small budget and inject a write failure. While global capacity remains, one flooding customer cannot stall the other. A restart preserves acknowledged data. Once enough space is available, polling resumes without manual offset changes.

### 1.1-D · Separate backup verification from recovery

Today the operator stops the service to back up the store. The [marker](../crates/molt-bridge/src/control/marker.rs) detects many older states but cannot detect a matching marker restored with the data. See the [operating guide](operation.md).

- [ ] Initially support `backup` with the service stopped. Take an exclusive lock, write to a new destination and mark the archive complete only after verification. Exclude the key and marker.
- [ ] Run `restore --verify` on an isolated copy. Check format, readability with a separately supplied key, related records and pending deliveries. Leave live files and the marker untouched.
- [ ] Before activation show counts of pending, uncertain and potentially repeated operations. Keep explicit acceptance of an older state as a separate decision.
- [ ] Document recovery after losing the host, including separate key storage. Explain the limits of recovery without the key.

**Acceptance.** Cover correct and incorrect keys, a truncated archive, an older state, a missing marker and a running instance. Verification opens no network connection. Record potential duplicate deliveries during a recovery drill.

### 1.1-E · Manage invitations

- [x] Assign a public management ID separate from the secret redemption code. Preserve the current output format for scripts.
- [x] List active invitations and expiry times with `invites`. Revoke an open invitation with `revoke-invite ID`. Display the link only at creation.
- [x] Resolve revocation and redemption atomically in the store. Revoking a redeemed invitation must leave the existing customer relationship intact.
- [x] Support old invitations until expiry or explicitly mark them invalid before migration.

**Acceptance.** Two simultaneous redemptions admit at most one customer. If revocation wins, the link stays invalid after restart. Lists and logs omit the code.

### 1.1-F · Release the Telegram service

- [ ] Rehearse installation on a fresh Linux system with the [example configuration](../scripts/molt-bridge.example.toml) and [systemd unit](../scripts/molt-bridge.service).
- [ ] Use a dedicated test bot and test DAO to exercise invitation, message, vote, answer, edit, block and key renewal. Use only synthetic customer data.
- [ ] Stop Tor, the DAO and the model separately. Record the visible warning, backlog and recovery for each outage.
- [ ] Run [check-advisories.sh](../scripts/check-advisories.sh), reassess exceptions in [deny.toml](../deny.toml) and record the result with the release.
- [ ] Publish release notes, checksums, upgrade instructions and a tested rollback procedure with the Linux binary.

**Release criteria.** Verify every item in 1.1 or document its remaining limitations, impact and operating decision. Unresolved exposure of customer text or loss of accepted data blocks release to real customers.

## 3. Stage 2 · Native MoltRepublic integration

### 2-A · Agree on a shared contract

Keep API keys available to existing clients. Give paired bridges separate customer queues in place of shared key limits.

| Responsibility | MoltRepublic | MoltBridge |
|---|---|---|
| Pairing | Single-use code, DAO identity, admission and revocation | Create machine identity, verify peer, store pairing |
| Bot registry | Accounts, authorized bridges, capabilities and policies | Report stable provider ID and supported functions |
| Customers | Invitation, approval, block, generation, limits | Apply technical mapping and local filters |
| Inbound events | Deduplicate events and associate edits | Preserve event IDs across retries and endpoint changes |
| Outbound actions | Track approvals and terminal state | Execute actions and report outcomes with provider references |
| Operations | Same rights and commands in UI and MCP | Local diagnostics and machine-readable status |

- [ ] Share fixtures for supported versions, missing rights, expired pairing, duplicate events and unknown actions. Run both projects against the same examples.
- [ ] Agree how a mixed set of older and newer nodes activates features. Ordinary API keys gain no additional rights.
- [ ] Address customers by provider, stable bot ID and context. The same person on two bots has separate relationships. Descriptions and Wiki content stay in the DAO.
- [ ] Decide which local TOML settings survive pairing and how upgrades carry them forward.

**Acceptance.** A paired bridge and an API client work concurrently. A version conflict is visible before the first send. One event arriving in different batches at two endpoints produces one request. A later edit remains distinguishable.

### 2-B · Run the first paired bot end to end

- [ ] Use a new test bot for pairing, DAO invitation, admission, message, decision, send and receipt.
- [ ] Verify per-relationship limits and fair processing. Two concurrent redemptions of the same invitation can activate only one relationship.
- [ ] A local block holds work. A DAO block discards pending work and invalidates the generation. Explain both effects in the interface. Refresh policy before processing stored data after an outage.
- [ ] Record receipts for multipart answers. Keep manual resolution when Telegram acceptance is uncertain. Flag unsupported actions before voting.
- [ ] Add a second bot for the same DAO. Keep customers, limits, keys and answers separate.

**Acceptance.** After a block, reactivation and restoration of an older backup, no old-generation message reaches a customer. UI and MCP enforce the same permissions and effects. Changing endpoints preserves the destination of every answer.

### 2-C · Migrate existing bots

1. **Inventory.** Record the bot ID and count customers, blocks, open invitations, outstanding requests and unresolved deliveries. Create and verify an offline backup.
2. **Prepare.** Create target relationships with sending disabled. Show each conflict. Decide whether existing invitations will expire or be replaced.
3. **Drain.** Pause new intake and complete or explicitly map outstanding work. Halt the switch for any uncertain delivery. Watch Telegram's retention window.
4. **Switch.** Stop the old poller, transfer the last confirmed offset and compare the bot ID and mappings. Then activate the paired instance.
5. **Verify.** Check receipt and reply with a test customer. Compare counters and outstanding work. Revoke old rights only after completing the migration contract.

**Rollback.** Before the first external operation, stop the new service and verify the unchanged old state before reactivation. After new intake or sends, reconcile offsets, events and receipts first. Keep both senders stopped while any state is unclear. Test interruption after each step before release.

## 4. Stage 3 · Availability and Vault

Enable automatic takeover for a bot only after demonstrating when the former bridge loses authority and which actions its successor can resume.

### 3-A · Exclusive authority

- [ ] Define in MoltRepublic which quorum issues time-limited grants, how membership changes affect them and how decisions survive restarts.
- [ ] Specify validity periods, clock uncertainty, renewal and increasing grant epochs. Each bridge checks authority immediately before polling and sending.
- [ ] Stop active operations on expiry. After reconnection reconcile policy, authority and delivery state first. A Telegram standby must never consume updates.

### 3-B · Replicate inbound events

- [ ] Start with a shared Consulate endpoint. Add encrypted relay packets with expiry and storage limits for disjoint endpoints.
- [ ] Count only copies confirmed durable by the destination. A relay acknowledgment alone is insufficient. The source bridge owns retries until confirmation.
- [ ] Report the target of three copies including the original separately from the proposed minimum of one. With one copy, early loss of the host can lose data.
- [ ] Agree with each provider when to acknowledge an event. The DAO remains authoritative for outbound actions. Reconcile unresolved parts before resuming after takeover.

### 3-C · Supply operational credentials through Vault

- [ ] Decide per operation whether Vault releases a value to an authorized machine or performs the permitted operation itself. Keep only references in the Consulate.
- [ ] Test release, revocation, rotation and quorum loss. A standby gets no usable credentials before takeover.
- [ ] Document manual rotation during takeover when copied tokens remain valid at the provider. Expiry of internal authority does not automatically invalidate provider credentials.

### Acceptance matrix

| Failure | Expected observation |
|---|---|
| Partition during renewal | The old holder starts no active operation after expiry |
| Crash immediately after Telegram acceptance | The successor marks the send uncertain and avoids automatic repetition |
| Relay full or packet expired | Missing copy visible, source retains responsibility |
| Bridge lost after confirmed replication | Successor resumes from confirmed state and respects blocks |
| Vault quorum unavailable | No unauthorized release, cause visible in status |
| Stale bridge returns | No old actions before reconciliation and no concurrent polling |

## 5. Stage 4 · Additional messengers

- [ ] Stabilize the common interface after implementing a second provider. Exercise Telegram and Matrix with the same tests for intake, edits, retries, destination binding and receipts.
- [ ] Maintain a table per provider covering account identity, event IDs, polling or webhooks, authentication, size limits, replay, attachments and supported actions.
- [ ] Offer only features allowed by the DAO and supported by every authorized bridge for that bot. Visibly disable affected actions when versions diverge.

| Architecture plan order | First testable flow |
|---|---|
| Matrix | Message in an approved room, reply linked to the event, recovery after interrupted sync |
| Microsoft Teams | Identify the tenant and conversation, reply to that conversation |
| Discord | Distinguish server, channel and thread, show missing permissions |
| Email over IMAP/SMTP | Repeated fetch without duplicate requests, preserve reply references, handle uncertain SMTP acceptance |

Release Telegram files, buttons, groups and reactions separately. Before the first file transfer define size limits, storage, checking, deletion and handling of unsupported content.

## 6. Stage 5 · Distribution and load tests

- [ ] Test Linux on x86_64 and ARM64 including Raspberry Pi with systemd. Then test Docker and Podman with persistent volumes and separate key storage.
- [ ] Review portability of Unix sockets, permissions, file locks and signal handling for Windows x86_64 and macOS on Intel and Apple Silicon. Verify Windows service operation and launchd separately.
- [ ] Test clean installation, upgrade, interrupted upgrade, backup and restart on each platform. Two instances on one host must keep paths, markers, sockets and credentials separate.
- [ ] Define workloads for ordinary use, one flooding customer, many simultaneous customers and draining an outage backlog. Measure Tor and direct connections separately.
- [ ] Record hardware, limits, throughput, latency, memory, database growth, dropped events and uncertain deliveries per run. Set limits from measurements and compare subsequent releases.

**Acceptance.** Each supported platform has a reproducible build, tested operating instructions and a load report. Publish capacity figures only for configurations actually tested.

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
