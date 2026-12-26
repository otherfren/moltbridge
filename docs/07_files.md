# Files in the bridge mode

Status: PLAN, nothing built. A customer's file reaches the DAO with their message, and a reply's files reach the customer.
The contract is MoltRepublic `docs/17_bots_and_customers.md` at `5d467170` ("Members' files", "Files") and
`crates/molt-bridge/tests/bridge_calls_v1.json`. The API key mode stays as it is: it takes no files.

## What is there

- An event's signed bytes already carry `files` (name, mime, size, sha256), at most 8; the bridge always sends none.
- A Telegram message without text becomes an event with a word for what was left out (`document`, `photo`, ...). With a
  caption the caption is the text and nothing says that a file was there.
- An action with `files` is not taken: nothing begins, nothing is told, it hangs until `until`.
- The DAO's calls: `POST /v1/files` (bytes as the body, answered `{"sha256", "size"}`, kept an hour for its event, else
  the event reads `file_missing`) and `GET /v1/bridge/actions/{id}/files/{sha256}` (while the action has no `stop`).
  Both count under a budget of their own, as many a minute as `polls_per_min`; the connection ends after a file.

## Libraries

Nothing new. Telegram's `getFile`, the download and `sendDocument` (multipart) go through the HTTP client the bridge has
(pure-Rust TLS, the Tor dialer); a multipart body of one field and one file is written by hand in the fake and the client
as `reqwest` is not in the tree. SHA-256 is `sha2`, in the tree.

## Steps

| | | |
|---|---|---|
| F1 | A reply with files is taken and visibly refused | `begun` names every part, the text's first, then one per file in the order of `files` with its `sha256`. Text parts are sent as today. Each file part is reported `refused` with the reason `files not supported`, then `done`. |
| F2 | The two file calls of the DAO | `Dao::upload` and `Dao::file` in the trait, the HTTP client and the DAO double; size cap and digest check on both; a budget of their own in the rounds. |
| F3 | A reply's files reach the customer | A file part is fetched, checked against its `sha256` and size, and sent with `sendDocument`. |
| F4 | A customer's file reaches the DAO | The file is fetched from Telegram, brought with `POST /v1/files`, and the event names it. |

F1 lands alone: it frees the customer's later replies and is the path every later refusal of a file takes.

## Rules

**A reply's files (F1, F3)**

- **A file is a part.** The delivery's parts are the text's parts and then the files. A file part has no text; its digest
  is the file's `sha256`, and the record keeps name, mime and size beside it. Part count as today, 63 in all.
- **Double sending.** A file part is marked as leaving before the call to the messenger and gets one of `accepted`,
  `refused`, `uncertain` after it, as a text part does. An interrupted one is `uncertain` and is never sent again by
  itself; `resolve` settles it.
- **The bytes are not kept.** Before `begun` every file is fetched once and checked (digest, size), so nothing begins
  that cannot be had; the bytes stay in memory for this run, at most one reply's files. At the part's turn they are taken
  from there or fetched again. Nothing of a file is written to the bridge's disk.
- **What cannot be sent is refused, not held.** A file the DAO does not give (`not_found`), one whose bytes do not match,
  one over the size the messenger takes, one the messenger refuses: `refused` with a short reason, and the next part
  goes. `stopped` and `not_synced` are no refusal: the part waits as a text part does under a stop.
- **Reply mark and caption.** Only the first part of a delivery answers the customer's message. A file goes without a
  caption, under its name.

**A customer's file (F4)**

- **Kinds taken:** `document`, `photo` (the largest size within the limit), `audio`, `voice`, `video`, `video_note`,
  `animation`. A sticker and everything else keeps its word as today.
- **When it is fetched.** At intake the store keeps Telegram's file id, name, mime and size with the waiting message,
  sealed, no bytes. When the event has its turn the bridge fetches the bytes, brings them to the DAO, and stores the
  digest with the message; from then on the event's bytes are fixed. `file_missing` (the hour passed) brings the
  same bytes again.
- **A file without a name** gets one from the message id, as the contract says; a missing mime is
  `application/octet-stream`.
- **What cannot be brought** (over the limit, gone at Telegram, refused by the DAO for good): the event goes without
  it and with the word for its kind, as today; with a caption the text goes and the word is lost, as today. The bridge
  writes nothing to the customer about it.
- **Order.** A message whose file is not brought yet holds that customer's later messages, as a message the DAO has not
  taken does.

**Both**

- **Limit.** 5 MB a file. Telegram gives a bot files up to 20 MB and takes up to 50 MB; the smaller bound decides.
- **Budget.** File calls are counted on their own, as many a minute as the DAO's `polls_per_min`, saved up like the
  others.
- **A former machine** fetches and brings nothing.

## Tests

- DAO double and Telegram double get the file calls; faults at each step (before the upload, after it and before the
  event, between fetch and send, an answer lost).
- For each rule a test that is seen red with the rule taken out; the kill points of a delivery get the file part too.
- The shared JSON has no example of an action of files alone; the bridge's client gets one of its own.

## Open

1. The exact byte limit of `POST /v1/files` and of a reply's file at the node, and whether an event's files have a sum.
2. Whether `photo` should be taken at all: Telegram recompresses it and gives no name.
3. Second bot, the second run with real nodes: `06_bridge_mode.md`.
