#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: run the GUI under Xvfb with a session bus and play a script of steps beside it.
#   vmgui2.sh <binary> <steps-file>      steps: shell lines; `shot NAME` takes ~/gui/NAME.png of the whole screen
BIN=$1; STEPS=$2
export XDG_RUNTIME_DIR=/run/user/$(id -u) LANG=${LANG_OVERRIDE:-en_US.UTF-8}
pkill -x Xvfb 2>/dev/null; sleep 0.5
Xvfb :77 -screen 0 1440x900x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
XV=$!; for i in $(seq 1 60); do [ -S /tmp/.X11-unix/X77 ] && break; sleep 1; done; sleep 1
export DISPLAY=:77 GUI_BIN="$BIN"; unset WAYLAND_DISPLAY
openbox >/tmp/openbox.log 2>&1 &
OB=$!; sleep 3
shot() { import -window root ~/gui/$1.png 2>>/tmp/import.log; echo "shot $1"; }
wins() { xwininfo -root -tree 2>/dev/null | grep '"' | sed 's/^ *//' | cut -c1-110; }
export -f shot wins
dbus-run-session -- bash -c '
  "$GUI_BIN" > /tmp/gui.log 2>&1 &
  G=$!
  . "$0"
  kill -0 $G 2>/dev/null && echo "ALIVE pid $G" || echo "EXITED"
  kill $G 2>/dev/null; sleep 2; kill -9 $G 2>/dev/null
' "$STEPS"
kill $OB $XV 2>/dev/null
echo "--- log"; sed "s/\x1b\[[0-9;]*m//g" /tmp/gui.log | grep -v "XRandR\|scale factor\|XSETTINGS" | tail -${LOGN:-14} | cut -c1-330
