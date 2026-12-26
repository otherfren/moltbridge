# MoltBridge in a container

For Linux on x86_64 and ARM64, with Podman or Docker. Steps 1 and 2 of [the setup guide](../setup_telegram.md),
the bot and the DAO, are the same.

**Not tried with an engine yet.** What was tried: [Platforms](../development.md#platforms).

## 1. Build the image

```sh
scripts/build-release.sh &&
ENGINE=podman scripts/test-container.sh &&
podman build -t molt-bridge -f Containerfile dist
```

The test needs neither Telegram nor a DAO and removes what it made. With Docker `ENGINE=docker` and `docker build`: the two do
not see each other's images.

It holds the static program, its licence and two empty directories: no shell, no secret. Never put token, key or
config into the image or into `-e`.

## 2. Config

`~/.config/molt-bridge/config.toml`, from `scripts/molt-bridge.example.toml`. Leave the paths as they are and fill in door,
Tor and limits as in [step 3](../setup_telegram.md#3-install). The file needs mode 0644, as it is read by the user 65532 of the container.
It holds no secret.

| Volume | Holds | Backup |
|---|---|---|
| `molt-bridge` | store, socket, locks | with `backup`, not by copying |
| `molt-bridge-key` | key and marker | the key once, by hand, elsewhere. The marker never |

Do not snapshot both at once: restored together, they hide that the state is old. Keep them on a local disk. On NFS
`setup` and `backup` fail.

## 3. Set up and start

### Podman, without root

```sh
podman run --rm -it --network=pasta:-T,4050,-T,9050 --read-only --read-only-tmpfs=false \
  --cap-drop=all --security-opt=no-new-privileges \
  -v ~/.config/molt-bridge/config.toml:/etc/molt-bridge/config.toml:ro \
  -v molt-bridge:/var/lib/molt-bridge -v molt-bridge-key:/var/lib/molt-bridge-key molt-bridge setup
mkdir -p ~/.config/containers/systemd
cp scripts/molt-bridge.container ~/.config/containers/systemd/
systemctl --user daemon-reload
systemctl --user start molt-bridge
sudo loginctl enable-linger "$USER"   # else it ends when you log out
```

4050 and 9050 are the ports of the DAO's door and of Tor on this machine. Only these two are passed on. If yours differ,
change them here, in `molt-bridge.container` and in the config.

### Docker

```sh
cp scripts/molt-bridge.compose.yaml ~/.config/molt-bridge/compose.yaml   # beside config.toml
cd ~/.config/molt-bridge &&
docker compose run --rm molt-bridge setup &&
docker compose up -d
```

It shares the network of the host, because door and Tor listen on its loopback only. So the container reaches every local
port of the machine.

## 4. Commands

```sh
podman exec molt-bridge molt-bridge status
```

All commands of [Operation](../operation.md) work like this while it runs. `backup` needs it stopped, and a place for the file:
the `run` line of step 3 with `-v /absolute/DIR:/backup` before `molt-bridge` and `backup /backup/FILE` in place of `setup`. With Docker:

```sh
docker compose run --rm -v /absolute/DIR:/backup molt-bridge backup /backup/FILE
```

`DIR` must be writable for the container's user: `podman unshare chown 65532:65532 DIR`, with Docker `sudo chown 65532:65532 DIR`.

## What differs from the service

- **Stopping** may take 25 seconds, so both files allow 40. With `podman stop -t` or `docker stop -t` never go below:
  a kill during a send leaves a part you have to resolve by hand.
- **A stop in the very first moment**, before the program can listen for it, is lost: the engine then waits those 40 seconds and kills it.
  Nothing has been opened by then.
- **Exit code 2** means you have to change something first. Podman's service then stays down; Docker tries 5 times and gives up.
  Read the log.
- **No health check that restarts.** Telegram or the DAO being away does not end the bridge, and a restart does not help.
- **No `IPAddressDeny`.** The service file lets the program reach this machine only. Nothing does so here.
- **The key as a Podman secret** needs `uid=65532,gid=65532,mode=0400`, else the bridge refuses it, and `marker_file` in the
  key volume. `setup` making the key in the volume is simpler.
- **Upgrade**: back up, build the new image, `systemctl --user restart molt-bridge` or `docker compose up -d`. The volumes stay.
  To go back, tag the older image `molt-bridge` again.
