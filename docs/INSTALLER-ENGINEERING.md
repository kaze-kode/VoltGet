# VoltGet Direct Installer — engineering

The approved visual design is the development records (locked). This file is
how the real installer implements it. The audit it rests on is
the development records.

## Decision

**VoltGet Setup is a small Rust program with three parts:**

| Part | What | Runs |
|---|---|---|
| `VoltGet-Setup.exe` (UI) | a native window (Slint, software renderer; no WebView2) showing the approved design, and the transactional install engine | **unelevated**, always |
| the same exe in helper mode (`--elevated-helper`) | the engine's machine-wide half, driven stage by stage over a private anonymous-pipe channel | elevated by UAC, only for *All users*, only while installing |
| `uninstall.exe` | the uninstaller: native Windows dialogs, the same engine | unelevated; elevates itself only to remove an all-users install |

The payload (the app's files) is embedded in the setup, compressed per file
(zstd) and described by a manifest with SHA-256 per file.

### Why not the alternatives

| | NSIS custom pages | NSIS payload + custom bootstrapper | **Rust setup (chosen)** |
|---|---|---|---|
| Approved UI | bitmaps and nsDialogs: no Inter, no SVG logo, no segmented bar | faithful | faithful: the design's tokens, Inter, the SVG logo |
| Scope + UAC | `MultiUser.nsh` elevates admins at start (`Highest`); declining = setup never opens | two installers to keep in step | unelevated UI; UAC only when machine work begins; declining returns to the window |
| Real progress | file copy only | NSIS progress must be scraped | every byte and operation is the engine's own |
| Rollback | none | none in the NSIS part | journal; every operation undoable |
| Updater (`/P /UPDATE /R`) | kept | kept | kept, and the per-machine CreateProcess/740 defect is gone |
| Size | smallest stub | stub + host | the window's code and fonts on top of the stub (the build record has the size); no runtime to install |
| Attack surface | broad (elevated from first frame) | broad | elevated code limited to a fixed request schema |
| Maintenance | copy of Tauri's 977-line template | two | one Rust project, tested like the rest |

VoltGet itself is the native Slint application (`apps/slint-native`, built by
`scripts/release-build.mjs`). Since Round 88 the setup window is native too:
Slint 1.18.1 with its software renderer on winit, the toolkit the app uses,
and the app's Inter files compiled in. Nothing needs WebView2, so the setup
carries no bootstrapper and never starts `msedgewebview2.exe`. (Before Round
88 the window was a Tauri/WebView2 page; `apps/desktop` remains only as the
rollback build.)

## Layout

```
apps/installer/                 own cargo workspace and lockfile (not the root's)
  engine/                       voltget-installer: no UI, fully unit-tested
    scope.rs     scopes, default folders, folder validation
    payload.rs   payload format: pack, read, verify
    plan.rs      stages and operations for one install
    txn.rs       the transaction: journal, progress, cancel, rollback, commit
    sys/         registry, shortcuts, known folders, pipes, process identity,
                 ACLs, Restart Manager (Windows)
    existing.rs  installed copies, versions, scope conflicts
    helper.rs    the elevated helper's request schema and validation
    uninstall.rs removal
    bin/voltget-pack.rs   builds a payload from a built app
  setup/                        VoltGet-Setup.exe (Slint; UI in setup/ui)
    ui/setup.slint              the six screens (language, welcome, advanced,
                                installing, complete, problem), tokens and strings
    ui/locales/                 languages.json and one catalog per language
    src/app.rs                  the window: state, wiring, the install thread
    src/text.rs                 codes → sentences (numbers, sizes, folders, errors)
    src/frame.rs                the frameless window's caption, drag and hit-testing
    build.rs                    payload, Slint compile, version/icon/manifest resource,
                                /DEPENDENTLOADFLAG:0x800
    windows.manifest            asInvoker (shared with uninstall.exe)
  uninstall/                    uninstall.exe (native dialogs)
  scripts/build-setup.mjs       app build → stage → pack → uninstall.exe → setup → release checks → build record
  scripts/check-setup-binaries.py   no build-machine paths in what ships
  qa/native-e2e.ps1             the real window, end to end, in a sandbox, by UI Automation
  qa/i18n-check.mjs             the language list, LCIDs and catalogs
  qa/clean-windows-validate.ps1 the install/upgrade/uninstall matrix on a clean Windows
```

Building a release:

```
node apps/installer/scripts/build-setup.mjs --out <dir>   # → VoltGet_<v>_x64-setup.exe, .sha256, .build.json
```

## Command line

| Arguments | Use |
|---|---|
| *(none)* | interactive: the approved window, opening on the language screen |
| `/P /UPDATE /R` | the in-app updater (`crates/voltget-update/src/launch.rs`, unchanged): the Installing screen only, the installed copy's scope, folder, choices and recorded language; VoltGet restarted afterwards — and also if the update did not take |
| `/S [/CURRENTUSER | /ALLUSERS] [/NODESKTOPSHORTCUT] [/STARTWITHWINDOWS] [/LAUNCH] [/D=<folder>]` | silent; exit 0 done, 1 failed, 2 usage, 3 elevation declined, 4 conflict, 5 VoltGet running |
| `/LANG=<tag or LCID>` (any mode, before `/D=`) | the installer language: `ar`, `pt-BR`, `1025`…, one of the sixteen (else exit 2); see *Localization* |
| `uninstall.exe [/S]` | remove (registered as `UninstallString` / `QuietUninstallString`) |

## Updater and scope

The installed scope is recorded in the uninstall entry (`VoltGetScope`,
`VoltGetInstaller=direct`) and read back by every later run: `/UPDATE` finds
the installed copy (the user's first, then the machine's) and installs over
it in the same scope and folder. A scope is never changed by an update.

* Just me: the update runs unelevated, into `%LOCALAPPDATA%\Programs\VoltGet`.
* All users: the update's setup starts unelevated (CreateProcess works:
  `asInvoker`), then asks UAC for the helper. Declined: "Update needs
  administrator approval", nothing changed, and closing the window starts the
  installed VoltGet again (`/R`).
* The app is not changed by this program. It could later tell an all-users
  user, before updating, that Windows will ask for approval (a small UI
  addition in `updater.rs`; deferred to keep shared code untouched).

## Manifests and elevation

`VoltGet-Setup.exe` and `uninstall.exe` embed the same manifest
(`setup/windows.manifest`): `requestedExecutionLevel asInvoker`, Common
Controls v6, PerMonitorV2. `scripts/build-setup.mjs` refuses a build whose
binaries do not declare `asInvoker`.

`asInvoker` decides only how the program *starts*: it does not de-elevate a
process started by an elevated parent. What keeps the elevation boundary is
explicit code, not the manifest:

* the window started elevated ("Run as administrator") starts itself again
  as the desktop user, through the shell, and exits;
* All users install, update and uninstall request UAC themselves, for the
  helper (`--elevated-helper`) or the uninstaller's `--elevated-machine`
  part only;
* *Launch VoltGet* (and `/R`) start VoltGet with `launch_as_user`: plain
  ShellExecute from an unelevated process, the desktop shell's own
  ShellExecute from an elevated one — VoltGet runs as the original,
  unelevated user.

## Errors

Fatal (rolled back, the problem screen says what and what was undone):
elevation failed, invalid folder, insufficient permissions, insufficient
disk space, payload verification failure, a file locked by another program,
a required registry write (uninstall entry), the Start Menu shortcut, the
post-install hash check, a journal that cannot be trusted, a scope conflict
or downgrade. Not fatal (installed; noted on the Complete screen and in the
log): browser integration (the app repairs it at start), the toast identity
(the app falls back to its own notice window), the desktop shortcut, Start
with Windows, launch after install, the recorded installer language.
Elevation declined and VoltGet running
have their own screens. Rollback failures are shown as such.

## Logging

`%TEMP%\VoltGet-Setup.log`: modes, scope, version, whether the folder is the
default, stage outcomes, warnings, errors. The profile path is written as
`%USERPROFILE%`. An install handles no credentials, tokens or secrets, so
none can be logged.

## Localization

Owner decision (2026-10-09): the installer keeps the NSIS installer's
sixteen languages and opens with a language screen. Round 88 adds Persian
(`fa`, LCID 1065, right to left), which the native app speaks, as the
seventeenth.

**The list** is the NSIS one, in its order, none dropped, then Persian:
English, Arabic, French, German, Spanish, Portuguese (Brazil), Italian,
Turkish, Russian, Ukrainian, Dutch, Vietnamese, Japanese, Korean, Chinese
(Simplified), Chinese (Traditional), Persian. It lives in three places,
checked against each other and against `tauri.conf.json` and
`installer_tests.rs` (the LCIDs NSIS recorded) by `qa/i18n-check.mjs` and the
unit tests: `setup/ui/locales/languages.json` (tags, the native names VoltGet
uses, direction), `engine/src/lang.rs` (tag ↔ LCID: the only list the
elevated helper trusts) and the catalogs. The native app reads the recorded
value on its first launch (`apps/slint-native/src/i18n.rs`,
`installer_language`).

**Interactive flow**: Language → Welcome (Advanced Options its secondary
view) → Installing → Complete. Every interactive launch opens on the
language screen — a fresh install, a reinstall and an interactive upgrade
alike; a language recorded earlier never skips it (owner decision,
2026-10-09). The language screen preselects `/LANG=` if
given, else the Windows display language when the installer speaks it (any
Arabic → Arabic, any Portuguese → Portuguese (Brazil), Chinese by script or
region, as VoltGet maps them), else English. Choosing previews the heading
and Continue in that language; nothing installs, elevates or registers
there. Welcome has a small language button (opposite the version) back to
it; scope, folder and options are kept.

**One catalog per language** (`setup/ui/locales/<tag>.json`, 136 keys),
compiled into the setup (`setup/src/i18n.rs`). The engine and flow send codes
and facts, never sentences: folder problems (`FolderProblem` kind and
component), conflicts (`Decision`), engine errors (`ErrorKind`), "not
started" causes, warnings (`Notice`), `launch_failed`; `setup/src/text.rs`
words them. Technical detail (an engine message, what rollback could not undo) is
an LTR-isolated *Details* line; the log stays English. Native dialogs read
the same catalogs (`voltget_installer::lang::text`): the damaged-setup
message and every uninstaller dialog (in the language the install recorded,
as the NSIS uninstaller did). The window and folder-dialog titles are localized. Only the
command-line usage error stays English: it answers whoever wrote the
command. The UAC prompt is Windows'.

**RTL** (Arabic, Persian): `setup.slint` mirrors the layout by the `T.rtl`
global: the caption buttons, arrows, the progress bar (it fills from the
right) and its head, the active stage's rail, the version's corner, the
language grid's columns and the arrow keys across them. The official logo
is never mirrored. Paths, folder names, versions, sizes and error codes are
wrapped in LTR isolates (U+2066…U+2069, `text.rs`, as VoltGet does); the
folder field stays left to right. Native dialogs use
`MB_RTLREADING | MB_RIGHT`.

**Keyboard**: Tab reaches every control (focus ring as the design's); Enter
takes the screen's default button, Escape goes back or closes the stop
question; the language and scope rows are radio groups (arrows move the
choice, Space picks); Space toggles a box. Every control has an accessible
role and name (UI Automation), which `qa/native-e2e.ps1` drives.

**Fonts**, by VoltGet's own rule: Inter for Latin, Cyrillic and Vietnamese
(the native app's Inter Variable files, `apps/slint-native/ui/fonts`,
compiled in); Windows' UI fonts for the rest: Segoe UI for Arabic and
Persian; Yu
Gothic UI, Malgun Gothic, Microsoft YaHei UI and Microsoft JhengHei UI for
the CJK languages, each with its regional glyphs. Nothing else is bundled.
Each language's name on the language screen is set in its own fonts.

**Long strings**: buttons do not wrap. Welcome keeps its primary action
where the approved design puts it (a two-line title takes the space above
the logo). With the declined notice, Advanced Options' rows tighten rather
than slide under the footer. Text that does not fit is elided, never drawn
outside its control. (The WebView2-era `ui-states.mjs` measured every state
in every language; the native window is checked by `qa/native-e2e.ps1`'s
screenshots in English, Arabic, Persian and German.)

**VoltGet's own language setting is never touched.** The choice is recorded
exactly where and how the NSIS installer recorded it:
`Software\VoltGet\InstallerLanguage` = the LCID as text, in the scope's hive
(HKCU for Just me; HKLM for All users, written by the helper). The app reads
it once, at its first launch, and only if the user never chose a language in
the app (`native.rs` `installer_language`, `firstRunLocale`). The value is
part of the transaction (rolled back with the rest, its key removed if the
install created it), optional (a failure to write it is a warning) and
removed by the uninstaller, as NSIS did.

**Passive and silent** never show the language screen. A passive update's
window uses `/LANG=`, else the installed copy's recorded language, else
Windows'. They record `/LANG=` or the earlier choice only; an unattended run
never invents one. The relaunch of an elevated interactive setup carries
`/LANG=` with the rest of its command line.

**Translation status**: all sixteen catalogs are complete (every key; no
English left except where the word is the same, "Details" in German and
Dutch). They follow VoltGet's own terms and register (notification area,
Browse, Retry; *Sie*, *vous*, *tú*, *je*…). They were written in this
program and have **not** been reviewed by native speakers; that review is a
release step listed in the development records.

## Scopes

| | Just me (default) | All users on this PC |
|---|---|---|
| Folder | `%LOCALAPPDATA%\Programs\VoltGet` | `%ProgramFiles%\VoltGet` |
| Elevation | none | UAC, at the start of installation |
| Uninstall entry | `HKCU\…\Uninstall\VoltGet` | `HKLM\…\Uninstall\VoltGet` |
| Toast identity | `HKCU\Software\Classes\AppUserModelId\com.voltget.desktop` | `HKLM\…` same path |
| Start Menu | the user's Programs | common Programs (`%ProgramData%`) |
| Desktop shortcut | the user's Desktop | Public Desktop |
| Start with Windows | the installing user's `HKCU\…\Run` | the installing user's `HKCU\…\Run` (never every user) |
| Browser hosts | the installing user's HKCU (via `voltget-browser`) | the same, for the installing user; each other user's VoltGet registers its own at first start |
| App data | `%APPDATA%\com.voltget.desktop` of each user, always | same |

Per-user writes in an all-users install are made by the unelevated setup,
never by the helper: an over-the-shoulder elevation's HKCU is the
administrator's.

## Trust boundary (All users)

The elevated helper is a privilege boundary. It assumes the unelevated side
may be fully controlled by any program running as the user, and is built so
that the most such a program can achieve through it is *install or roll back
VoltGet's own payload into a folder the rules allow*.

| Concern | How it is closed | Tests |
|---|---|---|
| Credentials | `ShellExecuteEx("runas")`: Windows owns the consent/credential prompt. No credential or secret crosses the command line, the channel, the journal or the log. | — |
| Endpoint hijack | **No named endpoint.** The setup creates two anonymous pipes; the helper `DuplicateHandle`s its ends out of the setup process. Nothing can be opened by name, squatted or reused. | `sys::pipe` |
| Who is the parent (not PID alone) | Before duplicating, the helper checks the process: same executable file as itself, same session, **not** elevated, the desktop shell's user SID, created before the helper (no reused PID). The setup knows its helper by the process handle UAC returned. | `sys::proc` (wrong image, session, user, elevated, newer), `a_process_that_is_not_the_setup_cannot_hand_over_a_channel` |
| Operation surface | Five typed requests: `begin {dir, desktop_shortcut, language}` (`language`: one of the sixteen LCIDs or none — only ever the data of the fixed `InstallerLanguage` value), `run_stage {stage}` in order, `commit`, `rollback`, `cancel`. Strict parse (unknown request or field, wrong type, >4 KB line → session ends and rolls back). No copy/delete/registry/command/source field exists. | `only_the_typed_requests_parse`, `an_unsupported_or_out_of_order_request_ends_the_session_and_undoes_it` |
| Destination | Re-validated in the helper for machine scope (syntax, reserved names, `.`/`..`, UNC, system and profile folders, ProgramData); refused if another machine copy exists elsewhere. | `a_malicious_destination_is_refused_inside_the_helper` |
| Links / reparse points | Canonical check before creating anything (the existing part of the path must resolve to itself: no junction, symlink, SUBST, 8.3 name); after the folder is secured, a recursive scan refuses any reparse point; files are created `CREATE_NEW` in a staging folder and *renamed* into place, never written through an existing path; shortcut targets that are links are refused. | `a_junction_in_the_destination_is_refused`, `a_junction_on_the_way_or_inside_is_found` |
| Folder permissions | A machine folder gets owner Administrators and Program Files' protected DACL (SYSTEM/Administrators full, Users/App packages read+execute) **before** any file is placed, so nothing can be planted mid-install. A folder setup creates (outside Program Files: the install folder and any above it; everywhere: each subfolder) is created *with* that descriptor, never briefly with its drive's permissions; every file is created in staging with it (owner Administrators, its own protected DACL) and renamed into place, which keeps it. | `the_machine_folder_descriptor_is_valid_and_protected`, `a_new_all_users_folder_is_administrators_own_from_its_first_moment`, `every_file_and_folder_placed_is_administrators_own_by_its_own_permissions`, `a_new_all_users_folder_and_file_are_described_as_securedir_leaves_them` |
| Folder contents (audit run 3, F4) | Locking the folder changes the folder object only: an entry another user put inside stays theirs. So the contents are read again, through handles that follow no link and keep each folder from being renamed meanwhile: as the install begins (a new or empty folder, or one holding VoltGet; anything else, or a folder that cannot be listed, is refused), right after the lockdown (now listable whatever its earlier DACL said), before the first file, and at *Verify installed* (every entry is a payload file, one of its folders, the record or the transaction's own folder; each placed one Administrators-owned with no other writer, by its own owner and DACL). An update in place keeps what an administrator keeps in the folder, but refuses anything there that is not Administrators' own. A stranger's entry fails the install and the transaction rolls back; the entry itself is never touched. A folder Windows will not list is "not empty", never empty (`FolderProbe::entries` is `None`). | `a_folder_that_cannot_be_listed_is_not_an_empty_folder`, `a_real_folder_windows_will_not_list_is_refused_not_taken_as_empty`, the `txn::tests::f4` tests, `contents_are_read_without_following_any_link_and_fail_closed` |
| DLLs beside the programs | `VoltGet.exe`, `voltget-cli.exe` and `voltget-nm-host.exe` load DLLs from System32 only, as the setup and uninstaller do (SEC-07): `/DEPENDENTLOADFLAG:0x800` (their `build.rs`) for static imports, `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` first thing in `main`. Nothing VoltGet ships sits beside them (FFmpeg's libraries are in `media\ffmpeg`, beside `ffmpeg.exe`). `check-setup-binaries.py` and `check-release-binaries.py --files` check the flag. | — |
| Payload TOCTOU | The helper installs **its own embedded payload** — in its own image, which Windows does not let anyone modify while it runs — and hashes every file itself (manifest + per-file SHA-256) before placing it. No source path is accepted. | `a_damaged_payload_fails_before_any_file_is_placed`, `a_damaged_file_is_never_reported_good` |
| Journal as instruction file | The machine journal lives in the secured folder and is set to owner Administrators; recovery acts on it only if owner and every write-capable ACE are SYSTEM/Administrators/TrustedInstaller, and only if every entry is something this install could have done (paths inside the folder, the scope's two shortcut files, the side's fixed keys). Path comparison rejects `.`/`..` outright. | `a_tampered_journal_is_never_executed`, `a_machine_journal_a_user_could_write_is_refused`, `only_an_administrators_file_is_trusted_by_the_helper` |
| Per-user writes | Never made by the helper (an over-the-shoulder elevation's HKCU is the administrator's); the unelevated setup makes them. | `a_whole_machine_install_through_the_helper_protocol` |
| Launch | From the unelevated setup; if the setup itself was started elevated, through the desktop shell's ShellExecute. | — |

Residual, by nature of any installer: the setup file is elevated from wherever
the user saved it; a program that replaces it *before* the UAC prompt is
what UAC then shows. Authenticode signing (release) is what lets UAC name
the publisher.

## Real progress

Units: uncompressed bytes for files (decompress + hash + place), and a fixed
weight per system operation. The percentage is units done over units
planned; a stage is ticked only when all of its operations are applied.
Nothing is timed.

| Stage | Real work |
|---|---|
| Core Engine | create the folder; verify the payload manifest; place `VoltGet.exe` (app + download engine) |
| Network Layer | place the command line that drives the engine over its local API (`voltget-cli.exe`), and any native networking library the payload carries (none today: the network stack is linked into `VoltGet.exe`) |
| Browser Integration | place `voltget-nm-host.exe` and `extension\`; register the native host for this user's browsers |
| System Integration | place the notification icon and `uninstall.exe`; toast identity; Start Menu and desktop shortcuts; Start with Windows |
| Final Configuration | re-hash every installed file; write the install record and the uninstall entry; commit (drop backups) |

The packer refuses a file it cannot map to a stage, so a new DLL in the
final RC needs an explicit decision, never a silent default.

## Transaction

Every operation is journaled before it is applied, with what it replaced:
files are written to a staging folder inside the target (same volume),
hashed, then the existing file is renamed to a backup and the new one
renamed into place; registry values and shortcuts record their previous
content or absence. Failure or cancel: the journal is undone in reverse.
Commit deletes the backups. The journal is on disk
(`<dir>\.voltget-setup\journal.json`), so a crash is rolled back by the next
setup run. A running executable can be renamed, so a browser holding the
native host open never blocks an update.

Cancel is honoured between operations; the operation in hand finishes, then
everything is undone.

## Upgrade and conflicts

| Found | Chosen | Result |
|---|---|---|
| nothing | either | fresh install |
| this scope, older | same | upgrade in place (same folder) |
| this scope, same | same | reinstall (repair) |
| this scope, newer | same | refused: downgrade |
| the other scope | other | refused with an explanation (no silent migration); default scope follows what is installed |
| a Tauri/NSIS install (same entry name) | its scope | upgraded in place; its keys taken over |

`/P /UPDATE /R` (the in-app updater) keeps the installed scope and folder;
for all users it asks UAC once.

## Running VoltGet

Files in use are found with Windows Restart Manager. *Close VoltGet and
continue* asks Windows to close it gracefully (Restart Manager, no forced
termination); if VoltGet does not close, setup says how to quit it from the
tray and offers *Retry*.

## Uninstall

Removes exactly the files of the install record, the installer's registry
keys and shortcuts, and for the user running it: browser hosts, Start with
Windows, protocol registrations, legacy keys. Never app data, downloads or
another user's registrations. Per user: no UAC. All users: UAC once.

Every registration is removed only when it belongs to the folder being
uninstalled, so an `uninstall.exe` run from a stray copy of an install folder
(record included) removes that copy's files and nothing of the registered
VoltGet:

* the hive's uninstall entry, toast identity, installer language and the NSIS
  folder key, only when that hive's registered VoltGet is this folder (or none
  is registered);
* browser hosts, only those whose manifest names this folder's host;
* Start with Windows, only when it starts this folder's `VoltGet.exe`;
* `VoltGet.Magnet`/`VoltGet.Torrent`, `Capabilities` and the
  `RegisteredApplications` value, only when no ProgID command starts another
  `VoltGet.exe`.

QA builds (`--features sandbox`, as the setup's) run the same code in the
setup's sandbox (`VOLTGET_SETUP_SANDBOX`), the machine part as the invoker;
the shipped uninstaller never has the feature (see *Release build*).

## Release build

`scripts/build-setup.mjs` builds and refuses, in order:

* a source tree that differs from its commit (`--allow-dirty` only for
  experiments; the record lists the changes);
* sidecars (`voltget-cli`, `voltget-nm-host`, by
  `apps/desktop/scripts/stage-sidecars.mjs`) not from the same run as the
  native `VoltGet.exe` (`apps/slint-native/scripts/release-build.mjs`), or any
  VoltGet executable whose version resource is not the release's; the app's
  build never inherits a `CARGO_TARGET_DIR` (each build has its own target
  folder: `VOLTGET_APP_TARGET_DIR`, `VOLTGET_SIDECAR_TARGET_DIR`; the CLI's
  `voltget.exe` would be `VoltGet.exe` in a shared one);
* the extension folder as anything but its committed files;
* the third-party notices not current for the native app
  (`scripts/third-party-notices.mjs --app native --check`);
* a setup or uninstaller without `asInvoker`, or carrying a QA sandbox build's
  mark (a sandbox build writes into a sandbox and reads its payload from a
  file);
* any shipped file holding this machine's paths or user name
  (`scripts/check-setup-binaries.py`, the rules of
  `scripts/check-release-binaries.py`): the installer's binaries are built
  with the app's source-path remapping (`release-flags.mjs`) plus the
  installer target folder as `target\`;
* any executable that is not x64 or imports a DLL Windows does not provide
  (`dumpbin /dependents`).

It writes `VoltGet_<version>_x64-setup.exe`, its `.sha256`, and
`….build.json`: label (NON-FINAL INTEGRATION CANDIDATE unless `--final`), the build id
(the source commit's first eight digits; `VOLTGET_BUILD_ID`, also in each program's ProductVersion and in About),
source commit and tree hashes, toolchain, the app's build features, each
executable's imports, and the SHA-256 of every staged file, the payload, the
setup and the uninstaller. With `TAURI_SIGNING_PRIVATE_KEY` set it signs the
setup for the updater (`.sig`) with the Tauri signer pinned in
`apps/desktop/package-lock.json`, run from `apps/desktop/node_modules` only
(`npx --no-install`: nothing is fetched while the key is in the environment).

`qa/native-e2e.ps1` drives the QA build of the same setup through UI
Automation in a sandbox (see its header): keyboard, languages, folder
validation, progress and cancel, failure and rollback, UAC declined, VoltGet
in use, silent, the updater's passive run and launch as the user.

## Signing

Two signatures, independent of each other. **Neither exists yet**: both wait for the owner.

| | Authenticode | Updater signature |
|---|---|---|
| For | Windows: SmartScreen, UAC's publisher name, the file's properties | VoltGet's own updater (`UPDATER.md`) |
| Key | a code-signing certificate, in a hardware token or a signing service | a minisign key pair |
| Set by | `VOLTGET_SIGN_PUBLISHER`, `VOLTGET_SIGN_TIMESTAMP`, and `VOLTGET_SIGN_THUMBPRINT` or `VOLTGET_SIGN_DLIB` with `VOLTGET_SIGN_METADATA` | `TAURI_SIGNING_PRIVATE_KEY` and its password; the public key and the address are built into the app |
| Without it | the build record says NOT SIGNED | no `.sig`: the setup is not an update |

`scripts/authenticode.mjs` signs in the only order that works:

1. `VoltGet.exe`, `voltget-nm-host.exe`, `voltget-cli.exe` and `uninstall.exe`, after their versions are checked and
   **before** the payload is packed, because the payload records each file's SHA-256;
2. the setup, **before** its own SHA-256 and the updater signature are made.

FFmpeg, yt-dlp and QuickJS are other projects' builds, pinned by SHA-256 and checked at each run: they are never signed,
because a signature would change them. After signing, Windows is asked about every file: anything but *Valid*, another
subject name than `VOLTGET_SIGN_PUBLISHER`, or no time stamp stops the build. For anything published build with
`--final --require-signature`, which refuses to start without a certificate.

Tested: the settings and the refusals (`node --test apps/installer/scripts/authenticode.test.mjs`). **Not tested: a
real signature**, because there is no certificate.

The publisher name in the programs, in Installed apps and in About is **KazeKode**. A certificate names the legal person
or company it was issued to, and Windows shows that name. If it is not KazeKode, users see both.

## Folder validation

Absolute local drive path; no UNC or network drive; no reserved device
names, trailing dots or spaces, invalid characters, `.`/`..`; not a drive
root or system folder; not a non-empty folder that is not VoltGet (a folder
Windows will not list counts as non-empty). Just me:
not under Program Files or Windows, and writable without elevation
(otherwise: "needs administrator approval" — choose the default, or switch to
All users; never a silent elevation). All users: not inside a user profile.

## Not in this program

A code-signing certificate (*Signing* above); the final RC payload qualification (see the handoff in
the development records).
