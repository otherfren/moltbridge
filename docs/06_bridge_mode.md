# Bridge mode

Status: PARTLY BUILT, see the table. The bridge as a machine the DAO names, beside the API key mode, which stays as it is.
The contract is MoltRepublic `docs/17_bots_and_customers.md`; the bytes both sides hash and sign are pinned in
`crates/molt-bridge/tests/bridge_vectors_v1.json`, a copy of MoltRepublic's.

## Packages

| | | |
|---|---|---|
| M1 | Machine key, `identity`, ids and signed bytes | built |
| M2 | `export` | built |
| M3 | The DAO's bridge calls behind one trait, and a simulated DAO for tests | the JSON of the calls comes with MoltRepublic B4 |
| M4 | Store for the bridge mode | |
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
- **Pending persons.** Of somebody whose code matches an open invitation, up to 10 messages or 64 KiB are kept until the
  DAO decides; of anybody else nothing.
- **Before Telegram is called** the attempt is on the disk. An attempt without a result after a restart is `uncertain`.
- **`export` stops admission.** From then on the bridge makes no invitation and admits nobody, else the DAO's list would lack
  them. `export --undo` ends that, as long as the bridge was not switched. Blocking goes on; the switch compares.
