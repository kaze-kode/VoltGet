#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The engine for Android: crates/voltget-android as libvoltget.so for each ABI, put where Gradle takes it from.
#
#   ANDROID_NDK_HOME=<ndk 27.2.12479018> LT_ROOT=<native libraries> packaging/android/build-native.sh [abi…]
#
# LT_ROOT holds <abi>/{lib,include}, made by native/build-openssl.sh and native/build-libtorrent.sh. Runs on Linux,
# macOS and Git Bash on Windows. `x86` is for the QA build alone (-PVOLTGET_QA_X86=true, API 25: an emulator on a PC
# without hardware virtualization); it is in no APK that is given to anyone. CARGO_TARGET_DIR may point anywhere; nothing of this machine's paths stays in the
# libraries (checked below), and their pages are aligned to 16 KB (checked below).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
: "${ANDROID_NDK_HOME:?}" "${LT_ROOT:?}"
API=26
ABIS=("$@"); [ ${#ABIS[@]} -gt 0 ] || ABIS=(arm64-v8a x86_64)
grep -q '^Pkg.Revision *= *27\.2\.12479018' "$ANDROID_NDK_HOME/source.properties" || { echo "NDK 27.2.12479018 is the one VoltGet is built with" >&2; exit 1; }

case "$(uname -s)" in
  MINGW*|MSYS*) HOST=windows-x86_64; W=.cmd; E=.exe; native() { cygpath -m "$1"; } ;;
  Darwin) HOST=darwin-x86_64; W=; E=; native() { echo "$1"; } ;;
  *) HOST=linux-x86_64; W=; E=; native() { echo "$1"; } ;;
esac
NDK="$(native "$ANDROID_NDK_HOME")"; LT="$(native "$LT_ROOT")"
BIN="$NDK/toolchains/llvm/prebuilt/$HOST/bin"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$(native "$PWD/target-android")}"
REPO="$(native "$PWD")"; CARGO="$(native "${CARGO_HOME:-$HOME/.cargo}")"; RUSTUP="$(native "${RUSTUP_HOME:-$HOME/.rustup}")"

# Both spellings of every path: cargo hands rustc the system's own, clang gets whichever a build script made.
US=$'\x1f'; RUST=""; C=""
remap() {
  local p="$1" b="${1//\//\\}"
  RUST+="--remap-path-prefix=$p=$2$US"; C+="-ffile-prefix-map=$p=$2 "
  [ "$b" = "$p" ] || { RUST+="--remap-path-prefix=$b=$2$US"; C+="-ffile-prefix-map=$b=$2 "; }
}
remap "$CARGO" cargo; remap "$RUSTUP" rustup; remap "$CARGO_TARGET_DIR" build; remap "$NDK" ndk; remap "$LT" lt; remap "$REPO" .
RUST+="-Clink-arg=-Wl,-z,max-page-size=16384${US}-Clink-arg=-Wl,-z,common-page-size=16384${US}-Clink-arg=-Wl,--build-id=sha1"
# A symbol nothing defines is an error here, not on the first device that loads the library.
RUST+="${US}-Clink-arg=-Wl,-z,defs"
export CFLAGS="$C" CXXFLAGS="$C"
# The symbol table stays for Gradle, which takes it out of the APK and keeps it beside the bundle for crash reports.
export CARGO_PROFILE_RELEASE_STRIP=debuginfo CARGO_INCREMENTAL=0

for abi in "${ABIS[@]}"; do
  API=26
  case "$abi" in
    arm64-v8a) target=aarch64-linux-android ;;
    x86_64) target=x86_64-linux-android ;;
    x86) target=i686-linux-android; API=25 ;;
    *) echo "unknown ABI $abi" >&2; exit 1 ;;
  esac
  t=${target//-/_}; T=${t^^}
  # 64-bit counters are calls into compiler-rt on 32-bit x86, and rustc does not link that by itself.
  EXTRA=""; [ "$abi" = x86 ] && EXTRA="${US}-Clink-arg=$(echo "$NDK/toolchains/llvm/prebuilt/$HOST"/lib/clang/*/lib/linux/libclang_rt.builtins-i686-android.a)"
  export CARGO_ENCODED_RUSTFLAGS="$RUST$EXTRA"
  export "CC_$t=$BIN/$target$API-clang$W" "CXX_$t=$BIN/$target$API-clang++$W" "AR_$t=$BIN/llvm-ar$E" \
    "CARGO_TARGET_${T}_LINKER=$BIN/$target$API-clang$W" "VOLTGET_LIBTORRENT_ROOT_$t=$LT/$abi"
  cargo build --locked --release -p voltget-android --target "$target" ${CARGO_ARGS:-}
  so="$CARGO_TARGET_DIR/$target/release/libvoltget.so"

  # Every segment on a 16 KB page, or the app does not start on a device that has them.
  if "$BIN/llvm-readelf$E" -lW "$so" | awk '$1 == "LOAD" && $NF != "0x4000" { bad = 1 } END { exit !bad }'; then echo "$abi: a segment is not aligned to 16 KB" >&2; exit 1; fi
  # Only what every Android has; a library of its own would have to be in the APK.
  if extra=$("$BIN/llvm-readelf$E" -d "$so" | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' | grep -vxE 'lib(c|m|dl|log|android)\.so'); then echo "$abi: needs $extra" >&2; exit 1; fi
  # Nothing is exported but the door.
  if other=$("$BIN/llvm-nm$E" -D --defined-only "$so" | awk '{print $NF}' | grep -vE '^(Java_com_voltget_|JNI_OnLoad$)'); then echo "$abi: also exports:" $(head -5 <<<"$other") >&2; exit 1; fi
  for p in "$CARGO" "$RUSTUP" "$REPO" "$CARGO_TARGET_DIR" "$LT" "$NDK"; do
    for s in "$p" "${p//\//\\}"; do if grep -aqF "$s" "$so"; then echo "$abi: the path $s of this machine is in the library" >&2; exit 1; fi; done
  done
  mkdir -p "apps/android/app/src/main/jniLibs/$abi"
  cp "$so" "apps/android/app/src/main/jniLibs/$abi/libvoltget.so"
  echo "$abi: $(stat -c %s "$so" 2>/dev/null || stat -f %z "$so") bytes"
done
