# Bridge mode

Status: BUILT 2026-12-27, not yet released: the description of what runs. What is open: [the rest](../06_bridge_mode_open.md).
The bridge as a machine the DAO names, beside the API key mode, which stays as it is.
The contract is MoltRepublic `docs_archive/consulate/bots_and_customers.md` (`docs/17_bots_and_customers.md` until it landed); the bytes both sides hash and sign are pinned in
`crates/molt-bridge/tests/bridge_vectors_v1.json`, a copy of MoltRepublic's.

## Packages

| | | |
|---|---|---|
| M1 | Machine key, `identity`, ids and signed bytes | built |
| M2 | `export` | built |
| M3 | The DAO's bridge calls behind one trait, a simulated DAO for tests, and the client over HTTP | built; the client is checked against `bridge_calls_v1.json` of MoltRepublic `63a43cf6` |
| M4 | Store for the bridge mode | built, compared with MoltRepublic `01115394` |
| M5 | `switch --check` | built; with `--api-key-file` it asks the DAO |
| M6 | The rounds: the store is brought up to the DAO, what it owes is told, replies are delivered; Telegram as the way in and out | built against the simulated DAO |
| M7 | `run`, `status`, `resolve`, `settle` in the bridge mode, and `switch` | built; a first run against two real nodes, `switch` not among it |

## The end of the API key mode

`switch` leaves the tables and the key of the API key mode as they are. The first `run` in the bridge mode removes them.

- **Record.** The bridge's row has `leftovers` after `switch`, with `kept` once a run found work in the old tables, and
  `old_key`, the id of the API key of that mode. A store set up with `setup --bridge` has neither.
- **`switch`** says in its last line that the backup from before is the way back until the first `run`.
- **The first `run`** asks `bots()` with the new key before it reads Telegram or tells a contact. Only an answer of
  the same DAO that names this machine for this bot counts; until then it waits and says so in the log. Then one
  commit: it checks once more that no message waits, no answer is on its way or uncertain and every customer of the old
  tables is a person of the bridge; it deletes the rows of the API key mode's tables, its rows in `Meta` (bot, bot name,
  API keys, Telegram's cursor and steps seen, export note, notes) and writes the record. If the check fails the
  tables stay, the record says `kept`, `status` shows it, the bridge goes on and tries again at each start.
- **Telegram's mark and the steps seen** are the bridge's since `switch`; the removal does not touch them.
- **Telegram is read only under the DAO's list of this run.** After every start the customers are read to their end
  before the first update is asked for, so whoever the DAO took in while the bridge stood still is known. A machine
  that finds another one named, or its key refused as `invalid_key`, reads no more; a former machine then ends.
- **`status`** shows `old key` with its id, to be revoked in the DAO, and once a run has begun that no backup from
  before the switch may be started: it would read updates and send a second time.
- **The way back.** A backup from before `switch` starts in the old mode as long as the bridge mode has not run.

## Rules

- **The store does not read a messenger's ids.** A connector hands over steps with the context as text and the ids of events
  already made; the store keeps the mark of how far the messenger was read, the steps seen and what waits for an admission
  in the bridge's own records. The switch takes the mark and the steps seen over once. The records of the API key mode stay
  as they are.
- **The key and the messenger's credential** stand sealed in the bridge's row. A new store begins in the bridge mode
  with both; the switch takes the bot token over and is given the key.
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

## Rounds

- **One round** looks at the bot's row and the customers (every 30 seconds), tells what the store owes, then carries
  every reply one step on: it begins it, sends its next part, or ends it. A round that moved something is followed at
  once by the next.
- **The calls go out in fixed turns**, one ring for each of the DAO's two budgets. Looks and reports: a report of
  what left, a look at a reply under way, the first look at a reply the list named. Lists and tells: a page of the
  list of replies, an admission, a contact, a batch of messages (at most 32 events). A kind gives up its turn only
  when it has nothing, and the turn stays where it was from round to round; within a kind the next one comes behind
  the one served last. So with one call a round every kind that has work moves on within as many rounds as its ring
  has kinds. A redemption the members have not decided is asked about again after 2 seconds, then 4, up to every 30.
- **Nothing is read from the messenger and nothing sent** before it has said that the credential is this bot's, and
  nothing is read before the DAO's customers were read to their end once: until then an unknown chat may be a customer.
- **Lists** (customers, replies) are read on in the next round when the calls run out; the order of their pages is the
  DAO's. A customer row the store does not take leaves the others of its page untouched. A reply the list named
  waits until its look comes, and leaves that queue only when the DAO answered the look, or when the list was read to
  its end without naming it again, in whatever state.
- **The look at bot and customers** comes every 30 seconds, and more rarely where it would take more than a quarter
  of the calls that come in.
- **An imported customer** comes without a chat. The store keeps the row and knows the chat with the first message
  from it.
- **The look before a part** is the DAO's word of that moment: `GET /v1/bridge/actions/{id}` and the part are one step,
  and no part leaves on an older answer.
- **Budgets.** The DAO names calls a minute for lists and tells, and for looks and reports. A quarter of a minute's
  count may be saved up and three quarters come in over a minute, counted at each call, so no minute, wherever it
  begins, sees more than the count. A bridge that starts has nothing saved and counts by what the DAO named last,
  which the store keeps, so starting again and again brings no call more; before the DAO ever named its count, 30 a
  minute are assumed. A count of none for lists is taken as one a minute: else a new count would never be heard.
- **A reply that does not move** (held, waiting for seats, in doubt, stopped, unknown at this node) is looked at again
  after 2 seconds, then 4, up to every 30. Other customers go on meanwhile.
- **A view without its beginning** (`begun` and `parts` null under the stop `seats`, with or without results) says the
  node has not heard the beginning yet: nothing is taken from it and it is asked again.
- **A reply of more than 63 parts** never begins: a `begun` cannot name more. Its end is reported `cancelled`.
- **A batch of events the DAO refuses** is sent again one event a call, so the one it does not take is found; that one
  rests for 30 seconds and is named in the log by its id, and the next customer has the turn.
- **An answer that does not read** (or a word not known) lets what was asked about rest: 30 seconds, twice as long each
  time, an hour at most, until it reads again. The round goes on; a second one ends it, and so does a fault of the door
  itself (5xx).
- **Events of a customer** rest after `limit` and `held` until the time named, an hour at most, after any other word
  that leaves them for 30 seconds; what the list of customers calls held waits as long as the list says so. A hold that
  is lifted or shortened ends that rest with the next look at the customers. A customer who rests takes none of the 32
  places of a batch.
- **What the messenger says of a part** is one of four: accepted with its id, refused for good (the customer left: the
  reply ends `customer_left` in the same commit; else the next part goes), surely not sent (nothing more goes out
  before the wait it names is over, counted from its answer), or in doubt. Only the first part is shown as a reply to
  the customer's message.
- **A stop** lets the call under way end, a part included, and makes no further one: no look and no part after a
  file was fetched, no upload after a download, and of a download's two calls not the second.
- **The DAO out of reach or refusing the bridge as a whole** ends the round; the next comes after 1 second, doubling
  to 60, and not before a wait the DAO named. It begins with the look at the bot's row. Nothing is dropped.
- **Another DAO at the door** ends the service.
- **A machine the DAO no longer names** for the bot sends no part, begins nothing and tells nothing but the reports
  of what it did, whatever its own store says of a reply. It learns it with the look before each part, where the
  action names the bot's machine of that moment (another key, or none: no part), and with the look at the bot's row.
  A key that is shown no bot any more (`no_bridge`, or the bot is not in its list) is the same case.
- **A new machine brings a new API key.** The DAO refuses a new machine key under the old API key, and the old key is
  to be revoked. A bridge moved with its own backup keeps its machine key and needs neither. A former machine is
  heard only on a reply it began or went on with. A report the DAO refuses with `not_your_bot` or `machine` stops that
  reply as `not_heard` for the operator, whose `settle` deletes it; with `invalid_key` the bridge ends with one line, its key was revoked.
- **A reply an earlier machine called ended** (`uncertain` with no part in doubt) is no leave to send, begin or end.
  With a delivery here it stops as `said_ended`, also where its first `begun` was refused as `uncertain`, and `settle`
  reports `cancelled` as for every stopped reply. With no delivery here, begun or not, nothing is kept: `status` shows it
  with its customer while the DAO's lists of this run name it, it is looked at once, and `settle` has the running bridge
  tell one `cancelled` at once and says what the DAO answered. A word that did not get through is given again by hand.
  That one call is the operator's and stands outside the bridge's count of calls. A machine the DAO no longer names is
  shown none and ends none.
  Whether later replies of that customer wait is the DAO's to say (`earlier`).
- **`switch`** runs with the bridge stopped and asks for the bot's new API key. A key with the id of the one of the
  API key mode is refused: the bot's key is one of its own. With it the DAO has to name this machine and this account
  for the bot, and the customers have to be the same on both sides, blocked ones too: nobody the store does not
  know, nobody missing, nobody blocked on one side only. `switch` and `switch --check --api-key-file` ask that with one function, the check also while the bridge runs;
  the refusal names how many differ, and the ids of those only the DAO has. The list compared is the one taken over,
  and the commit compares it once more. The chats the store knows go to the customers the DAO names, in that commit,
  and each is told to the DAO as a contact. What the check refuses in the store, `switch` refuses with the same words
  before it asks for the key: a paused storage, a decision that waits, and messages or answers not finished, with
  their count. What the commit would not take of the DAO's rows (a generation 0, a context id that is not the
  customer's) the check refuses as well.
- **A report over the socket** (`doctor`, `switch --check`) is given up when its asker goes: it may hold a key.
- **A view without the beginning** (`parts` null under `seats`) is no leave: no part and no end follows it.
- **A name longer than 1,024 bytes** is cut at a character, and a username that cannot be one (longer than 64 bytes,
  or with `@` in front) is left out: in a contact, at the switch and in the export. Nobody is refused for it.
- **`setup --bridge`** that was cut off after it wrote the store is ended by running it again.
- **`doctor`** in the bridge mode checks the store, the messenger and the DAO: that it speaks the protocol, is the
  same DAO, and names this machine for the bot.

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
  context id, invitation, code hash, `gen` and update id, so a repeated update gives the same.
- **A code the list does not name** may belong to an invitation newer than the list, so the start waits, in the bridge's
  record and in the same commit as the offset, for a list asked for after it came: code, chat, name and username, no text.
  That list decides: a pending redemption, or nothing. At most 256 wait, one per sender (the newest); with more the oldest
  goes and `status` counts it. Waiting starts bring one look at the bot's row forward, out of the
  polls: at most a quarter of them, and one in 10 seconds. The person hears nothing either way. What they write before
  the code proved valid is not kept.
- **A blocked customer's message** may come after the block was lifted and before the bridge knows, so it waits the same
  way for one list of customers begun after it: at most 10 messages or 64 KiB of one customer, 64 messages of all, the
  oldest goes. A list that names the customer active lets all of them in, in their order, as events of the new
  generation, also an older list: the DAO judges each event. Only a list begun after a message drops it, in that commit,
  and `status` counts it. No look is brought forward for them. Strangers and ended customers get nothing kept.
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
- **`gen` of a redemption** is 1 for a chat not known, else the last generation plus 1. `wrong_gen` names the one to use next;
  the row then gets it with a new operation id, in one commit. `admitted` names the `generation` that holds. `op_reused` ends the
  row, counted: the next `/start` has another id.
- **After a change of machine** the first part without a result, of a delivery another machine began, stands among the results as
  `uncertain`, without a text. It is never sent from here unasked; the operator resolves it or the old machine's report does.
  Such a doubt is the door's word, not this machine's, and the store marks it so. It ends without the operator only when
  this store itself told the result of the part before it, and a view asked for later names this machine, has no stop and
  no part in doubt, and names exactly that part next: then nobody had leave to send it, and it is a part never touched,
  with every check of one. The first part of a reply, and a part behind a result somebody else told, wait for the operator.
  A doubt of this machine's own send, and one in a record from before the mark, only its operator ends. An older version
  does not know the mark and drops it when it writes the record: the doubt is then an own one.
- **After the loss of the store** under the same machine key the DAO sees no change. So a delivery that has begun there and is not
  known here gets its first part without a result reported as `uncertain`, and is not sent.
  Which part that is the node says: a result the lost store told seconds before, which that node does not hold yet, puts the
  doubt one part too early, and the part behind it may leave twice. A result the operator gives a second time counts as told here
  too, though the lost store sent the part behind it. Nothing but the door's comparison with enough seats bounds either.
- **Results count by content:** `accepted` wins over everything, a refusal settles a doubt.
- **A stop hinders sending, never the storing of what is told.** The DAO stores a `begun` that is in time by its own clock
  under any stop, and every answer to a report names the stop of now.
- **`begun` refused:** `conflict`, an end, and a lasting stop from a node that still refuses with it delete the row, as nothing
  was sent; a conflict is counted for the operator.
  `earlier` leaves it: an earlier reply is still open at that node, so the bridge asks again. `uncertain` stops it as `said_ended`.
  Any other refusal leaves it too.
  While a `begun` waits, no other of that customer begins, as a later one ends an earlier one for good.
- **A stop that never goes away** (`generation_over`, `displaced`) ends a reply whose `begun` is stored: after the results still
  to be told the bridge reports `cancelled`, or `customer_left` if the customer left. A part under way gets its result first;
  an uncertain part stays uncertain at the DAO. Once heard, such a stop is kept: no part leaves after it, whatever a node that
  is behind says later. It ends a reply taken over from another machine too. A node that does not hold the `begun` yet ends nothing.
- **A part leaves only what enough seats hold** (MoltRepublic `docs_archive/consulate/bots_and_customers.md`).
  Under the stop `seats` nothing is sent and the bridge asks for the action again; `status` shows the reply as waiting for
  seats. Without leave for the first part by `until` the reply never leaves: the bridge reports `cancelled`. Results count
  whenever they come. If the `begun` that counts at the DAO is not the one on this disk, the bridge neither sends nor ends:
  the reply stops as `contradicts` for the operator. The named machine goes on from another machine's `begun` once no part
  is in doubt.
- **A word the bridge does not know** (state, stop, result) is never leave to send and never "stored": it asks again. An answer
  it cannot read may have counted.
- **A later report the DAO refuses for good** is neither dropped silently nor sent for ever. The delivery keeps it with the DAO's
  word and stops: nothing more of it is sent or reported. `status` names the reply and the word, and an operator command ends it by
  reporting `cancelled`: else the DAO would hold every later reply. `contradicts`, two different `begun`, stops it as well.
  Other customers go on; later replies to this one wait until then, or until the DAO itself says the action has ended. An action
  the DAO calls ended is done with: the row goes at once, with a log line.
  What a part came to and is not told yet is told first: the row keeps only those reports, sends and ends nothing, holds no
  later reply back, and goes once they are told or refused. `not_found`, `not_begun` and `part_before` are asked again for an hour.
- **A `begun` that was stored once** and now meets `stopped` never deletes the row, as something may have been sent; it follows the
  hour below.
- **A node that is behind.** The operator may point the bridge at another member's node, which can miss the last minutes. So a
  delivery keeps all its reports until its end is stored. `not_begun` sends them again from `begun` on, `part_before` from that part on,
  byte for byte. `not_found`, to `begun` too, is asked again. Only when a node that otherwise answers has said such a word for
  an hour, counted anew after a start, does `not_found` delete the row and do the other two stop the delivery.
- **An end:** `cancelled` and `customer_left` also over an uncertain part, `done` only with a result for every part.
- **Beginning the bridge mode** needs an API key mode without unfinished work. What that mode leaves in its tables stays
  until the first run removes it.
- **An action that exists at the DAO with other parts** than this store would cut is not sent: it needs the operator.
