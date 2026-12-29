#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Where a finished download lands on Android's shared storage when its name is in the way (B-37, B-33).
#
#   packaging/android/qa/publish-conflict.sh <adb serial> <package> [origin host as the device sees it]
#
# Needs root (the emulator's `adb root`), the test server on 47407 (process-death.sh says how to start it), the app
# and its test app installed. Three cases, each a whole download of long.bin:
#   free     nothing at the name: the file takes long.bin.
#   file     a person's file at long.bin: the download takes another name (the one its address gives, or a
#            numbered one); the person's file is unchanged.
#   stale    a media store entry for long.bin with no file under it (the file removed below the media store, as a
#            crash or another tool can leave it): the download is whole under the name it reports. long.bin when the
#            file system lets the name go; a numbered name only with the engine's "refused a name that nothing else
#            uses" lines saying why, twice for that name (each name is tried twice). Never its own part file as the
#            reason (B-37).
# In every case the finished file has the origin's SHA-256 and is where the engine's record says.
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; P="$2"; O="${3:-10.0.2.2}"; F=/sdcard/Download/VoltGet; LOWER=/data/media/0/Download/VoltGet
WHOLE=8e696db67be2c86eb4eefe4d6c66953595c99b3067ff181d25483e910ff07453
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
"$ADB" -s "$S" root >/dev/null 2>&1 || true; sleep 3
[ "$(sh id -u)" = 0 ] || { echo "FAIL: needs root (adb root)"; exit 1; }
entries() { sh "content query --uri content://media/external/file --projection _id:_data --where \"_data LIKE '%/Download/VoltGet/long%'\"" | grep -c "_data=" || true; }
bad=0
# What a failed case leaves, for its cause: the folder above and below the media store, its rows, the engine's log, logcat.
keep() {
  local d="${EVID:-.}/publish-conflict-$1"; mkdir -p "$d"
  { echo "-- $F:"; sh "ls -la $F" || true; echo "-- $LOWER:"; sh "ls -lain $LOWER" || true
    echo "-- media rows:"; sh "content query --uri content://media/external/file --projection _id:_data:owner_package_name:_size --where \"_data LIKE '%/Download/VoltGet/%'\"" || true; } > "$d/folder.txt" 2>&1
  sh "cat /data/data/$P/files/logs/*" > "$d/engine.log" 2>&1 || true
  sh "logcat -d" > "$d/logcat.txt" 2>&1 || true
  echo "  kept: $d"
}
for case in ${CASES:-free file stale}; do
  echo "== $case $(date +%T)"
  # The rescan drops the media rows of what rm took below the media store: a row left for a part name refuses that
  # name to the next download, which then fails at once (s5, 2026-12-18).
  sh "am force-stop $P; rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null; mkdir -p $F"; sleep 2
  case $case in
    file) sh "echo 'a person keeps this' > $F/long.bin" ;;
    stale)
      sh "echo 'soon gone' > $F/long.bin"; sleep 2
      sh "rm -f $LOWER/long.bin"
      echo "  media store entries for long*: $(entries); on disk: '$(sh "ls $LOWER" || true)'" ;;
  esac
  sh "logcat -c; rm -f /data/data/$P/files/logs/*" || true
  r=$(sh "am instrument -w -r -e publish 1 -e origin $O -e class com.voltget.android.RecoveryTest#aDownloadIsFinishedForTheShell $P.test/androidx.test.runner.AndroidJUnitRunner")
  printf '%s\n' "$r" | grep -q "OK (1 test)" || { printf '%s\n' "$r" | grep -E "Error|Assertion|ended" | head -5; echo "FAIL: $case: the download did not complete"; keep $case; bad=$((bad + 1)); continue; }
  path=$(sh "logcat -d -s RecoveryTest:I" | sed -n 's/.*ended Completed at \(.*\)$/\1/p' | tail -1)
  name=${path##*/}
  sum=$(sh "sha256sum '$path' 2>/dev/null" | cut -d' ' -f1) || sum=
  refused=$(sh "cat /data/data/$P/files/logs/* 2>/dev/null" | grep "refused a name that nothing else uses" || true)
  echo "  took: $name; sha256 ${sum:0:16}; refusals logged: $(printf '%s' "$refused" | grep -c . || true)"
  printf '%s\n' "$refused" | grep . | cut -c1-260 | sed 's/^/  engine: /' || true
  [ -n "$sum" ] || { echo "FAIL: $case: nothing at $path, where the engine says it finished"; keep $case; bad=$((bad + 1)); continue; }
  [ "$sum" = "$WHOLE" ] || { echo "FAIL: $case: the finished file is not whole"; keep $case; bad=$((bad + 1)); continue; }
  case $case in
    free) [ "$name" = long.bin ] || { echo "FAIL: free: took $name"; keep $case; bad=$((bad + 1)); continue; } ;;
    file)
      [ "$name" != long.bin ] || { echo "FAIL: file: took long.bin"; keep $case; bad=$((bad + 1)); continue; }
      [ "$(sh "cat $F/long.bin")" = "a person keeps this" ] || { echo "FAIL: file: the person's file changed"; keep $case; bad=$((bad + 1)); continue; } ;;
    stale)
      if [ "$name" != long.bin ]; then
        # Numbered only for the file system's own refusal, logged twice for long.bin, and nothing of ours at long.bin.
        [ "$(printf '%s\n' "$refused" | grep -c 'long.bin"')" -ge 2 ] || { echo "FAIL: stale: numbered ($name) without the refusal logged twice"; keep $case; bad=$((bad + 1)); continue; }
        echo "  numbered for the file system's refusal: explained"
      fi ;;
  esac
  echo "PASS: $case"
done
sh "rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null" || true
[ $bad = 0 ] && echo "PASS: every case finished whole under the name the engine reports" || { echo "FAIL: $bad case(s)"; exit 1; }
