#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Sign a Linux release folder's SHA256SUMS with the publisher's OpenPGP key, and check the result.
#   sign-release.sh <release-dir> <key fingerprint>       makes SHA256SUMS.asc (detached, ASCII-armoured)
#   sign-release.sh --verify <release-dir> <public key>   verifies SHA256SUMS.asc with that key alone, then every hash
# The key must already be in the signer's keyring (GNUPGHOME). Nothing here makes, imports or exports a secret key,
# and nothing names a signer: the fingerprint is the owner's input.
# What a user does is the --verify half (README-LINUX.txt, "Checking a download"): a matching SHA-256 alone says
# the file is the one listed, not who listed it; the signature over SHA256SUMS says that.
set -euo pipefail
if [ "${1:-}" = --verify ]; then
  DIR=$2; KEY=$3
  G=$(mktemp -d); trap 'rm -rf "$G"' EXIT; chmod 700 "$G"
  gpg --homedir "$G" --batch --quiet --import "$KEY"
  gpg --homedir "$G" --batch --status-fd 1 --verify "$DIR/SHA256SUMS.asc" "$DIR/SHA256SUMS" | grep -E '^\[GNUPG:\] (VALIDSIG|GOODSIG|BADSIG|ERRSIG|EXPKEYSIG|REVKEYSIG)'
  gpg --homedir "$G" --batch --status-fd 1 --verify "$DIR/SHA256SUMS.asc" "$DIR/SHA256SUMS" 2>/dev/null | grep -q '^\[GNUPG:\] VALIDSIG' || { echo "signature NOT valid" >&2; exit 1; }
  ( cd "$DIR" && sha256sum -c SHA256SUMS )
  exit 0
fi
DIR=$1; FPR=$2
case "$FPR" in *[!0-9A-Fa-f]*|'') echo "give the key's full fingerprint" >&2; exit 2;; esac
[ ${#FPR} -ge 40 ] || { echo "give the key's full fingerprint (40 hex digits)" >&2; exit 2; }
rm -f "$DIR/SHA256SUMS.asc"
gpg --batch --yes --local-user "$FPR!" --armor --detach-sign --output "$DIR/SHA256SUMS.asc" "$DIR/SHA256SUMS"
gpg --batch --verify "$DIR/SHA256SUMS.asc" "$DIR/SHA256SUMS"
