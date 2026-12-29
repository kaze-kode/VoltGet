#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Release check of the ELF programs a Linux package ships. Run on Linux (binutils):
#   check-elf.sh [--glibc 2.35] [--needed-file <allowed sonames>] <file-or-folder>...
# Every ELF file found has to be:
#   - x86-64, position independent (ET_DYN with a PT_INTERP, or a shared object);
#   - full RELRO (PT_GNU_RELRO and BIND_NOW) and a non-executable stack (PT_GNU_STACK without E);
#   - without RPATH/RUNPATH, or with one made of $ORIGIN entries only (never a build path, never relative);
#   - without text relocations;
#   - linked to no GLIBC_ symbol version above the floor (default 2.35);
#   - linked only to the libraries the allow-list names, when one is given;
#   - free of build-machine paths (drive letters, /home/<user>, a cargo registry or rustup path).
# Prints one line per file and per finding; exit 1 when anything failed.
# Files named in CHECK_ELF_THIRD_PARTY (a regex on the path) are other projects' builds shipped unchanged:
# for them the hardening lines and their own makers' paths are reported as "note", not "FAIL" (their glibc floor is
# still checked).
set -euo pipefail
FLOOR=2.35; NEEDED_FILE=""; TP=${CHECK_ELF_THIRD_PARTY:-}
while [ $# -gt 0 ]; do case "$1" in
  --glibc) FLOOR=$2; shift 2;;
  --needed-file) NEEDED_FILE=$2; shift 2;;
  *) break;;
esac; done
[ $# -gt 0 ] || { echo "usage: check-elf.sh [--glibc X.Y] [--needed-file F] <file-or-folder>..." >&2; exit 2; }
bad=0; n=0
ver_gt() { [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -1)" = "$1" ] && [ "$1" != "$2" ]; }
check() {
  local f=$1 tp=0 fails=() notes=()
  [ -n "$TP" ] && [[ "$f" =~ $TP ]] && tp=1
  local hdr ph dyn
  hdr=$(readelf -hW "$f" 2>/dev/null) || return 0
  ph=$(readelf -lW "$f" 2>/dev/null); dyn=$(readelf -dW "$f" 2>/dev/null || true)
  n=$((n+1))
  hard() { if [ $tp = 1 ]; then notes+=("$1"); else fails+=("$1"); fi; }
  grep -q 'Machine:.*X86-64' <<<"$hdr" || fails+=("not x86-64")
  local static=0; grep -q 'There is no dynamic section' <<<"$dyn" && static=1
  if grep -q 'Type:.*EXEC' <<<"$hdr"; then
    if [ $static = 1 ]; then notes+=("static, not position independent"); else hard "not position independent (ET_EXEC)"; fi
  fi
  if [ $static = 0 ]; then
    grep -q 'GNU_RELRO' <<<"$ph" || hard "no RELRO"
    grep -Eq '\((BIND_NOW)\)|FLAGS.*BIND_NOW|FLAGS_1.*NOW' <<<"$dyn" || hard "RELRO is partial (no BIND_NOW)"
    grep -q 'TEXTREL' <<<"$dyn" && hard "text relocations"
  fi
  local stack; stack=$(grep 'GNU_STACK' <<<"$ph" || true)
  if [ -z "$stack" ]; then hard "no PT_GNU_STACK (stack executable by default)"
  elif grep -Eq 'RWE' <<<"$stack"; then fails+=("executable stack"); fi
  local rp; rp=$(grep -E '\((RPATH|RUNPATH)\)' <<<"$dyn" | sed -E 's/.*\[(.*)\].*/\1/' || true)
  if [ -n "$rp" ]; then
    local IFS=:; for p in $rp; do case "$p" in '$ORIGIN'|'$ORIGIN/'*) ;; *) fails+=("search path '$p'");; esac; done; unset IFS
  fi
  local top; top=$(readelf -VW "$f" 2>/dev/null | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -Vu | tail -1 || true)
  if [ -n "$top" ] && ver_gt "$top" "$FLOOR"; then fails+=("needs glibc $top (floor $FLOOR)"); fi
  local needed; needed=$(grep '(NEEDED)' <<<"$dyn" | sed -E 's/.*\[(.*)\].*/\1/' | sort | tr '\n' ' ' || true)
  if [ -n "$NEEDED_FILE" ] && [ $tp = 0 ]; then
    for so in $needed; do grep -qxF "$so" "$NEEDED_FILE" || fails+=("links $so, which the allow-list does not name"); done
  fi
  # Every such path found in a string, whatever text stands around it; /home/me/ is the example in VoltGet's own messages.
  local paths; paths=$(strings -n 6 "$f" | grep -oE '(^|[^A-Za-z])[A-Za-z]:[\\/](Users|VoltGet|src|build|a|b)[\\/].{0,60}|/home/[a-z_][a-z0-9_-]*/.{0,60}|/Users/[A-Za-z].{0,60}|\.cargo[\\/]registry.{0,60}|\.rustup[\\/]toolchains.{0,60}|/root/\..{0,60}' | grep -v '^/home/me/' | head -3 || true)
  [ -n "$paths" ] && hard "build-machine path: $(head -1 <<<"$paths" | cut -c1-120)"
  local state=ok; [ ${#fails[@]} -gt 0 ] && { state=FAIL; bad=$((bad+1)); }
  printf '%-4s %s  glibc<=%s  needed: %s\n' "$state" "$f" "${top:-none}" "${needed:-none}"
  local x; for x in "${fails[@]+"${fails[@]}"}"; do echo "       FAIL: $x"; done
  for x in "${notes[@]+"${notes[@]}"}"; do echo "       note: $x"; done
}
for a in "$@"; do
  [ -e "$a" ] || { echo "there is no $a" >&2; exit 2; }
  if [ -d "$a" ]; then
    while IFS= read -r -d '' f; do
      [ "$(head -c 4 "$f" | od -An -c | tr -d ' ')" = '177ELF' ] && check "$f"
    done < <(find "$a" -type f -print0 | sort -z)
  else check "$a"; fi
done
echo "checked $n ELF file(s), $bad failed"
[ $n -gt 0 ] && [ $bad = 0 ]
