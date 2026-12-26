# Stage 1.1: operating one Telegram bot

Status: BUILT 2026-12-26, not yet released. Covers the [roadmap of stage 1.1](03_roadmap_stage_1_1.md); the rules of
[stage 1](02_stage_1_telegram.md) stay as they are.
What is left: [release list](../release_1_1.md).

No change here alters a stored record or the schema number. So any build of stage 1 opens the
store again, and going back means installing the older binary. The [index](#index) is extra: an
older build leaves it alone, and it is made anew after that.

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
| `payload` | bytes of all sealed records, kept with each commit. See [Index](#index) |
| `file` | what the database file takes on the disk. It does not shrink reliably, but reuses what is free inside |
| `disk_free` | what the filesystem still gives this user |

`used` = the smaller of `file` and three times `payload`. The three is an estimate, the most the load runs settled at:
1.7 with long waiting messages, 2.8 to 3.0 with closed ones, which are short and fill their pages badly. What the
file holds beyond that is mostly free inside. redb can count its pages only by reading them all. The pause below 64 MB of
free disk does not depend on it.

```toml
[storage]            # may be left out
budget_mb = 10240    # at least 100
min_free_mb = 1024   # below it: a warning. Default: 10 % of the filesystem, at most 1024
```

| State | From | Until | Effect |
|---|---|---|---|
| warning | `used` at 80 % of the budget, or `disk_free` below `min_free_mb` | below 75 %, and above 1.1 times `min_free_mb` | log, `status` |
| paused | `used` at 90 % of the budget, or `disk_free` below 64 MB | below 85 %, and above 80 MB | no `getUpdates`; all else goes on. It polls again by itself |

The 64 MB are fixed: what finishing accepted work may need. The largest commit, a batch of 100
messages of 4096 characters, takes about 5 MB with its copies; a full shelf 4 MB; the bodies of
two requests each of 1,000 customers about 25 MB; the rest is for reports and marks. So a bridge
that runs well on a rather full disk gets a warning from an upgrade and goes on.

The last 10 % of the budget serve the same end. The state is
looked at before a poll and again before its batch is stored. A batch that finds no room is not
stored and the offset stays, so Telegram gives it again, for 24 hours. A failed write ends the
bridge with code 1 as before: the store cannot be trusted until it is opened again. If the disk is
full, the process first waits for more than 80 MB, so that the service's limit of 5 starts in 10
minutes does not keep it down.

The caps per customer are another thing. What they drop is counted as `dropped`, and
`dropped_since_start` for this run.

## Index

Without it every round of the two loops and every `status` read all messages. Tables of their own,
sealed like the others and written in the same commit as the message:

| Table | Row | For |
|---|---|---|
| `unfinished` | each message neither new nor closed: all of it but text and body | both loops, `status`, `customers` |
| `waiting` | each chat with new messages: the same of each, in order | the submit loop takes the oldest; `status`, `customers` |
| `refs` | chat and message id: the requests it became or belongs to | what an edit or a reply refers to |
| `totals` | one row: messages by state, failed answers, requests taken in the last hour, stored bytes, stamp | limits, `status`, storage |

- Text and body are read for the one message that is sent.
- The stamp holds the version of the index, the lineage with its commit count, the last sequence
  number and how many outgoing parts are marked sending and uncertain. If one of them does not match
  the store at the open, an older build has written: the index is made anew, once, by reading
  everything. The same if there is none.
- `payload` counts the rows of all tables but these four.
- A backup leaves the index out, so its format stays. A restored store makes it at its first open.
- `backup` and `doctor` compare it with the messages and name a mismatch. The way out is a backup
  and a restore; a wrong index never stops a backup.
- Each commit records redb's free pages, so an open reads little, after a kill as well. The check of
  every page is left to `backup`, `restore` and `doctor`: a start can miss damage on the disk. A
  damaged newest commit still never brings back the one before.

## Backup

| Command | |
|---|---|
| `backup FILE` | writes the stopped bridge's store to a new file |
| `restore FILE --verify [--key-file KEY]` | checks it and says what is in it. Changes nothing |
| `restore FILE` | the same, then puts it into the empty data directory |

- One file: a fresh database with every record as it is sealed, and last a sealed record that
  says when it was made and holds a digest of all the others. It gets its name only after it was read back whole, and replaces nothing.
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
| index | matches the messages |
| telegram | `getMe` over the configured route shows the stored bot |
| door | takes the key |
| protection | this node withholds unchecked text |

A running bridge holds the store, so it does the last six itself when asked over its socket.
A store that was not closed cleanly is not repaired: its checks are skipped.
Each result is `ok`, `failed`, or `skipped` with the reason. Exit code 0 if nothing failed, 2 if
the operator has to change something, else 1.

## Going to real customers

The node says over its door whether it withholds unchecked text from agents. It speaks for itself
only, never for the other nodes of the DAO.

| The node | `invite` | Customers already in |
|---|---|---|
| withholds | works | |
| does not withhold | refused | go on, warning in `status` |
| says nothing: older version, unreadable reply, no reply | refused | go on, warning in `status` |

- `invite --unproven` makes one invitation all the same. It says on stderr, and in the JSON as
  `unproven`, what is not proven; stdout stays the bare link.
- A model that is down is no reason to refuse: the text stays withheld meanwhile.
- After the upgrade `invite` is refused beside a node that cannot answer yet. The release notes
  say so.
