# MoltBridge development roadmap after Stage 1

Updated 28 December 2026 · Open work only. What is done is in the [archive](archive/), with the guides.

**Built and waiting for their release:** stage 1.1, the reliable operation of one Telegram bot, and of stage 2 the bridge mode for a new bot. **Next:** email and Microsoft Teams, private chats only.

## 1. Starting point and sequence

[Stage 1](archive/02_stage_1_telegram.md) describes the Telegram flow in use today. The [architecture plan](archive/01_moltbridge.md) describes the long-term design and is built in part. This roadmap orders the work and proposes release criteria. New commands, limits and protocol features below are proposals.

| Stage | Outcome | Release criteria |
|---|---|---|
| 1.1, built | One Telegram bot under operator supervision | See section 2 |
| 2, built in part | Customer relationships and bots managed by the Consulate | Versioned contract and tested migration of existing installations |
| 3 | Controlled takeover by a second bridge | Exclusive authority, state reconciliation and Vault release verified |
| 4 | More messengers | Common interface tested with Telegram and Matrix |
| 5 | Platforms and distribution | Installation, upgrade and load tests for each supported platform |

Today one instance connects one bot to a local Consulate door with one API key, in the API key mode or the bridge mode. It supports private chats, in the bridge mode with files, single-use invitations, customer management, encrypted storage, Tor, delivery reports and manual resolution of uncertain sends. The service and CLI are available. The [operating limits](archive/limits.md) apply until the relevant changes ship.

### Rules for every stage

- Send only answers the DAO approved. Even during an outage the bridge writes no answer of its own.
- After an uncertain Telegram send, hold the affected part until someone resolves it. Preserve that hold across takeover.
- When Tor is required, wait if the proxy fails. Apply the same transport policy to diagnostics and new connectors.
- Keep message text, names, invitation links, tokens and keys out of status, test reports and routine logs. Show customer details only through explicit administrative commands.
- For every persistent state change, test an old store and an interrupted upgrade. Document how to roll back.

## 2. Stage 1.1 · What is left

Built: [design](archive/04_stage_1_1.md), [work list](archive/03_roadmap_stage_1_1.md).

- [ ] Load-test 10 GB per instance. Done so far: [Load](archive/development.md#load-runs).
- [ ] Before each release and after changes to the Consulate contract, run the [real-node tests](archive/development.md#real-nodes) and record them.
- [ ] Release it. [Rehearsed](archive/release_1_1.md); left for the owner:

  1. A test bot of its own at @BotFather and a test DAO: invitation, message, vote, answer, edit, block, key renewal over
     the real Telegram. Nothing here has spoken to Telegram.
  2. An installation as root on a fresh Linux by [the setup guide](archive/setup_telegram.md), with the service file as it is.
  3. `scripts/check-advisories.sh` with a fresh database on the day of the release.
  4. Version number, build, checksums, signature and publication.

## 3. Stage 2 · Native MoltRepublic integration

Built as the [bridge mode](archive/06_bridge_mode.md) with [files](archive/07_files.md): the DAO names the bot's machine,
admits and blocks its customers and holds every reply; both projects run against the same examples
(`crates/molt-bridge/tests/bridge_vectors_v1.json`, `bridge_calls_v1.json`). API keys stay for existing clients.

The [real-node tests](archive/development.md#real-nodes) cover [two bots in one DAO](archive/operation.md#a-second-bot)
and [restoring a backup before the first run](archive/operation.md#a-bot-that-runs-with-an-api-key).
The [open work](02_bridge_mode_open.md) covers Telegram photos and the 10 GB load test.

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

**Teams runs only as a trial**, with `trial = true`: it was never tried with Microsoft. Left: [the plan](01_teams.md).

**Email runs only as a trial**, with `trial = true`, and only sends: voted replies as signed mail,
[guide](archive/setup_email.md). It was never tried with a real mail server. Left: the
[test sheet](archive/setup_email.md#test-sheet). The independent access review is done.

Telegram files are built in the bridge mode. Release buttons, groups and reactions separately.

## 6. Stage 5 · Distribution and load tests

- [ ] Run the ARM64 program, which so far only builds: the suite, then a Raspberry Pi with systemd.
- [ ] Run the [container](archive/setup_container.md) with Podman and Docker: `scripts/test-container.sh`, then the guide. So far only its [places](archive/development.md#platforms) were tried.
- [ ] Review portability of Unix sockets, permissions, file locks and signal handling for Windows x86_64 and macOS on Intel and Apple Silicon. Verify Windows service operation and launchd separately.
- [ ] Test clean installation, upgrade, interrupted upgrade, backup and restart on each platform.
- [ ] Define workloads for ordinary use, one flooding customer, many simultaneous customers and draining an outage backlog. Measure Tor and direct connections separately.
- [ ] Record hardware, limits, throughput, latency, memory, database growth, dropped events and uncertain deliveries per run. Set limits from measurements and compare subsequent releases.

**Acceptance.** Each supported platform has a reproducible build, tested operating instructions and a load report. Publish capacity figures only for configurations actually tested.
