#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# VoltGet is updated during a download, and not opened after it: Android starts it again (MY_PACKAGE_REPLACED, the
# job), it finishes, the list is kept and the file is whole.
#
#   packaging/android/qa/app-update.sh <adb serial> <package> <older apk> <newer apk> [origin host as the device sees it]
#
# Both packages with the same name and key (a debug build of two commits, or two previews). Needs the test server.
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; P="$2"; OLD="$3"; NEW="$4"; O="${5:-10.0.2.2}"; F=/sdcard/Download/VoltGet
WANT=8e696db67be2c86eb4eefe4d6c66953595c99b3067ff181d25483e910ff07453
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
at() { sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | python -c "
import re,sys; m=re.search(r'resource-id=\"$1\"[^>]*?bounds=\"\[(\d+),(\d+)\]\[(\d+),(\d+)\]\"',sys.stdin.read()); sys.exit(1) if not m else print((int(m[1])+int(m[3]))//2,(int(m[2])+int(m[4]))//2)"; }
version() { sh "dumpsys package $P" | grep -E -m2 'versionCode|versionName' | tr -d ' ' | tr '\n' ' '; }
"$ADB" -s "$S" uninstall "$P" >/dev/null 2>&1 || true
"$ADB" -s "$S" install "$OLD" | tail -1
sh "pm grant $P android.permission.POST_NOTIFICATIONS 2>/dev/null; rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null; cmd package compile -m speed -f $P >/dev/null"
echo "before: $(version)"
sh "am start -W -n $P/com.voltget.android.MainActivity -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT http://$O:47407/file" | grep Status
for _ in $(seq 60); do c=$(at add-start) && break; sleep 2; done
for _ in $(seq 10); do sh "input tap $c"; sleep 3; [ -n "$(sh "ls $F 2>/dev/null" || true)" ] && break; c=$(at add-start) || true; done
sleep 10; sh "ls -l $F"; sh "input keyevent HOME"
t=$(date +%s); "$ADB" -s "$S" install -r "$NEW" | tail -1; echo "after: $(version)"
sh "cmd package compile -m speed -f $P >/dev/null" || true
for _ in $(seq 60); do p=$(sh "pidof $P" || true); [ -n "$p" ] && break; sleep 2; done
echo "process by itself $(( $(date +%s) - t )) s after the update: '${p:-}'"
for _ in $(seq 200); do [ "$(sh "ls $F 2>/dev/null" || true)" = long.bin ] && break; sleep 3; done
got=$(sh "sha256sum $F/long.bin 2>/dev/null" | cut -d' ' -f1 || true)
[ "$got" = "$WANT" ] && echo "PASS: finished unopened $(( $(date +%s) - t )) s after the update, file whole" || { echo "FAIL: '$got'"; sh "ls -l $F"; exit 1; }
