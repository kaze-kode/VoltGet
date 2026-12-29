#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Wi-Fi goes away during a download: VoltGet goes on over mobile data by itself (with "Wi-Fi and mobile data
# together" off) and the file is whole. Then the same with both networks on: connections over both.
#
#   packaging/android/qa/network-change.sh <adb serial> <package> [origin host as the device sees it]
#
# An emulator has both networks (both end in the PC: this proves the paths, not a gain in speed). Needs the test
# server (process-death.sh says how to start it) and the setting "both networks" off at the start.
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; P="$2"; O="${3:-10.0.2.2}"; F=/sdcard/Download/VoltGet
WANT=8e696db67be2c86eb4eefe4d6c66953595c99b3067ff181d25483e910ff07453   # long.bin of android_origin
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
at() { sh "uiautomator dump /data/local/tmp/ui.xml >/dev/null; cat /data/local/tmp/ui.xml" | python -c "
import re,sys; m=re.search(r'resource-id=\"$1\"[^>]*?bounds=\"\[(\d+),(\d+)\]\[(\d+),(\d+)\]\"',sys.stdin.read()); sys.exit(1) if not m else print((int(m[1])+int(m[3]))//2,(int(m[2])+int(m[4]))//2)"; }
U=$(sh "dumpsys package $P" | grep -m1 -oE "userId=[0-9]+|appId=[0-9]+" | tr -dc 0-9)
# Open connections of the app, by local address (hex, last 8 digits of IPv4 or IPv6-mapped).
socks() { sh "cat /proc/net/tcp /proc/net/tcp6" | awk -v u="$U" '$8==u && $4=="01"{split($2,a,":"); print substr(a[1],length(a[1])-7)}' | sort | uniq -c | tr '\n' ';'; echo; }
start() {
  sh "rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null; am start -W -n $P/com.voltget.android.MainActivity -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT http://$O:47407/file" | grep Status
  local c; for _ in $(seq 60); do c=$(at add-start) && break; sleep 2; done
  for _ in $(seq 10); do sh "input tap $c"; sleep 3; [ -n "$(sh "ls $F 2>/dev/null" || true)" ] && break; c=$(at add-start) || true; done
}
whole() {
  # Every 30 s: how far it is, and the app's connections, so a stall shows where it stopped.
  local i; for i in $(seq 200); do [ "$(sh "ls $F 2>/dev/null" || true)" = long.bin ] && break
    [ $((i % 10)) = 0 ] && echo "  $(date +%T) $(sh "stat -c %s $F/long.bin* 2>/dev/null | head -1" || true) bytes; sockets: $(socks)"; sleep 3; done
  local got; got=$(sh "sha256sum $F/long.bin 2>/dev/null" | cut -d' ' -f1 || true)
  [ "$got" = "$WANT" ] && echo "PASS: $1, file whole" || { echo "FAIL: $1: '$got'"; sh "ls -l $F"; exit 1; }
}
sh "ip -o -4 addr" | awk '{print $2,$4}' | tr '\n' ' '; echo
# An empty list: a finished long.bin that another check left in it keeps its name, and this one would be long (1).bin.
sh "pm clear $P; pm grant $P android.permission.POST_NOTIFICATIONS" >/dev/null
# Wi-Fi stays off over a restart: however this ends, it is on again, or the next check has no network.
trap 'sh "svc wifi enable" >/dev/null 2>&1 || true' EXIT
sh "svc wifi enable; svc data enable"
# Without both networks there is nothing to change over to: that is no result, neither a pass nor a fail.
n=0; for _ in $(seq 60); do n=$(sh "ip -o -4 addr" | awk '$2!="lo"' | wc -l); [ "$n" -ge 2 ] && break; sleep 2; done
[ "$n" -ge 2 ] || { echo "NO RESULT: the device has $n network(s), this check needs Wi-Fi and mobile data"; exit 3; }
echo "== Wi-Fi lost during a download"
start; sleep 10; echo "on Wi-Fi: $(socks)"
sh "svc wifi disable"; echo "Wi-Fi off $(date +%T)"
for _ in 1 2 3; do sleep 10; echo "sockets: $(socks)"; done
whole "went on over mobile data"
sh "svc wifi enable"; sleep 20
if [ -n "${BOTH:-}" ]; then
  echo "== both networks (the setting is turned on by hand or by BOTH=1 before this part)"
  start; sleep 15; s=$(socks); echo "sockets: $s"; whole "both networks"
  [ "$(echo "$s" | tr ';' '\n' | grep -c .)" -ge 2 ] && echo "PASS: connections from two addresses" || echo "NOTE: connections from one address only: $s"
fi
