# Files in the bridge mode

Status: F1 to F4 built; open: the second run with real nodes. A customer's file reaches the DAO with their message,
and a reply's files reach the customer.
The contract is MoltRepublic `docs/17_bots_and_customers.md` at `ea4549c3` ("Members' files", "Files") and
`crates/molt-bridge/tests/bridge_calls_v1.json`. The API key mode stays as it is: it takes no files.

## What was there before

- An event's signed bytes carried `files` (name, mime, size, sha256), at most 8; the bridge always sent none.
- A message without text became an event with a word for what was left out; with a caption nothing said that a file
  was there.
- An action with `files` was not taken and hung until `until`.

## Libraries

Nothing new. Telegram's `getFile`, the download and `sendDocument` (multipart) go through the HTTP client the bridge has
(`hyper`, pure-Rust TLS, the Tor dialer). The multipart body is written by hand: the bridge only writes it, never reads
one, and for one file with fixed fields, so a crate would bring a parser and a client nobody needs. The boundary is
random and checked not to stand in the content; the file name goes without CR, LF, quotes and control characters,
its non-ASCII kept; a test pins the exact bytes. SHA-256 is `sha2`, in the tree.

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
- **The bytes are not kept.** Before `begun` every file is fetched once and hashed while it streams, then dropped, so
  nothing begins that cannot be had. At the part's turn it is fetched again. One file is in memory at a time, never a
  reply's files together, and nothing of a file is written to the bridge's disk.
- **No file leaves on an older word.** A fetch may take minutes. After it the reply is looked at again, and the file is
  dropped if that look says stop. Where the budget has no look left, the one file is kept and goes with the next
  look at its reply, so a budget of one look a minute still delivers. While a file is kept, its reply has the next
  look first and no other file is fetched or brought; a look that says stop, not found or another machine drops it.
- **What cannot be sent is refused, not held.** A file the DAO does not give (`not_found`), one whose bytes do not match,
  one over the size the messenger takes, one the messenger refuses: `refused` with a short reason (`not found`,
  `not the file named`, `too large`, or the messenger's), and the next part goes. `stopped` and `not_synced` are no refusal: the part waits as a text part does under a stop.
- **Reply mark and caption.** Only the first part of a delivery answers the customer's message. A file goes without a
  caption, under its name.

**A customer's file (F4)**

- **Kinds taken:** `document`, `photo` (the largest size within the limit), `audio`, `voice`, `video`, `video_note`,
  `animation`. A sticker and everything else keeps its word as today. An album is single messages and stays so.
- **The download.** Telegram's address for a file holds the bot token. The host is the configured one, `file_path` is
  taken only without scheme, host, `..` and query, no redirect is followed, and the address is in no log, error text
  or `status`. The size is cut off while reading, whatever Telegram said before. Same proxy setting as every Telegram call.
- **When it is fetched.** At intake the store keeps Telegram's file id, name, mime and size with the waiting message,
  sealed, no bytes. When the event has its turn the bridge fetches the bytes, brings them to the DAO, and stores the
  digest with the message; from then on the event's bytes are fixed. `file_missing` (the hour passed) brings the
  same bytes again, from the same source; if the messenger no longer gives them, the event goes as `gone`.
- **A file without a name** gets one from the message id, as the contract says; a missing mime is
  the one of its kind (`image/jpeg` for a photo, `audio/ogg` for a voice message, `video/mp4` for a video, a video
  note and an animation), else `application/octet-stream`.
- **What cannot be brought** (over the limit, gone at Telegram, refused by the DAO for good): the event goes without
  it, with the word for its kind in `omitted` and the why in `omitted_why` (`too_large`, `gone`, `refused`). The why
  is decided once and stays with the event, so a repeat carries the same bytes. A caption never goes alone: text and
  word go together, also for a sticker or another kind with a caption. The bridge writes nothing to the customer
  about it. A messenger that does not give the file now is asked five times, then it is `gone`.
- **The limit per customer counts files.** A file is one message and one event, so the DAO's limits per customer
  (open events, per minute, per hour, bytes) count it as they count a text. A file is brought only when its event
  has its turn: the customer's next message, and its file, is not tried before the DAO took the one before, and a
  customer resting under `limit` brings nothing. So a customer costs at most one upload beyond what those limits
  let in. File calls go round the customers in turn.
- **Order.** A message whose file is not brought yet holds that customer's later messages, as a message the DAO has not
  taken does.

**Both**

- **Limit to the DAO.** The smaller of 5 MB and `files.max_bytes` of the DAO's `capabilities`, which is what the DAO
  voted for the key (65,536 if nothing was voted). Text and files of one event also stand under the customer's own
  limit: the upload may pass and the event still answer `too_large`; then the event goes again without the file, with
  its word and `too_large`. Telegram gives a bot files up to 20 MB.
- **The operator sees that limit.** `status` and `doctor` say it in one line, for example
  `files up to 64 KB - the DAO can raise it by vote`, and the setup guide names it with 5 MB as the suggestion.
- **Limit to the customer.** A reply's file up to 50 MB at the DAO and at Telegram; the bridge takes 20 MB, as it holds
  one file in memory. Size and `sha256` are both compared: a transfer that broke off is shorter than named.
- **Budget.** File calls are counted on their own, as many a minute as the DAO's `polls_per_min`, saved up like the
  others.
- **A former machine** fetches and brings nothing.

## Tests

- DAO double and Telegram double get the file calls; faults at each step (before the upload, after it and before the
  event, between fetch and send, an answer lost).
- For each rule a test that is seen red with the rule taken out; the kill points of a delivery get the file part too.
- The shared JSON has no example of an action of files alone; the bridge's client gets one of its own.

## Open

1. Whether `photo` should be taken at all: Telegram recompresses it and gives no name.
2. Second bot, the second run with real nodes: `06_bridge_mode.md`.
3. Tests still missing: a false digest or size in the DAO's answer to an upload; the rest after `limit` counted
   from the answer; the size of files asked again after ten minutes; an answer about the size that arrives after
   the key was replaced; `settle --rest` on a reply the bridge stopped meanwhile.
