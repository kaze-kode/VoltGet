#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The headers and link stubs the cross-build takes from the oldest supported system. Run on Ubuntu 22.04 (amd64) with
# libssl-dev and libfontconfig-dev installed:
#   make-sysroot.sh <out.tar>
# Unpack it, then point VG_SYSROOT at a folder holding include/openssl and lib/{libssl,libcrypto,libfontconfig}.so.
set -euo pipefail
OUT=$(realpath -m "$1"); L=usr/lib/x86_64-linux-gnu
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT; mkdir -p "$W/include" "$W/lib"
cp -rL /usr/include/openssl "$W/include/"; cp -L /usr/include/x86_64-linux-gnu/openssl/* "$W/include/openssl/"
for so in libssl.so.3 libcrypto.so.3 libfontconfig.so.1; do cp -L "/$L/$so" "$W/lib/$so"; cp -L "/$L/$so" "$W/lib/${so%.so.*}.so"; done
tar --owner=0 --group=0 --sort=name -C "$W" -cf "$OUT" include lib
dpkg-query -W libssl-dev libssl3 libfontconfig1 libfontconfig-dev 2>/dev/null || true
