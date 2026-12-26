#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The same commit gives the same bytes, wherever checkout, cargo and rustup lie.
# usage: scripts/build-release.sh [target triple]
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
sysroot="$(rustc --print sysroot)"
remap=(
  "--remap-path-prefix=$PWD=/build"
  "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}/registry/src=/cargo"
  "--remap-path-prefix=$sysroot=/rust"
)
# takes the place of any RUSTFLAGS of the caller
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${remap[*]}")"
export CARGO_ENCODED_RUSTFLAGS

cargo build --release --locked -p molt-bridge --target-dir target ${1:+--target "$1"}
cd "target/${1:+$1/}release"
sha256sum molt-bridge | tee molt-bridge.sha256
