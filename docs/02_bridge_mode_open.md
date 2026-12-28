# Bridge mode: what is open

Status: OPEN. The rest of the [bridge mode](archive/06_bridge_mode.md) and its [files](archive/07_files.md), which are
built and describe what runs. The contract is MoltRepublic `docs_archive/consulate/bots_and_customers.md`.

## Open

1. The way back from a [move](archive/operation.md#a-bot-that-runs-with-an-api-key) with the backup, against real nodes.
2. A second bot for one DAO: customers, limits, keys and replies apart.
3. Whether `photo` should be taken at all: Telegram recompresses it and gives no name.
4. The load run with 10 GB in the bridge mode.
5. Tests still missing:
   - a false digest or size in the DAO's answer to an upload;
   - the rest after `limit` counted from the answer;
   - the size of files asked again after ten minutes;
   - an answer about the size that arrives after the key was replaced;
   - `settle --rest` on a reply the bridge stopped meanwhile;
   - a record whose own doubt names a part marked as copied is refused;
   - the end of a reply the DAO does not know, and under a key it refuses.
