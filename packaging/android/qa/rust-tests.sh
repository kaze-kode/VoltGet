#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The engine's own Rust tests, built for Android and run on a device or emulator (Android's kernel, libc and file
# system), for what the desktop runs cannot show of Android.
#
#   ANDROID_NDK_HOME=<ndk> LT_ROOT=<native libraries> packaging/android/qa/rust-tests.sh <adb serial> <abi> <spec>... [-- <filter and test flags>]
#
# A spec is <package>:<test target>, with `lib` for the unit tests: voltget-core:traffic_accounting voltget-app-api:lib.
# What comes after `--` goes to every test program (a name filter, --ignored, --test-threads=1 ...).
# Each program runs in a folder of its own under /data/local/tmp/vgt with HOME and TMPDIR there. Exit: 0 when every
# program passed. OUT=<folder> keeps each program's whole output. Same settings as build-native.sh, except that nothing is stripped or checked for paths.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../../.."
export MSYS_NO_PATHCONV=1
: "${ANDROID_NDK_HOME:?}" "${LT_ROOT:?}"
ADB="${ADB:-adb}"; S="$1"; abi="$2"; shift 2
SPECS=(); while [ $# -gt 0 ] && [ "$1" != -- ]; do SPECS+=("$1"); shift; done; [ "${1:-}" = -- ] && shift; ARGS=("$@")
case "$(uname -s)" in
  MINGW*|MSYS*) HOST=windows-x86_64; W=.cmd; E=.exe; native() { cygpath -m "$1"; } ;;
  Darwin) HOST=darwin-x86_64; W=; E=; native() { echo "$1"; } ;;
  *) HOST=linux-x86_64; W=; E=; native() { echo "$1"; } ;;
esac
API=26
case "$abi" in
  arm64-v8a) target=aarch64-linux-android ;;
  x86_64) target=x86_64-linux-android ;;
  *) echo "arm64-v8a or x86_64" >&2; exit 2 ;;
esac
NDK="$(native "$ANDROID_NDK_HOME")"; LT="$(native "$LT_ROOT")"; BIN="$NDK/toolchains/llvm/prebuilt/$HOST/bin"
t=${target//-/_}; T=${t^^}
export "CC_$t=$BIN/$target$API-clang$W" "CXX_$t=$BIN/$target$API-clang++$W" "AR_$t=$BIN/llvm-ar$E" \
  "CARGO_TARGET_${T}_LINKER=$BIN/$target$API-clang$W" "VOLTGET_LIBTORRENT_ROOT_$t=$LT/$abi" CARGO_INCREMENTAL=0
export CARGO_ENCODED_RUSTFLAGS="-Clink-arg=-Wl,-z,max-page-size=16384"

sel=(); for s in "${SPECS[@]}"; do p=${s%%:*}; k=${s#*:}; if [ "$k" = lib ]; then sel+=(-p "$p" --lib); else sel+=(-p "$p" --test "$k"); fi; done
# The test programs cargo made, one JSON line each.
exes=$(cargo test --locked --no-run --target "$target" ${CARGO_ARGS:-} --message-format=json "${sel[@]}" \
  | python -c "
import json,sys
for l in sys.stdin:
    try: m=json.loads(l)
    except ValueError: continue
    if m.get('reason')=='compiler-artifact' and m.get('profile',{}).get('test') and m.get('executable'): print(m['target']['name']+'|'+m['executable'])")
[ -n "$exes" ] || { echo "no test program was built" >&2; exit 1; }
D=/data/local/tmp/vgt; "$ADB" -s "$S" shell "rm -rf $D; mkdir -p $D" ; rc=0
LOG="${OUT:-$(mktemp -d)}"; mkdir -p "$LOG"; echo "whole output in $LOG"
while IFS='|' read -r name exe; do
  # adb reads its standard input: from /dev/null, or it would eat the rest of this list.
  exe=${exe%$'\r'}
  "$ADB" -s "$S" push "$exe" "$D/$name/$name" >/dev/null < /dev/null || { echo "== $name: could not be copied ($exe)"; rc=1; continue; }
  echo "== $name $(date +%T)"
  q=""; for a in "${ARGS[@]}"; do q+=" '$a'"; done
  "$ADB" -s "$S" shell "cd $D/$name && mkdir -p t && chmod 755 $name && HOME=$D/$name TMPDIR=$D/$name/t RUST_BACKTRACE=1 ./$name$q; echo \"exit \$?\"" < /dev/null | tr -d '\r' | tee "$LOG/$name.txt" | grep -E '^test |^test result|panicked|^exit ' || true
  grep -q '^exit 0$' "$LOG/$name.txt" || rc=1
done <<< "$exes"
exit $rc
