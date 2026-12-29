# The Windows installer

> **Release path (V1.0): VoltGet Setup**, the custom installer in
> `apps/installer`, built by `node apps/installer/scripts/build-setup.mjs
> --final`. Its architecture, trust boundary, scopes (current user by
> default, all users through the elevated helper), transaction, uninstall
> and QA are in [INSTALLER-ENGINEERING.md](INSTALLER-ENGINEERING.md) and
> the development records. The rest of this
> file describes the **NSIS bundle** that `tauri.conf.json` still makes
> (`npm run tauri:build -- --legacy-nsis`): kept as the reference the custom installer was
> made to match (folders, languages, registrations), not the release path.
> The NSIS configuration stays in `tauri.conf.json` because tests and the
> custom installer read its languages, identifier and registrations from it;
> the build script refuses to make the bundle without `--legacy-nsis`, so no
> NSIS installer is produced by habit, and none is ever distributed.

The NSIS bundle is built by Tauri (`npm run tauri:build`
in `apps/desktop`; see *Building a release* below). It is **unsigned** and never shipped. VoltGet Setup is signed
when the owner's certificate is given to its build (`INSTALLER-ENGINEERING.md`, *Signing*; `UPDATER.md` explains how
the updater signature is separate from it).

## What it installs

| | |
|---|---|
| Scope | Per machine (`installMode: perMachine`), with one UAC prompt. Default folder `C:\Program Files\VoltGet` (the 64-bit Program Files) |
| Program | `VoltGet.exe`, `voltget-nm-host.exe` (the browser's Native Messaging host), `voltget-cli.exe` (the command line, `CLI.md`; not on `PATH`), `uninstall.exe` |
| Resources | `extension\` (the browser extension, same version as the app), `notification-icon.png` |
| Shortcuts | Start Menu `VoltGet.lnk` for all users; a desktop shortcut too (the default, silent installs included) |
| Uninstall entry | `HKLM\…\Uninstall\VoltGet`, with version, publisher and icon |
| Toast identity | `HKLM\Software\Classes\AppUserModelId\com.voltget.desktop` (`NOTIFICATIONS.md`); the app also accepts an earlier per-user one |
| Language | the installer's selector, 16 languages; the pick is passed to the app's first run (`hooks.nsh`) |
| WebView2 | The Evergreen Runtime, from Microsoft's bootstrapper **embedded** in the installer (`webviewInstallMode: embedBootstrapper`, about 1.7 MB). Installed already (Windows 11, current Windows 10): nothing is downloaded or run. Missing: the bootstrapper downloads and installs the Evergreen Runtime, silently. If it cannot (offline, downloads from Microsoft blocked), setup stops and says so in the installer's language, with what to do (*WebView2* below). The full offline Runtime is not bundled |
| Icons | the VoltGet icon for the installer, the uninstaller, the executable and the uninstall entry |
| Artwork | the Welcome/Finish sidebar and the page header, drawn from the brand pack (`scripts/render-installer-art.py`: graphite, Volt yellow, off-white; no effects) |

## Where everything lives

| What | Where | Why |
|---|---|---|
| Program: `VoltGet.exe`, `voltget-cli.exe`, `voltget-nm-host.exe`, the extension, `uninstall.exe` | `C:\Program Files\VoltGet\` | binaries belong to the machine; users cannot change them |
| Settings, the Vault (job store), history, rules, tags, analytics, pairings | `%APPDATA%\com.voltget.desktop\state\` (Tauri's `app_data_dir` + `state`, `src-tauri/src/lib.rs`) | per user |
| Logs | `%APPDATA%\com.voltget.desktop\logs\` | per user |
| Native-messaging manifests | `%LOCALAPPDATA%\com.voltget.desktop\native-messaging\` | per user |
| Each unfinished download's resume state | `%APPDATA%\com.voltget.desktop\state\downloads\<id>\` | small, the app's own |
| Unfinished payloads | `…\com.voltget.desktop\state\staging\` for the data folder's volume; `<volume>\.VoltGet\staging\<owner>\` on others, listed in `state\staging-roots.json` | on the destination's volume (`PARTIAL-FILES.md`) |

Nothing mutable is written into Program Files; installer QA checks it.
The app data was not moved for this: it was already per user.

The app itself registers the Native Messaging host (by itself, for every
verified browser on this PC: `BROWSER-INTEGRATION.md`) and, when asked, the
`voltget:` protocol and autostart, at run time, under each user's HKCU. The
installer's hooks (`apps/desktop/src-tauri/installer/hooks.nsh`) are what take
those away again on uninstall, for the user who uninstalls.

**Elevation.** The installer asks for administrator rights once, at start
(UAC). It writes HKLM only for what belongs to the installation (the toast
identity, the installer language, the install folder): an elevated
installer's HKCU can be another account's when a standard user types an
administrator's password, so nothing the user's VoltGet needs is written
there.

## Upgrade, update and repair

* **Upgrade (N → N+1).** Running a newer installer over an install closes a
  running VoltGet first, then replaces the files in the same folder. The job
  store, settings and history are in the app data, which an upgrade does not
  touch.
* **Update mode.** The in-app updater starts the installer with
  `/P /UPDATE /R` (`UPDATER.md`). Update mode skips the uninstall hooks, so
  browser and toast registrations stay in place; `/R` relaunches VoltGet
  afterwards, and without it nothing is launched.
* **Repair.** Settings › Apps shows no *Repair* or *Modify* for VoltGet,
  on purpose: Tauri's template registers `NoRepair=1` and `NoModify=1`, and
  VoltGet keeps them. Tauri's uninstaller has no repair mode and the setup
  file is not kept after installing, so such a button could not perform a
  reliable repair. What repairs VoltGet is **running VoltGet Setup again**
  (for the installed version it offers *Add/Reinstall components*, which
  rewrites the application files and keeps settings and downloads) and
  **Browser Integration › Repair All**, which rewrites every browser's
  registration. The app also repairs its registrations at every start, so a
  broken host key never needs a reinstall.
* **From a per-user install.** Builds before this installed per user
  (`%LOCALAPPDATA%\VoltGet`). The per-machine installer finds that copy's
  uninstall entry and runs its uninstaller in update mode: its files and
  entry go, its app data, autostart and registrations stay, and the new copy
  repairs the registrations' and autostart's paths at its first start. Its
  per-user shortcuts are removed. There is one VoltGet afterwards, in
  Program Files.
* **Updates** install over Program Files, so each update asks for UAC once.

## Uninstall

The uninstaller removes the program files, both shortcuts, the uninstall
entry, the toast identity, the browser host registrations with their
manifests, and VoltGet's own `HKCU\Software\VoltGet` key. It never removes a
parent key another application shares (`NativeMessagingHosts`,
`AppUserModelId`).

### Who is cleaned up, on a PC with several Windows users

VoltGet is installed once, per machine, but each user's VoltGet registers
itself for that user, at run time, under that user's `HKCU`. The uninstaller
runs elevated, as one account, and removes:

| Scope | Removed | Not removed |
|---|---|---|
| **Application files** | `C:\Program Files\VoltGet\` (the three executables, the extension, the notification icon, `uninstall.exe`), the all-users Start Menu shortcut, the desktop shortcut | — |
| **Machine-wide (`HKLM`)** | the uninstall entry; `Software\Classes\AppUserModelId\com.voltget.desktop` (toast identity); `Software\VoltGet` `InstallerLanguage` and the remembered install folder (`Software\VoltGet\VoltGet`); `Software\VoltGet` itself when empty | keys shared with other applications (`AppUserModelId`) |
| **The uninstalling account (`HKCU`)** | `com.voltget.native` under Chrome's, Edge's, Brave's and Firefox's `NativeMessagingHosts`, and the manifests they point at; the `Run` and `StartupApproved\Run` values named `VoltGet`; `VoltGet.Magnet`, `VoltGet.Torrent`, VoltGet's `.torrent` Open-with entry, `Software\VoltGet\Capabilities` and its `RegisteredApplications` value; an earlier per-user toast identity; `Software\VoltGet` (install folder, installer language). Its app data only when *Delete the application data* is ticked | the shared parents (`NativeMessagingHosts`, `Run`, `.torrent`, `magnet`), and the user's own default-app choice |
| **Every other Windows user** | nothing | whatever their own VoltGet registered: browser host keys and manifests, the autostart value, the magnet and `.torrent` ProgIDs, the Default Apps entry, and their app data |

*The uninstalling account* is the account the elevated uninstaller runs as.
For an administrator that is their own account. For a standard user who
types an administrator's password at the UAC prompt, it is **the
administrator's** account: the standard user's own registrations then stay,
like any other user's.

**Why other users are left alone.** Reaching another user's registrations
from one uninstall session means loading their registry hive
(`NTUSER.DAT`): impossible while they are signed in, unsafe on roaming or
redirected profiles, and not something an uninstaller should do behind
their back. VoltGet prefers the safe Windows behaviour. What is left behind
is inert: every entry names an executable that no longer exists.

* A browser that tries to start the host reports it cannot find it; the
  extension then shows VoltGet as not connected. Nothing else changes.
* Windows skips a startup entry whose program is missing (Task Manager may
  list it without a name until it is removed).
* A magnet link or `.torrent` file still associated with VoltGet makes
  Windows ask for another app.

Such a user removes their own entries by signing in and uninstalling VoltGet
there (after reinstalling it), or by choosing other default apps; installing
VoltGet again repairs every entry at its first start instead. A per-user
clean-up at each user's next sign-in (Windows *Active Setup*) would reach
them, at the cost of a machine-wide key that outlives VoltGet and commands
run in other users' sessions; it is not implemented.

**Remove the application, or the application and its data.** The app data
(`%APPDATA%\com.voltget.desktop`, `%LOCALAPPDATA%\com.voltget.desktop`: the
Vault, settings, history, and every unfinished download's resume state and
payload) is kept unless the user ticks *Delete the application data* in the
interactive uninstaller, off by default. A silent uninstall always keeps it,
so an uninstall never loses an unfinished download by accident. With the box
ticked, the uninstaller also runs `voltget-cli remove-staging --data
"%APPDATA%\com.voltget.desktop\state"` (corrected in MASTER PROMPT 2: an
earlier hook named the Local folder, where the list is not, and removed
nothing) before
anything is deleted: it removes the staging folders that data folder made on
other volumes (`<volume>\.VoltGet\staging\<owner>`, and `.VoltGet` itself
when empty), and nothing else: a path in the list that is not shaped like
VoltGet's own staging folder is skipped. It never deletes a destination
folder or a finished file. (The checkbox keeps Tauri's wording in each
language; overriding the 16 language files for one label was judged riskier
than the label.)

**Fixed in this phase:** Tauri's installer remembers the install folder in
`HKCU\Software\VoltGet\VoltGet` and forgets it only when the app data is
deleted too. Every ordinary uninstall left that key behind, and the next
install silently went back to the old folder even after it was gone. The
uninstall hook now removes it (test:
`toast::tests::the_uninstaller_forgets_the_install_folder`).

## Installer QA

`test-support/installer/qa.sh` runs the whole cycle silently against two
real installers, and is run by hand before a release, **from an elevated
shell** (a per-machine installer needs administrator rights; the script
refuses rather than raise UAC prompts) on a machine where VoltGet is not
installed (it refuses otherwise). It never launches the installed app, whose
release build would use the real app data. With `PERUSER_INSTALLER` set to
an earlier per-user setup, it first installs that and checks the new
installer replaces it.

```
# build N and N+1: set a version, build, copy the installer; repeat; restore
node scripts/version.js set 0.1.1
npx tauri build            (in apps/desktop)
node scripts/version.js set 0.1.0
git checkout -- Cargo.lock apps/desktop/src-tauri/Cargo.lock
bash test-support/installer/qa.sh <folder with both installers>
```

It checks, in order:

0. **(optional) A per-user install** that step 1 must replace: afterwards its
   files, entry and Start Menu shortcut are gone.
1. **Clean install of N:** Program Files; the HKLM uninstall entry's version
   and icon; program, host, extension (at N's version), icon and uninstaller
   present; all-users Start Menu shortcut; HKLM toast identity pointing into
   the install; nothing mutable beside the program; nothing launched.
2. **Upgrade to N+1 with VoltGet running** (a stand-in process named
   `VoltGet.exe`): the running copy is closed first; entry and extension move
   to N+1; one install location.
3. **Update mode** without `/R`: installs, launches nothing.
4. **Repair:** deleted files are restored.
5. **The staging clean-up command** the uninstaller runs: on a scratch data
   folder, VoltGet's own staging folder goes and a listed folder it does not
   own stays.
6. **Uninstall:** files, entry, toast identity, `HKLM\Software\VoltGet` and
   `HKCU\Software\VoltGet`, both shortcuts gone; the shared
   `AppUserModelId` parent as it was; the app data byte-for-byte as it was.

Result on 2026-09-25, Windows 11 Pro 26200, unsigned 0.1.0 → 0.1.1, per
user: **30 passed, 0 failed.** The first run found the leftover
install-folder key described above; the fix was verified by the second.

The per-machine cycle has **not been run yet**: it needs an elevated shell
(a UAC approval only the machine's owner can give). The hooks, configuration
and artwork are checked by `installer_tests.rs`, and the installer builds.

### Not covered

* **SmartScreen and signing.** An unsigned installer gets the "Windows
  protected your PC" prompt when downloaded from the internet; only a code
  signing certificate with reputation removes it. Out of scope.
* **A machine without WebView2** (Windows 10 LTSC, for instance): the
  embedded bootstrapper needs a network connection there. The paths are
  checked in the generated script and `installer_tests.rs`, not on such a
  machine (*WebView2* below).
* **A per-user install:** no longer offered. `installMode: both` would add
  a mode page and a second set of paths for the updater and every
  registration; per machine is the recommended layout and the only one.
* **A branded bootstrapper** (a custom Welcome, Customize, Browser and
  Complete flow drawn in VoltGet's own UI) is not built: the stock Tauri
  wizard carries VoltGet's artwork and icons, and browser setup happens in
  the app at first start (the first-launch card), where its status is live.
  A bootstrapper around the same NSIS backend remains the path to a fully
  custom flow; it would need interactive installer QA on a real machine.
* **Dark installer title bar:** NSIS draws its own window; the stock wizard
  follows the system's light frame.

## WebView2

VoltGet's window is a WebView2 control, so the Evergreen WebView2 Runtime
must be present. The installer's WebView2 step (Tauri's), before anything is
installed:

| Case | What happens |
|---|---|
| Runtime installed (Windows 11; Windows 10 with current updates) | Detected in the registry (`EdgeUpdate\Clients\{F3017226-…}` `pv`, machine or user); nothing is extracted, downloaded or run |
| Missing, online | The embedded Microsoft bootstrapper (`MicrosoftEdgeWebview2Setup.exe`, signed by Microsoft) runs silently, downloads the Evergreen Runtime and installs it; setup continues |
| Missing, offline | The bootstrapper fails; setup stops before installing VoltGet and shows the message below |
| Missing, downloads from Microsoft blocked (proxy, firewall, policy) | Same as offline |
| Update mode (`/UPDATE`, the in-app updater) | The step is skipped: an installed VoltGet already had the Runtime |

The message (`hooks.nsh`, `.onInstFailed`, in all 16 installer languages)
says VoltGet needs the WebView2 Runtime and setup could not install it; to
check the PC is online and downloads from Microsoft are not blocked, then
run VoltGet Setup again; and, on a PC that cannot go online, to install the
WebView2 Runtime first (Microsoft's Evergreen Standalone Installer) and then
run VoltGet Setup again. It appears only when the Runtime is still missing
after the failure. A silent install shows nothing and exits with NSIS's
failure code.

**Not bundled:** the full offline Runtime (about 180 MB) would multiply the
installer's size for the few PCs without WebView2 and without internet. If
that case needs serving, a separate offline installer can be built from the
same configuration with `webviewInstallMode: offlineInstaller`; it is not
built today.

**Checked:** the configuration, the generated script's WebView2 step and the
failure message (`installer_tests.rs`, the built installer); on the build
machine the Runtime is registered where the step looks (`WOW6432Node`, 64-bit
Windows), so the step would skip. **Not run:** the installer itself here (a
per-machine install needs a UAC approval), and the missing-online,
missing-offline and blocked cases, which need a PC without the Runtime (it
cannot be removed from Windows 11; no such PC or VM was available).

## Building a release

```
npm run tauri:build -- --legacy-nsis --media-cache <cache>   (in apps/desktop; the legacy NSIS bundle, never a release)
npm run check:release        (the same folder: python ../../scripts/check-release-binaries.py)
```

**No build-machine paths.** A release binary would otherwise carry the
build machine's absolute paths in panic locations, `file!()` and the C
libraries' `__FILE__`: the checkout (the developer's user name and folders)
and cargo's registry under their profile. `scripts/tauri-build.mjs` runs
the build with `apps/desktop/scripts/release-flags.mjs`, which remaps them
for every cargo build it starts, the sidecars included:

* rustc: `--remap-path-prefix` maps the checkout to nothing (paths read
  `crates\voltget-core\src\…`), cargo's home to `cargo\` and rustup's to
  `rustup\`, through `CARGO_ENCODED_RUSTFLAGS` so paths with spaces survive;
* C and C++ (MSVC): `/d1trimfile:` strips the same prefixes, through
  `CFLAGS`/`CXXFLAGS` read shell-style (`CC_SHELL_ESCAPED_FLAGS`). Each
  prefix is given twice, long and in its 8.3 form (`CARGO~1`): aws-lc-sys
  compiles from the 8.3 form of its folder to stay under `MAX_PATH`, and
  `/d1trimfile` compares text.

Debug builds are not remapped. `check-release-binaries.py` then scans every
shipped file: the three executables, the setup's stub, its LZMA payload
decompressed, and an uncompressed rebuild of the same generated
`installer.nsi` (so the uninstaller is read as plain bytes too). It fails on
the checkout's path, the profile path, the user name in a path, cargo's or
rustup's home (each also in its 8.3 form), or the earlier product name,
in UTF-8 or UTF-16, and prints each executable's VERSIONINFO.

**Version information.** Every VoltGet executable carries CompanyName `KazeKode`,
ProductName `VoltGet`, the release version as FileVersion and
ProductVersion, its own FileDescription, InternalName and OriginalFilename,
and the copyright:

| File | FileDescription | From |
|---|---|---|
| `VoltGet.exe` | VoltGet | `tauri-build` (tauri.conf.json) plus `[package.metadata.tauri-winres]` |
| `voltget-cli.exe` | VoltGet Command Line | `crates/voltget-versioninfo`, from its `build.rs` |
| `voltget-nm-host.exe` | VoltGet Browser Native Messaging Host | the same |
| `VoltGet_<version>_x64-setup.exe` | VoltGet | Tauri's template, plus CompanyName, InternalName and OriginalFilename from `hooks.nsh` |

The version is `[workspace.package] version` everywhere (`scripts/version.js`
keeps the app crate equal to it); nothing repeats it. The setup's
FileDescription stays Tauri's (a second definition of a key Tauri writes is
a compile error).
