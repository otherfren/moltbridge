# Load runs of stage 1.1

Status: RECORDED 26 December 2026. 10 GB per instance is still open, see the [roadmap](../03_roadmap.md).

How to run it and all other sizes: [Load runs](../development.md#load-runs).

## 1 GB of closed messages

`MOLT_LOAD_MB=1024 MOLT_LOAD_CLOSED=1`, sources of `5a341e7`, release profile, glibc. Passed in 2 h 43 min on a shared machine, load 20 to 29.

**The disk was not waited for:** `fsync` and `fdatasync` did nothing in this run. With them it would have taken an
estimated 5 to 8 hours. File sizes and memory hold; at 5 MB both ways gave 2.95 and 2.97 as file / payload.
Times that write are too good, the commit above all.

| Phase | Payload | File | File / payload |
|---|---|---|---|
| filled | 1,073,750,943 | 2,927,403,008 | 2.73, at most 4.40 on the way |
| closed messages deleted | 297,038,677 | 2,932,121,600 | 9.87 |
| refilled | 1,073,803,562 | 2,936,020,992 | 2.73 |

The file does not shrink after deletion; the room is used again.

| | Time |
|---|---|
| Open | 0.4 ms |
| Open after a kill | 170 ms |
| Open with a new index | 105 s |
| `status` | 208 ms |
| Submit round, 50 unfinished | 931 ms |
| Answer round | 6 ms |
| Commit | 13 ms, without `fsync` |

| | Peak memory |
|---|---|
| Filling | 27 MB |
| Running | 35 MB |
| Making the index | 446 MB |

## What it says

- With closed messages, everyday work stays small: 35 MB, and `status` in 0.2 s.
- Making the index is the expensive step. It holds a reference for every message that got a request id, so memory grows with
  the history: 67 MB at 100 MB, 446 MB at 1 GB. It happens at the first start after an upgrade from a version without the index.

## Open

- 10 GB, with open or with closed messages. In proportion, making the index would take several GB of memory; nobody has measured it.
- 1 GB of closed messages with a real `fsync`.
