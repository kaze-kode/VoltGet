#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Stage everything a Linux package holds, from release builds and this checkout, into one folder that
# packaging/linux/build-package.sh turns into the .deb and the .tar.gz.
#   stage.sh --gui <VoltGet ELF> --cli <voltget-cli ELF> --host <voltget-nm-host ELF> \
#            --updater <voltget-install-update ELF> \
#            --media-cache <verified Linux helper cache> --out <stage dir>
# Runs on the build machine (Linux, or Git Bash on Windows with node in PATH). Reads only committed files of
# this checkout (git ls-files), so an untracked or ignored file never ends up in a package. Never downloads:
# the helper cache is laid out and verified first by `node scripts/fetch-helpers.mjs --platform linux`.
# Refuses a dirty checkout unless STAGE_ALLOW_DIRTY=1 (the label then says so).
set -euo pipefail
GUI=""; CLI=""; HOST=""; UPDATER=""; CACHE=""; OUT=""
while [ $# -gt 0 ]; do case "$1" in
  --gui) GUI=$2; shift 2;; --cli) CLI=$2; shift 2;; --host) HOST=$2; shift 2;; --updater) UPDATER=$2; shift 2;;
  --media-cache) CACHE=$2; shift 2;; --out) OUT=$2; shift 2;;
  *) echo "unknown argument $1" >&2; exit 2;;
esac; done
for v in CLI HOST UPDATER CACHE OUT; do [ -n "${!v}" ] || { echo "--${v,,} is required" >&2; exit 2; }; done
REPO=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
cd "$REPO"
if [ -n "$(git status --porcelain --untracked-files=no)" ] && [ "${STAGE_ALLOW_DIRTY:-0}" != 1 ]; then
  echo "the checkout has uncommitted changes; packages are built from a commit" >&2; exit 2
fi
rm -rf "$OUT"; mkdir -p "$OUT/bin" "$OUT/icons" "$OUT/extension"
[ -n "$GUI" ] && cp "$GUI" "$OUT/bin/voltget"
cp "$CLI" "$OUT/bin/voltget-cli"; cp "$HOST" "$OUT/bin/voltget-nm-host"; cp "$UPDATER" "$OUT/bin/voltget-install-update"
# The extension as committed, plus its icons, which are generated from the brand pack (scripts/make-icons.js
# names the placements; the Windows installer stages them the same way: apps/installer/scripts/build-setup.mjs).
git ls-files -z -- extensions/browser | while IFS= read -r -d '' f; do
  mkdir -p "$OUT/extension/$(dirname "${f#extensions/browser/}")"; cp "$f" "$OUT/extension/${f#extensions/browser/}"
done
grep -oE "\['[^']+',[[:space:]]*'extensions/browser/icons/[^']+'\]" scripts/make-icons.js |
  sed -E "s/\['([^']+)',[[:space:]]*'extensions\/browser\/icons\/([^']+)'\]/\1 \2/" |
  while read -r from to; do
    git ls-files --error-unmatch "assets/brand/$from" >/dev/null
    mkdir -p "$OUT/extension/icons"; cp "assets/brand/$from" "$OUT/extension/icons/$to"
  done
node -e '
  const fs = require("fs"), path = require("path"), d = process.argv[1]
  const m = JSON.parse(fs.readFileSync(path.join(d, "manifest.json"), "utf8"))
  const refs = [...Object.values(m.icons ?? {}), ...Object.values(m.action?.default_icon ?? {})]
  for (const r of refs) if (!fs.existsSync(path.join(d, r))) { console.error("extension names " + r + ", which is not staged"); process.exit(1) }
' "$OUT/extension"
# The media helpers: pinned Linux builds, licences, notice and manifest (fails on any hash mismatch).
node scripts/stage-media.mjs --platform linux --cache "$CACHE" --out "$OUT"
for n in 16 24 32 48 64 128 256 512; do cp "assets/brand/icon-$n.png" "$OUT/icons/"; done
cp assets/brand/voltget-app-icon.svg "$OUT/icons/"
tr -d '\r' < apps/slint-native/legal/linux/THIRD-PARTY-NOTICES.txt > "$OUT/THIRD-PARTY-NOTICES.txt"
tr -d '\r' < packaging/linux/README-LINUX.txt > "$OUT/README-LINUX.txt"
tr -d '\r' < packaging/linux/CHANGELOG-LINUX.txt > "$OUT/CHANGELOG-LINUX.txt"
mkdir -p "$OUT/packaging"; git ls-files -z -- packaging/linux | while IFS= read -r -d '' f; do cp "$f" "$OUT/packaging/"; done
{ echo "commit $(git rev-parse HEAD)"; echo "dirty $(git status --porcelain --untracked-files=no | wc -l)"
  ( cd "$OUT" && sha256sum bin/* ); } > "$OUT/STAGE-PROVENANCE.txt"
cat "$OUT/STAGE-PROVENANCE.txt"
