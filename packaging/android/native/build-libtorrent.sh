#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# libtorrent 2.1.2 with VoltGet's port patches (native/ports/libtorrent), static, for one Android ABI, with the options of
# the Windows and Linux builds: no deprecated functions, no WebTorrent.
#   build-libtorrent.sh <source-dir> <boost-include> <abi> <out-root>
# <source-dir>: the v2.1.2 source with the port's patches applied and deps/try_signal at 105cce5.
# <boost-include>: Boost 1.92.0 headers. <out-root>: where build-openssl.sh installed OpenSSL for the same ABI; it becomes
# VOLTGET_LIBTORRENT_ROOT. Environment: ANDROID_NDK_ROOT, JOBS (default 8), VG_API (default 26).
set -euo pipefail
SRC=$1; B=$2; ABI=$3; OUT=$4; HERE=$(cd "$(dirname "$0")" && pwd)
: "${ANDROID_NDK_ROOT:?}"; API=${VG_API:-26}
mixed() { if command -v cygpath >/dev/null; then cygpath -m "$1"; else realpath -m "$1"; fi; }
SRC=$(mixed "$SRC"); B=$(mixed "$B"); mkdir -p "$OUT"; OUT=$(mixed "$OUT"); HERE=$(mixed "$HERE"); NDK=$(mixed "$ANDROID_NDK_ROOT")
BOOST_CFG=$(mixed "$HERE/../../linux/build/boost")
W="$OUT/build-lt"; rm -rf "$W"
export VG_BOOST_INCLUDE="$B"
cmake -S "$SRC" -B "$W" -G Ninja -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" -DCMAKE_BUILD_TYPE=Release \
  -DANDROID_ABI="$ABI" -DANDROID_PLATFORM="android-$API" -DANDROID_STL=c++_static -DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON \
  -DCMAKE_INSTALL_PREFIX="$OUT" -DBoost_DIR="$BOOST_CFG" -DCMAKE_FIND_ROOT_PATH_MODE_PACKAGE=BOTH \
  -DBUILD_SHARED_LIBS=OFF -Dstatic_runtime=OFF -Dgnutls=OFF -Ddeprecated-functions=OFF -Dwebtorrent=OFF \
  -Dbuild_examples=OFF -Dbuild_tests=OFF -Dbuild_tools=OFF -Dpython-bindings=OFF \
  -DOPENSSL_ROOT_DIR="$OUT" -DOPENSSL_INCLUDE_DIR="$OUT/include" -DOPENSSL_SSL_LIBRARY="$OUT/lib/libssl.a" -DOPENSSL_CRYPTO_LIBRARY="$OUT/lib/libcrypto.a" \
  -DCMAKE_CXX_FLAGS="-DBOOST_DISABLE_CURRENT_LOCATION -ffile-prefix-map=$SRC=libtorrent -ffile-prefix-map=$B=boost -ffile-prefix-map=$OUT/include=openssl"
cmake --build "$W" -j "${JOBS:-8}"
cmake --install "$W"
# Renamed into place whole: a copy that was cut short must not pass for the headers.
if [ ! -d "$OUT/include/boost" ]; then rm -rf "$OUT/include/boost.part"; cp -r "$B/boost" "$OUT/include/boost.part"; mv "$OUT/include/boost.part" "$OUT/include/boost"; fi
rm -rf "$W"
ls -la "$OUT/lib"
