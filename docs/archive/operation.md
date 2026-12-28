# Operation

All commands run as `sudo -u molt-bridge molt-bridge ...`; `--config FILE` names another config
than `/etc/molt-bridge/config.toml`.

## Upgrading

Beside MoltRepublic up to v0.2.1, the bridge refuses `invite` after the upgrade because
the node cannot report protection. Existing customers, messages, answers and open links
continue to work. Use `invite --unproven` for one invitation if you accept the risk.

Install the new `scripts/molt-bridge.service` with the binary, run `sudo systemctl daemon-reload`,
then restart the service. An older running bridge rejects the new
client's `invite` with `malformed request`, even without the option. The upgraded service
checks requests from older clients as usual, with no override.

The first start after the upgrade reads the whole store once and makes an index; at 1 GB that took
10 to 26 seconds with open messages, and 2 to 6 minutes with closed ones. The log line `making_index` says every
5 seconds how far it is. Stopped on the way, it ends at once with `making_index_stopped` and begins anew at the next start. To go back, stop the service, install the older binary and start it: it opens the same
store. The next upgrade makes the index anew.

## Commands

| Command | |
|---|---|
| `setup` | asks for token and key, checks both, creates key file and store |
| `doctor [--offline]` | checks the installation, stopped or running |
| `identity` | prints the public machine key, stopped or running. Creates the key on first use |
| `switch` | moves the stopped bridge into the bridge mode with the bot's new key (`--api-key-file`) |
| `switch --check` | checks migration readiness without changes, stopped or running. With `--api-key-file` it asks the DAO with the bot's new key and compares the customers as `switch` does |
| `export FILE` | writes the customer list and stops admission, stopped or running |
| `export --undo` | resumes admission, stopped or running |
| `run` | until SIGTERM or Ctrl-C |

| Command, while it runs | |
|---|---|
| `status` | counts, waits and why, what needs a decision, and how this node treats customers' text |
| `invite --valid 7d` | prints a link that admits one customer. `--json` also gives its id |
| `invite --unproven` | allows this invitation even when protection is off or unknown |
| `invites` | lists open invitation ids and time left, earliest expiry first |
| `revoke-invite ID` | disables the link. A customer already admitted stays active |
| `customers` | names, ids and what waits; the only command that prints customer names |
| `block ID`, `unblock ID` | holds a customer's messages and answers |
| `remove ID` | deletes a customer; refused, and nothing changed, while something is unfinished, so `block` them first |
| `remove ID --discard` | also gives up their messages and answers not sent yet, and says how many; the DAO is told of the answers, one after the other as it answers, and `remove` works after that. An open request still has to be answered or discarded by the DAO |
| `resolve ANSWER PART sent\|failed` | says whether an uncertain part arrived |
| `settle ANSWER` | ends a failed answer shown as `untold`, without the DAO being told |
| `decide MESSAGE KEYS again\|close` | sends an undecided message again, or closes it |
| `new-key`, `new-token` | checks a renewed API key or bot token and stores it; one at a time |

A command for a part or keys that no longer apply is refused.

A block does not stop a message already on its way: the door may have it, so it is repeated
until the door says so, and may reach the DAO only after the block. `status` counts these.

`--json` prints one line for machines. In `setup` and `status` it holds `node`: `protection`
is `on`, `off` or `unknown`; beside `on` stands `checker` (`working`, `unavailable`,
`no_run_yet`, `not_set_up`), beside `unknown` stands `why`. It is about this node only.
`status` and `invite` share the answer for a minute, or ten seconds for `unknown`.
If delivery needs the poll budget or the door counted too many calls, they keep the last answer and its `asked_at` for up to
ten minutes. A failed call replaces the answer.

`invite` requires `on` even if there are already customers. A checker outage leaves text
withheld and invitations open. With `off` or `unknown`, `status` warns when there are
customers (`warnings` includes `unproven`). An override then prints the reason on stderr
and only the link on stdout. With `--json`, the reply includes `unproven` with `off` or
the `why` word. The `invited` log entry records the same word.

Token and key come from a prompt, from stdin (one line each, the token first) or from
`--token-file` and `--api-key-file`, never from arguments.
Such a file must be yours with mode 0600; a pipe is taken as it is, a terminal is asked.
Exit codes: 0 done, 1 failed, 2 the operator has to change something first.

## Moving the bot into the DAO's care

In the bridge mode the DAO's members admit, block and answer customers, and the bridge only
carries messages. The move goes one way.

### A bot that runs with an API key

Every seat runs MoltRepublic v0.2.3 or newer. Customers need no new invitation, blocked ones stay blocked, and
what they write while the bridge is stopped arrives afterwards. The members do their steps in the window or over MCP.

1. `export customers.json` writes the customers and stops admission. Messages and answers go on as before.
   `export` writes over no file; give a second one a new name.
2. `identity` prints the machine key. The members switch on the feature `consulate-bots`, vote a new API key for this
   bridge alone (`consulate_key_create`, limits as in [the setup guide](setup_telegram.md)) and the bot with this machine and
   that key (`consulate_bot_create`; the account is the number before the colon of the bot token).
3. A member puts the list to the vote: `consulate_customers_import` with the path of the file on their node. After
   the vote the DAO lets the customers in by itself, within a few minutes.
4. `switch --check --api-key-file KEYFILE` until it exits with 0; the bridge may run. It names what is left:
   messages and answers not finished yet, or customers who are not the same on both sides. Somebody blocked
   here after the export is still active at the DAO: the members block them there too (`consulate_customer_set`).
   A second list with the same people is refused.
5. Stop the bridge and make a `backup`.
6. `switch --api-key-file KEYFILE`, then start the bridge. If the switch was cut off, run it again; `already switched`
   means it is done. At its first start the bridge removes what the API key mode stored, with its API key. With a
   very large store this can take some minutes.
7. `status` names the `old key`: the members revoke it (`consulate_key_revoke`). The line stays afterwards. If
   `status` also shows `api mode  tables kept`, the bridge found unfinished work in the old data and left it; it runs
   on and tries again at each start.

If the start ends with `Another DAO answers at the door`, correct `door` in the config and start again.

To go back before the start in step 6: empty the data directory, `restore` the backup, start once with
`run --accept-restored-state`, then `export --undo`. After it never start a backup from before the switch: it
would read Telegram again and send a second time.

### A new bot straight in the bridge mode

Step by step: [the setup guide](setup_telegram.md). In short: `identity`, the members vote an API key
for this bridge alone (`consulate_key_create`) and the bot with this machine key (`consulate_bot_create`),
then `setup --bridge --token-file TOKENFILE --api-key-file KEYFILE`, `doctor`, and the service. `setup`
refuses until the DAO names this machine for the bot. If it was cut off, run it again.

### Another machine

Only the machine the DAO names for the bot reads Telegram and sends. To move the bot:

1. Stop the old bridge first. While both run, the old one still tells the DAO what it had sent, but a
   reply it had begun and not finished stops there.
2. On the new machine: `identity`, a new API key, then the members vote the new machine key into the
   bot (`consulate_bot_edit`) and revoke the old API key (`consulate_key_revoke`).
3. `setup --bridge` on the new machine, as above.
4. Once `settle` and `resolve` have nothing left on the old machine, delete its data folder: it still
   holds customers' data.

What the old machine had begun and could not report is a gap the DAO shows as uncertain: the members
decide it there. Messages Telegram delivered to the old machine in its last seconds and the DAO did
not get are lost; ask customers who wrote during the move. Who tapped an invitation link just before
the move taps it again.

A bot that moves to a new machine with a new machine key needs a new API key too; the DAO refuses
the old one for it. A bridge restored from its own backup keeps its machine key and needs neither.
On the new machine a reply the old one went on with shows `uncertain REPLY part N`: look at the chat
and `resolve` it. Parts after it that the old machine cannot have sent go on by themselves.
A part resolved as `failed` is not sent again and the later parts go on: the members vote a new
reply with what is missing.
In `status`, `stopped REPLY not heard` on the old machine means the DAO takes that reply's
reports from the new machine only: `settle REPLY`.
`stopped REPLY said ended` means an earlier machine told the DAO the reply had ended. The bridge
sends nothing of it and does not end it; the DAO holds later replies to that customer meanwhile.
`settle REPLY` reports it as cancelled. Where the line names a customer, the bridge must be running and
tells the DAO at once: if it says `Not ended - try again`, give the command again.
Known limit: a reply ended with `settle` that a node does not know for an hour stops again and takes a second `settle`; nothing is sent to the customer by it.

### New key or token in the bridge mode

Both commands work with the bridge running or stopped. Customers, what waits and what is in doubt stay.

`new-token --token-file TOKENFILE`: after `/revoke` at @BotFather. The bridge asks Telegram whose
token it is and takes it only for the same bot.

`new-key --api-key-file KEYFILE`: the bridge asks the DAO with the new key and takes it only when the
DAO names this machine for the bot under it.

- An ordinary renewal: a member proposes `consulate_key_renew`. The old secret stays valid for a day,
  so give the bridge the new one within that time; nothing stops.
- After a leak: the members renew with `overlap_secs: 0`. The old secret ends at once, and the bridge
  stands still until it has the new one.
- A revoked key cannot be renewed. The members create another key (`consulate_key_create`) and vote it
  into the bot with the same machine key (`consulate_bot_edit`); then `new-key`. A customer's file on
  its way at that moment is brought again.

### The machine was broken into

Whoever was in there may have all of this: the API key, the **machine key**, the bot token, client secret or mailbox
password, and the customers' data. A new API key or token alone is not enough: the machine key stays the same.

1. Stop the bridge, and end what the messenger knows it by: `/revoke` at @BotFather, delete the client secret at Microsoft,
   or change the mailbox's password.
2. The members revoke the API key by vote (`consulate_key_revoke`). **Pausing the bot is not enough**: with the key of a
   paused bot one still reads the customers with their addresses or chats, the open invitations, and which replies wait
   with the names of their files. Only the replies' texts and the files are held back.
3. On a clean machine, with a new data folder and a new `key_file`: `identity`. Do not restore a backup, it brings the old
   machine key back.
4. The members create a new API key and vote it and the new machine key into the bot (`consulate_bot_edit`). They end
   the open invitations (`consulate_invite_end`) and make new ones. Then `setup --bridge`.
5. Treat every older backup as stolen, and delete those you still have.

What had begun on the old machine shows as uncertain: see [another machine](#another-machine). The customers' ids do not
change, so whoever had the old machine can still recognise them. If a member's node ran on it too, their seat was open as
well: that is for the members to deal with, and more urgent.

### Files

A customer's document, photo, audio, voice message, video or animation goes to the DAO with the
message, up to the size the DAO voted for the bridge's key and at most 5 MB. `status` and `doctor`
show the size: `files from customers up to 64 KB - the DAO can raise it by vote`. Members raise it
with `bytes` of the key (`consulate_key_edit`). A file that is too large, gone at Telegram or
refused is left out: the members see its kind and why, the customer is told nothing.
A reply's files reach the customer as documents, each up to 20 MB, after the text.

### What `status` shows in the bridge mode

| It shows | Do |
|---|---|
| `machine  another machine is named` or `not named to this key` | This bridge reads and sends nothing. If that is wrong, the members name this machine key for the bot. If it is right, stop this bridge |
| `machine  API key refused` | The DAO takes this key no more: [`new-key`](#new-key-or-token-in-the-bridge-mode) |
| `telegram  failing for 12 min - ...` | Telegram cannot be read: the reason follows. `token refused`: [`new-token`](#new-key-or-token-in-the-bridge-mode). `another poller`: a second program reads with the same token |
| `trial`, `refused`, `microsoft`, `sending` | A Teams bot: [its guide](setup_teams.md#what-status-shows) |
| `trial`, `mail`, `sending`, `waiting  REPLY not taken yet` | An email bot: [its guide](setup_email.md#what-status-shows) |
| `dao  ...` | The last round ended early with this word; the bridge tries again by itself |
| `storage  paused (disk) - ...` | Telegram is not read; replies and reports go on. See [Storage](#storage) |
| `waiting  REPLY for seats, 1 of 2` | Too few nodes of the DAO are online for the next part. It goes on when they are back. To give it up: `settle REPLY` shows how many parts were sent, `settle REPLY --rest` ends it; the rest is not sent |
| `waiting  REPLY customer held` or `bot paused` | The DAO keeps the reply back. Nothing to do here |
| `customer  ID over the DAO's limit` | Their messages wait in the bridge for the time shown |
| `uncertain  REPLY part 2` | The connection broke during a send. Look at the chat, then `resolve REPLY 2 sent` or `failed` |
| `stopped  REPLY ...` | See above: `settle REPLY` |

For `export`, choose a new file outside the data directory. Keep it private (mode 0600). It contains
customer ids, names, usernames, state and reachability. The command prints the count
and digest. Each export uses a fresh salt and gives a new digest.

Admission stops when the list is made. If writing the file fails after that, the command says so:
export again to a new file. Messages, answers and customer management continue.
`status` shows how long admission has been stopped. `export --undo` allows new invitations
and makes unexpired, unrevoked links work again.

An older version ignores the export record and admits customers again after a downgrade.

## Checking the installation

Run `molt-bridge doctor` to check the config, paths, permissions, store, storage limits and index.
It asks Telegram which bot the token belongs to, checks the API key at the door and reports
text protection on this node only. It sends no message and reads no updates.
Use `--offline` to skip network checks. A running bridge answers over its local socket.

Read the report on stdout, or use `--json`. Exit code 2 means you need to change something,
1 means try again later and 0 means no check failed. Look for `skipped` too. Before setup
there is no store to check.

A normal start does not read the whole store, so it can miss damage on the disk. `backup` reads
and checks every page, `doctor` too if the bridge was stopped cleanly; after a kill or a power cut
it says `skipped`.

## What `status` may ask you for

| It shows | Do |
|---|---|
| `storage` | State, MB used of the budget and MB free on the disk. See [Storage](#storage) |
| `oldest` | Age of the oldest waiting customer message, from its send or edit time. Shown only while messages wait |
| `uncertain ANSWER part 1 of 2` | The connection broke during a send. Ask the customer or look at the chat, then `resolve ANSWER 1 sent` or `resolve ANSWER 1 failed`. Later answers to this customer wait until you do |
| `undecided MESSAGE 1-2` | Nobody knows whether the DAO got this message before the key changed. `decide MESSAGE 1-2 again` sends it, perhaps twice; `decide MESSAGE 1-2 close` gives it up. `1-2`: it went with the first API key and would now go with the second; `1-1` is a harmless repeat |
| `untold ANSWER` | A send failed and the DAO could not be told. Tell the members, then `settle ANSWER` |
| `shelf 3 from the DAO to an unknown request` | Nothing at first: the request may still become known, for example once you decide an `undecided` message. After 7 days they are deleted, and the log says `unclaimed` with the id |
| `shelf 100 ... Full` | Another program probably uses the same key. Give it its own. Known requests go on |
| `unclaimed ID unknown request` | Nobody got this text. Tell the members, if it was for one of your customers. Shown only while the DAO still lists it; the log keeps it |
| `wait ... API key refused` | The key was renewed or revoked: see [below](#renew-the-api-key) |

`this node  protection off` or `unknown`: see [the setup](setup_telegram.md#a-bot-in-the-api-key-mode).

Log: `journalctl -u molt-bridge`. It holds no names, texts, token or key. If the bridge ends
with exit code 2, you have to change something first, and the log says what; systemd does not
start it again. After any other end, such as code 1 for a missing config, systemd starts it again
after 10 seconds, up to 5 starts in 10 minutes.

Telegram, Tor or the DAO being away never ends the bridge. On a full disk it logs `disk_full`,
answers no commands, and starts again by itself once more than 80 MB are free.

### The service stays down

`systemctl status molt-bridge` shows `failed`, the log perhaps `Start request repeated too quickly`.

1. Read the last lines of the log. `panic` or `damaged page` points to a damaged store.
2. Make a [backup](#backup-and-restore). It reads every page and names the damage. If it finds
   any, [restore](#recovery-after-losing-the-host) the last good backup into an empty data directory.
3. Once the cause is gone: `sudo systemctl reset-failed molt-bridge`, then
   `sudo systemctl start molt-bridge`.

Your own quick restarts count too: after more than 5 in 10 minutes `reset-failed` helps as well.

## Storage

`warning` leaves intake running. It starts at 80% of the budget or below the free space
warning level. It clears below 75% with free space above 110% of that level.

`paused` stops fetching updates at 90% of the budget (`budget`) or below 64 MB free
(`disk`). Accepted work and operator commands continue. The bridge checks every 10 seconds
and resumes automatically below 85% with more than 80 MB free.

**Telegram keeps updates for 24 hours from arrival.** Free disk space promptly. For a budget
pause, remove customers whose data you no longer need with `remove ID` (API key mode only), or raise
`[storage]` `budget_mb` and restart the bridge. Removing records frees room inside the
database. The file may stay the same size.

The default budget is 10240 MB, minimum 100 MB. The optional `min_free_mb` sets the warning
level only. It defaults to 10% of the filesystem, capped at 1024 MB. One MB is 1048576 bytes.

In `status --json`, `storage.payload` counts stored keys and sealed values. `file` counts
allocated bytes. `used` is the smaller of `file` and three times `payload`, an estimate. `remaining` estimates
bytes until the nearer pause limit. If `disk_free` is null, only the budget applies.
`messages.oldest_waiting_s` includes new, submitting and undecided messages, or is null
when none wait. `dropped` counts messages over the individual caps of current customers.
`dropped_since_start` counts all such drops in this run.

## Keys and token

### Renew the API key

A member proposes it with some hours in which the old key still works:
**Renew**, or `consulate_key_renew`. After the vote that member shows the new key. Then, before
the old one ends:

```sh
sudo -u molt-bridge molt-bridge new-key
```

An older key is refused while the DAO still takes the current one. Once the door refuses the
current one, an older key that is good again can come back the same way.

### Renew the bot token

`/token` at @BotFather, then `molt-bridge new-token`. The old one ends at once.

### Stolen key

In the API key mode; for a bridge in the bridge mode see [above](#the-machine-was-broken-into).
Revoke it in the DAO. All its open requests close, and the bridge does not take
a key with another id. Stop the bridge, move `/var/lib/molt-bridge` and
`/var/lib/molt-bridge-key` away, create both directories again as in step 3 of the
[setup](setup_telegram.md), then repeat steps 4 and 5: the customers need new invitations.

## Backup and restore

Choose a new file outside the data directory, writable by the bridge user.

```sh
sudo systemctl stop molt-bridge
sudo -u molt-bridge molt-bridge backup FILE
sudo systemctl start molt-bridge
```

Only a mismatch adds this warning to the text report.

> The index does not match the messages. Restoring this backup repairs it.

With `--json`, `index` is `ok`, `rebuild` (made anew at the next start) or `mismatch` with the tables in `index_tables`.

Keep a copy of `key_file` in a separate safe place. If you lose the key, you lose the entire backup
and must set up a new bridge and invite every customer again. Leave the marker out of backups.
Restoring it with the store can hide a rollback.

Verify regularly, including with the separately stored key. This works while the bridge runs
and needs no network. Omit `--key-file KEY` to use the configured key.

```sh
sudo -u molt-bridge molt-bridge restore FILE --verify --key-file KEY
```

### Recovery after losing the host

1. Make sure the old bridge cannot start again. Install MoltBridge on the new machine and
   leave the service stopped.
2. Recreate the config with an empty data directory. Put the key at `key_file`, owned by
   `molt-bridge` with mode 0600. Skip `setup`.
3. Run `sudo -u molt-bridge molt-bridge restore FILE`. Check the age and the counts under
   `may repeat`. Requests and deliveries can repeat. Telegram updates older than 24 hours are gone.
4. With a missing marker, an older backup or another lineage, accept the risk explicitly with
   `sudo -u molt-bridge molt-bridge run --accept-restored-state`. Press Ctrl-C once ready.
   Skip this step for a current backup. In the bridge mode a reply that had begun and not ended goes into doubt at the part
   that waited: it may have left after the backup. Look at the chat, or in the mail server's log, then `resolve` it.
5. Run `sudo systemctl start molt-bridge`, then `sudo -u molt-bridge molt-bridge status`
   and check uncertain deliveries and undecided messages. What was done after the backup is
   undone: revoke, block and remove again. A link used or revoked since may admit someone again;
   see `invites`.

For earlier tar archives, unpack the stopped store into the empty data directory by hand, then
follow steps 4 and 5.

### Copies

Never run two copies of one bridge. For another bot: [a second bot](#a-second-bot).

The `marker` file notices a state with fewer commits than it recorded, one of another setup, and
its own absence. Not noticed: a copy with all the commits, such as of the stopped bridge, used
with the same marker; a marker restored or copied together with the state, as by a snapshot of
the machine.

### A second bot

A DAO can have several bots, of one messenger or of several. Each has a bridge of its own, and both can use the same
door. The second bridge needs:

- its own config with its own `data_dir`, `key_file` and `marker_file`; `setup` refuses a marker that exists. Name it in
  every command: `molt-bridge --config /etc/molt-bridge/second.toml ...`;
- its own system user and its own service file, with that `--config` in `ExecStart`, that user in `User` and its two
  folders in `StateDirectory`. Under one user, whoever breaks into one bridge has the keys of both;
- its own machine key (`identity`) and its own API key. Never name one API key for two bots.

Then as for the first: [Telegram](setup_telegram.md), [Teams](setup_teams.md) or [email](setup_email.md).

The DAO keeps the bots apart. Somebody who writes to both is two customers: a block, a limit or a hold at one bot does
not count at the other. A reply goes to one customer, and so out by one bot only. `consulate_customers` with `bot`
lists the customers of one. When one bridge is down or its bot is paused, the other goes on.

## The host

The door proves nothing about itself: the API key and the customers'
messages go to whatever listens on its port. While the DAO is not running, any account on the
machine could listen there. So run the bridge only where you trust every account and process.

## In a container

[Setting up a container](setup_container.md) with Podman or Docker. Not tried with an engine yet.

## Key file as a systemd credential

Add `LoadCredential=store.key:/etc/molt-bridge/store.key` (or `LoadCredentialEncrypted=`) to the
service, and set `key_file = "/run/credentials/molt-bridge.service/store.key"` with
`marker_file` in a directory the service may write. Only the service can read the key then,
so `setup` and `--accept-restored-state` have to run inside it as well.
