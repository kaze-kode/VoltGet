#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: run again the programs a run did not pass, one after another, into ~/out/<new-run>-all.txt
# (logs of the target are overwritten; the earlier run's are kept as ~/out/<prev-run>-logs).
#   vmre.sh <target> <prev-run> <new-run> [-- test args]
T=$1; PREV=$2; RUN=$3; shift 3; OUT=~/out/$RUN-all.txt
if [ -z "${VMALL_IN_SESSION:-}" ]; then
  export VMALL_IN_SESSION=1 XDG_RUNTIME_DIR=/run/user/$(id -u)
  exec dbus-run-session -- bash "$0" "$T" "$PREV" "$RUN" "$@"
fi
echo -n vmtest | gnome-keyring-daemon --unlock --components=secrets > /dev/null 2>&1; sleep 1
[ -d ~/out/$PREV-logs ] || cp -r ~/out/$T ~/out/$PREV-logs
: > "$OUT"
for n in $(grep -v 'rc=0 \|ALLDONE' ~/out/$PREV-all.txt | awk '{print $1}'); do
  c=""; for d in ~/wt/crates/*; do b=$(basename $d); [ -f $d/tests/$n.rs ] && c=$b; [ "${b//-/_}" = "$n" ] && c=$b; done
  [ -n "$c" ] || { echo "$n: no crate" >> "$OUT"; continue; }
  python3 ~/qa/run-tests.py "$T" "$c" "$n" 1800 "$@" >> "$OUT" 2>&1
done
echo ALLDONE >> "$OUT"
