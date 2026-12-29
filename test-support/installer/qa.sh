#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# VoltGet installer QA: install N per machine (Program Files), upgrade to N+1
# with the app "running", update mode, repair, the uninstaller's staging
# clean-up, uninstall. Optionally first: an earlier per-user install that N
# must replace. Silent throughout; the installed app is never launched (it
# would use the real app data). Only VoltGet's own registrations are created
# and removed; the app data is compared before and after.
#
#   bash test-support/installer/qa.sh <folder holding both installers> [N] [N+1]
#   PERUSER_INSTALLER=<an earlier per-user VoltGet setup.exe> bash test-support/installer/qa.sh ...
#
# N and N+1 default to 0.1.0 and 0.1.1. Build them with docs/INSTALLER.md.
# A per-machine installer needs administrator rights: run this from an
# elevated shell (it refuses otherwise, rather than raise UAC prompts). It
# refuses to run where VoltGet is already installed.
set -u
# Git Bash would rewrite /S, /v, /FI as paths.
export MSYS_NO_PATHCONV=1
DIR="${1:?usage: qa.sh <folder holding both installers> [N] [N+1]}"
VN="${2:-0.1.0}"; VN1="${3:-0.1.1}"
N="$DIR/VoltGet_${VN}_x64-setup.exe"
N1="$DIR/VoltGet_${VN1}_x64-setup.exe"
# Scratch: snapshots, the stand-in process, the staging fixture; never in the repo.
QA="$(mktemp -d)"
UNKEY='HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet'
USER_UNKEY='HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet'
AUMID='HKLM\Software\Classes\AppUserModelId\com.voltget.desktop'
PF="$(cygpath -u "${PROGRAMW6432:-$PROGRAMFILES}")"
ALLUSERS_MENU="$(cygpath -u "$PROGRAMDATA")/Microsoft/Windows/Start Menu/Programs"
PASS=0; FAIL=0
ok()   { echo "PASS  $*"; PASS=$((PASS+1)); }
bad()  { echo "FAIL  $*"; FAIL=$((FAIL+1)); }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
regval() { reg query "$1" /v "$2" 2>/dev/null | awk -v n="$2" '$1==n {sub(/^[ \t]*[^ \t]+[ \t]+[^ \t]+[ \t]+/,""); print}'; }
snapshot() {
  { find "$APPDATA/com.voltget.desktop" -printf '%P %s %T@\n' 2>/dev/null | sort
    find "$LOCALAPPDATA/com.voltget.desktop" -maxdepth 2 -printf '%P %y\n' 2>/dev/null | sort; } > "$1"
}
wait_gone() { for _ in $(seq 1 60); do [ -e "$1" ] || return 0; sleep 1; done; return 1; }

[ -f "$N" ] && [ -f "$N1" ] || { echo "installers missing"; exit 2; }
net session >/dev/null 2>&1 || { echo "run this from an elevated shell: a per-machine installer needs administrator rights"; exit 2; }
reg query "$UNKEY" >/dev/null 2>&1 && { echo "VoltGet is already installed here; refusing to touch it"; exit 2; }
reg query "$USER_UNKEY" >/dev/null 2>&1 && [ -z "${PERUSER_INSTALLER:-}" ] && { echo "a per-user VoltGet is installed here; refusing to touch it"; exit 2; }
PARENT_BEFORE=$(reg query "HKLM\Software\Classes\AppUserModelId" >/dev/null 2>&1 && echo yes || echo no)
NM_EMPTY_BEFORE=$([ -d "$LOCALAPPDATA/com.voltget.desktop/native-messaging" ] && echo yes || echo no)
snapshot "$QA/data-before.txt"

if [ -n "${PERUSER_INSTALLER:-}" ]; then
  echo "== 0. an earlier per-user install, to be replaced"
  "$PERUSER_INSTALLER" /S; sleep 2
  OLD=$(regval "$USER_UNKEY" InstallLocation | tr -d '"'); OLD=$(cygpath -u "$OLD" 2>/dev/null || echo "$OLD")
  check "the per-user copy is installed"          '[ -f "$OLD/VoltGet.exe" ]'
fi

echo "== 1. clean install of N ($VN), per machine"
"$N" /S; sleep 2
INST=$(regval "$UNKEY" InstallLocation | tr -d '"')
[ -z "$INST" ] && INST="$PF/VoltGet"
INST=$(cygpath -u "$INST" 2>/dev/null || echo "$INST")
echo "   installed at: $INST"
check "it installs to Program Files"              '[ "$INST" = "$PF/VoltGet" ]'
check "the uninstall entry is per machine and says N" '[ "$(regval "$UNKEY" DisplayVersion)" = "$VN" ]'
check "VoltGet.exe is installed"                  '[ -f "$INST/VoltGet.exe" ]'
check "the native messaging host is installed"    '[ -f "$INST/voltget-nm-host.exe" ]'
check "the voltget-cli command line is installed" '[ -f "$INST/voltget-cli.exe" ]'
check "the browser extension is installed"        '[ -f "$INST/extension/manifest.json" ]'
check "the extension is the release version"      'grep -q "\"version\": \"$VN\"" "$INST/extension/manifest.json"'
check "the notification icon is installed"        '[ -f "$INST/notification-icon.png" ]'
check "the uninstaller is installed"              '[ -f "$INST/uninstall.exe" ]'
check "the Start Menu shortcut is for all users"  '[ -f "$ALLUSERS_MENU/VoltGet.lnk" ]'
check "the toast identity is registered per machine" '[ "$(regval "$AUMID" DisplayName)" = "VoltGet" ]'
check "the toast icon points into the install"    'regval "$AUMID" IconUri | grep -qi "Program Files.*notification-icon.png"'
check "the uninstall entry has an icon"           '[ -n "$(regval "$UNKEY" DisplayIcon)" ]'
check "nothing mutable is written beside the program" '[ -z "$(find "$INST" -name "*.json" -newer "$INST/uninstall.exe" -not -path "*/extension/*" 2>/dev/null)" ]'
check "nothing was launched"                      '! tasklist /FI "IMAGENAME eq VoltGet.exe" | grep -qi VoltGet.exe'
if [ -n "${PERUSER_INSTALLER:-}" ]; then
  check "the per-user copy's files are gone"      '[ ! -f "$OLD/VoltGet.exe" ]'
  check "the per-user uninstall entry is gone"    '! reg query "$USER_UNKEY" >/dev/null 2>&1'
  check "its Start Menu shortcut is gone"         '[ ! -f "$APPDATA/Microsoft/Windows/Start Menu/Programs/VoltGet.lnk" ]'
fi

echo "== 2. upgrade to N+1 ($VN1) while VoltGet is running"
mkdir -p "$QA/standin" && cp "$SYSTEMROOT/System32/PING.EXE" "$QA/standin/VoltGet.exe"
"$QA/standin/VoltGet.exe" -n 120 127.0.0.1 >/dev/null 2>&1 &
sleep 1
check "a stand-in VoltGet.exe is running"         'tasklist /FI "IMAGENAME eq VoltGet.exe" | grep -qi VoltGet.exe'
"$N1" /S; sleep 3
check "the running copy was closed first"         '! tasklist /FI "IMAGENAME eq VoltGet.exe" | grep -qi VoltGet.exe'
check "the uninstall entry says N+1"              '[ "$(regval "$UNKEY" DisplayVersion)" = "$VN1" ]'
check "the extension moved with the release"      'grep -q "\"version\": \"$VN1\"" "$INST/extension/manifest.json"'
check "still one install location"                '[ -f "$INST/VoltGet.exe" ]'

echo "== 3. update mode (as the in-app updater runs it), without /R"
"$N1" /S /UPDATE; sleep 3
check "update mode installs"                      '[ "$(regval "$UNKEY" DisplayVersion)" = "$VN1" ]'
check "update mode does not relaunch without /R"  '! tasklist /FI "IMAGENAME eq VoltGet.exe" | grep -qi VoltGet.exe'

echo "== 4. repair: a missing file is put back"
rm -f "$INST/notification-icon.png" "$INST/voltget-nm-host.exe"
"$N1" /S; sleep 3
check "the missing icon was restored"             '[ -f "$INST/notification-icon.png" ]'
check "the missing host was restored"             '[ -f "$INST/voltget-nm-host.exe" ]'

echo "== 5. the uninstaller's staging clean-up (its command, on a scratch data folder)"
mkdir -p "$QA/data" "$QA/vol/.VoltGet/staging/0123456789abcdef" "$QA/vol/Downloads"
echo x > "$QA/vol/.VoltGet/staging/0123456789abcdef/1.part"; echo keep > "$QA/vol/Downloads/mine.txt"
printf '["%s","%s"]' "$(cygpath -m "$QA/vol/.VoltGet/staging/0123456789abcdef")" "$(cygpath -m "$QA/vol/Downloads")" > "$QA/data/staging-roots.json"
"$INST/voltget-cli.exe" remove-staging --data "$(cygpath -w "$QA/data")" >/dev/null
check "VoltGet's own staging folder is removed"   '[ ! -e "$QA/vol/.VoltGet" ]'
check "a folder it does not own is left alone"    '[ -f "$QA/vol/Downloads/mine.txt" ]'

echo "== 6. uninstall"
"$INST/uninstall.exe" /S
wait_gone "$INST/VoltGet.exe"; sleep 3
check "the program files are gone"                '[ ! -f "$INST/VoltGet.exe" ]'
check "the uninstall entry is gone"               '! reg query "$UNKEY" >/dev/null 2>&1'
check "the toast identity is gone"                '! reg query "$AUMID" >/dev/null 2>&1'
check "VoltGet's own machine key is gone"         '! reg query "HKLM\Software\VoltGet" >/dev/null 2>&1'
check "VoltGet's own user key is gone"            '! reg query "HKCU\Software\VoltGet" >/dev/null 2>&1'
check "the Start Menu shortcut is gone"           '[ ! -f "$ALLUSERS_MENU/VoltGet.lnk" ]'
check "the desktop shortcut is gone"              '[ ! -f "$(cygpath -u "$PUBLIC")/Desktop/VoltGet.lnk" ]'
check "the AppUserModelId parent is as it was"    '[ "$(reg query "HKLM\Software\Classes\AppUserModelId" >/dev/null 2>&1 && echo yes || echo no)" = "$PARENT_BEFORE" ]'

# The uninstaller removes the (empty) native-messaging folder it cleans; put
# back exactly what was there before.
if [ "$NM_EMPTY_BEFORE" = yes ] && [ ! -d "$LOCALAPPDATA/com.voltget.desktop/native-messaging" ]; then
  mkdir -p "$LOCALAPPDATA/com.voltget.desktop/native-messaging"
  echo "   (restored the empty native-messaging folder the uninstaller removed)"
fi
snapshot "$QA/data-after.txt"
check "the user's app data is exactly as it was"  'diff -q "$QA/data-before.txt" "$QA/data-after.txt" >/dev/null'
rm -rf "$QA"

echo
echo "installer QA: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
