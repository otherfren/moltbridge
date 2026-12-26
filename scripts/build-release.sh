#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The static programs of a release, packed, under dist/. The same commit gives the same bytes,
# wherever checkout, cargo and rustup lie. dist/ is also the context of the Containerfile.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export LC_ALL=C TZ=UTC
SOURCE_DATE_EPOCH="$(git log -1 --pretty=%ct)"
export SOURCE_DATE_EPOCH
sysroot="$(rustc --print sysroot)"
remap=(
  "--remap-path-prefix=$PWD=/build"
  "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src=/cargo"
  "--remap-path-prefix=$sysroot=/rust"
)
# takes the place of any RUSTFLAGS of the caller
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${remap[*]}")"
export CARGO_ENCODED_RUSTFLAGS

cargo build --release --locked -p molt-bridge --target-dir target \
  --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl

rm -rf dist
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
