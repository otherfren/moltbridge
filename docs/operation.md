# Operation

All commands run as `sudo -u molt-bridge molt-bridge ...`; `--config FILE` names another config
than `/etc/molt-bridge/config.toml`.

## Commands

| Command | |
|---|---|
| `setup` | asks for token and key, checks both, creates key file and store |
| `run` | until SIGTERM or Ctrl-C |

| Command, while it runs | |
|---|---|
| `status` | counts, waits and why, what needs a decision |
| `invite --valid 7d` | prints a link that admits one customer. `--json` also gives its id |
| `invites` | lists open invitation ids and time left, earliest expiry first |
| `revoke-invite ID` | disables the link. A customer already admitted stays active |
| `customers` | names, ids and what waits; the only command that names anyone |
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

`--json` prints one line for machines. Token and key come from a prompt, from stdin (one line
each, the token first) or from `--token-file` and `--api-key-file`, never from arguments.
Such a file must be yours with mode 0600; a pipe is taken as it is, a terminal is asked.
Exit codes: 0 done, 1 failed, 2 the operator has to change something first.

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

Log: `journalctl -u molt-bridge`. It holds no names, texts, token or key. If the bridge ends
with exit code 2, you have to change something first, and the log says what; systemd does not
start it again. After code 1, such as for a missing config, systemd tries again every 10 seconds.

## Storage

`warning` leaves intake running. It starts at 80% of the budget or below the free space
warning level. It clears below 75% with free space above 110% of that level.

`paused` stops fetching updates at 90% of the budget (`budget`) or below 64 MB free
(`disk`). Accepted work and operator commands continue. The bridge checks every 10 seconds
and resumes automatically below 85% with more than 80 MB free.

**Telegram keeps updates for 24 hours from arrival.** Free disk space promptly. For a budget
pause, remove customers whose data you no longer need with `remove ID`, or raise
`[storage]` `budget_mb` and restart the bridge. Removing records frees room inside the
database. The file may stay the same size.

The default budget is 10240 MB, minimum 100 MB. The optional `min_free_mb` sets the warning
level only. It defaults to 10% of the filesystem, capped at 1024 MB. One MB is 1048576 bytes.

In `status --json`, `storage.payload` counts stored keys and sealed values. `file` counts
allocated bytes. `used` is the smaller of `file` and twice `payload`. `remaining` estimates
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

Revoke it in the DAO. All its open requests close, and the bridge does not take
a key with another id. Stop the bridge, move `/var/lib/molt-bridge` and
`/var/lib/molt-bridge-key` away, create both directories again as in step 3 of the
[setup](setup_telegram.md), then repeat steps 4 and 5: the customers need new invitations.

## Backup and restore

Back up `/var/lib/molt-bridge` while the bridge is stopped, and
`/var/lib/molt-bridge-key/store.key` at another place. One is useless without the other.
Leave out the file `marker`: by it the bridge notices an old state.

```sh
sudo systemctl stop molt-bridge
sudo tar -C /var/lib -czf bridge-state.tar.gz molt-bridge
sudo install -m 600 /var/lib/molt-bridge-key/store.key store.key.backup
sudo systemctl start molt-bridge
```

To restore, put both back with owner `molt-bridge` and mode 0600 for the key. The bridge
refuses to start, because an old state can send messages and requests a second time. If you
accept that:

```sh
sudo systemctl stop molt-bridge
sudo -u molt-bridge molt-bridge run --accept-restored-state    # Ctrl-C once it is ready
sudo systemctl start molt-bridge
```

Never run two copies of one bridge. A second bridge, for another bot, needs its own config with
its own `data_dir`, `key_file` and `marker_file`: `setup` refuses a marker that exists.

The `marker` file notices a state with fewer commits than it recorded, one of another setup, and
its own absence. Not noticed: a copy with all the commits, such as of the stopped bridge, used
with the same marker; a marker restored or copied together with the state, as by a snapshot of
the machine.

## The host

The door proves nothing about itself: the API key and the customers'
messages go to whatever listens on its port. While the DAO is not running, any account on the
machine could listen there. So run the bridge only where you trust every account and process.

## Key file as a systemd credential

Add `LoadCredential=store.key:/etc/molt-bridge/store.key` (or `LoadCredentialEncrypted=`) to the
service, and set `key_file = "/run/credentials/molt-bridge.service/store.key"` with
`marker_file` in a directory the service may write. Only the service can read the key then,
so `setup` and `--accept-restored-state` have to run inside it as well.
