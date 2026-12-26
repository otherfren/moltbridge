# Release of stage 1.1

Status: PREPARED, not published. The version number, the build and the publication are the owner's.

## Release notes

| New | |
|---|---|
| `doctor` | checks config, paths, permissions, store, limits, bot and DAO, without sending a message |
| `backup`, `restore`, `restore --verify` | one file, checked before it counts as complete |
| `invites`, `revoke-invite` | lists open invitations by a public id and ends one |
| Protection of customers' text | `setup`, `status` and `invite` say whether this node withholds unchecked text |
| Storage limits | a warning first, then a pause of intake; all else goes on and nothing accepted is lost |
| Opening and `status` | no longer read every message |
| Service file | stays down as `failed` after 5 starts in 10 minutes, instead of restarting for ever |

**Before you upgrade**

- Beside MoltRepublic up to v0.2.1 `invite` is refused, as that node cannot say whether it withholds unchecked text, and
  `doctor` ends with 2. Customers already in go on. `invite --unproven` makes one invitation all the same.
- The first start reads the whole store once. At 1 GB on a busy machine that took 10 to 26 seconds with open
  messages, and 2 to 6 minutes with closed ones. The log says every 5 seconds how far it is.
- A normal start no longer checks every page for damage. `backup` does.
- Install the new service file too.

Steps: [Upgrading](operation.md#upgrading). To go back, install the older program: it opens the same store.

## Rehearsed on one machine, without root and without Telegram

| | How | Result |
|---|---|---|
| Same bytes | `scripts/build-release.sh` in two directories, each with its own cargo home | the same checksum |
| The release program itself | all 72 tests of `operator`, with `BRIDGE` naming it | passed, the next two among them |
| Service file | `the_service_outlasts_an_outage_and_stays_down_on_damage`, under `systemctl --user` | passed; the parts only root can do are not covered |
| Upgrade, going back, upgrade again, with a kill | `an_older_program_and_back`, release build of `f603ff0` | passed |
| [The setup guide](setup_telegram.md), steps 3 to 5, then `backup` and `restore --verify` | its commands in a namespace of `bwrap`, with a made-up Telegram and DAO | passed. Not covered: steps 1 and 2, `useradd`, the owner of the two directories, `sudo -u`, `systemctl enable` as root, the prompt of `setup` (read from stdin), Tor |
| Real nodes | all eight tests of [Real nodes](development.md#real-nodes) | passed, see [Recorded runs](development.md#recorded-runs) |

| Away | Shown | Backlog and recovery |
|---|---|---|
| Tor | `wait bot_check: telegram: ... Tor proxy unreachable, next try in ...`, log `bot_not_checked` | tried again by itself; Telegram keeps updates for 24 hours. `tor_away_is_named_and_tried_again` |
| Telegram and DAO | one `wait` line each | nothing ends, nothing is restarted; goes on by itself. `it_starts_without_telegram_and_door_and_goes_on_once_they_are_there` |
| DAO paused, a member away | `wait submit` | messages wait here and are submitted after the pause. `a_bridge_lives_with_a_real_dao` |
| Model of the check | `protection on, but the checker gave no answer the last time: texts wait` | the text stays withheld at the DAO and passes once the model is back. `a_model_that_is_down_lets_nothing_through` |
| Disk full | log `disk_full` | waits for room, then starts again by itself; tried by hand on a 200 MB filesystem |

## Left for the owner

1. A test bot of its own at @BotFather and a test DAO: invitation, message, vote, answer, edit, block, key renewal over
   the real Telegram. Nothing here has spoken to Telegram.
2. An installation as root on a fresh Linux by [the setup guide](setup_telegram.md), with the service file as it is.
3. `scripts/check-advisories.sh` with a fresh database on the day of the release.
4. Version number, build, checksums, signature and publication.

```sh
scripts/build-release.sh      # dist/: the programs for x86_64 and ARM64, packed, and SHA256SUMS
(cd dist && sha256sum -c SHA256SUMS)
```

The same commit gives the same bytes wherever the checkout and cargo's home lie. The programs are static and linked by the
toolchain of `rust-toolchain.toml`, without this machine's C compiler or libc; more in [Platforms](development.md#platforms). A plain `cargo build` writes the path of
cargo's home into the program. Tried on one machine only.
