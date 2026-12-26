# Stage 1: one Telegram bot

Status: BUILT, decided 2026-12-24, all seven steps, tried with the real Telegram. Implements the first part of
[MoltBridge](../01_moltbridge.md). Setup: [setup_telegram.md](../setup_telegram.md). Customers are connected only once the
pre-check in MoltRepublic (`docs/13_client_text_precheck.md` there) works.

## Scope

One headless binary `molt-bridge`: one bot, private chats, text, long polling,
one API key, one Consulate door on the same machine (the door binds loopback
only). It takes no decision and writes nothing to a customer by itself.

Not in this stage: groups, files, buttons, several bots or bridges, takeover,
other messengers.

## Differences from the main plan

| Main plan | Stage 1 | Why |
|---|---|---|
| Uncertain send is retried | Reported, never repeated | Telegram has no idempotent send |
| DAO approves invitations | Operator creates single-use `/start` links | The API key door cannot carry invitations |

## Building blocks

| Need | Choice | Verdict on the alternatives |
|---|---|---|
| Telegram | own types for `getMe`, `getUpdates`, `sendMessage` over hyper 1 | teloxide 0.17: ring, no release since 2025-07; frankenstein 0.54: aws-lc (C) |
| TLS | tokio-rustls, rustls-rustcrypto 0.0.2-alpha, webpki-roots; TLS 1.3, X25519 | Same as MoltRepublic, a pre-release. Handshake with api.telegram.org measured 2026-12-24 |
| Tor | tokio-socks 0.5, target as host name, fail closed | |
| Arguments, config | clap 4.6, toml 1.2 (MIT or Apache-2.0, pure Rust) | |
| State | redb 5, values sealed with XChaCha20-Poly1305, keys as HMAC | fjall: built for more writes; plain files: hand-written transactions |

The key file (0600) must lie outside the data directory. The bot token is part
of the Telegram URL: no URL is ever logged.

## Rules

**Intake.** Batch and new offset are one commit; Telegram is told only by the
next poll. Offset = last received + 1, never a maximum: ids restart at random
after a quiet week. From one hour before six quiet days are over, the poll carries no
offset until something arrives, because one just above the new ids would discard them:
the last update may have been a day old when it came, and Telegram applies the offset
again at the end of a poll. Each update is parsed
alone. Unknown senders and groups leave nothing on disk but the id and time of the
update. A customer who blocks the bot is marked as gone until they unblock it or write
again; an operator's block stays through both.

**Request.** Idempotency key `tg1:` + HMAC-SHA256 over bot, chat, message, edit
date, text digest and, for an edit, the update id, each length-prefixed. The body is built once, stored, and
repeated byte for byte. `text` is the customer's text unchanged; `json` names
kind, customer (name, username, user id), time, and the request an edit or reply refers to. An edit
with unchanged text is skipped. A message without text is submitted with
`omitted` and its caption.

A message is built only once every earlier one of the same customer has its request id
or was refused for good, so an edit or reply to one of them always finds the id. An
unknown target is left out. `sent_at` of an edit is the time of the edit. New messages
of a customer who is blocked or gone wait until they are active again; that is checked
in the commit that stores the body.

A message that may be on its way cannot be closed: the wish is stored and carried out
once the door has said what became of it. If it was taken, its request id is stored too.

**Door replies.**

| Reply | Bridge |
|---|---|
| 201, 200 | store the request id |
| none, `busy`, `not_synced` | same body after `Retry-After`, with backoff |
| `rate_limited` | all submits wait for `Retry-After` |
| `limit_open` | retry when a request ends, else every 60 s |
| `paused` | hold submits for `Retry-After`, at most 10 minutes; keep reading the queue |
| `invalid_key` | stop door calls, alert, keep taking updates; one call alone tries every 5 minutes. A call from before the refusal changes nothing |
| `too_large`, `bad_request`, `conflict` | terminal, reported; text is never shortened |
| `bad_request` to a repeat | the door says so of an incomplete body too. Maybe taken before: `undecided`, alert. Taken, then 404: same body, with backoff |
| 404 to a status | repeat the stored body once and look before all else, until that look fails; then in turn; 404 again is terminal, reported, also after a restart. The request id stays |
| 404 or 403 to a submit | the door serves no REST here: all calls wait, with backoff |
| anything unknown | same body, with backoff, reported |

Only JSON objects count as replies; a refusal of Telegram that also carries a result is
uncertain. Of foreign words no error shows more than a code or reason known to this build.

Discarded requests never appear in the queue: poll open requests in turn, below
half the poll budget. Submits and due status polls take turns, and so do status and
queue polls when both wait. A poll budget of 1 or 2 is refused: no status poll would
stay below half of it. So is an open limit of 1 (`Limits::check`): a delivery report never
takes the last open place, so none could ever go.

After a key renewal a body is repeated only with the secret it was first sent with,
because another one can make a second request. That secret is kept until the message
is closed. Once the door refuses it:

| The body | Bridge |
|---|---|
| was refused for certain at every try | goes with the newest key |
| may have been taken | `undecided`, alert: the operator closes it or sends it with the newest key. With the same key it still counts as maybe taken. Later messages of the customer wait |
| was taken, then 404 | closed as lost, reported |

`busy`, `not_synced` and unknown refusals are not certain. A key with another id is
refused. After `invalid_key` for the newest key a newer key, a restart, the operator or
the next try five minutes later starts the calls again.

**Fairness.** One FIFO per customer, round robin, at most 2 open requests and a
quarter of the hourly budget each, 100 messages or 1 MiB waiting. Anything over
that is dropped, counted and reported.

**Answers.** Queue, store, `sending`, send, `sent`, confirm. No `parse_mode`.
Split at 4096 UTF-16 units: at the last paragraph break that fits, else line break, else
white space, else between graphemes. The white space at a cut is in no part, and neither is a part
that shows nothing: white space, control characters, Unicode's default-ignorable code
points, U+2800. One message a second to each customer, 30 in all.

The door's word counts per run: a stored answer or DAO message goes once the queue, or
reading it, showed in this run that it still holds. The others go on.

Every successful reply counts in full, whichever task asked for it:

| Reply | Teaches | Kept in |
|---|---|---|
| queue | the entries and that each holds | memory; read again after a restart |
| | their order | store, `places` |
| | what a message is about; a report is answered | with the message; report closed |
| | another answer to a request than the one verified | memory: the verified one is asked about again |
| submit, status | request id, received, ended, answered or no longer | store, inbox, one commit |
| result | which answer holds, and its text | store, one commit; the others of the request leave the shelf or drop what is not sent. Verified: memory |
| | nothing holds any more | store: withdrawn, off the shelf; the request is open again unless it ended |
| | text deleted | a stored answer still holds; otherwise the request ends as expired, reported |
| | that the request ended without an answer | not kept: the status says it until the submitter stored it |
| message | text and what it is about | store, one commit |
| | about nothing, or no text | store, notes |
| | about a report | memory until it is confirmed |
| result, message | text for a request that is not known here | store, `shelf` |
| confirm, also 404 | off the queue | store, `confirmed` |
| send | sent with id, failed, uncertain, customer gone | store, part marks and customer |

**One reply, one commit.** What a reply means is decided from it, the last list and the store
inside one transaction, which then holds all that follows; a reply without news writes nothing.
A crash leaves the store as if the reply had been lost, or with all of it. Events are logged
after the commit.

| Reply | In its one commit |
|---|---|
| queue | the order, notes that are no longer listed |
| result | the answer stored or shelved, older ones off the shelf and dropped, the request closed or open again, the expiry report, the note |
| message | stored, shelved or noted |
| confirm | `confirmed` |
| submit, status | id, state, reason, expiry report; refused with an old key: that, and the key that is current by then |
| Telegram's to a send | the part, the later parts, the report, the customer who is gone |
| `getUpdates` | the batch and the offset |

More than one commit is made only where each stands alone and the next look at the store does
the rest: taking from the shelf what has got its request, closing a report the queue shows as
answered, deleting old records. `sending` and a body are committed before their call, not after
a reply.

The bridge keeps facts only: the last list, what reading showed, tries, pauses, clocks and the
store. What is to be done is found anew from them before each step, never kept.

**Shelf.** Whatever the queue lists is read, also if its request is not known here: the id may
still come, from a repeated submit, a decision of the operator, or after a restore. Its text
then waits on the shelf, whatever the state of any message. It leaves the shelf in three ways:

- its request becomes known: it goes to the outbox in one commit;
- it is 7 days since it was read: it is deleted and noted as `unclaimed` in one commit, and not
  read again unless its request becomes known. The note stays while the door lists the
  entry, which by default is less than 7 days; the log keeps the id. Read again it waits no longer;
- a later result shows another answer to its request, one without text, or none.

**One answer per request.** The store holds at most one answer to a request that is current,
on the shelf or in the outbox, and the last successful result call decides which. What it shows
takes the older one away in the same commit, so an answer taken from the shelf never replaces
one that was read later. A submit or a status that says "expired" ends the request only if no
answer waits on the shelf; one in the outbox has ended it before. A result that says so ends it
if the queue named a newer answer than the one stored, which then is dropped.

The shelf holds 100 texts or 4 MiB. While it is full, nothing on it is dropped, an entry that
names an unknown request is not read, and `status` says so; known requests go on. A message
listed without `about` is read even then, because it may be for a known one. If it is not, it
stays at the door and is read again once there is room.

Nothing on the shelf is confirmed, so the door keeps listing it until it expires there. The
door lists at most 256 entries: more than that many nobody claims would hide newer ones. An
answer is still found by the status of its request, a message is not.

The queue, all entries to be read and all confirmations stand in one line, and each try
moves to the end. So nothing is tried twice while something else that is ready has not been
tried once. When the door refuses a call for all, all wait as long as it says.

What is read is stored at once, even if its turn to be sent has not come, because the door
may delete it. Only the sending keeps an order, that of the queue, per customer. An entry that
is not read yet, or a stored answer that cannot be asked about, holds back only the later ones
of its customer. An answer sent in part is ended first. The hold ends when it is read, the door no longer has it, it leaves the queue, or the customer's
clock shows 10 minutes. The clock starts with the first failure in what waits for them,
whatever failed: a refusal, a 404, a replaced answer, no door, or a text on the shelf (which
concerns all customers with a submit on its way), or an answer that only the status
told of. It stops only when nothing waits
for them any more. Past 10 minutes nothing holds back anything of theirs, so after a longer
outage of the door their messages can arrive in another order.
`flow/answers/tests/oracle.rs` judges random days by these rules; the days run the real
store, scheduler and sending against a made-up door and Telegram. On two days of three the
bridge is killed up to four times, just before or after a random commit or between two of one
step.
Only the operator ends the hold of an uncertain part. The one exception to the order: a
message listed without `about` holds nobody until it is read, because nobody knows whose
it is.

An answer that only the status told of has no place in the queue. The queue is read at once;
if it does not list the answer within the 10 minutes, the result is read and the answer goes last.

| Telegram | Bridge |
|---|---|
| failed dial, 401, 409 | not sent: again after the pause |
| 429 | not sent: this chat waits as told, all others for a moment, because the reply does not say which limit it was |
| other 4xx | failed, with all parts not sent yet |
| 403 | the same, and the customer is marked as gone. If they wrote or returned since the send began: again |
| no parsed reply after the first byte, 5xx | **uncertain**: never repeated, later parts and answers wait for the operator |

Not sent or uncertain: all sends pause, then one at a time tries. Only a send that began
after the pause ends this.

| Queue entry | Bridge |
|---|---|
| only `json`, or a text that shows nothing | reported once, unconfirmed; the request ends |
| message listed without `about` | read once to find it |
| message about nothing | reported once, unconfirmed |
| unknown request | read, kept on the shelf for 7 days, then reported once; unconfirmed |
| answer to a delivery report | confirmed, goes to nobody |
| newer answer to a request | drops what is not sent of the older one, follows what is. If only a result names it, it is stored at once, behind all that is listed |

A stored answer or message that is unsent and not in the queue is looked up once, also when
the queue cannot be read: it is sent if it still holds, also after its text expired at the
door. A withdrawn answer stays withdrawn when a send of it fails late, until the door lists it
again. An answer waits for a customer who is gone without a time limit.

**Delivery reports.** One per answer, stored in the commit that finds it uncertain or
failed: `json` with `kind` "delivery", `outcome`, `request` and `answer` (or `message`),
no text. One more per request whose answer the door deleted before it was read: `outcome`
"expired", no `answer`, because the door does not name it. Once the door took the report, a
failed answer is confirmed, so failures cannot fill the queue. Reports go when no customer can, one at a time, and never take the last open place.

**Deletion.** A request without an answer loses its text and body as it closes; the
reason stays. Otherwise the texts go in the commit that settles the last answer of a
closed request; the request map 30 days after the request closed, but not while the DAO
has not been told of a failed answer.

**Operator.** `setup` checks token and key before it creates anything. Commands go to the
running bridge over a socket (0600, only its own user and root, 8 KiB, 5 s). A renewed key or
token is stored only once the door or Telegram has taken it, one at a time; the same key keeps
its number. A replaced one is refused while the door still takes the current one; after that it
may come back under a new number, which its stored bodies get as well. Only `customers` shows names and
ids, nothing shows text. A stop waits 20 s for sends on their way, then they are uncertain.
Nothing is sent before `getMe` has shown in this run that the token is this bot's.

The bridge cannot tell the door from another process on its port, which would get the API key:
the host and its accounts must be trusted. The process cannot be dumped or traced by its user.
What only an operator can repair ends it with code 2, and systemd does not restart it. A file
or directory that cannot be read right now ends it with 1.

A marker outside the data directory follows the store's count of commits, at most a second
behind. A state with fewer commits, another lineage or no marker is refused; accepting it
starts a new lineage, so every state from before stays old. A setup interrupted at any
point can be repeated: the store knows its first lineage before the marker does. Store, key file and
first marker appear whole and replace nothing (`RENAME_NOREPLACE`, which NFS lacks); later a
marker replaces only itself. Not noticed: a copy with at least as many commits, a marker restored or copied along (a snapshot of the whole machine), and
commits of the last second before a crash.

`remove` is refused, and changes nothing, while anything about the customer is unfinished. A
text on the shelf whose request is theirs is moved to the outbox in the same commit and counts
as an answer not sent. One without a known request holds up no removal. After a removal nothing
here tells that a request was theirs, so a text for it ends as `unclaimed`.
`remove --discard` closes what the door never got and fails what was not sent, which the DAO is
told first. Open requests, undecided messages, uncertain parts and confirmations it does not
give up.

A block does not hold a message the door may already have: it is repeated until the door says
what became of it. `status` counts these.

A command names what it decides, so a repeated or late one decides nothing new: `resolve` the
part, `decide` the numbers of the key the message went with and of the one it would go with.

A failed answer whose report ended or is undecided stays unconfirmed at the door. `status`
shows it; `settle ANSWER`, or closing the undecided report, settles it without the
DAO being told.

## Crash points

| Crash after | Restart |
|---|---|
| update received | Telegram sends it again (24 h) |
| batch and offset committed | continues |
| body stored, reply lost or not sent | same body, same request |
| request id stored | polls |
| answer released, not stored | the queue still lists it |
| reply received, not committed | as if it had been lost: asked again. An answer that expired by then is not listed any more, so an older one on the shelf goes out if its request is known |
| text read, its request id not stored | it is on the shelf, and goes out once the id is stored |
| answer stored | sends once the door says it still holds |
| `sending` committed | uncertain: reports, also to the DAO |
| report stored | submits it like a message |
| `sent` committed, confirm lost | confirms again |

Limits: a bridge down for more than 24 h loses updates at Telegram; down for
longer than the DAO's retention (default 3 days) it loses the answer. Restoring
an old state can repeat both, so it starts only with `run --accept-restored-state`.

## Steps

Each step: red tests first, review by Codex, findings fixed, green commit.

1. **Store.** Seal, tables, transactions, file lock. Tests: wrong key, swapped
   or changed record fail; no chat id or text readable in the file.
2. **Net.** Dial, TLS, one HTTP exchange that reports whether a byte was sent.
   Tests: no direct dial and no local DNS with Tor; no ring, aws-lc or `cc` in
   the graph. The door has its own loopback-only route, so no direct one exists
   while Tor is configured. A reply that ends only by closing counts as uncertain.
3. **Telegram and intake**, against a fake Bot API with faults. Tests: refetched
   batch, restarted ids, strangers leave nothing.
4. **Submit**, against a fake door. Tests: every reply above, lost reply gives
   one request, key renewal, a flooding customer does not stop a second one.
5. **Answers.** Tests: every crash point gives at most one request and one
   message; blocked customer; split at 4095, 4096, 4097 and surrogate pairs.
6. **Operator commands** over a local socket: setup, run, status, invite, block,
   resolve (uncertain parts and undecided messages). Test: no token or key in any log line.
7. **Real door.** `moltd` nodes and `dev_relay`, `tests/real_door.rs`. One list of calls
   goes to the real and the fake door. What the real one said is recorded in
   `tests/real_door/*.txt`, so every test run compares the fake with it. Then the real
   binary's whole life between the fake Telegram and three nodes. Setup guide. Not produced
   by real nodes: a displaced answer.

Layout: one package `crates/molt-bridge` with `net`, `telegram`, `consulate`,
`store`, `flow` (state machines without I/O), `control`.

## Decided

- Members see everything Telegram gives the bot about a customer: first and last
  name, username, user id (2026-12-24). It travels in `json`, never in `text`,
  and falls under the pre-check like the rest. Deletion does not reach members'
  own copies; the privacy notice has to say so.
- The operator admits customers by single-use `/start` link, until the DAO can
  approve invitations through the door.
- An uncertain or failed delivery is shown to the operator and submitted as a
  request with a delivery report; it uses the key's limits.
- Long answers are split at paragraphs, text unchanged.
- The pre-release pure Rust TLS of MoltRepublic, kept behind `net::tls`.

The key's default limit of 5 open requests is tight for a whole bot; the DAO can
raise it to 100.
