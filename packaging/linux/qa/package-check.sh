#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# The two Linux packages, checked as a user meets them. Run in a machine made for tests, as an ordinary user who may
# use sudo: it installs, upgrades, removes and installs VoltGet again.
#   package-check.sh <folder with the .deb, the .tar.gz and SHA256SUMS> <unpacked packaging/linux> [<earlier .deb>]
# With an earlier .deb that one is installed first and then upgraded. This user's VoltGet data is compared before and
# after every step. Each line starts with "ok", "FAIL" or "note"; exit 1 when a check failed.
set -uo pipefail
PK=$(cd "$1" && pwd); TOOLS=$(cd "$2" && pwd); OLD=${3:-}
DEB=$(ls "$PK"/voltget_*_amd64.deb); TAR=$(ls "$PK"/voltget-*-linux-x86_64.tar.gz)
DATA=${XDG_DATA_HOME:-$HOME/.local/share}/com.voltget.desktop
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT; bad=0
ok() { echo "ok    $*"; }; fail() { echo "FAIL  $*"; bad=$((bad+1)); }; note() { echo "note  $*"; }
is() { if [ "$2" = "$3" ]; then ok "$1"; else fail "$1: '$2', not '$3'"; fi; }
run() { local what=$1; shift; if out=$("$@" 2>&1); then ok "$what"; else fail "$what: $(head -c 600 <<<"$out")"; fi; }
data_sum() { [ -d "$DATA" ] && ( cd "$DATA" && find . -type f -print0 | sort -z | xargs -0r sha256sum | sha256sum | cut -c1-16; ) || echo none; }
APT="sudo env DEBIAN_FRONTEND=noninteractive apt-get -y -o Dpkg::Use-Pty=0"

echo "== the files"
run "SHA256SUMS matches" sh -c "cd '$PK' && sha256sum -c SHA256SUMS"
V=$(dpkg-deb -f "$DEB" Version); ARCH=$(dpkg-deb -f "$DEB" Architecture); ok "version $V, $ARCH"
MT=$(dpkg-deb -f "$DEB" Maintainer); case "$MT" in *.invalid\>|*@invalid\>) note "the maintainer is a placeholder, not for publication: $MT";; *) ok "maintainer: $MT";; esac
dpkg --compare-versions "$V" gt '1.0.0~preview5' && ok "sorts after 1.0.0~preview5" || fail "sorts before preview 5"
dpkg --compare-versions "$V" le 1.0.0 && ok "sorts not after 1.0.0" || fail "sorts after 1.0.0"
dpkg-deb -R "$DEB" "$W/deb"; mkdir "$W/tar"; tar -xzf "$TAR" -C "$W/tar"; T=$(ls -d "$W"/tar/*)
[ "$(ls "$W/tar" | wc -l)" = 1 ] && ok "the .tar.gz holds one folder" || fail "the .tar.gz holds more than one folder"
tar -tvzf "$TAR" | awk '{print $2}' | sort -u | grep -qvx '0/0' && fail "an entry of the .tar.gz is not owned by 0/0" || ok "every entry of the .tar.gz is owned by 0/0"
is "no file of the packages can be written by others or runs as another user" "$(find "$W/deb/usr" "$T" ! -type l -perm /6022 | wc -l)" 0
is "everything in the .deb lies under /usr" "$(ls "$W/deb" | tr '\n' ' ')" "DEBIAN usr "
run "md5sums matches the files" sh -c "cd '$W/deb' && md5sum --quiet -c DEBIAN/md5sums"
is "md5sums names every file" "$(wc -l < "$W/deb/DEBIAN/md5sums")" "$(find "$W/deb/usr" -type f | wc -l)"
for f in voltget voltget-cli voltget-nm-host; do cmp -s "$W/deb/usr/lib/voltget/$f" "$T/$f" && ok "$f: the same in both packages" || fail "$f differs between the packages"; done
# What pkexec runs as root: in the .deb alone, and nobody but root may change it.
is "voltget-install-update belongs to the .deb alone" "$(ls "$W/deb/usr/lib/voltget/voltget-install-update" "$T/voltget-install-update" 2>/dev/null | wc -l)" 1
is "its polkit policy names that very program" "$(grep -c '>/usr/lib/voltget/voltget-install-update<' "$W/deb/usr/share/polkit-1/actions/com.voltget.update.policy")" 1
diff -rq "$W/deb/usr/lib/voltget/media" "$T/media" >/dev/null && diff -rq "$W/deb/usr/lib/voltget/extension" "$T/extension" >/dev/null && ok "helpers and extension: the same in both packages" || fail "helpers or extension differ"

echo "== validators"
CHECK_ELF_THIRD_PARTY='/media/' bash "$TOOLS/check-elf.sh" --needed-file "$TOOLS/linux-needed.txt" "$W/deb/usr" > "$W/elf.txt" 2>&1 && ok "check-elf: $(tail -1 "$W/elf.txt")" || fail "check-elf"; cat "$W/elf.txt"
run "desktop-file-validate" desktop-file-validate "$W/deb/usr/share/applications/com.voltget.desktop.desktop"
M=$W/deb/usr/share/metainfo/com.voltget.desktop.metainfo.xml
if command -v appstreamcli >/dev/null; then appstreamcli validate --no-net "$M" > "$W/as.txt" 2>&1 && ok "appstreamcli validate" || fail "appstreamcli validate"; sed 's/^/      /' "$W/as.txt"; else note "appstreamcli is not installed"; fi
if command -v lintian >/dev/null; then lintian --no-tag-display-limit "$DEB" > "$W/lin.txt" 2>&1; grep -q '^E:' "$W/lin.txt" && note "lintian: $(grep -c '^E:' "$W/lin.txt") error(s), $(grep -c '^W:' "$W/lin.txt") warning(s), read them below" || ok "lintian: no error, $(grep -c '^W:' "$W/lin.txt") warning(s)"; sed 's/^/      /' "$W/lin.txt"; else note "lintian is not installed"; fi

echo "== the .deb: upgrade, remove, install again"
mkdir -p "$DATA"; [ -e "$DATA/package-check-marker" ] || echo "kept by package-check.sh" > "$DATA/package-check-marker"
before=$(data_sum)
if [ -n "$OLD" ]; then
  $APT --allow-downgrades install "$(realpath "$OLD")" >"$W/apt0.txt" 2>&1 && ok "the earlier package installs: $(dpkg-query -W -f '${Version}' voltget)" || { fail "the earlier package"; tail -5 "$W/apt0.txt"; }
else $APT purge voltget >/dev/null 2>&1; fi
$APT install "$DEB" >"$W/apt1.txt" 2>&1 && ok "apt install ./$(basename "$DEB")" || { fail "apt install"; tail -8 "$W/apt1.txt"; }
is "installed version" "$(dpkg-query -W -f '${Version} ${db:Status-Status}' voltget)" "$V installed"
# A system set up without documentation (path-exclude: containers, minimal cloud images) leaves those files out by itself.
if grep -rqs '^path-exclude.*/usr/share/doc' /etc/dpkg/dpkg.cfg /etc/dpkg/dpkg.cfg.d; then nodoc='^missing  *[c]* */usr/share/\(doc\|man\)/'; note "this system installs no documentation: its files are not looked for"; else nodoc='^$'; fi
is "dpkg -V finds every file as packaged" "$(dpkg -V voltget | grep -v "$nodoc")" ""
run "nothing is left half-installed (dpkg --audit)" sh -c '[ -z "$(dpkg --audit)" ]'
is "every installed file belongs to root and only root can write it" "$(dpkg -L voltget | while read -r f; do [ -L "$f" ] || [ ! -e "$f" ] || find "$f" -maxdepth 0 \( ! -user root -o -perm /022 \); done | wc -l)" 0
ldd /usr/lib/voltget/voltget | grep -q 'not found' && fail "a library is missing" || ok "every linked library is found"
run "voltget-cli runs from PATH" voltget-cli --version; echo "      $(voltget-cli --version)"
run "FFmpeg runs" /usr/lib/voltget/media/ffmpeg/ffmpeg -hide_banner -version
[ -n "$(gtk-launch --version 2>/dev/null)" ] && note "gtk-launch is here"
is "magnet links open VoltGet" "$(grep -c 'com.voltget.desktop.desktop' <<<"$(grep '^x-scheme-handler/magnet=' /usr/share/applications/mimeinfo.cache)")" 1
is "this user's VoltGet data is unchanged by the upgrade" "$(data_sum)" "$before"
$APT remove voltget >"$W/apt2.txt" 2>&1 && ok "apt remove" || fail "apt remove"
left=$(ls -d /usr/lib/voltget /usr/bin/voltget /usr/bin/voltget-cli /usr/share/applications/com.voltget.desktop.desktop /usr/share/doc/voltget 2>/dev/null); is "nothing is left under /usr" "$left" ""
grep -q voltget /usr/share/applications/mimeinfo.cache && fail "the desktop's cache still names VoltGet" || ok "the desktop's cache no longer names it"
is "the data is still there after removing" "$(data_sum)" "$before"
$APT install "$DEB" >/dev/null 2>&1 && ok "installs again" || fail "installs again"
$APT purge voltget >/dev/null 2>&1 && ok "apt purge" || fail "apt purge"
is "the data is still there after purging" "$(data_sum)" "$before"
$APT install "$DEB" >/dev/null 2>&1; is "installed for the checks that follow" "$(dpkg-query -W -f '${Version}' voltget)" "$V"

echo "== the portable folder"
n=0
for where in "with spaces" "Ünïcode – ملفات 下载" "quote\" dollar\$ tick\` back\\slash"; do
  n=$((n+1)); P="$W/p$n/$where"; mkdir -p "$P"; tar -xzf "$TAR" -C "$P"; D=$(ls -d "$P"/*)
  ( export XDG_DATA_HOME="$W/data $n"; cd /
    out=$("$D/voltget-cli" --version 2>&1) && ok "runs from '$where'" || fail "from '$where': $out"
    "$D/install-user.sh" >"$W/iu.txt" 2>&1 && ok "install-user.sh" || fail "install-user.sh: $(cat "$W/iu.txt")"
    E="$XDG_DATA_HOME/applications/com.voltget.desktop.desktop"
    run "its menu entry is valid" desktop-file-validate "$E"
    if command -v python3 >/dev/null && python3 -c 'import gi; gi.require_version("Gio","2.0")' 2>/dev/null; then
      got=$(python3 - "$E" <<'PY'
import gi, sys
gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib
print(GLib.shell_parse_argv(Gio.DesktopAppInfo.new_from_filename(sys.argv[1]).get_commandline())[1][0])
PY
      ); is "the desktop reads the program's path from it" "$got" "$D/voltget"
    else note "python3-gi is not installed: the entry's path was not read back as a desktop reads it"; fi
    "$D/uninstall-user.sh" >/dev/null 2>&1; is "uninstall-user.sh leaves nothing" "$(find "$XDG_DATA_HOME" -type f -name '*voltget*' | wc -l)" 0
    exit $bad ); bad=$?
done
rm -f "$DATA/package-check-marker"
echo "== $bad check(s) failed"; [ $bad = 0 ]
