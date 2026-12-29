#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# OpenSSL 3.6.5, static, for Android: libtorrent's only use of it (trackers over HTTPS, protocol encryption, hashes).
#   build-openssl.sh <openssl-3.6.5 source dir> <abi: arm64-v8a|x86_64, or x86 for the QA build> <out root>
# Environment: ANDROID_NDK_ROOT (r27 or later), API (default 26), JOBS (default 8), MAKE (default make).
# Runs on Linux and in Git Bash on Windows. The source is built in a copy, so one tree serves every ABI.
set -euo pipefail
SRC=$1; ABI=$2; OUT=$3; HERE=$(cd "$(dirname "$0")" && pwd)
: "${ANDROID_NDK_ROOT:?}"; API=${API:-26}; JOBS=${JOBS:-8}
case $ABI in arm64-v8a) T=android-arm64;; x86_64) T=android-x86_64;; x86) T=android-x86;; *) echo "unknown ABI $ABI" >&2; exit 2;; esac
MAKE=${MAKE:-$(command -v make || command -v mingw32-make)}
case $(uname -s) in MINGW*|MSYS*|CYGWIN*) ANDROID_NDK_ROOT=$(cygpath -u "$ANDROID_NDK_ROOT"); H=windows-x86_64; SH="SHELL=$(cygpath -m /usr/bin/sh.exe)";; *) H=linux-x86_64; SH=SHELL=/bin/sh;; esac
export ANDROID_NDK_ROOT PATH="$ANDROID_NDK_ROOT/toolchains/llvm/prebuilt/$H/bin:$PATH"
W=$OUT/build-openssl; rm -rf "$W"; mkdir -p "$W" "$OUT/include" "$OUT/lib"; cp -r "$SRC/." "$W/"; cd "$W"
# Git for Windows' perl lacks core modules the build loads. The stand-ins go where the build already looks (".",
# util/perl): a PERL5LIB with a drive letter does not survive a native make.
if [ "$H" = windows-x86_64 ]; then cp -r "$HERE/perl/." .; cp -r "$HERE/perl/." util/perl/; export PERL5LIB=util/perl; fi
# No file names compiled in (they name the build machine's folders); none of the old protocols, engines or modules.
perl ./Configure $T -D__ANDROID_API__=$API no-shared no-tests no-apps no-docs no-engine no-module no-legacy no-dso no-ui-console \
  no-ssl3 no-tls1 no-tls1_1 no-dtls1 no-comp -DOPENSSL_NO_FILENAMES -fvisibility=hidden -fPIC --prefix=/openssl --openssldir=/nonexistent
# Git Bash would turn these folders into paths of its own installation.
export MSYS2_ARG_CONV_EXCL='-DOPENSSLDIR=;-DENGINESDIR=;-DMODULESDIR='
"$MAKE" "$SH" -j "$JOBS" build_libs
grep -aq 'OPENSSLDIR: "/nonexistent"' libcrypto.a || { echo "OpenSSL would read its settings from another folder than /nonexistent" >&2; exit 1; }
cp libssl.a libcrypto.a "$OUT/lib/"; cp -r include/openssl "$OUT/include/"; rm -f "$OUT"/include/openssl/*.in
ls -la "$OUT/lib"
