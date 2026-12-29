#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# A schedule rule starts its queue on time with VoltGet closed and the phone in Doze, or after the phone restarted.
#
#   packaging/android/qa/schedule-doze.sh <adb serial> <package> [origin host as the device sees it]
#
# Needs the test server (process-death.sh says how to start it), the app and its test app installed, and root for
# the restart's checks. HOW=doze (default): screen off, unplugged, `dumpsys deviceidle force-idle`, held in deep idle
# until the download has finished. HOW=restart: `adb reboot` right after the rule is saved, then nothing is opened.
# The download is long.bin (47407, 64 KiB/s a connection): it must be under way within LATE seconds (90) of the rule's
# minute, finish within DONE_IN seconds (900) with its SHA-256, and the engine's record must say so. EVID=<folder>
# keeps logcat, alarms, jobs, the job store and the engine's log when something fails, and after a restart.
# EXACT=1 (default) gives the app "Alarms and reminders" first, as LIMITATIONS.md asks for a schedule on its minute.
# EXACT=0 takes it away: Android may then be minutes late (LIMITATIONS.md), so LATE is 900 s and the delay is told.
# Then Android refuses the background start at the alarm and VoltGet's plain job waits for a network, which Doze gives
# only in a maintenance window (B-38). Held in deep idle the phone would never have one; so from MAINT_AFTER s (60) past
# the minute, deep idle is stepped on to its maintenance window once (`dumpsys deviceidle step`), as a phone left alone
# reaches one by itself, and the start in that window is what is checked. That window is FORCED: it shows the download
# starts once Android gives one, not how long a phone left alone waits for it (Android spaces natural windows from
# minutes to hours); the output says so, and no real-world delay is read from it.
set -euo pipefail
export MSYS_NO_PATHCONV=1
ADB="${ADB:-adb}"; S="$1"; P="$2"; O="${3:-10.0.2.2}"; F=/sdcard/Download/VoltGet; HOW="${HOW:-doze}"
sh() { "$ADB" -s "$S" shell "$@" | tr -d '\r'; }
# keep <why>: with EVID=<folder on this computer>, what the phone holds about VoltGet goes there (EVID/<why>-<time>).
keep() {
  [ -n "${EVID:-}" ] || return 0; local d="$EVID/$1-$(date +%H%M%S)"; mkdir -p "$d"
  sh "logcat -d -v threadtime" > "$d/logcat.txt" 2>&1 || true
  sh "dumpsys alarm" | grep -B2 -A6 "$P" > "$d/alarm.txt" 2>&1 || true
  sh "dumpsys jobscheduler $P" > "$d/jobs.txt" 2>&1 || true
  sh "dumpsys activity processes $P; dumpsys deviceidle" > "$d/process-idle.txt" 2>&1 || true
  sh "ls -la $F; cat $F/*.voltget-resume.json" > "$d/files.txt" 2>&1 || true
  sh "cat /data/data/$P/files/state/voltget-jobs.json" > "$d/voltget-jobs.json" 2>&1 || true
  "$ADB" -s "$S" pull /data/data/$P/files/logs "$d/engine-logs" >/dev/null 2>&1 || true
  echo "  evidence: $d"
}
sh "rm -rf $F; content call --uri content://media --method scan_volume --arg external_primary >/dev/null; logcat -c"
# Before the rule is saved: the app chooses its kind of alarm when it sets one.
[ "${EXACT:-1}" = 1 ] && sh "appops set $P SCHEDULE_EXACT_ALARM allow" || sh "appops set $P SCHEDULE_EXACT_ALARM deny"
# Android writes app-op changes to disk some time later; a restart in that time (HOW=restart reboots a minute later)
# would find the grant gone and the app would rightly set an inexact alarm (d4, 2026-12-17). Written now, as a person's
# grant long before a restart is.
sh "appops write-settings" >/dev/null 2>&1 || true
[ "${EXACT:-1}" = 1 ] && LATE=${LATE:-90} || LATE=${LATE:-900}
echo "Alarms and reminders: $(sh "appops get $P SCHEDULE_EXACT_ALARM")"
# Ahead of now by LEAD minutes: 2 for Doze; a restart of the software-CPU emulator takes minutes, so 10 there.
[ "$HOW" = restart ] && lead=${LEAD:-10} || lead=${LEAD:-2}
r=$(sh "am instrument -w -r -e schedule_in $lead -e origin $O -e class com.voltget.android.RecoveryTest#aRuleIsLeftForTheShell $P.test/androidx.test.runner.AndroidJUnitRunner")
printf '%s\n' "$r" | grep -q "OK (1 test)" || { printf '%s\n' "$r" | tail -15; echo "FAIL: the rule was not set"; exit 1; }
at=$(sh "logcat -d -s RecoveryTest:I" | sed -n 's/.*rule at \([0-9]*\).*/\1/p' | tail -1); [ -n "$at" ] || { echo "FAIL: no rule time"; exit 1; }
echo "rule at $(date -d @$((at / 1000)) +%T), now $(date +%T)"
# Left as a person leaves it: on the home screen, its process ended by Android, its alarm kept (a force-stop would
# drop the alarm, which no person does by accident).
sh "input keyevent KEYCODE_HOME; am kill $P"; sleep 2
echo "Restart receiver in memory: $(sh "pm dump $P" | grep -A4 enabledComponents | grep -c work.Restart) (1 = on)"
echo "alarm: $(sh "dumpsys alarm" | grep -A3 "$P" | grep -m1 -oE 'type=[A-Z_]+|origWhen=[^ ]+|window=[^ ]+' | tr '\n' ' ')"
case "$HOW" in
  restart)
    "$ADB" -s "$S" reboot; sleep 20; "$ADB" -s "$S" wait-for-device
    until [ "$(sh getprop sys.boot_completed)" = 1 ]; do sleep 5; done; echo "the phone is up again $(date +%T)"
    "$ADB" -s "$S" root >/dev/null 2>&1 || true; sleep 4
    # What Android holds for VoltGet once the phone is up: the restart must have set the alarm again.
    sleep 60; echo "after the restart: process '$(sh "pidof $P" || true)'; receiver on disk: $(sh "grep -c work.Restart /data/system/users/0/package-restrictions.xml" || true); Alarms and reminders: $(sh "appops get $P SCHEDULE_EXACT_ALARM")"
    echo "alarm after the restart: $(sh "dumpsys alarm" | grep -A3 "$P" | grep -m1 -oE 'type=[A-Z_]+|origWhen=[^ ]+|window=[^ ]+' | tr '\n' ' ')"
    keep after-restart ;;
  *)
    sh "svc power stayon false; dumpsys battery unplug; input keyevent KEYCODE_SLEEP; dumpsys deviceidle enable deep >/dev/null; dumpsys deviceidle force-idle deep"
    echo "idle: $(sh "dumpsys deviceidle get deep")" ;;
esac
stepped=
doze() {
  [ "$HOW" = doze ] || return 0
  if [ "${EXACT:-1}" = 0 ] && [ -z "$stepped" ] && [ "$(date +%s)" -ge $(( at / 1000 + ${MAINT_AFTER:-60} )) ]; then
    # Through IDLE to IDLE_MAINTENANCE (each `step` moves one state); then Android itself ends the window.
    for _ in 1 2 3 4 5 6; do [ "$(sh "dumpsys deviceidle get deep")" = IDLE_MAINTENANCE ] && break; sh "dumpsys deviceidle step deep" >/dev/null; done
    stepped=$(date +%s); echo "  $(date +%T) deep idle stepped to: $(sh "dumpsys deviceidle get deep")"; return 0
  fi
  # Held in deep idle, but never across the maintenance window once it is given.
  [ -n "$stepped" ] && [ $(( $(date +%s) - stepped )) -lt 300 ] && return 0
  [ "$(sh "dumpsys deviceidle get deep")" != IDLE ] && sh "dumpsys deviceidle force-idle deep" >/dev/null; true
}
end=$(( at / 1000 + LATE )); started=
while [ "$(date +%s)" -le "$end" ]; do
  # Anything in the folder (emptied above): the engine names the download from the origin as it starts.
  [ -n "$(sh "ls $F 2>/dev/null" || true)" ] && { started=$(date +%s); break; }
  doze; sleep 3
done
echo "process: '$(sh "pidof $P" || true)'; deep idle: $(sh "dumpsys deviceidle get deep")"
undoze() { [ "$HOW" = doze ] && sh "dumpsys deviceidle unforce; dumpsys battery reset; svc power stayon true; input keyevent KEYCODE_WAKEUP" >/dev/null; true; }
[ -n "$started" ] || { echo "FAIL: not under way $LATE s after its minute ($(date +%T))"; keep not-started; undoze; exit 1; }
echo "under way $(( started - at / 1000 )) s after its minute (seen every 3 s)${stepped:+; $(( started - stepped )) s into a FORCED maintenance window (not a measure of real-world delay)}"
# Under way is not done. The engine reserves the whole file at its start (fallocate), so the file's length says
# nothing; what counts: the bytes the engine has written and recorded (bytes_committed of its resume record) grow, the
# download finishes with the phone still in deep idle (Doze) or left alone (restart), the finished file has long.bin's
# SHA-256, and the engine's own record says it is done. The file is followed by the name the engine records for it,
# never a fixed one: a taken name is numbered (`long (1).bin`), and that is not a vanished file (B-37, B-33).
# rec: the engine's record of the download, "<state> <destination>".
rec() { sh "cat /data/data/$P/files/state/voltget-jobs.json 2>/dev/null" | python -c "
import json,sys
try: jobs=[j for j in json.load(sys.stdin).get('jobs',[]) if str(j.get('request',{}).get('url','')).endswith(':47407/file')]
except Exception: jobs=[]
j=max(jobs,key=lambda j:j.get('id',0)) if jobs else None
print(str(j.get('state','?'))+' '+str(j.get('destination','')) if j else 'none -')" 2>/dev/null || echo "none -"; }
committed() { sh "cat '$1.voltget-resume.json' 2>/dev/null" | grep -oE '"bytes_committed": *[0-9]+' | grep -oE '[0-9]+$' || true; }
U=$(sh "dumpsys package $P" | grep -m1 -oE "userId=[0-9]+|appId=[0-9]+" | tr -dc 0-9)
conns() { sh "cat /proc/net/tcp /proc/net/tcp6" | awk -v u="$U" '$8==u && $4=="01" && $3 ~ /:B96F$/' | wc -l; }
# Neither the part nor a file at the recorded name: asked twice, 3 s apart, as the record follows the file by a moment.
# While the record still says queued or probing, its destination is the name from before the origin named the file
# (".../file"; s3-tunnel saw the record keep it 30 s into the download): then this download's own part or resume
# record in the folder, emptied for it, is where it is.
gone() { local r d; for _ in 1 2; do r=$(rec); d=${r#* }; case "$r" in completed\ *) return 1;; esac
  [ -n "$(sh "ls '$d' '$d.voltget-part' 2>/dev/null" || true)" ] && return 1
  case "$r" in queued\ *|probing\ *) [ -n "$(sh "ls $F 2>/dev/null" | grep -E '\.voltget-(part|resume\.json)$' || true)" ] && return 1;; esac
  sleep 3; done; return 0; }
first=; most=0; done_at=; t0=$(date +%s); n=0; dest=
while [ $(( $(date +%s) - t0 )) -le "${DONE_IN:-900}" ]; do
  r=$(rec); st=${r%% *}; dest=${r#* }
  files=$(sh "ls $F 2>/dev/null" | tr '\n' ' ' || true); c=$(committed "$dest")
  [ -n "$c" ] && { [ -z "$first" ] && first=$c; [ "$c" -gt "$most" ] && most=$c; }
  [ $((n % 6)) = 0 ] && echo "  $(date +%T) $st, committed ${c:-none} bytes; connections $(conns); files: $files"
  case "$st" in
    completed) done_at=$(date +%s); break ;;
    failed|cancelled) echo "FAIL: the engine says $st ($(date +%T)): $files"; keep ended; undoze; exit 1 ;;
  esac
  if [ "$st" != none ] && gone; then echo "FAIL: the download's files are gone before it finished ($(date +%T)): $files"; keep vanished; undoze; exit 1; fi
  doze; n=$((n + 1)); sleep 5
done
undoze
[ -n "$done_at" ] || { echo "FAIL: not finished ${DONE_IN:-900} s after it started; committed $first -> $most"; keep not-finished; exit 1; }
name=${dest##*/}
sum=$(sh "sha256sum '$dest'" | cut -d' ' -f1)
echo "finished $(( done_at - started )) s after it started; committed grew $first -> $most; engine record: completed; name: $name"
if [ "$name" != long.bin ]; then
  # Numbered: say why. A real file at long.bin, or the file system refusing a name nothing used (the engine logs each).
  echo "  the name was numbered; at long.bin: '$(sh "ls -l $F/long.bin 2>/dev/null" || true)'"
  sh "cat /data/data/$P/files/logs/* 2>/dev/null" | grep "refused a name that nothing else uses" | tail -4 | cut -c1-300 | sed 's/^/  engine: /'
fi
echo "sha256 $sum"
[ "$sum" = 8e696db67be2c86eb4eefe4d6c66953595c99b3067ff181d25483e910ff07453 ] || { echo "FAIL: the finished file is not whole"; keep not-whole; exit 1; }
[ -n "$first" ] && [ "$most" -gt "$first" ] || echo "note: the resume record was not seen growing (sampled every 5 s; a fast finish leaves none)"
if [ -n "$stepped" ]; then echo "PASS (forced maintenance window): the queue started in the window Android was made to give, it downloaded and the file is whole; real-world delay not measured"
else echo "PASS: the rule started the queue ($HOW) on time, it downloaded and the file is whole"; fi
