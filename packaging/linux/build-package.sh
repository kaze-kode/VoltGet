#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Build VoltGet's Linux packages from a stage folder (packaging/linux/stage.sh makes one):
#   build-package.sh <stage-dir> <out-dir> <version> <label>
# Runs on Linux (dpkg-deb, python3), as an ordinary user; files are root-owned inside the packages.
#
# <stage-dir> layout (all required; bin/voltget may be left out for a command-line-only package):
#   bin/{voltget,voltget-cli,voltget-nm-host}  release programs; bin/voltget-install-update for the .deb alone
#   extension/manifest.json ...                the browser extension, unpacked, with its icons
#   media/{ffmpeg,yt-dlp,quickjs}/..., media/manifest.json, NOTICE.txt, LICENSES/  (stage-media.mjs --platform linux)
#   icons/icon-<n>.png, icons/voltget-app-icon.svg
#   THIRD-PARTY-NOTICES.txt, README-LINUX.txt, CHANGELOG-LINUX.txt
#   packaging/  a copy of packaging/linux (desktop entry, metainfo, maintainer scripts, tarball scripts, copyright)
# Environment:
#   VOLTGET_MAINTAINER   "Name <address>" for the .deb. Required, unless VOLTGET_ALLOW_PLACEHOLDER_MAINTAINER=1,
#                        which names KazeKode without an address and says "not for publication" in the description.
#                        The identity is an owner input: this script never invents one.
#   VOLTGET_HOMEPAGE     optional Homepage: field; left out when unset.
#   SOURCE_DATE_EPOCH    optional; the time of every file in both packages (default: the CLI program's time).
# Makes <out-dir>/voltget_<version>_amd64.deb, voltget-<version>-linux-x86_64.tar.gz and SHA256SUMS.
set -euo pipefail
S=$(cd "$1" && pwd); O=$2; V=$3; LABEL=$4
case "$V" in *[!A-Za-z0-9.+~-]*|'') echo "bad version '$V'" >&2; exit 2;; esac
P=$S/packaging
MAINT=${VOLTGET_MAINTAINER:-}
if [ -z "$MAINT" ]; then
  [ "${VOLTGET_ALLOW_PLACEHOLDER_MAINTAINER:-0}" = 1 ] || { echo "VOLTGET_MAINTAINER is not set (the approved maintainer identity is an owner input)" >&2; exit 2; }
  MAINT="KazeKode (no public address yet) <maintainer-not-set@invalid>"; LABEL="$LABEL, unsigned, not for publication: no maintainer address is approved yet"
else
  # An address nobody can write to is a placeholder too: V1.0.0 Final went out with one, unmarked.
  case "$MAINT" in
    *.invalid\>|*@invalid\>|*@example.*|*@localhost\>) echo "VOLTGET_MAINTAINER is a placeholder address; leave it unset with VOLTGET_ALLOW_PLACEHOLDER_MAINTAINER=1 for a package that is not for publication" >&2; exit 2;;
    *?' <'?*@?*.?*\>) ;;
    *) echo "VOLTGET_MAINTAINER must read \"Name <address>\"" >&2; exit 2;;
  esac
fi
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(stat -c %Y "$S/bin/voltget-cli")}
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
R=$W/root; L=$R/usr/lib/voltget; D=$R/usr/share/doc/voltget
mkdir -p "$R/DEBIAN" "$L" "$R/usr/bin" "$D"
GUI=0; [ -f "$S/bin/voltget" ] && GUI=1
for b in voltget voltget-cli voltget-nm-host; do
  [ -f "$S/bin/$b" ] || { [ "$b" = voltget ] && continue; echo "missing $b" >&2; exit 2; }
  install -m 0755 "$S/bin/$b" "$L/$b"
  strip --strip-unneeded "$L/$b"
done
ln -s ../lib/voltget/voltget-cli "$R/usr/bin/voltget-cli"
# Installs an update of this package, as root, once its signature verifies (com.voltget.update.policy).
if [ $GUI = 1 ]; then
  [ -f "$S/bin/voltget-install-update" ] || { echo "missing voltget-install-update" >&2; exit 2; }
  install -m 0755 "$S/bin/voltget-install-update" "$L/voltget-install-update"
  strip --strip-unneeded "$L/voltget-install-update"
fi
# The browser extension: the app looks for <exe dir>/extension/manifest.json (apps/slint-native/src/browser.rs).
[ -f "$S/extension/manifest.json" ] || { echo "missing extension/manifest.json" >&2; exit 2; }
cp -r "$S/extension" "$L/extension"
# The media helpers: the app looks for <exe dir>/media/<tool>/<file> and hashes it again before every run.
[ -f "$S/media/manifest.json" ] || { echo "missing media/manifest.json (stage-media.mjs --platform linux)" >&2; exit 2; }
cp -r "$S/media" "$L/media"
find "$L" -type d -exec chmod 0755 {} +
find "$L/extension" "$L/media" -type f -exec chmod 0644 {} +
python3 - "$L/media" <<'PY'
import hashlib, json, os, sys
root = sys.argv[1]
for tool in json.load(open(os.path.join(root, 'manifest.json')))['tools']:
    for f in tool['files']:
        p = os.path.join(root, f['path'])
        if hashlib.sha256(open(p, 'rb').read()).hexdigest() != f['sha256']:
            sys.exit(f"media: {f['path']} is not the pinned build")
        m = f.get('mode', 0o644)
        os.chmod(p, int(m, 8) if isinstance(m, str) else m)
print('media: every pinned file matches its SHA-256')
PY
DEPENDS="libc6 (>= 2.35)"
if [ $GUI = 1 ]; then
  ln -s ../lib/voltget/voltget "$R/usr/bin/voltget"
  install -D -m 0644 "$P/com.voltget.update.policy" "$R/usr/share/polkit-1/actions/com.voltget.update.policy"
  install -D -m 0644 "$P/com.voltget.desktop.desktop" "$R/usr/share/applications/com.voltget.desktop.desktop"
  install -D -m 0644 "$P/com.voltget.desktop.metainfo.xml" "$R/usr/share/metainfo/com.voltget.desktop.metainfo.xml"
  for n in 16 24 32 48 64 128 256 512; do
    install -D -m 0644 "$S/icons/icon-$n.png" "$R/usr/share/icons/hicolor/${n}x${n}/apps/com.voltget.desktop.png"
  done
  install -D -m 0644 "$S/icons/voltget-app-icon.svg" "$R/usr/share/icons/hicolor/scalable/apps/com.voltget.desktop.svg"
  # Linked (readelf -d; check-elf.sh holds them to linux-needed.txt): libc, libm, libgcc_s, libssl3/libcrypto3,
  # libfontconfig. Loaded with dlopen when the window opens (winit, Slint, AccessKit): the X11/XCB/xkbcommon or the
  # Wayland client libraries, and EGL/GL for hardware drawing (software drawing without them).
  DEPENDS="$DEPENDS, libgcc-s1, zlib1g, libssl3 | libssl3t64, libfontconfig1, libfreetype6, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxrandr2, libwayland-client0, libwayland-cursor0, libwayland-egl1, fonts-dejavu-core | fonts-noto-core"
fi
install -m 0644 "$S/THIRD-PARTY-NOTICES.txt" "$D/THIRD-PARTY-NOTICES.txt"
install -m 0644 "$S/README-LINUX.txt" "$D/README-LINUX.txt"
gzip -9n < "$S/CHANGELOG-LINUX.txt" > "$D/CHANGELOG-LINUX.txt.gz"
# Debian's own changelog format (Policy 4.4): this version's entry, which names the full list of changes.
{
  echo "voltget ($V) unstable; urgency=medium"; echo
  echo "  * The changes of this version and of the previews before it are in"
  echo "    /usr/share/doc/voltget/CHANGELOG-LINUX.txt.gz."; echo
  echo " -- $MAINT  $(LC_ALL=C date -u -R -d "@$SOURCE_DATE_EPOCH")"
} | gzip -9n > "$D/changelog.gz"
chmod 0644 "$D/changelog.gz" "$D/CHANGELOG-LINUX.txt.gz"
install -m 0644 "$P/copyright" "$D/copyright"
for m in voltget.1 voltget-cli.1; do
  { [ $GUI = 0 ] && [ $m = voltget.1 ]; } && continue
  mkdir -p "$R/usr/share/man/man1"; sed "s/@VERSION@/$V/" "$P/$m" | gzip -9n > "$R/usr/share/man/man1/$m.gz"; chmod 0644 "$R/usr/share/man/man1/$m.gz"
done
# Policy 5.6.20: every file rounded up to a KiB, one KiB for each folder and link (du would count disk blocks, which vary).
SIZE=$(find "$R/usr" -printf '%y %s\n' | awk '{ n += $1 == "f" ? int(($2 + 1023) / 1024) : 1 } END { print n }')
{
  echo "Package: voltget"
  echo "Version: $V"
  echo "Architecture: amd64"
  echo "Maintainer: $MAINT"
  echo "Installed-Size: $SIZE"
  echo "Depends: $DEPENDS"
  echo "Recommends: pkexec | policykit-1, xdg-utils, xdg-desktop-portal, gnome-keyring | kwalletmanager | keepassxc, 7zip"
  echo "Suggests: 7zip-rar, clamav"
  echo "Section: net"
  echo "Priority: optional"
  [ -n "${VOLTGET_HOMEPAGE:-}" ] && echo "Homepage: $VOLTGET_HOMEPAGE"
  echo "Description: download manager with segmented downloads, torrents and browser capture"
  echo " VoltGet downloads files over HTTP(S), FTP and BitTorrent, splits large"
  echo " downloads over several connections and resumes them after a restart. It"
  echo " takes links from Chromium-family browsers and Firefox through its"
  echo " extension, and reads video and audio pages with the bundled yt-dlp and"
  echo " FFmpeg."
  echo " ."
  echo " KazeKode - Engineered to Flow."
  echo " ."
  echo " Build: $LABEL."
  echo " Read /usr/share/doc/voltget/README-LINUX.txt first."
} > "$R/DEBIAN/control"
if [ $GUI = 1 ]; then
  install -m 0755 "$P/deb-postinst" "$R/DEBIAN/postinst"
  install -m 0755 "$P/deb-postrm" "$R/DEBIAN/postrm"
fi
( cd "$R" && find usr -type f -print0 | sort -z | xargs -0 md5sum ) > "$R/DEBIAN/md5sums"; chmod 0644 "$R/DEBIAN/md5sums"
find "$R" -type d -exec chmod 0755 {} +
find "$R" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
mkdir -p "$O"
dpkg-deb --root-owner-group -Zxz --build "$R" "$O/voltget_${V}_amd64.deb" >/dev/null
# The portable .tar.gz: the same programs, extension and helpers. Unpack anywhere and run ./voltget;
# ./install-user.sh adds a menu entry for this user only (no root).
T=$W/voltget-$V-linux-x86_64; mkdir -p "$T"
cp -a "$L/." "$T/"
rm -f "$T/voltget-install-update"   # the .deb's: this folder's files are replaced by VoltGet itself
cp "$D/THIRD-PARTY-NOTICES.txt" "$D/README-LINUX.txt" "$D/copyright" "$T/"
cp "$S/CHANGELOG-LINUX.txt" "$T/CHANGELOG-LINUX.txt"
if [ $GUI = 1 ]; then
  mkdir -p "$T/share"
  cp "$P/com.voltget.desktop.desktop" "$P/com.voltget.desktop.metainfo.xml" "$T/share/"
  cp "$S/icons/icon-256.png" "$T/share/com.voltget.desktop.png"
  cp "$S/icons/voltget-app-icon.svg" "$T/share/com.voltget.desktop.svg"
fi
install -m 0755 "$P/install-user.sh" "$T/install-user.sh"
install -m 0755 "$P/uninstall-user.sh" "$T/uninstall-user.sh"
find "$T" -type d -exec chmod 0755 {} +
find "$T" -maxdepth 1 -type f ! -name voltget ! -name voltget-cli ! -name voltget-nm-host ! -name '*.sh' -exec chmod 0644 {} +
find "$T" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
tar --owner=0 --group=0 --numeric-owner --sort=name --mtime="@$SOURCE_DATE_EPOCH" -C "$W" -cf - "voltget-$V-linux-x86_64" | gzip -9n > "$O/voltget-$V-linux-x86_64.tar.gz"
( cd "$O" && sha256sum "voltget_${V}_amd64.deb" "voltget-$V-linux-x86_64.tar.gz" > SHA256SUMS && cat SHA256SUMS )
dpkg-deb -I "$O/voltget_${V}_amd64.deb" | sed -n '1,30p'
