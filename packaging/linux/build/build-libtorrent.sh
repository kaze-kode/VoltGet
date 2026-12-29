#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# libtorrent 2.1.2 with VoltGet's port patches (native/ports/libtorrent), static, for Linux x86-64 and glibc 2.35.
# The options are those of native/ports/libtorrent with the manifest's features (none): no deprecated functions, no
# WebTorrent. OpenSSL is the system's 3.x, linked from the sysroot's stubs and never shipped.
#   build-libtorrent.sh <source-dir> <work-dir> <out-root>      <out-root> becomes VOLTGET_LIBTORRENT_ROOT
# <source-dir>: the v2.1.2 source with the port's patches applied and deps/try_signal at 105cce5 (README.md says how).
# Environment: VG_ZIG (the zig program), VG_SYSROOT (make-sysroot.sh), VG_BOOST_INCLUDE (Boost 1.92.0 headers),
#              JOBS (default 4).
set -euo pipefail
SRC=$1; W=$2; OUT=$3; HERE=$(cd "$(dirname "$0")" && pwd)
: "${VG_ZIG:?}" "${VG_SYSROOT:?}" "${VG_BOOST_INCLUDE:?}"
mixed() { if command -v cygpath >/dev/null; then cygpath -m "$1"; else realpath -m "$1"; fi; }
SRC=$(mixed "$SRC"); W=$(mixed "$W"); OUT=$(mixed "$OUT"); HERE=$(mixed "$HERE")
S=$(mixed "$VG_SYSROOT"); B=$(mixed "$VG_BOOST_INCLUDE"); Z=$(mixed "$VG_ZIG")
rm -rf "$W/build" "$W/wrap"; mkdir -p "$W/wrap"
if command -v cygpath >/dev/null; then
  VG_EXT=.bat; for t in ar ranlib; do printf '@"%s" %s %%*\r\n' "$(cygpath -w "$Z")" $t > "$W/wrap/zig-$t.bat"; done
else
  VG_EXT=; for t in ar ranlib; do printf '#!/bin/sh\nexec "%s" %s "$@"\n' "$Z" $t > "$W/wrap/zig-$t"; chmod +x "$W/wrap/zig-$t"; done
fi
export VG_ZIG="$Z" VG_WRAP="$W/wrap" VG_EXT VG_BOOST_INCLUDE="$B"
cmake -S "$SRC" -B "$W/build" -G Ninja -DCMAKE_TOOLCHAIN_FILE="$HERE/zig-linux.cmake" -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="$OUT" -DCMAKE_PREFIX_PATH="$HERE/boost" -DBoost_DIR="$HERE/boost" \
  -DBUILD_SHARED_LIBS=OFF -Dstatic_runtime=OFF -Dgnutls=OFF -Ddeprecated-functions=OFF -Dwebtorrent=OFF \
  -Dbuild_examples=OFF -Dbuild_tests=OFF -Dbuild_tools=OFF -Dpython-bindings=OFF \
  -DOPENSSL_ROOT_DIR="$S" -DOPENSSL_INCLUDE_DIR="$S/include" -DOPENSSL_SSL_LIBRARY="$S/lib/libssl.so" -DOPENSSL_CRYPTO_LIBRARY="$S/lib/libcrypto.so" \
  -DCMAKE_CXX_FLAGS="-DBOOST_DISABLE_CURRENT_LOCATION -ffile-prefix-map=$SRC=libtorrent -ffile-prefix-map=$B=boost -ffile-prefix-map=$S/include=openssl"
cmake --build "$W/build" -j "${JOBS:-4}"
cmake --install "$W/build"
mkdir -p "$OUT/include" "$OUT/lib"
cp -r "$B/boost" "$OUT/include/"; cp -r "$S/include/openssl" "$OUT/include/"; cp "$S/lib/libssl.so" "$S/lib/libcrypto.so" "$OUT/lib/"
ls -la "$OUT/lib"
