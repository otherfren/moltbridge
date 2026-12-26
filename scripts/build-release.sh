#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The same commit gives the same bytes, wherever checkout, cargo and rustup lie.
# usage: scripts/build-release.sh [target triple]
set -euo pipefail

[ $# -le 1 ] || { echo "usage: scripts/build-release.sh [target triple]" >&2; exit 2; }
unset CDPATH CARGO_BUILD_TARGET CARGO_INCREMENTAL
for v in $(compgen -e CARGO_PROFILE_RELEASE_); do unset "$v"; done
# cargo hands its home on as it is named, so name it by its real path
mkdir -p "${CARGO_HOME:=$HOME/.cargo}"
CARGO_HOME="$(cd "$CARGO_HOME" && pwd -P)"
export CARGO_HOME
cd -P "$(dirname "${BASH_SOURCE[0]}")/.."
sysroot="$(rustc --print sysroot)"
remap=(
  "--remap-path-prefix=$PWD=/build"
  "--remap-path-prefix=$CARGO_HOME/registry/src=/cargo"
  "--remap-path-prefix=$sysroot=/rust"
)
# replaces RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS and the rustflags of cargo's config
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${remap[*]}")"
export CARGO_ENCODED_RUSTFLAGS

out="target/${1:+$1/}release"
# a build.target in cargo's config puts the program elsewhere: fail, do not sum an old one
rm -f "$out/molt-bridge" "$out/molt-bridge.sha256"
cargo build --release --locked -p molt-bridge --target-dir target ${1:+--target "$1"}
cd "$out"
sha256sum molt-bridge | tee molt-bridge.sha256
