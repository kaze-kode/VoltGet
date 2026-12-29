#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The packages for the public under the final name, com.voltget.android: three APKs and the bundle, signed with the
# owner's release key. Stops without that key, and with the machine's debug key.
#   packaging/android/release.sh <new folder>
# From the environment only, never from the command line: VOLTGET_KEYSTORE (an absolute path; D:/... on Windows),
# VOLTGET_KEYSTORE_PASSWORD, VOLTGET_KEY_ALIAS, VOLTGET_KEY_PASSWORD. Also ANDROID_HOME and JAVA_HOME.
# Before it: the engine libraries of this very source (packaging/android/build-native.sh arm64-v8a x86_64).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
O=${1:?folder}; [ ! -e "$O" ] || { echo "$O exists" >&2; exit 2; }
for v in VOLTGET_KEYSTORE VOLTGET_KEYSTORE_PASSWORD VOLTGET_KEY_ALIAS VOLTGET_KEY_PASSWORD; do
  [ -n "${!v:-}" ] || { echo "$v is not set: the owner's release key is needed" >&2; exit 4; }
done
[ -f "$VOLTGET_KEYSTORE" ] || { echo "no file at VOLTGET_KEYSTORE" >&2; exit 4; }
case "$(basename "$VOLTGET_KEYSTORE") $VOLTGET_KEY_ALIAS" in *debug*) echo "a debug key never signs a public package" >&2; exit 4;; esac
for a in arm64-v8a x86_64; do [ -f "apps/android/app/src/main/jniLibs/$a/libvoltget.so" ] || { echo "no engine for $a: run build-native.sh" >&2; exit 6; }; done
[ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "uncommitted changes" >&2; exit 7; }
SIGNER=$(ls -d "${ANDROID_HOME:?}"/build-tools/*/lib/apksigner.jar | sort -V | tail -1)
mkdir -p "$O"; O=$(cd "$O" && pwd); git rev-parse HEAD > "$O/commit.txt"; cd apps/android
./gradlew --no-daemon :app:clean
./gradlew --no-daemon :app:testDebugUnitTest :app:lintRelease :app:assembleRelease -PVOLTGET_SPLIT_ABIS=true
# An unsigned APK is named app-<abi>-release-unsigned.apk, so the copy stops on one.
cp app/build/outputs/apk/release/app-{arm64-v8a,x86_64,universal}-release.apk "$O"
cp app/build/outputs/mapping/release/mapping.txt "$O/mapping-release.txt"
# For a store, which updates it itself: without the permission to install packages.
./gradlew --no-daemon :app:bundleRelease -PVOLTGET_STORE=true
cp app/build/outputs/bundle/release/app-release.aab "$O"
for f in "$O"/*.apk; do
  P=$("${JAVA_HOME:?}/bin/java" -jar "$SIGNER" verify --print-certs "$f"); echo "$(basename "$f"): $(grep -m1 'certificate DN' <<<"$P")"
  ! grep -q 'CN=Android Debug' <<<"$P" || { echo "signed with a debug key" >&2; exit 5; }
done
cd "$O"; sha256sum -- * > SHA256SUMS; cat SHA256SUMS
