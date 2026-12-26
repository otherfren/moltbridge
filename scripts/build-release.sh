#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The static programs of a release, packed, under dist/. The same commit gives the same bytes,
# wherever checkout, cargo and rustup lie. dist/ is also the context of the Containerfile.
set -euo pipefail

[ $# -eq 0 ] || { echo "usage: scripts/build-release.sh" >&2; exit 2; }
unset CDPATH CARGO_BUILD_TARGET CARGO_INCREMENTAL
for v in $(compgen -e CARGO_PROFILE_RELEASE_); do unset "$v"; done
# cargo hands its home on as it is named, so name it by its real path
mkdir -p "${CARGO_HOME:=$HOME/.cargo}"
CARGO_HOME="$(cd "$CARGO_HOME" && pwd -P)"
export CARGO_HOME
cd -P "$(dirname "${BASH_SOURCE[0]}")/.."
export LC_ALL=C TZ=UTC
SOURCE_DATE_EPOCH="$(git log -1 --pretty=%ct)"
export SOURCE_DATE_EPOCH
sysroot="$(rustc --print sysroot)"
remap=(
  "--remap-path-prefix=$PWD=/build"
  "--remap-path-prefix=$CARGO_HOME/registry/src=/cargo"
  "--remap-path-prefix=$sysroot=/rust"
)
# replaces RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS and the rustflags of cargo's config
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${remap[*]}")"
export CARGO_ENCODED_RUSTFLAGS

rm -rf dist target/*-unknown-linux-musl/release/molt-bridge
cargo build --release --locked -p molt-bridge --target-dir target \
  --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl

# owner and mode a new named volume takes over
mkdir -p dist/state/molt-bridge dist/state/molt-bridge-key
chmod 700 dist/state/*
for arch in x86_64:amd64 aarch64:arm64; do
  target="${arch%:*}" image="${arch#*:}"
  install -D -m 755 "target/$target-unknown-linux-musl/release/molt-bridge" "dist/$image/molt-bridge"
  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" --mode=a+rX,u+w,go-w \
    -cf - -C "dist/$image" molt-bridge -C "$PWD" COPYING \
    -C "$PWD/scripts" molt-bridge.example.toml molt-bridge.service molt-bridge.container molt-bridge.compose.yaml \
    | gzip -9n > "dist/molt-bridge-linux-$target.tar.gz"
done
cp COPYING dist/
cd dist
sha256sum -- *.tar.gz amd64/molt-bridge arm64/molt-bridge | tee SHA256SUMS
