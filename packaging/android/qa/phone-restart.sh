#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# After a restart of the phone a running download goes on by itself, VoltGet unopened, and the file is whole.
#
#   packaging/android/qa/phone-restart.sh <adb serial> <package> [origin host as the device sees it]
#
# Needs the test server (process-death.sh says how to start it). Emulator: whatever was mounted or set is gone after it.
# RUN_FOR: seconds of downloading before the restart (15; 0 = at once, B-17).
# HOW=abrupt (default): `adb reboot`, which ends Android without its shutdown, like a crash or a battery taken out.
# HOW=graceful: `svc power reboot`, what the person's own "Restart" does: Android shuts down and writes what it held.
# SNAP=<device folder>: the download's records as the restart left them are copied there (root), to see what a
# download that is not whole went on from.
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; P="$2"; O="${3:-10.0.2.2}"; F=/sdcard/Download/VoltGet
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
at() { sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | python -c "
import re,sys; m=re.search(r'resource-id=\"$1\"[^>]*?bounds=\"\[(\d+),(\d+)\]\[(\d+),(\d+)\]\"',sys.stdin.read()); sys.exit(1) if not m else print((int(m[1])+int(m[3]))//2,(int(m[2])+int(m[4]))//2)"; }
sh "pm clear $P >/dev/null; pm grant $P android.permission.POST_NOTIFICATIONS; rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null; am start -W -n $P/com.voltget.android.MainActivity -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT http://$O:47407/file" | grep Status
for _ in $(seq 60); do c=$(at add-start) && break; sleep 2; done
# Pressed until a file is there: one press can fall on the sheet while it still slides in, and the screen cannot
# always be read.
for _ in $(seq 10); do sh "input tap $c"; sleep 3; [ -n "$(sh "ls $F 2>/dev/null" || true)" ] && break; n=$(at add-start) && c=$n || true; done
sleep "${RUN_FOR:-15}"; f=$(sh "ls -l $F"); echo "$f"; case "$f" in *long.bin.voltget-part*) ;; *) echo "FAIL: it is not under way"; exit 1;; esac
# What Android holds of the receiver that starts VoltGet again: in memory, and (with root) on disk.
echo "Restart receiver in memory: $(sh "pm dump $P" | grep -A4 enabledComponents | grep -c work.Restart) (1 = on)"
# The file is binary XML from Android 12 on; abx2xml reads it. Without root this line is left out.
R=/data/system/users/0/package-restrictions.xml
d=$(sh "abx2xml $R - 2>/dev/null || cat $R 2>/dev/null" || true)
case "$d" in *"<pkg "*) echo "Restart receiver on disk: $(printf '%s' "$d" | python -c "
import re,sys; t=sys.stdin.read(); i=t.find('<pkg name=\"$P\"'); e=t.find('<pkg ',i+1) if i>=0 else -1
p=t[i:e if e>0 else len(t)] if i>=0 else ''; print(1 if 'work.Restart' in p.split('<disabled-components')[0] else 0)") (1 = on)";; esac
case "${HOW:-abrupt}" in
  graceful) sh "svc power reboot" || true ;;
  *) "$ADB" -s "$S" reboot ;;
esac
# Bounded (BOOT_WAIT s, 900): a device that does not come back (an emulator that died booting) fails the round at
# once instead of holding the build slot without end.
sleep 20; up=
for _ in $(seq $(( ${BOOT_WAIT:-900} / 5 ))); do
  [ "$(timeout 15 "$ADB" -s "$S" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] && { up=1; break; }; sleep 5
done
[ -n "$up" ] || { echo "FAIL: the device did not come back within ${BOOT_WAIT:-900} s of the restart (no result: environment)"; exit 3; }
echo "the phone is up again"
[ -n "${SNAP:-}" ] && { sh "rm -rf $SNAP; mkdir -p $SNAP; ls -l $F > $SNAP/ls.txt; for f in $F/*.json $F/*.bak $F/*.tmp; do [ -f \"\$f\" ] && cp \"\$f\" $SNAP/; done" || true; }
for _ in $(seq 60); do p=$(sh "pidof $P" || true); [ -n "$p" ] && break; sleep 5; done; echo "process by itself: '$p'"
for _ in $(seq 200); do [ "$(sh "ls $F 2>/dev/null" || true)" = long.bin ] && break; sleep 3; done
got=$(sh "sha256sum $F/long.bin 2>/dev/null" | cut -d' ' -f1 || true)
want=$(python -c "
import hashlib,urllib.request as u; from concurrent.futures import ThreadPoolExecutor as T
get=lambda i: u.urlopen(u.Request('http://127.0.0.1:47407/file',headers={'Range':'bytes=%d-%d'%(i<<20,(i+1<<20)-1)})).read()
h=hashlib.sha256(); [h.update(b) for b in T(64).map(get,range(64))]; print(h.hexdigest())")
[ "$got" = "$want" ] && echo "PASS: it went on by itself and the file is whole ($got)" || { echo "FAIL: $got, not $want"; exit 1; }
