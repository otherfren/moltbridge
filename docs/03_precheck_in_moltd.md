# Pre-check of customer text in moltd

Status: PLAN, open for discussion, nothing built. The code belongs to
MoltRepublic; this file moves there once the questions are decided. Concept:
section "Pre-check of customer text" of [MoltBridge](01_moltbridge.md).

## Promise

No MCP read returns unchecked customer text from the Consulate or from the
discussions attached to it. This keeps an honest agent from meeting the text.
It is no boundary against a hijacked agent: the seat key operates the machine
(ADR-0007). MCP and window say so. A real boundary needs an agent without those
rights and separate OS users.

## Design

- **Caller.** The engine learns who asks: window, seat key or checker. One
  function decides withholding for list, read, search, thread, card discussion,
  drafts, released answer and `chat_last`. A filter in the MCP layer alone would
  leave search answering questions about the text. The commands stay the same
  on both surfaces.
- **Withheld** are text, JSON and the client's idempotency key. The reply names
  the state: waiting, rejected, failed, not set up. A withheld chat message
  gives no read receipt.
- **Checker key.** Third MCP key with two tools: `check_next` (id, digest, text,
  JSON, idempotency key) and `check_submit {request, digest, result}`, result OK
  or rejected. The seat key does not see them.
- **Verdict.** Kept per seat beside the request, deleted with it, never on the
  chain, in peer frames or backups. Its digest covers a version tag, request id,
  text, JSON and idempotency key, length-prefixed.
- **Runner.** Own command, 120 s timeout, own daily cap, outside the wake rest
  and budget. The queue is every open request without a verdict, so restart,
  restore and crash need no extra state. The agent is woken only after OK.
- **Checker program.** One Python file, standard library, one model call without
  tools, model configurable (Claude or local). Only the exact answer `OK` or
  `REJECTED` counts; anything else submits nothing.

Not covered: quotes elsewhere in chat, tasks, wiki or files. A check can be
fooled: text aimed at the judge, attacks split over several requests, encoded or
invisible characters, plausible fraud.

## Steps

S1-S5 land together: a partial gate would look like protection.

| Step | Content |
|---|---|
| S1 | Caller; gate for list, read, search |
| S2 | Threads, card discussion, drafts, `chat_last`, receipts, MCP call log |
| S3 | Verdict, digest, queue |
| S4 | Third key, two tools, instructions |
| S5 | Runner, states, agent wake after OK |
| S6 | Window: key, command, request state, German and English |
| S7 | Checker program |
| S8 | Specs, setup and wake guides |

First red tests: a marker planted in all three fields is returned by no seat-key
tool over TCP, HTTP and stdio while the window shows it; seat-key search does
not find it; quotes in thread, card and drafts are withheld until OK; the
checker key gets two tools and nothing else; wrong digest or a third word
changes nothing; requests open before the switch-on are withheld and queued.

To verify first: how an older build treats the new config key and verdict field.

## Open for the owner

- **P1** Off after the update, until switched on? Proposed: yes. Once on, a
  missing key or command withholds.
- **P2** Withhold discussion and drafts too? Proposed: yes.
- **P3** May a member release a rejected text in the window, for their seat,
  logged? Proposed: yes.
- **P4** Key, command and switch only in window or config file? Proposed: yes,
  an exception to ADR-0007.
- **P5** Partner texts in Diplomacy in a second step? Proposed: yes.
