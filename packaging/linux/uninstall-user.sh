#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Remove what install-user.sh added for this user: the menu entry (only if it is the portable build's own,
# marked X-VoltGet-Portable) and its two icons. Never removes the program folder, your settings
# (~/.local/share/com.voltget.desktop) or your downloads; README-LINUX.txt says how to remove those yourself.
set -eu
data=${XDG_DATA_HOME:-$HOME/.local/share}
case "$data" in /*) ;; *) echo "XDG_DATA_HOME must be absolute" >&2; exit 1;; esac
entry=$data/applications/com.voltget.desktop.desktop
if [ -f "$entry" ] && [ ! -L "$entry" ] && grep -q '^X-VoltGet-Portable=' "$entry"; then
  rm -f "$entry"
  for f in "$data/icons/hicolor/256x256/apps/com.voltget.desktop.png" "$data/icons/hicolor/scalable/apps/com.voltget.desktop.svg"; do
    [ -f "$f" ] && [ ! -L "$f" ] && rm -f "$f"
  done
  command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$data/applications" || true
  echo "Removed the menu entry. The program folder, settings and downloads were left as they are."
else
  echo "No menu entry of the portable build was found; nothing removed."
fi
