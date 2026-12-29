#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# VoltGet portable build: add a menu entry, icon and the magnet/.torrent association for THIS user only.
# No root, nothing outside ~/.local/share is written, nothing is downloaded. Run it from the unpacked folder:
#   ./install-user.sh            (the programs stay where they are; move the folder first if you want)
# Undo with ./uninstall-user.sh. Paths with spaces or non-ASCII characters are fine.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
[ -x "$here/voltget" ] || { echo "voltget is not in $here" >&2; exit 1; }
case "$here" in *'
'*) echo "the folder name holds a line break; move the folder first" >&2; exit 1;; esac
data=${XDG_DATA_HOME:-$HOME/.local/share}
case "$data" in /*) ;; *) echo "XDG_DATA_HOME must be absolute" >&2; exit 1;; esac
apps=$data/applications; icons=$data/icons/hicolor
mkdir -p "$apps" "$icons/256x256/apps" "$icons/scalable/apps"
# Desktop Entry spec: the path in double quotes with \ " ` $ escaped by a backslash, then every backslash
# doubled for the string level. awk takes the value from the environment, so no character of it is special.
tmp=$(mktemp "$apps/.com.voltget.desktop.XXXXXX")
VG_EXE="$here/voltget" awk '
  function q(s,   r) { gsub(/\\/, "\\\\", s); gsub(/"/, "\\\"", s); gsub(/`/, "\\`", s); gsub(/\$/, "\\$", s); gsub(/\\/, "\\\\", s); return s }
  /^Exec=/ { print "Exec=\"" q(ENVIRON["VG_EXE"]) "\" %U"; next }
  /^TryExec=/ { next }
  { print }' "$here/share/com.voltget.desktop.desktop" > "$tmp"
printf 'X-VoltGet-Portable=%s\n' "$here" >> "$tmp"
chmod 0644 "$tmp"
for f in "$apps/com.voltget.desktop.desktop" "$icons/256x256/apps/com.voltget.desktop.png" "$icons/scalable/apps/com.voltget.desktop.svg"; do
  [ -L "$f" ] && { rm -f "$tmp"; echo "$f is a link; not replaced" >&2; exit 1; }
done
mv -f "$tmp" "$apps/com.voltget.desktop.desktop"
cp "$here/share/com.voltget.desktop.png" "$icons/256x256/apps/com.voltget.desktop.png"
cp "$here/share/com.voltget.desktop.svg" "$icons/scalable/apps/com.voltget.desktop.svg"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$apps" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$icons" 2>/dev/null || true
echo "VoltGet is in your applications menu (for $(id -un) only). Undo: $here/uninstall-user.sh"
