#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Android may end an app's process at any time. A download that was running goes on by itself when VoltGet starts
# again, and the file is whole. Not an instrumentation test: those run in the process that has to die.
#
#   packaging/android/qa/process-death.sh <adb serial> <package> [origin host as the device sees it]
#
# On an emulator whose own network loses bytes: `adb reverse tcp:47407 tcp:47407` and the host 127.0.0.1.
# Needs `cargo run -p voltget-testserver --example android_origin` and a debuggable build.
set -euo pipefail
ADB="${ADB:-adb}"; S="$1"; P="$2"; O="${3:-10.0.2.2}"
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
# Android keeps its own index of shared files, and refuses a new file under a name that only the index still has.
SCAN="content call --uri content://media --method scan_volume --arg external_primary"
# What the list shows, such as "37 percent": the proof that it went on and did not begin again.
shown() { sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | grep -oE '[0-9]+ percent' | head -1; }
tag() { # the centre of the element with this test tag
  sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | python -c "
import re,sys; t=sys.stdin.read()
m=re.search(r'resource-id=\"$1\"[^>]*?bounds=\"\[(\d+),(\d+)\]\[(\d+),(\d+)\]\"',t); sys.exit(1) if not m else print((int(m[1])+int(m[3]))//2,(int(m[2])+int(m[4]))//2)"; }
reference() { # over many connections, as the server gives each of them little
  python -c "
import hashlib,urllib.request as u; from concurrent.futures import ThreadPoolExecutor as T
get=lambda i: u.urlopen(u.Request('http://127.0.0.1:47407/file',headers={'Range':'bytes=%d-%d'%(i<<20,(i+1<<20)-1)})).read()
h=hashlib.sha256(); [h.update(b) for b in T(64).map(get,range(64))]; print(h.hexdigest())"; }
wait_tag() { for _ in $(seq 60); do tag "$1" && return; sleep 2; done; echo "no $1 on the screen" >&2; return 1; }

sh "pm clear $P >/dev/null; for g in POST_NOTIFICATIONS READ_EXTERNAL_STORAGE WRITE_EXTERNAL_STORAGE; do pm grant $P android.permission.\$g 2>/dev/null; done; rm -rf /sdcard/Download/VoltGet; $SCAN" >/dev/null
if [ "$O" = 127.0.0.1 ]; then # over `adb reverse`; only a link typed by hand may name the device itself
  sh "am start -W -n $P/com.voltget.android.MainActivity" | grep -E "Status|TotalTime" || true
  sh "input tap $(wait_tag add)"; sh "input tap $(wait_tag add-link)"; sleep 5; # In pieces: a slow device throws away keys that wait too long.
  for piece in http :// 127. 0.0. 1:47 407/ file; do sh "input text $piece"; sleep 3; done; wait_tag add-size >/dev/null
else
  sh "am start -W -n $P/com.voltget.android.MainActivity -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT http://$O:47407/file" | grep -E "Status|TotalTime" || true
fi
# Pressed until a file is there: one press can fall on the sheet while it still slides in, and the screen cannot
# always be read.
c=$(wait_tag add-start); 
for _ in $(seq 10); do sh "input tap $c"; sleep 3; [ -n "$(sh "ls /sdcard/Download/VoltGet 2>/dev/null" || true)" ] && break; n=$(tag add-start) && c=$n || true; done
sleep "${RUN_FOR:-15}"
pid=$(sh "pidof $P"); echo "before: process $pid, $(shown)"; f=$(sh "ls -l /sdcard/Download/VoltGet"); echo "$f"
case "$f" in *long.bin.voltget-part*) ;; *) echo "FAIL: it is not under way"; exit 1;; esac
sh "am broadcast -n $P/com.voltget.android.QaDie" >/dev/null; sleep "${DEAD_FOR:-2}"
echo "after the kill: process '$(sh "pidof $P" || true)'"
# With NO_START the app stays closed, and only Android can start the transfer again.
[ -n "${NO_START:-}" ] || { sh "am start -W -n $P/com.voltget.android.MainActivity" | grep Status; echo "started again: process $(sh "pidof $P"), $(shown)"; }
for _ in $(seq 150); do f=$(sh "ls /sdcard/Download/VoltGet"); [ "$f" = long.bin ] && break; sleep 2; done
got=$(sh "sha256sum /sdcard/Download/VoltGet/long.bin 2>/dev/null" | cut -d' ' -f1 || true); want=$(reference)
[ "$got" = "$want" ] && echo "PASS: it went on by itself and the file is whole ($got)" || { echo "FAIL: $got, not $want"; sh "ls -la /sdcard/Download/VoltGet"; exit 1; }
