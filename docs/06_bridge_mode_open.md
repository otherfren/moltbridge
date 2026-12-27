# Bridge mode: what is open

Status: OPEN. The rest of the [bridge mode](archive/06_bridge_mode.md) and its [files](archive/07_files.md), which are
built and describe what runs. The contract is MoltRepublic `docs_archive/consulate/bots_and_customers.md`.

## Moving a bot from the API key mode

`export`, `switch --check` and `switch` are built and tested against the simulated DAO only. Not offered to users
until the move ran against real nodes, with a kill at each step. The steps as they are meant:

1. `export FILE`. The members take the list into the DAO and create the bot there with the
   machine key that `identity` prints and a new API key of its own.
2. `switch --check --api-key-file KEYFILE` until it exits with 0. It works while the bridge runs.
   It names what is left to do: messages and answers not finished, customers that differ.
3. Stop the bridge and make a backup. Until the first start after the switch this backup is the way back.
4. `switch --api-key-file KEYFILE`.
5. Start the bridge. It waits until the DAO names this machine for the bot, then removes what the
   API key mode stored, with its API key. With a very large store this can take some minutes.
6. `status` shows `old key`: have the members revoke that key in the DAO. If it also shows
   `api mode  tables kept`, the bridge found unfinished work in the old data and left it; it runs on
   and tries again at each start. If the start ends with `Another DAO answers at the door`, correct
   `door` in the config and start again.

To go back before step 5: empty the data directory, `restore` the backup, start once with
`run --accept-restored-state`, then `export --undo`. After step 5 never start a backup from
before the switch: it would read Telegram again and send a second time.

## Open

1. The move above against real nodes.
2. A second bot for one DAO: customers, limits, keys and replies apart.
3. The setup guide and the README's quickstart walk the API key mode; a new bot's steps are in
   [Operation](operation.md#a-new-bot-straight-in-the-bridge-mode) only.
4. Whether `photo` should be taken at all: Telegram recompresses it and gives no name.
5. The load run with 10 GB in the bridge mode.
6. Tests still missing:
   - a false digest or size in the DAO's answer to an upload;
   - the rest after `limit` counted from the answer;
   - the size of files asked again after ten minutes;
   - an answer about the size that arrives after the key was replaced;
   - `settle --rest` on a reply the bridge stopped meanwhile;
   - a record whose own doubt names a part marked as copied is refused;
   - the end of a reply the DAO does not know, and under a key it refuses.
