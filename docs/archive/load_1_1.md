# Load runs of stage 1.1

Status: RECORDED 26 December 2026. 10 GB per instance is still open, see the [roadmap](../03_roadmap.md).

How to run it and all other sizes: [Load runs](../development.md#load-runs).

## 1 GB of closed messages

Before the index was made in portions, see [below](#making-the-index-before-and-after). `MOLT_LOAD_MB=1024 MOLT_LOAD_CLOSED=1`, sources of `5a341e7`, release profile, glibc. Passed in 2 h 43 min on a shared machine, load 20 to 29.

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
- Making the index was the expensive step. It held a reference for every message that got a request id, so memory grew with
  the history: 67 MB at 100 MB, 446 MB at 1 GB. It happens at the first start after an upgrade from a version without the index.

## Making the index, before and after

One store for all runs: 1,200,000 closed messages, half of them answered, 1,100,756,287 bytes of payload, a file of 2.3 GB.
More and smaller rows than above, so more memory before. With `fsync`, release profile, glibc, load 10 to 43.

| | Runs | Peak memory | Time | CPU, user |
|---|---|---|---|---|
| `9f83b87`, all references in memory | 4 | 945 to 1007 MB | 94, 128, 142, 152 s | 24 to 28 s |
| References written in portions | 5 | 30 to 33 MB | 118, 138, 210, 238, 333 s | 28 to 33 s |

Every run made the same index, byte for byte once opened. The time is mostly waiting for the shared disk and varied more
between runs than between programs; whether portions are slower on a quiet disk is not known. The CPU time of the first run of `9f83b87` is
left out, as it filled the store too.

To repeat: `MOLT_LOAD_DIR=/a/directory cargo test --locked --release -p molt-bridge --lib -- --ignored --nocapture storage_rebuild`
fills the directory once and makes the index anew on every call.

## Open

- 10 GB, with open or with closed messages.
- Memory for making the index still grows with messages that wait, with those of the last hour, with failed answers, and with the edits of one single message.
- 1 GB of closed messages with a real `fsync`.
