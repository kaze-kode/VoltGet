#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The release programs of a Linux package, from this checkout: the window (VoltGet), the command line (voltget-cli)
# and the browser extension's host (voltget-nm-host), for x86-64 and glibc 2.35, with Zig as C compiler and linker.
#   build-release.sh <target-root>        cargo's output goes to <target-root>/{app,tools}
# Runs on Linux or in Git Bash on Windows. Refuses a dirty checkout (BUILD_ALLOW_DIRTY=1 overrides; About then shows no
# build id). Every path of the build machine is remapped, so none is left in the programs (check-elf.sh checks it).
# Environment: VG_ZIG (the zig program), VG_ZIGBUILD (cargo-zigbuild's folder; may be in PATH already), VG_SYSROOT,
#              VOLTGET_LIBTORRENT_ROOT (build-libtorrent.sh), CARGO_BUILD_JOBS.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); REPO=$(git -C "$HERE" rev-parse --show-toplevel)
: "${VG_ZIG:?}" "${VG_SYSROOT:?}" "${VOLTGET_LIBTORRENT_ROOT:?}"
WIN=0; command -v cygpath >/dev/null && WIN=1
mixed() { if [ $WIN = 1 ]; then cygpath -m "$1"; else realpath -m "$1"; fi; }
ROOT=$(mixed "$1"); REPO=$(mixed "$REPO"); TRIPLE=x86_64-unknown-linux-gnu; FLOOR=2.35
if [ -n "$(git -C "$REPO" status --porcelain --untracked-files=no)" ]; then
  [ "${BUILD_ALLOW_DIRTY:-0}" = 1 ] || { echo "the checkout has uncommitted changes; a release is built from a commit" >&2; exit 2; }
  unset VOLTGET_BUILD_ID
else
  VOLTGET_BUILD_ID=$(git -C "$REPO" rev-parse --short=8 HEAD); export VOLTGET_BUILD_ID
fi
export VG_SYSROOT VOLTGET_LIBTORRENT_ROOT PKG_CONFIG_ALLOW_CROSS=1
VG_SYSROOT=$(mixed "$VG_SYSROOT"); VOLTGET_LIBTORRENT_ROOT=$(mixed "$VOLTGET_LIBTORRENT_ROOT")
if [ $WIN = 1 ]; then PKG_CONFIG="$(mixed "$HERE")/pkg-config.bat"; ZDIR=$(cygpath -u "$(dirname "$(mixed "$VG_ZIG")")"); ZB=${VG_ZIGBUILD:+$(cygpath -u "$VG_ZIGBUILD")}
else PKG_CONFIG="$HERE/pkg-config"; ZDIR=$(dirname "$VG_ZIG"); ZB=${VG_ZIGBUILD:-}; fi
export PKG_CONFIG PATH="$ZDIR${ZB:+:$ZB}:$PATH"
unset CC_x86_64_unknown_linux_gnu CXX_x86_64_unknown_linux_gnu AR_x86_64_unknown_linux_gnu RUSTFLAGS
CARGO_H=$(mixed "${CARGO_HOME:-$HOME/.cargo}"); RUSTUP_H=$(mixed "${RUSTUP_HOME:-$HOME/.rustup}")
remap() { # $1 = target dir: the rustc and C flags that take this machine's paths out, in every spelling they come in
  local us=$'\x1f' f="" c="" p low
  local pairs=("$REPO=." "$CARGO_H=cargo" "$RUSTUP_H=rustup" "$1=target" "$VOLTGET_LIBTORRENT_ROOT=libtorrent" "$VG_SYSROOT=sysroot" "$(dirname "$(mixed "$VG_ZIG")")=zig")
  add() { f+="--remap-path-prefix=$1$us"; c+="-ffile-prefix-map=$1 "; }
  for p in "${pairs[@]}"; do
    add "$p"
    if [ $WIN = 1 ]; then
      low="$(printf %s "${p:0:1}" | tr 'A-Z' 'a-z')${p:1}"; add "$low"
      local w; w="$(cygpath -w "${p%=*}")=${p##*=}"; add "$w"; add "$(printf %s "${w:0:1}" | tr 'A-Z' 'a-z')${w:1}"
    fi
  done
  export CARGO_ENCODED_RUSTFLAGS="${f%"$us"}" CFLAGS_x86_64_unknown_linux_gnu="$c" CXXFLAGS_x86_64_unknown_linux_gnu="$c"
}
echo "commit $(git -C "$REPO" rev-parse HEAD) build id ${VOLTGET_BUILD_ID:-none}"; rustc --version; cargo-zigbuild --version; echo "zig $("$VG_ZIG" version)"
export CARGO_TARGET_DIR="$ROOT/app"; remap "$CARGO_TARGET_DIR"
( cd "$REPO/apps/slint-native" && cargo zigbuild --locked --release --target $TRIPLE.$FLOOR --message-format short --bin VoltGet )
export CARGO_TARGET_DIR="$ROOT/tools"; remap "$CARGO_TARGET_DIR"
( cd "$REPO" && cargo zigbuild --locked --release --target $TRIPLE.$FLOOR --message-format short -p voltget-cli -p voltget-nm-host --bins )
( cd "$REPO" && cargo zigbuild --locked --release --target $TRIPLE.$FLOOR --message-format short -p voltget-update --features installer --bin voltget-install-update )
for f in app/$TRIPLE/release/VoltGet tools/$TRIPLE/release/voltget-cli tools/$TRIPLE/release/voltget-nm-host tools/$TRIPLE/release/voltget-install-update; do sha256sum "$ROOT/$f"; done
