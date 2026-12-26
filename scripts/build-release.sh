#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The static programs of a release, packed, under dist/. The same commit gives the same bytes,
# wherever checkout, cargo and rustup lie. dist/ is also the context of the Containerfile.
set -euo pipefail

unset CDPATH
from="$PWD"
cd -P "$(dirname "${BASH_SOURCE[0]}")/.."
# first of all: whatever fails below, no old release is left to be taken for the new one
rm -rf dist
out=target/molt-bridge-dist
rm -rf "$out" target/{x86_64,aarch64}-unknown-linux-musl/release/molt-bridge
fail() { echo "build-release: $*" >&2; exit 2; }
[ $# -eq 0 ] || fail "takes no arguments"

# what else could change the programs or the archives
for v in $(compgen -e); do
  case "$v" in
    CARGO_HOME|CARGO_BUILD_JOBS|CARGO_NET_*|CARGO_HTTP_*|CARGO_TERM_*) ;;
    CARGO*|RUSTC*|RUSTFLAGS|RUSTUP_TOOLCHAIN|ICU4X_*|TAR_OPTIONS|GZIP) unset "$v" ;;
  esac
done
export LC_ALL=C TZ=UTC
# empty or 0 also overrides cargo's config
export RUSTC_WRAPPER="" RUSTC_WORKSPACE_WRAPPER="" CARGO_INCREMENTAL=0

# cargo hands its home on as it is named, so name it by its real path
CARGO_HOME="$(cd "$from" && mkdir -p "${CARGO_HOME:=$HOME/.cargo}" && cd "$CARGO_HOME" && pwd -P)"
export CARGO_HOME

# cargo also reads the config of its home and of every directory above, and merges it into ours
dir="$PWD"
while [ "$dir" != / ]; do
  dir="$(dirname "$dir")"
  configs+=("${dir%/}/.cargo/config.toml" "${dir%/}/.cargo/config")
done
for f in "${configs[@]}" "$CARGO_HOME/config.toml" "$CARGO_HOME/config"; do
  if [ -e "$f" ] && grep -qE '^[[:space:]]*\[*[[:space:]]*["'"'"']?(profile|env|patch|paths|include|unstable)\b' "$f"; then
    fail "$f can change the programs: move it away or build elsewhere"
  fi
done

# before an override for the directory
RUSTUP_TOOLCHAIN="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
export RUSTUP_TOOLCHAIN
version="$(rustc -V)"
[[ "$version" == "rustc $RUSTUP_TOOLCHAIN "* ]] || fail "needs rustc $RUSTUP_TOOLCHAIN, found $version"
sysroot="$(rustc --print sysroot)"
export RUSTC="$sysroot/bin/rustc"

remap=(
  "--remap-path-prefix=$PWD=/build"
  "--remap-path-prefix=$CARGO_HOME/registry/src=/cargo"
  "--remap-path-prefix=$sysroot=/rust"
)
# replaces the rustflags of cargo's config
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${remap[*]}")"
export CARGO_ENCODED_RUSTFLAGS
cargo build --release --locked -p molt-bridge --target-dir target \
  --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl

SOURCE_DATE_EPOCH="$(git log -1 --pretty=%ct)"
# owner and mode a new named volume takes over
mkdir -p "$out/state/molt-bridge" "$out/state/molt-bridge-key"
chmod 700 "$out"/state/*
for arch in x86_64:amd64 aarch64:arm64; do
  target="${arch%:*}" image="${arch#*:}"
  install -D -m 755 "target/$target-unknown-linux-musl/release/molt-bridge" "$out/$image/molt-bridge"
  tar --format=gnu --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" --mode=a+rX,u+w,go-w \
    -cf - -C "$out/$image" molt-bridge -C "$PWD" COPYING \
    -C "$PWD/scripts" molt-bridge.example.toml molt-bridge.service molt-bridge.container molt-bridge.compose.yaml \
    | gzip -9n > "$out/molt-bridge-linux-$target.tar.gz"
done
install -m 644 COPYING "$out/"
(cd "$out" && sha256sum -- *.tar.gz amd64/molt-bridge arm64/molt-bridge > SHA256SUMS)
mv "$out" dist
cat dist/SHA256SUMS
