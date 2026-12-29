#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Under a VPN the transfer job starts like without one. Needs a rooted emulator (`adb root`), the debug app, its test
# package (which has a VPN that carries nothing) and the test server (process-death.sh says how to start it).
#
#   packaging/android/qa/under-vpn.sh <adb serial> [origin host as the device sees it]
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; O="${2:-10.0.2.2}"; P=com.voltget.android.debug; T=$P.test
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
trap 'sh "am force-stop $T; cmd deviceidle whitelist -$T" >/dev/null || true' EXIT
sh "pm clear $P >/dev/null; pm grant $P android.permission.POST_NOTIFICATIONS; rm -rf /sdcard/Download/VoltGet; content call --uri content://media --method scan_volume --arg external_primary; appops set $T ACTIVATE_VPN allow; cmd deviceidle whitelist +$T; am startservice -n $T/com.voltget.android.QaVpn" >/dev/null
sleep 5
sh "dumpsys connectivity" | grep -oE "ni[{]VPN CONNECTED" || { echo "FAIL: no VPN"; exit 1; }
sh "am start -W -n $P/com.voltget.android.MainActivity -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT http://$O:47407/file" | grep Status
at() { sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | python -c "
import re,sys; m=re.search(r'resource-id=\"$1\"[^>]*?bounds=\"\[(\d+),(\d+)\]\[(\d+),(\d+)\]\"',sys.stdin.read()); sys.exit(1) if not m else print((int(m[1])+int(m[3]))//2,(int(m[2])+int(m[4]))//2)"; }
# Pressed until a file is there: one press can fall on the sheet while it still slides in, and the screen cannot
# always be read.
for _ in $(seq 60); do c=$(at add-start) && break; sleep 2; done
for _ in $(seq 10); do sh "input tap $c"; sleep 3; [ -n "$(sh "ls /sdcard/Download/VoltGet 2>/dev/null" || true)" ] && break; n=$(at add-start) && c=$n || true; done
for _ in $(seq 60); do
  # Into a variable: `grep -q` ends at the first match, and with `pipefail` the program before it then counts as failed.
  s=$(sh "dumpsys activity services $P")
  case "$s" in *com.voltget.android.work.TransferJob*) echo "PASS: the transfer job runs under the VPN"; exit 0;; esac
  sleep 2
done
echo "FAIL: no transfer job"; sh "dumpsys jobscheduler $P" | grep -iE "Unsatisfied|Required constraints" | head; exit 1
