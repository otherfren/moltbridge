# Bridge mode

Status: PARTLY BUILT, see the table. The bridge as a machine the DAO names, beside the API key mode, which stays as it is.
The contract is MoltRepublic `docs/17_bots_and_customers.md`; the bytes both sides hash and sign are pinned in
`crates/molt-bridge/tests/bridge_vectors_v1.json`, a copy of MoltRepublic's.

## Packages

| | | |
|---|---|---|
| M1 | Machine key, `identity`, ids and signed bytes | built |
| M2 | `export` | built |
| M3 | The DAO's bridge calls behind one trait, and a simulated DAO for tests | built; the JSON of the calls comes with MoltRepublic B4 |
| M4 | Store for the bridge mode | built; four changes of the contract follow as M4b |
| M5 | `switch --check` | |

Later, with the real calls: `switch`, intake, delivery, admission.

## Rules

- **Without a switch nothing changes.** The store keeps schema 9 and an older version still opens it. The switch raises the
  schema in one commit and adds the tables; an older version then refuses. The way back is the backup from before.
- **Machine key.** Ed25519, 32 random bytes, sealed in the store, made once at the first `identity`, never printed or
  logged, never replaced by itself. It is in a backup like the bot token: a restored bridge is the same machine, and the
  marker keeps two copies from running. A stolen one is ended by naming another machine in the DAO.
- **`identity`** prints the public key as 64 hex digits, whether the bridge runs or not.
- **An event says only what the messenger says.** Nothing in it comes from the store or the bridge's clock, so every
  machine builds the same bytes. `edits` names the event id of `m:<message id>` of the event's own generation, known or
  not. `reply_to` names that, or the messenger's id of a message of the bot.
- **`omitted`** is the kind of the content left out, `other` for a kind not in the list. It stands beside a text too.
- **A contact's time** is Telegram's in milliseconds, or the last one plus 1 if that is later; the bridge's clock only
  without one.
- **A report's time** is set once and stored, so a repeat has the same bytes.
- **The chat id** of a customer comes from their messages or, after a loss of the store, from the DAO (`context`).
- **Pending persons.** Of somebody whose code matches an open invitation, up to 10 messages or 64 KiB are kept until the
  DAO decides; of anybody else nothing.
- **Before Telegram is called** the attempt is on the disk. An attempt without a result after a restart is `uncertain`.
- **`export` stops admission.** From then on the bridge makes no invitation and admits nobody, else the DAO's list would lack
  them. `export --undo` ends that, as long as the bridge was not switched. Blocking goes on; the switch compares.

## Store

Only what is unfinished stands in the store, so a round reads that and nothing else, without an index of its own. What
the DAO has stored is deleted here in the commit that notes its answer.

| Table | One row per | Holds |
|---|---|---|
| `bridge`, one row | - | the DAO's id, bot, account, context secret, state, hashes and ends of the open invitations |
| `people` | customer | chat id, customer id, generation, state, hold; the newest contact and whether the DAO has it; the waiting events in order, with their sizes |
| `events` | waiting event | the event as it will be signed, without files' bytes |
| `pending` | person whose code fits | the redemption, its state, up to 10 messages or 64 KiB |
| `deliveries` | reply under way | the parts with digest, text and mark; the reports not stored yet, in order, each with its fixed time |

- **Intake** is one commit with the Telegram offset, as today. A message of a customer becomes an event of the generation
  known then. A `/start` whose code's hash is known becomes a pending redemption; its operation id is the SHA-256 over bot,
  context id and update id, so a repeated update gives the same. A code that fits nothing leaves nothing.
- **Caps** are today's: 100 waiting messages or 1 MiB per customer; what is over is counted, not stored.
- **Answers to events:** `stored`, `duplicate` and `conflict` end an event here. `limit`, `held`, `paused`, `after_earlier`,
  `unknown_customer` and an unknown word leave it. `too_large` and `stale_generation` end it and are counted, as they never pass.
- **A new generation, a block or an end** deletes the waiting events of the old one, counted. A hold deletes nothing.
- **Admitted:** the person becomes a customer and the kept messages become events, in one commit. Any other end deletes
  the row with its messages.
- **A contact** is noted when something of it changed, with a time that rises. `outdated` sets the last time to the DAO's
  and leaves the contact to be told again. Of a customer whose name is not known here, leaving alone is not told: an empty
  name would replace the DAO's.
- **Delivery:** `begun` is a stored report first; no part may be marked `sending` before the DAO has it, nor before the DAO
  has the result of every part before. `sending` is a commit before Telegram is called. The result of a part and its report
  are one commit. Opening the store turns `sending` into `uncertain` with its report. A row goes once its end and all its
  reports are stored at the DAO.
- **A refusal that is only temporary** puts the part back from `sending` to waiting, without a report.
- **An end:** `cancelled` and `customer_left` also over an uncertain part, `done` only with a result for every part.
- **Beginning the bridge mode** needs an API key mode without unfinished work. What that mode leaves in its tables stays for
  now; `switch` has to delete it.
- **An action that exists at the DAO with other parts** than this store would cut is not sent: it needs the operator.
