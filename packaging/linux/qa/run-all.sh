#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: every test program of a target, one line each into ~/out/<run>-all.txt and logs in ~/out/<target>.
#   vmall2.sh <target> <run-name> [crate ...]
# Unit tests (the crate's own program and its binaries') first, then each integration test; benchmarks left out.
# With a session bus and an unlocked keyring, as a desktop session has (secret_linux.rs needs the Secret Service).
T=$1; RUN=$2; shift 2; OUT=~/out/$RUN-all.txt
if [ -z "${VMALL_IN_SESSION:-}" ]; then
  export VMALL_IN_SESSION=1 XDG_RUNTIME_DIR=/run/user/$(id -u)
  exec dbus-run-session -- bash "$0" "$T" "$RUN" "$@"
fi
echo -n vmtest | gnome-keyring-daemon --unlock --components=secrets > /dev/null 2>&1; sleep 1
: > "$OUT"
CRATES=("$@"); [ ${#CRATES[@]} = 0 ] && CRATES=($(ls ~/wt/crates))
for c in "${CRATES[@]}"; do
  u=${c//-/_}
  if ls ~/t/$T/deps/$u-???????????????? >/dev/null 2>&1; then python3 ~/qa/run-tests.py "$T" "$c" "$u" 1800 >> "$OUT" 2>&1; fi
  [ -d ~/wt/crates/$c/tests ] || continue
  for f in ~/wt/crates/$c/tests/*.rs; do
    n=$(basename "$f" .rs)
    case "$n" in *benchmark*|*_bench|hybrid_ab|handle_soak|torture_matrix) continue;; esac
    ls ~/t/$T/deps/$n-???????????????? >/dev/null 2>&1 || continue
    python3 ~/qa/run-tests.py "$T" "$c" "$n" 1200 >> "$OUT" 2>&1
  done
done
echo ALLDONE >> "$OUT"
