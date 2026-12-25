# Stage 1.1: operating one Telegram bot

Status: DESIGN, being built. Covers section 2 of the [roadmap](03_roadmap.md); the rules of
[stage 1](02_stage_1_telegram.md) stay as they are. A part counts as built once its box in the
roadmap is ticked.

No change here alters a stored record or the store's schema. So any build of stage 1 opens the
store again, and going back means installing the older binary.

## Invitations

| Command | |
|---|---|
| `invites` | id and expiry of each open invitation |
| `revoke-invite ID` | the link admits nobody from then on |

- The id is the first 16 hex digits of the key its record already has in the store, an HMAC of
  the code. So invitations from before have one as well, and it tells nothing about the code.
- `invite` prints the link as before. `--json` also gives the `id`.
- Redeeming and revoking are one commit each. A redeemed invitation is gone, so its id is
  unknown and the customer stays.
- What counts for the expiry is when Telegram got the message. A link used in time can still
  admit after its expiry has passed here, unless it is revoked.

## Storage

Three numbers, none of which can stand for another:

| Number | What |
|---|---|
| `payload` | bytes of all sealed records. Added up at open, then kept with each commit |
| `file` | size of the database file. It does not shrink reliably, but reuses what is free inside |
| `disk_free` | what the filesystem still gives this user |

`used` = the smaller of `file` and twice `payload`: a record takes at most about twice its size,
and what the file holds beyond that is free inside. The load test checks the factor.

```toml
[storage]            # may be left out
budget_mb = 10240    # at least 100
min_free_mb = 2048   # default: 10 % of the filesystem, at most the budget
```

| State | When | Effect |
|---|---|---|
| ok | | |
| warning | `used` from 80 % of the budget, or `disk_free` below 1.25 times the minimum | log, `status` |
| paused | `used` from 90 % of the budget, or `disk_free` below the minimum | no `getUpdates`; all else goes on |
| ok or warning again | `used` below 85 % and `disk_free` above 1.1 times the minimum | polls again by itself |

The last 10 % are for bodies, answers and delivery reports of what was accepted. The state is
looked at before a poll and again before its batch is stored. A batch that finds no room is not
stored and the offset stays, so Telegram gives it again, for 24 hours. A failed write ends the
bridge with code 1 as before: the store cannot be trusted until it is opened again.

The caps per customer are another thing. What they drop is counted as `dropped`, and
`dropped_since_start` for this run.

## Backup

| Command | |
|---|---|
| `backup FILE` | writes the stopped bridge's store to a new file |
| `restore FILE --verify [--key-file KEY]` | checks it and says what is in it. Changes nothing |
| `restore FILE` | the same, then puts it into the empty data directory |

- One file: a fresh database with every record as it is sealed, and last a sealed record that
  says when it was made. It gets its name only after it was read back whole, and replaces nothing.
  Key and marker are never in it.
- `backup` holds the store's own lock, so it refuses a running bridge. It settles nothing: a part
  just being sent stays so.
- Verifying opens the file for reading only, with redb's check of every page. Then every record
  has to open with the key, and the records have to fit together. No connection is made.
- It says how the state stands to the marker of this config: current, older by how many commits,
  another one, or no marker to compare with.
- *May repeat* counts what the lost bridge could have done after the backup: messages the DAO
  may already have, and answers not sent yet at that time.
- `restore` does not accept the old state. `run --accept-restored-state` stays a decision of its own.

## Doctor

`doctor [--offline]` looks at one thing after the other and changes nothing. No message is sent
and no update is read.

| Check | |
|---|---|
| config, paths, permissions | as `run` would judge them |
| store | opens, right key, setup finished, marker |
| storage | the state above |
| telegram | `getMe` over the configured route shows the stored bot |
| door | takes the key |

A running bridge holds the store, so it does the last four itself when asked over its socket.
Each result is `ok`, `failed`, or `skipped` with the reason. Exit code 0 if nothing failed, 2 if
the operator has to change something, else 1.

## Going to real customers

How the bridge learns whether a node withholds unchecked text, and what it does then, is
section 1.1-B of the roadmap and follows from the contract with MoltRepublic.
