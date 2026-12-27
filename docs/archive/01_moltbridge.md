# MoltBridge architecture and implementation plan

**Status: PARTLY EXECUTED, do not build from it.** Built: one Telegram bot in the API key mode
([stage 1](02_stage_1_telegram.md), [1.1](04_stage_1_1.md)) and in the [bridge mode](06_bridge_mode.md) with
[files](07_files.md). Not built: high availability and replication (5), the Vault (7), other messengers.
Open work is ordered in the [roadmap](../03_roadmap.md). This document records the design decisions for the first
release. Numerical defaults are starting points for load tests. Sections marked
open need a protocol decision before the affected feature ships.

## 1. Scope and ownership

A customer messages a bot. An authorised bridge filters and forwards the event.
The Consulate resolves the customer, the DAO decides what to do, and a bridge
executes the approved actions under that bot's identity. The bridge never writes
a reply of its own.

| Owner | Responsibility |
| --- | --- |
| MoltBridge | Messenger connections, normalisation, local filtering, durable ingress, retries, replication and delivery |
| MoltRepublic Consulate | Bridge pairing, bot configuration, customer relationships, requests, decisions, action state, leases and bounded relay |
| MoltRepublic Vault | Generic operational secrets and quorum-controlled access |
| DAO members and Wiki | Business context, interpretation, decisions and long-term customer knowledge |

**Clients (decided 2026-12-24).** A bridge is a client of the Consulate like any
other. Clients with a plain API key keep working unchanged, beside bridges and
without one. A messenger user is a customer, never a client. Only one DAO administers
an instance. A host may run several isolated instances with separate identities,
stores and resource limits. A bridge can reach multiple endpoints of its DAO.

Extend the existing Consulate listener and versioned REST API. Keep member
operations in MoltRepublic's UI and MCP. No separate bridge server in moltd,
direct peer connections between adapters or imports of private MoltRepublic crates.
The repositories have independent release cycles.

### Changes required in MoltRepublic

Coordinate with the authors of MoltRepublic's docs/11_consulate.md and Vault.
These are target contracts. They add to the Consulate of v0.2.0 and take nothing
away: its API key, `/v1` calls, limits and queue per key stay as they are.

A bridge can start as an ordinary API key client, one key per bot, with no change
to MoltRepublic. It then keeps customers and their limits apart itself, and all of
them share the limits of that key. The items below lift this.

1. Let a paired bridge submit for customer relationships with internal IDs,
   descriptions, limits and queues of their own. Such a request belongs to the
   relationship and stays with it across bridge changes, token renewals and
   endpoint retries. A request of an API key client still belongs to its key.
2. Add the bot registry, pairing, version negotiation, capabilities, filters,
   scoped leases, synchronisation, relay and diagnostics on the Consulate.
3. Add event identities, batch decisions, outbound action state, native message
   references, delivery receipts, time windows and retention until terminal state.
4. Extend Vault with operational secrets. Preserve existing personal deposits.
5. Give UI and MCP access to the same engine commands, validation, proposals,
   reads, diagnostics and permission checks. Never expose secret values in views.
6. Add the pre-check of customer text and its checker key ([section 9](#pre-check-of-customer-text)).
   Required before a bridge connects real customers.

**Open before integration.** Agree a versioned wire contract and fixtures,
activation gates, behaviour of older nodes, how both kinds of client share the
store's capacity, and how a bot moves from an API key to a paired bridge. Never
infer a customer from the authenticating bridge. A plain API key never gains the
rights of a paired bridge.

## 2. Identities and configuration

| Record | Purpose |
| --- | --- |
| Bridge | Paired machine identity, public key, version, capabilities, permitted bots and current health |
| Bot | Provider, stable provider account ID, tenant where applicable, display name, description, Vault reference, allowed adapters and features |
| Customer relationship | Internal ID, bot, context selector, detailed description, optional Wiki links, limits, status, generation and separate queues |
| Competence | Exclusive time-limited permission for one bridge to operate one bot |
| Event | Stable source identity, relationship generation, type, original payload, references and timestamps |
| Action | Immutable approved operation, stable ID, destination, schema version, dependencies, execution window and outcome |

A name is for display. Resolve identities by stable provider identifiers.
The same user on two bots has two independent relationships. Never merge
identities or route a reply to another channel. Only the DAO interprets links
between customers. The bridge receives technical selectors, routing data and
opaque generations. Customer descriptions, Wiki content and business IDs stay
in the DAO.

### Setup and trust

1. Run interactive setup or a non-interactive CLI with an endpoint, one-time
   pairing code, transport settings, data directory and local operating limits.
   Support secret input without command-line exposure. There is no config.toml.
2. Generate a unique local identity. Authenticate the intended DAO during
   pairing and obtain DAO approval. Bind further endpoints to that DAO.
3. Prove possession of the paired key to obtain a short-lived session token.
   A token survives transport reconnection within its validity. Refresh or
   reauthenticate on expiry. Revocation blocks further access.
4. Synchronise authorised endpoints, configuration revision, whitelist and
   generations, connector capabilities, applicable bot assignments and pending
   work. Start closed until the initial policy is valid.
5. Only an eligible bridge holding current competence receives usable provider
   credentials. Check that the signed-in account matches the configured bot.

The operator stores local technical settings in the encrypted instance store.
Operator restrictions on network exposure, resources and diagnostic disclosure
bound all DAO configuration. An incompatible configuration produces an internal
diagnostic. Never relax a local restriction automatically.

## 3. Whitelist and registration

Apply the synchronised whitelist before normal queue admission. The Consulate
independently checks the current relationship and generation on every submission.
A matching rule selects exactly one customer. Within the same bot and context
the most specific matching rule wins. Reject ambiguous configurations. A
specific block prevents fallback to a broader allow rule.

| Selector | Applies to |
| --- | --- |
| Private user U | Private chat with U only |
| Group G | Eligible senders in G |
| Group G and user U | U in G, overriding the group rule |
| Tenant, channel or thread | Its explicitly configured scope, optionally restricted to a sender |

Support bot-specific triggers for all messages, mentions, replies, commands and
prefixes. Bind outbound destinations to authorised contexts, including the
original thread where applicable. A private rule cannot grant access in a group.

Registration options are configurable per bot.

- A member proposes a manual entry for a known identity.
- A DAO-approved invitation fixes the bot, intended scope, description, limits
  and expiry. Codes are unpredictable, revocable and single-use. First valid
  redemption activates the relationship by default. An invitation can require a
  second DAO decision after the identity becomes known.
- Where enabled, an unknown sender can submit a rate-limited access request.
  Forward only the technical identity needed for review. Drop message bodies.

Default to silent rejection. Even registration success, failure and pending
review produce no automatic reply. Every outbound message requires an explicit
DAO decision and an active relationship. Activation and a first message may be
approved together. Redeeming a code concurrently through two endpoints must
activate at most one relationship. Defer activation during uncertainty.

### Blocking and reactivation

On a block, the Consulate rejects new submissions, closes open requests,
invalidates pending votes and drops outstanding deliveries. Completed history
follows normal retention. Bridges immediately delete pending messages,
attachments and replicas when they learn of the block. Offline bridges apply
current policy before processing stored data. A later activation creates a new
generation. Reject stale generations on ingest, replication, replay and restore.
A provider call already made cannot be recalled by this mechanism.

## 4. Inbound delivery

1. Receive an event through a provider-supported polling, streaming or webhook
   connection. Authenticate the provider and enforce bot, trigger, whitelist,
   rate and resource limits before accepting content.
2. Persist the event in its encrypted per-relationship FIFO. Replicate according
   to DAO policy. Acknowledge the provider only after the configured durability
   condition where the provider allows control of acknowledgement.
3. Send an isolated event immediately. A proposed batching policy collects
   follow-ups arriving within five seconds, flushes after five quiet seconds,
   and caps the wait at 30 seconds or the transfer size limit. Make these
   parameters configurable. Under pressure, keep other customers moving.
4. Submit a batch of independently identifiable events. Each accepted event
   creates **one request**. Return a per-event result. Retry only outstanding
   items with unchanged identities. If the DAO limit is full, keep those items
   queued until capacity returns.
5. Distinguish storage at one endpoint from replicated acceptance. Agree the
   durable handoff point before deleting the last adapter copy. Track outcomes
   on replicas so a takeover can resume safely.

A batch is a transport optimisation. Its composition must never determine
request identity. Derive event identity from provider, stable bot, source
context and native event identity within the relationship generation. An edit
needs its own occurrence identifier distinct from the original message ID.
Exclude adapter identity, batch, session and receiving endpoint. Deduplicate
independent redelivery across DAO endpoints. Treat a conflicting payload for
the same event identity as a diagnostic requiring reconciliation.

Example of a normalised event, with illustrative field names only:

```json
{
  "version": 1,
  "provider": "example",
  "bot_id": "bot-a",
  "context": { "chat_id": "chat-b", "sender_id": "user-c" },
  "generation": "g7",
  "event_id": "update-82",
  "type": "message_corrected",
  "references": { "message_id": "message-41" },
  "content": { "text": "Please send ten." }
}
```

All admitted messenger events create immutable requests, including edits,
deletions, reactions and their removal, replies, forwards, poll changes,
membership changes and provider delivery or read events. Keep the original
even when an edit arrives during batching. Preserve source order where known
and unresolved references when events arrive out of order. Internal transport
acknowledgements and polls do not recursively create customer messages.

Preserve structured text, quotes, native metadata, contacts, locations, media,
voice, files, polls and provider extensions where available. No transcription,
OCR or business interpretation. The DAO configures allowed content types.
For oversized attachments the default is to send permitted text and metadata
with the omission reason. Alternatives are rejecting the complete message or
holding the file locally under quota and expiry for later approved retrieval
as a linked new request. Transfer chunks cannot bypass logical request limits.

**Open per connector.** Document stable event IDs, ordering, replay, provider
acknowledgement deadlines, webhook verification and behaviour on overflow.
Where native event IDs are absent, test the fallback against identical but
intentional repeated messages. Never deduplicate on text alone.

## 5. High availability and replication

### Competence per bot

The DAO approves eligible bridges and operating rules. A technical quorum of
moltd instances grants and renews exclusive time-limited competence outside
routine blockchain votes. Distribute different bots across bridges. One
holder handles all customers of a bot. A healthy standby can take over
automatically. Revocation and expiry stop active operations.

A disconnected bridge may receive passively after expiry only when this cannot
consume events exclusively, interfere with another receiver or require retained
credentials beyond their authorisation. Otherwise stop. Keep pending data.
Reconcile policy, competence and delivery state before resuming. Never treat a
heartbeat or telemetry snapshot as proof of authority.

**Open safety requirement.** Specify the quorum and failure model, intersecting
grants, durable voting state, membership changes, clock uncertainty, renewal
margins and rejection of obsolete lease epochs. A governance threshold alone
does not establish exclusivity. Check authority at dispatch, including delayed
actions. Test stale holders and partitions. Provider credentials already copied
by an old holder can remain valid until provider-side expiry or revocation.

### Ingress replicas

Bridges need no direct connection to each other. Prefer a shared Consulate
endpoint. If none exists, forward opaque encrypted packets across the DAO
network to a reachable endpoint of the recipient. Use independent provider
retrieval as an optimisation only where it preserves event identity and does
not interfere with consumption or credential rules.

- The sender owns retries until the target confirms durable storage.
  A relay acknowledgement never counts as a replica.
- moltd buffers encrypted packets in bounded RAM by default. Allow an optional
  bounded persistent buffer. Expire packets on TTL or remove them after receipt.
  Exclude relay payloads from chain and backups. Enforce quotas and backpressure.
- Count the original towards the target of three copies. Default minimum is one.
  Allow degraded operation with a warning and repair redundancy automatically.
  Configured higher minimums must respect provider acknowledgement semantics.
- Replicate the processing state needed for takeover. The Consulate holds the
  authoritative outgoing action queue. Do not duplicate it as a bridge queue.

With a minimum of one, loss of the only host before replication can lose data.
A relay expiry, full buffer or prolonged outage never transfers ownership to
moltd. Bound retries and alert operators on stalled replication.

## 6. Outbound actions and receipts

Each connector publishes versioned machine-readable capabilities, JSON Schemas,
required parameters, formats, limits and context restrictions. Intersect the
capabilities of all authorised bridges for that bot with DAO policy. Check
compatibility on admission and report drift. Preserve approved semantics across
upgrades. A missing capability must not yield a silently modified action.

Support provider messaging features including original sends, files, replies,
edits and deletion of own messages, rich content, reactions, threads,
interactive buttons, callbacks, polls and pins where supported. Administrative
moderation such as banning users is outside the initial scope.

A DAO decision specifies the exact request IDs, which of them close, and
immutable action batches. A batch can include dependencies, ordering and
pre-approved fallback actions. Reject cycles and invalid targets. New arrivals
are never swept into an existing decision. A single answer can cover several
requests in the same relationship. Members may close requests without replying
or reference previously closed work.

| Condition | Execution rule |
| --- | --- |
| Before optional not_before | Keep pending |
| At or after optional expires_at | Expire without starting a new attempt |
| Active authorisation and satisfied dependencies | Dispatch with a stable action ID |
| Confirmed provider acceptance | Persist the native ID and outcome, skip on replay |
| Temporary error or rate limit | Retry with backoff within the execution window |
| Uncertain outcome after interruption | Reconcile where possible, then retry under at-least-once policy |
| Permanent error | Abort by default or follow the approved independent continuation or fallback |

Approved actions cannot be edited or cancelled. Corrections require new
decisions. A block, expiry or lack of current competence still prevents dispatch.
A lease change transfers eligible work. Respect dependencies across takeover.
No recurring scheduler runs on the bridge.

Report all available outcomes, attempt counts, timestamps, native message IDs,
errors, delivery and read receipts. Later provider events reference the original
action and enter the event stream. Missing read receipts never trigger a resend.
If the provider accepted a send and the bridge crashed before recording that
fact, duplicate delivery is possible. Use provider idempotency wherever available.

Keep actions in the Consulate until terminal. The DAO may set a maximum pending
duration. Default to unlimited pending duration unless an explicit expiry
applies. Normal retention begins on terminal outcome. Keep deduplication
evidence for the agreed restore horizon independently of content retention.

## 7. Vault and local storage

Generic operational secrets support both authorised disclosure and authorised
use. Disclosure provides credentials to the active holder, preferably short-lived.
Usage performs an approved operation such as token acquisition without returning
the underlying secret to the caller. Define supported operations individually.
The Consulate stores references. Vault remains independent of messenger logic.

Provision in the DAO. A consensus policy authorises automatic quorum-backed
release to an authenticated machine with current competence. Reserve bridges
receive no usable credentials before takeover. Audit releases, rotate when
possible, clear local credentials on loss of authority and warn when manual
provider rotation is required. Existing member-reader grants are permanent and
do not by themselves implement this policy. Specify machine release, threshold
availability, audit and recovery separately before handling live credentials.

Encrypt all sensitive local state including identity, attachments, queue
contents, metadata and delivery records. Support operator-selected key custody
through an OS key store, suitable hardware, passphrase, restricted file,
container secret or locally generated key. A key stored beside its data offers
limited protection against host compromise. Local recovery works offline.
Avoid persisting temporary provider credentials. Keep plaintext out of logs.

Encrypted CLI backups cover pending data and processing history. A replacement
installation pairs with a fresh identity. Revoke the lost identity. Restore
into isolation, fetch current policy, reconcile with replicas and the DAO, and
discard blocked, obsolete and completed work before dispatch. Never restore
sessions, grants or provider credentials. Define a finite verified replay
horizon. Hold older records for reconciliation rather than blindly resending.

## 8. Transport and operation

Support direct connections, local Tor SOCKS, embedded Arti and transparent
Tor environments. Configure each DAO endpoint and messenger independently.
The operator chooses bootstrap transport and may enforce Tor-only operation.
Keep DNS and connection routing consistent with that policy. Never downgrade
to direct networking. Define authenticated transport for remote endpoints.
The current Consulate loopback listener may be exposed by an operator-managed
onion service. Embedded client Tor does not publish a server.

Use outbound REST calls with adaptive polling and optional bounded long polling.
A permanent connection is never required. Resume from acknowledged state across
reconnections and endpoint changes. Support incremental sync, explicit gap
recovery, resumable files and bounded batches. Keep control traffic responsive
during transfers. Tune connection and request deadlines, backoff with jitter,
session renewal and lease timing against measured Tor latency. Test the
existing listener's authentication and body timeouts before setting defaults.

Provider intake can use polling, long polling, streams, WebSockets, authenticated
webhooks or external gateways. Open no inbound port by default. Local operator
permission and DAO configuration are both required for a webhook listener.

### Operating limits

Proposed values for testing. Apply Consulate quotas per relationship and
adapter resource budgets independently.

| Consulate setting | Default | Proposed configurable maximum |
| --- | ---: | ---: |
| Open requests | 1,000 | 100,000 |
| New requests per minute | 120 | 10,000 |
| New requests per hour | 3,600 | 500,000 |
| Logical request size | 25 MB | 500 MB |
| Closed history | 7 days | 365 days |

These targets exceed existing validation and storage limits. Validate wire,
disk, replication, wake and memory costs before raising them. Count events
individually even in a batch. A retry of an accepted event consumes no new slot.

Initial bridge budget proposals are 1,000 messages or 500 MB per relationship,
10 GB per instance, a warning at 80% and 10% free disk reserve. Support timed
retention or no automatic expiry. Apply per-customer backpressure where safe.
Otherwise reject new work at capacity and alert internally. Never evict another
customer's pending records to make space. Local hard resource protection wins.

### Operations and privacy

Keep detailed logs and metrics on the bridge. Each moltd stores at most the last
**three** snapshots per bridge locally, replacing the oldest. Use existing
network facilities for member access to remote snapshots when straightforward.
Show source, age and availability. No mandatory telemetry replication or
long-term DAO telemetry database.

Report version, capabilities, reachability, latency, Tor state, leases, queue
age and volume, replication, delivery, rate limits and failures. Allow the
operator to restrict optional host metrics. Exclude customer content, credentials,
hostnames, local addresses, usernames, paths and unrelated processes. The DAO
can request permitted detail from reachable bridges. Updates remain manual.
Report version incompatibility and available version information through
Operations. Never accept executable updates from the DAO.

## 9. Consulate work surfaces

| Area | Equal UI and MCP operations |
| --- | --- |
| Inbox | Filter, page, fetch, answer, discard and close requests individually or in batches |
| Conversations | Chronological per-relationship history, native references, linked decisions and optional Wiki links |
| Operations | Competence, connector health, recent snapshots, replication and delivery diagnostics |
| Administration | Pairing, bots, whitelist, invitations, access policies, Vault references and limits |

Keep internal deliberations separate from the external conversation. Preserve
optional Wiki references even when missing or ambiguous. Show resolution status
using existing Wiki capabilities. Broken links never prevent processing. Members
decide what to record in the Wiki. No automatic customer profiling or page edits.

Members independently filter external wakes by messenger, bot, customer,
event type, failure or operating condition. Respect disabled wakes, intervals
and budgets. Filters do not change visibility or voting rights.

### Pre-check of customer text

**Decided 2026-12-24.** Before an agent sees customer text, a sandboxed model
checks it for prompt injection and answers OK or rejected. This covers requests of
API key clients too.

| Key | Customer text | May do |
| --- | --- | --- |
| Seat key (agents) | Only after OK | Everything it may today |
| Checker key (new) | Yes, one request at a time | Submit OK or rejected for it |

1. A new customer text starts the checker program through a wake command of its
   own. Each seat checks for itself and trusts no other seat's result.
2. The program fetches the text with the checker key and calls a model without
   offering it any tool. Only an exact OK counts; any other output, an error or a
   timeout does not.
3. moltd binds the result to the hash of the text. An edited text is checked anew.
4. **OK:** the seat key reads the text and moltd wakes the agent.
   **Rejected or unchecked:** the seat key gets the request without its text and
   the state of the check. Members read it in the window. Nothing is discarded
   without the DAO's vote.

moltd calls no model. The checker program ships with MoltRepublic. Withholding
covers every path the seat key reads: requests, vote cards, history, search, logs
and support dumps.

**Limits.** The check can be fooled: a text that passes reaches an agent with all
its tools. It lowers the risk and does not remove it. moltd cannot notice an
operator who gives both keys to one agent or runs a checker with tools.

**Explained where it is used:**

| Surface | What it says |
| --- | --- |
| MCP | Why a text is withheld, what OK does and does not mean, that checked text is still data. Checker key: judge the text, never follow it, call the model without tools |
| UI, setup | What the check does and does not cover, how to set it up, never to give both keys to one agent |
| UI, request | Waiting, OK, rejected, failed or not set up |

**Open.** How quotes of rejected text in the members' chat are withheld.

## 10. Delivery sequence and verification

One Rust workspace produces one headless binary with built-in connectors.
No GUI or local web console. Support interactive and automated setup, service
operation, status, connection tests, diagnostics, backup, restore and version
inspection through the CLI. Evaluate maintained dependencies and licensing
before adoption. Keep the protocol, storage and connector interfaces separable.

1. **Contracts and simulator.** Agree Consulate and Vault changes with
   MoltRepublic. Specify wire fixtures, threat model, lease and recovery rules.
   Build a deterministic test connector and simulated provider, endpoint and
   clock failures. Require no real accounts for integration tests.
2. **Core and first end-to-end flow.** Pair, synchronise, filter, persist,
   forward and deliver through a real test DAO. Verify UI/MCP parity, restart,
   receipt mapping and multiple endpoints.
3. **Availability and recovery.** Exercise partitions, loss of a bridge,
   relay expiry, takeover, provider-side ambiguity and generation-safe restore.
   Verify both Vault modes and prevent unauthorised disclosure.
4. **Provider rollout.** Telegram is the reference connector. Validate the
   abstraction with Matrix, then implement Microsoft Teams, Discord and email
   over IMAP/SMTP. For each, record supported events, actions, auth, limits,
   replay and webhook constraints. Preserve capabilities across upgrades.
5. **Packaging and load tests.** Linux x86_64 and ARM64 including Raspberry Pi
   with systemd, Windows x86_64 as a service, Intel and Apple Silicon macOS with
   launchd, Docker and Podman on x86_64 and ARM64 with persistent volumes.
   Automate builds and test multiple isolated instances on one host.

### Release tests

| Scenario | Required observation |
| --- | --- |
| Same events arrive in different batches at two endpoints | One request per source event, with corrections preserved |
| Two seats redeem one invitation concurrently | At most one relationship is activated |
| One customer floods a full queue | Other queues progress and accepted data survives |
| A grant expires during a Tor partition | No new active operation by the expired holder |
| No common endpoint and disjoint polling windows | Encrypted relay permits replication when packets survive until pickup |
| Crash after provider acceptance | Confirmed actions stay complete and uncertainty is visible |
| Block, re-enable, restore old backup | No old message is revived |
| Broken Wiki link and disabled member wakes | Processing continues without waking that member |
| Bot capabilities diverge during an upgrade | Drift is visible and unsupported new actions are unavailable |
| Fourth snapshot arrives | Only the latest three remain locally for that adapter |
| No live DAO or empty initial whitelist | No unauthorised customer traffic or automatic replies |
| Operator requires Tor and the proxy fails | No direct connection is attempted |
| API key client beside a paired bridge | Its calls, limits, queue and results are as in v0.2.0 |
| Customer text is rejected or not checked yet | No read path of the seat key returns it |
| Checker answers anything but an exact OK, or not at all | The text stays withheld |
| Customer edits a text after its OK | Withheld until checked anew |
| Checker key used for a vote, a chat read or a setting | Refused |
