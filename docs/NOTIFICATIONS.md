# Notifications

VoltGet tells the user about a few things that happen while they are not
looking: a download finished or failed, a download link was copied while
VoltGet was hidden, an archive was extracted or could not be. One system
carries all of them; there is no second notification path for any source.

```text
 sources (main window)                 the centre                      surfaces
 ─────────────────────                 ──────────                      ────────
 completion  (store.onCompleted,  ─┐
             completion_overflow)  │   notify/useNotifier.ts           window on screen
 failure     (store.onLifecycle)   ├─► surfaceFor(category,     ─┬──►  in-app toast
 extraction  (archive.state diff)  │      prefs, showing)        │
 clipboard   (clipboard candidate)─┘   dedup · route actions     └──►  desktop notice
                                                                        (shell: notice.rs)
             ◄──────── action (open / openFolder / download / retry / show) ────────┘
             the source's `run` → the application's own commands
```

The Core knows nothing of notifications. The renderer knows nothing of
Win32. The shell's desktop adapter (`notice.rs`) knows nothing of what an
action means.

---

## 1. The model

`apps/desktop/src/renderer/src/notify/model.ts` — source-neutral, pure:

| Concept | What it is |
|---|---|
| `AppNotification` | `{ id, category, severity, title, body, actions }` |
| `id` (NotificationId) | The **event**: `done:12`, `fail:12`, `done:3,4,5`, `extract:9:complete`, `clip:7`. |
| `NotificationCategory` | `completed`, `failed`, `clipboard`, `extracted`, `extractFailed` — one user switch each |
| `NotificationSeverity` | `info`, `success`, `warn` |
| `NotificationAction` | `{ id: open \| openFolder \| download \| retry \| show, label }` |
| Policy | `surfaceFor(category, prefs, showing)` → `inApp`, `desktop` or `none` |
| `Coalescer` | Collects events of one kind arriving together; one batch after 600 ms of quiet |
| `RecentIds` | The same id twice within 3 s is one notification; then it is forgotten |
| `safeName` | A file name as a notification may show it (see §6) |

`notify/useNotifier.ts` is the centre: it applies the policy, draws the
toast or hands the notice to the shell, and routes the chosen action to the
`run` function the source passed. It implements no action itself.

## 2. Categories and defaults

Options › **Notifications**:

| Setting | Default | Covers |
|---|---|---|
| Show desktop notifications (master) | On | Everything VoltGet shows on the desktop |
| A download completes | On | One download, or "N downloads finished"; torrents say "Torrent complete" |
| A download fails | On | One failure with its reason, or "N downloads failed" |
| A download link is copied while VoltGet is not the window in front | On | The clipboard offer on the desktop |
| An archive is extracted | On | Extraction finished |
| An archive cannot be extracted | On | Extraction failed |

Deliberately not notified: queue starts and stops, pauses, speed changes,
retries in progress, debrid preparation, anything a user did themselves. A
password-protected archive waiting for its password shows in the list and its
windows; it is not a notification in this phase. `notifyOnDone` is the old,
never-wired preference key, now given its meaning; users who had it off keep
it off.

## 3. Where a notification goes

| Window | Category on | Master on | Result |
|---|---|---|---|
| In front (visible, not minimised, focused) | yes | — | In-app toast |
| In front | no | — | Nothing (the clipboard toast is the exception: it *is* the Clipboard Monitor) |
| Hidden, minimised, or behind another application | yes | yes | Desktop notice |
| Hidden, minimised, or behind another application | — | no | Nothing |
| Hidden, minimised, or behind another application | no | — | Nothing |

"In front" is asked of the window (`isVisible && !isMinimized &&
isFocused`), not inferred from a setting. **Never both surfaces for one
event.**

Until the clipboard and resume reliability sprint, "on screen" meant only
visible and not minimised. A window open *behind* another application
counted as on screen, so its notices went to an in-app toast nobody could
see — and that is exactly where VoltGet is when a link is copied: in the
browser, with VoltGet behind it. The link was detected and offered, in a
window the user was not looking at, and Windows showed nothing. A
completion or failure while VoltGet sat behind other windows went the same
way. Focus is part of the question now (`thisWindowShowing`), so those
notices reach the desktop; tests: `a link copied in another application,
VoltGet open behind it, reaches the desktop` and `a completed download while
VoltGet is behind another application is a desktop notice`.

**A download's own window says it first.** Before a failure or an
extraction result is posted, the shell is asked whether that download's
Progress/completion window is open (`download_window_open`); if it is, that
window already shows what happened, and nothing else is posted.

**Completion has one policy** (unchanged in spirit, now explicit):

* Completion windows on (default): each finished download gets its
  completion window, and **no** toast or notice. Past the four windows the
  shell opens at once, the rest are counted into one notification.
* Completion windows off: the notification is the only surface — a toast
  when the window is on screen, a desktop notice when it is not.

So a completion window, an in-app toast and a desktop notice never all fire
for the same download; exactly one of them does.

## 4. Actions

| Action | Offered on | Runs |
|---|---|---|
| Open | one completion | `open_download` |
| Open Folder | one completion, extraction complete | `reveal_download` |
| Download | clipboard offer | the ordinary Add / Add Torrent / Batch window, pre-filled |
| Retry | one failure, when resumable | `resume_download` (the toolbar's Resume) |
| Show | groups, failures, extraction failed | `show_main_window`, list filtered to that status |

Actions arrive at the main window as `voltget://notice_action {id, action}`
from the notice window — in the same process. Nothing an action does can
start a second VoltGet. Only the latest desktop notice can be acted on (the
shell shows one at a time and a new one replaces it); its route is dropped
once used, so an action never runs twice.

Ignoring or dismissing a notice does nothing.

## 5. Storms

* **Grouping.** Completions and failures arriving within 600 ms of each
  other are one notification: "12 downloads finished", "3 downloads failed".
  Deterministic: a fixed quiet period, no adaptive timers.
* **De-duplication.** An event id seen in the last 3 s is dropped. Ids are
  per event, so a later real event of the same kind is never suppressed. The
  clipboard's own repeat suppression stays in the Clipboard Monitor (it
  drops the same text copied again within seconds); every candidate that
  reaches the centre is a new event.
* **One notice at a time.** A new desktop notice replaces the one on screen.

## 6. Privacy

A desktop notice can be read over a shoulder or on the lock screen. So:

* **Only file names.** Never a URL, a query string, a magnet URI, a token,
  a cookie, an Authorization header, a password or clipboard text. A
  clipboard notice shows the link's file name (`file.iso` from
  `…/file.iso?token=…`); a magnet without a name shows no link at all, since
  its trackers can carry a private passkey.
* **The reason, not the error.** A failure shows the presented reason from
  `downloadError()` (e.g. "The server refused the request"), never the
  Core's own message, which can contain a URL, a path or a provider's text.
* **No spoofed names.** Bidirectional overrides and control characters are
  stripped from file names, in the renderer (`safeName`) and again in the
  shell (`notice::clean`), so `invoice\u202Efdp.exe` cannot read as
  `invoiceexe.pdf`. The notice isolates the name (`<bdi>`), so Arabic and
  Persian names are shown as they are.
* **Nothing stored.** No notification history, no database. The centre
  keeps the route of the one notice on screen and a few seconds of ids.
  Nothing is logged.

## 7. Windows toasts, and the fallback

**A Windows toast whenever Windows knows VoltGet** (`toast.rs`). A toast is
Windows' own notification:

* focus assist and "do not disturb" apply to it;
* it stays in the notification centre;
* it appears on the right monitor at the right scale;
* a screen reader reads it.

A toast belongs to an AppUserModelID, and for an app that is not packaged,
Windows accepts one only once it is registered. The installer registers
VoltGet's under `HKCU\Software\Classes\AppUserModelId\com.voltget.desktop`
(`DisplayName`, and `IconUri` pointing at the `notification-icon.png` it
installs). The uninstaller removes that key, and only that key. VoltGet never
writes it itself. So a development build, a portable copy, or a machine where
it was removed shows no toast that Windows would drop or credit to another
app.

**VoltGet's own notice window is the fallback** (`notice.rs`, described in
[TRAY.md](TRAY.md) §4). It is used when there is no registration, and when a
toast fails to show: undecorated, always on top, never focused, in the bottom
corner of the work area of the monitor the main window was on (the primary
when that monitor is gone). It follows Windows' quiet state
(`SHQueryUserNotificationState`) for both forms: presentation, full-screen or
focus assist means nothing is shown and nothing is queued.

**The toast itself:**

* **XML:** `ToastGeneric`, with the title, the body and the detail as
  escaped text (a file name is never markup), and silent (VoltGet makes no
  sound here).
* **Buttons:** up to three, each `activationType="foreground"`, carrying the
  notice id and the action percent-encoded in its arguments.
* **A click** (Windows raises `Activated` while VoltGet runs, which is always
  while a toast from it is visible) goes to the main window as
  `EV_NOTICE_ACTION`, the same event the notice window's buttons send. A
  click on the body brings VoltGet forward.
* **Tag and group:** the tag is a short hash of the notice id, in the group
  `voltget`, so a second notice for the same event replaces the first.

**History, honestly:**

* The renderer keeps the routes of the last 32 desktop notifications, so a
  toast still in the notification centre works when clicked, and each acts
  once.
* A toast left behind after VoltGet exits could not reach it. Starting VoltGet
  from a toast needs a COM activator registered by the installer, which is
  packaging work outside this phase. So VoltGet clears its toasts from the
  notification centre when it exits, and every toast expires on reboot.

**Quiet hours** (Options › Notifications): no desktop notification between
two times of day, in minutes after local midnight. The span may run through
midnight. Equal times are no quiet hours, never a silent day. Only the
desktop is held back: with the window on screen, the notification still
appears in it, and everything that happened is in the list either way.

**Tested:**

* **XML escaping, arguments, tags:** unit tests in `toast.rs`.
* **Installer:** a test reads `hooks.nsh` and `tauri.conf.json` for the
  registration, its removal and the icon.
* **A real toast.** `a_real_toast_is_shown_kept_in_history_and_cleared` is
  ignored by default because it shows one on the desktop. Run by hand on the
  closure machine (Windows 11, 2026-09-25), it registered VoltGet's own id for
  the test, had Windows accept a toast, found it in the notification centre
  under VoltGet's id, cleared it, and removed the id again.
* **Renderer:** routes for several notices, quiet hours and the preference
  repair.

## 8. What was tested, and how

**Automated.** Frontend (`notifications.test.tsx`, 32 tests): the surface
rule for every category, master and category switches, the clipboard
exception; `safeName` (bidi, controls, Arabic, long names keep their
extension); grouping (50 → one batch, dispose), de-duplication (and
forgetting); completion while hidden (payload, Open, Open Folder, acted on
once), torrent title, completion windows on → nothing else, overflow → one
notice, 12 → one grouped notice with Show → `show_main_window`, visible →
toast only, master/category off; failure while hidden (reason, and no
URL/token/Authorization/provider text anywhere in the payload), Retry →
`resume_download`, own window open → nothing (and the shell was asked),
cancelled → nothing, 3 → one, visible → toast; extraction: existing state at
startup → nothing, complete → notice with Open Folder, failed → notice, each
switch independent; clipboard: file name only for a signed URL, a nameless
magnet shows no link (no passkey), switched off on the desktop while the
window's toast stays; Options page defaults and persistence; Arabic title and
isolated name in the toast. Tray tests (`tray.test.tsx`) cover the clipboard
notice's routing through the centre. Rust (`notice.rs`): text cleaning incl.
bidi controls, and the window commands.

**Manually, in the running app:** see §9.

**Packaging-dependent:** Windows toasts, Action Center, click-to-launch after
exit (§7).

**Deferred:** notification history; a waiting-for-password notice; queue
notifications; per-category sounds (none by design).

## 9. Manual QA in the running app

Windows 11, development build (`VOLTGET_DEV_NOTICES_IGNORE_QUIET=1`, because
the Claude desktop app's full-screen overlay makes Windows report busy),
real downloads from a public test server into a scratch folder, removed
afterwards. Notices were read from the notice window's own page; nothing was
injected into the desktop.

| # | Check | Result |
|---|---|---|
| 13 | Completion with the window on screen → toast "Finished: …", no desktop notice | Pass |
| 1 | Completion while hidden → "Download complete · name · Open / Open Folder" | Pass |
| 19 | The foreground window was the same before and after every passive notice | Pass |
| 7 | **Open** on the notice opened that file (a `.vgqa` file, so Windows showed its own Open-with picker; closed by PID) | Pass |
| 8 | **Open Folder** opened Explorer on the download's folder | Pass |
| 2 | Failure (HTTP 404) while hidden → "Download failed · missing.dat · The server refused the request. · Retry / Show"; no URL anywhere on it | Pass |
| 18 | Four completions landing together → one "4 downloads finished" notice. In a second run the first finished more than 600 ms before the rest → its own notice, then "3 downloads finished": the rule working as specified, not a storm | Pass (as designed) |
| 3 | URL with a query copied while hidden → the file name only (no `sig=`, no URL) | Pass |
| 9 | **Download** on that notice → Add Download, pre-filled with the full link | Pass |
| 4 | Magnet copied while hidden → "Magnet link copied · Phase.C.Sample.mkv"; no hash, no URI | Pass |
| 10 | Ignored notice → gone by itself; no window opened | Pass |
| 15 | Main window minimised (not hidden) → desktop notice | Pass |
| 11 | Desktop notifications off → nothing on the desktop | Pass |
| 12 | "A download completes" off → completion silent; a failure still notified | Pass |
| 5 | Archive extracted while hidden → "Extraction complete · Open Folder" | Pass |
| 6 | A real archive damaged after its header → "Extraction failed" | Pass |
| 16/17 | Dark theme, Arabic: completion and failure notices right to left, Arabic text, Latin file names intact | Pass |

Found along the way (harness, not VoltGet): the page's `invoke` cannot be
wrapped for observation (Tauri defines it read-only), and random bytes named
`.zip` are not an archive at all — the Core rightly never offers to extract
them.
