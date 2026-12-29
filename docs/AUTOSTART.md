# Start with Windows

Options › General › Startup:

```text
☐ Start VoltGet when I sign in to Windows          ← off until the user turns it on
    ☑ Start minimized to the notification area      ← on by default, only meaningful when the first is on
```

Starting software at sign-in is a different kind of thing from watching the
clipboard while VoltGet runs, so it is **opt-in**. Nothing registers it for an
existing user, and no launch ever creates it — only this switch does.

---

## 1. The mechanism

One per-user registry value:

```text
HKCU\Software\Microsoft\Windows\CurrentVersion\Run
    VoltGet = "C:\...\VoltGet.exe" --startup
```

* **Per-user**: no administrator rights, no UAC prompt. No scheduled task, no
  service, nothing under HKLM.
* **The value is the setting.** VoltGet stores no "autostart on" flag of its
  own; Options asks Windows each time it opens (`autostart_get`). What Options
  shows is what sign-in will do.
* **Windows' own switch.** Task Manager's *Startup apps* page records an
  off-switch for a Run entry under
  `HKCU\...\Explorer\StartupApproved\Run\VoltGet`. VoltGet reads it: an entry
  turned off there shows as **off** in Options, with a line saying so.
  Turning it on in Options clears that off-switch — the user has just asked,
  here, for it to be on. Turning it off removes both values.
* **Off is immediate.** The value is deleted when the box is cleared; no
  restart, nothing left behind.
* **Moved or updated copies.** At every launch, a registration that points at
  another copy of VoltGet is re-pointed at the running one (when the running
  one may be registered — see §2). A registration is never *created* at
  launch.

Implementation: `apps/desktop/src-tauri/src/autostart.rs`. The rules are pure
functions over a small `Store` trait; the registry is one implementation of
it, and the tests use a map (plus one round trip against a scratch key under
`HKCU\Software\VoltGet-test-autostart-<pid>`, removed by a drop guard).

## 2. Never a build folder

A registration outlives the process that wrote it. Registering a development
build would make every future sign-in launch whatever happens to sit at that
path. So `registrable()` refuses:

| Executable | Result |
|---|---|
| A development (debug) build | Refused — *development_build* |
| Anything under `\target\debug\` or `\target\release\` | Refused — *temporary_location* |
| Anything under the temp folder (which includes Claude/session scratch folders) | Refused — *temporary_location* |
| A relative path, or one containing `"` | Refused — *unusable_path* |
| An installed copy (e.g. `%LOCALAPPDATA%\VoltGet\VoltGet.exe` for the per-user NSIS install) | Allowed |

A refused copy shows the switch disabled with *"Available in the installed
copy of VoltGet."* rather than failing when pressed; the command refuses too,
so the rule does not depend on the page.

For by-hand QA, a debug build can be allowed with `VOLTGET_DEV_AUTOSTART=1`
(debug builds only). Whatever it registers must be removed by the same run.

## 3. `--startup`

The Run value passes one argument, `--startup`. It is matched **exactly, as a
whole argument**: `--startup=1`, `--STARTUP`, `"--startup" ` or a URL
containing the text are not it, and the link router ignores it (it is not a
link, a magnet or a `.torrent` path). It means only "Windows started you at
sign-in".

| Launch | Window |
|---|---|
| Manual (Start menu, desktop shortcut, double-click) | Shown — whatever the startup preference says |
| `--startup`, *Start minimized* on (default) | **Hidden**: tray icon only, no window, no focus taken |
| `--startup`, *Start minimized* off | Shown |
| `--from-browser` (native messaging host) | Hidden, as before |

The tray and the Clipboard Monitor are installed **before** the window
decision, so a quiet start is never a start without them (a frontend test
checks the order in `lib.rs`).

The main window is also **created unfocused** (`"focus": false` in
`tauri.conf.json`, pinned by a Rust test). Created focused, WebView2 pulls
focus into it while it is still hidden; a process that holds foreground
rights (as one launched by Explorer at sign-in can) then makes an
*invisible* window the foreground one, and the user's typing goes nowhere.
The integration pass found this live: after a `--startup` launch the
foreground was VoltGet's hidden main window. Every path that shows the
window (manual launch, tray, second launch, notice actions) calls
`set_focus()` itself, so a shown window still gets the keyboard.

## 4. One instance

The single-instance plugin hands a second launch to the running process.
`second_launch_shows()` decides what it does with the window:

* a second `--startup` launch (Windows starting VoltGet after the user
  already opened it) or a `--from-browser` launch: **nothing** — the running
  window stays where it is;
* any other launch: the running window is shown and brought forward, and any
  link it carries opens its Add window.

Either way there is one process, one tray icon, one clipboard listener.

## 5. What an uninstaller must remove

Exactly two values, both under HKCU, both named `VoltGet`:

```text
HKCU\Software\Microsoft\Windows\CurrentVersion\Run                        VoltGet
HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run  VoltGet
```

Only the values — never the keys, which hold every other application's
entries. The current NSIS hook (`src-tauri/installer/hooks.nsh`,
`NSIS_HOOK_POSTUNINSTALL`) already deletes both; a Rust test checks that the
hook names the same key paths and value name the app writes. An uninstall has
not been run as part of this phase.

Not startup state, and deliberately left alone by uninstall: the UI
preference `startMinimized` (in the app data's `ui-preferences.json`, with the
rest of the user's settings).

## 6. What was tested, and how

**Automated.** Rust (`autostart.rs`): off by default and never
created by a launch; on/off/on writes and removes exactly one value with the
exact command line; off also removes Windows' off-switch; on clears an
earlier Task Manager off; a refused copy writes nothing (and off is always
allowed); build, temp, relative and quoted paths refused, the QA switch
allowed; only a value VoltGet could have written is read as a target;
stale/foreign registrations are reported and repaired only by a copy that may
register; `--startup` exact-match rules; start modes for manual, quiet,
visible and browser launches; second launches; the uninstaller hook; a real
registry round trip under a scratch key; the main window created hidden and
unfocused (14 tests in all). Frontend (`autostart.test.tsx`, 10
tests): off by default with *Start minimized* disabled; on/off/on through the
shell; the Windows state shown, including *blocked*; a refused copy disabled
with its reason; a refusal shown as an error; the preference and its default;
the two commands and the preference registered in the shell; tray and
clipboard installed before the window decision.

**Manually, on this machine's real per-user Run key** (debug build, allowed
for the run with `VOLTGET_DEV_AUTOSTART=1`, 19 checks):

* without the QA switch the debug build reported *development_build* and
  refused to register; nothing was written;
* off by default; on wrote exactly `"…\VoltGet.exe" --startup` under HKCU;
  nothing under HKLM;
* **startup invocation simulated** by running the registered command line
  itself: process up, window hidden, one tray icon, the foreground window
  unchanged, and a copied link produced the desktop notice (Clipboard Monitor
  running);
* a second `--startup` launch while running: still one process, window still
  hidden, one tray icon; a manual second launch showed the running window;
* *Start minimized* off: the startup launch showed the window;
* a Task Manager-style off-switch was reported as blocked; turning it on in
  VoltGet cleared it;
* off removed the value at once; a later launch did not bring it back;
* afterwards: no `VoltGet` value in either key, no VoltGet process, and all 20
  other startup entries on the machine byte-for-byte unchanged.

**Not tested: a physical sign-out/sign-in cycle.** Registration was verified
and the startup invocation was simulated with the exact registered command
line; Windows itself launching VoltGet at a real sign-in was not exercised.

**Packaging-dependent:** the allowed path in practice is the installed copy;
an uninstall run removing the two values.

**Deferred:** a physical sign-in cycle (above); a per-machine (HKLM) option,
which VoltGet deliberately does not offer.
