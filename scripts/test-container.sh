#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The container against a real engine, without Telegram and without a DAO: what an image has to be.
# usage: ENGINE=podman|docker scripts/test-container.sh   (after scripts/build-release.sh)
# Everything it makes is called molt-bridge-test-* and removed at the end.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
engine="${ENGINE:-podman}"
name="molt-bridge-test-$$"
work="$(mktemp -d)"
finish() {
  "$engine" rm -f "$name" >/dev/null 2>&1 || true
  "$engine" volume rm "$name-data" "$name-key" >/dev/null 2>&1 || true
  "$engine" rmi -f "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap finish EXIT
fail() { echo "FAILED: $*" >&2; exit 1; }
passed() { echo "ok  $*"; }

case "$(uname -m)" in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; *) fail "no program for $(uname -m)" ;; esac
"$engine" build -q -t "$name" --build-arg "TARGETARCH=$arch" -f Containerfile dist >/dev/null

"$engine" save "$name" -o "$work/image.tar"
mkdir "$work/image" "$work/root"
tar -xf "$work/image.tar" -C "$work/image"
find "$work/image" -type f | while read -r f; do tar -tf "$f" 2>/dev/null || true; done \
  | sed 's#^\./##; s#/$##' | grep -v '^$' | sort -u > "$work/files"
for f in $(cat "$work/files"); do
  case "$f" in
    COPYING|usr|usr/local|usr/local/bin|usr/local/bin/molt-bridge|var|var/lib|var/lib/molt-bridge|var/lib/molt-bridge-key) ;;
    *) fail "the image holds $f" ;;
  esac
done
passed "the image holds the program, its licence and two directories"
"$engine" inspect "$name" | grep -qiE 'token|mrk_|api.?key' && fail "a secret in the image's settings"
passed "no secret in its settings"

# nobody listens there
cat > "$work/config.toml" <<'C'
door = "http://127.0.0.1:9"
telegram = "http://127.0.0.1:9"
tor = "off"
data_dir = "/var/lib/molt-bridge"
key_file = "/var/lib/molt-bridge-key/store.key"
marker_file = "/var/lib/molt-bridge-key/marker"
C
chmod 755 "$work"; chmod 644 "$work/config.toml"
hard=(--read-only --cap-drop=all --security-opt=no-new-privileges --ulimit core=0 --stop-timeout 40
  -v "$work/config.toml:/etc/molt-bridge/config.toml:ro")
volumes=(-v "$name-data:/var/lib/molt-bridge" -v "$name-key:/var/lib/molt-bridge-key")

"$engine" run --rm "${hard[@]}" "${volumes[@]}" "$name" doctor --offline > "$work/doctor" || fail "doctor: $(cat "$work/doctor")"
grep -q "not set up yet" "$work/doctor" || fail "doctor: $(cat "$work/doctor")"
passed "doctor reads config and both volumes"

code=0
printf '42:made-up\nmrk_0123456789abcdef_made-up\n' \
  | "$engine" run --rm -i "${hard[@]}" "${volumes[@]}" "$name" setup > "$work/setup" 2>&1 || code=$?
[ "$code" = 1 ] || fail "setup without Telegram: $code: $(cat "$work/setup")"
passed "setup reaches the network step and stores nothing"

code=0
"$engine" run --name "$name" "${hard[@]}" "${volumes[@]}" "$name" 2> "$work/run" || code=$?
[ "$code" = 2 ] || [ "$code" = 1 ] || fail "run before setup: $code: $(cat "$work/run")"
grep -q "run setup first" "$work/run" || fail "run before setup: $(cat "$work/run")"
passed "run before setup says so"
