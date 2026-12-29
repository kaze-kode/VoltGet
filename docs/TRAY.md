# Tray and desktop notices

VoltGet keeps running when its window is closed: downloads, queues, the
scheduler, browser integration and the Clipboard Monitor do not need a window.
The notification-area icon is how the user finds it again, and a desktop
notice is how VoltGet speaks while there is no window to speak in.

```text
             ┌──────────────── the shell (src-tauri) ────────────────┐
 Explorer ──►│ tray.rs   icon, menu, clicks ──► voltget://tray_command│──► main window
             │ notice.rs the notice window  ◄── notice_show ──────────│◄── (commands,
             │           Download / ×       ──► voltget://notice_action│──►  toasts, prefs)
             └───────────────────────────────────────────────────────┘
```

The Core knows nothing of any of it: no icon, no menu, no notice. The
renderer never touches Win32: it sends labels and state, and receives command
ids.

---

## 1. The icon

* **One per process.** `tray::install` runs once, in `setup`. Renderer
  reloads, show/hide, minimise/restore and window recreation rebuild the
  *menu* (`set_tray_menu`), never the icon. A second launch is handed to the
  running instance by the single-instance plugin before any tray code runs.
* **The brand icon.** The icon is the brand pack's own render for the tray
  slot at the system's scaling (`brand::small_icon`: 16px at 100%, 20 at
  125%, 24 at 150%, 32 at 200%), never the 16px default stretched, and never
  redrawn. The size is chosen at start-up. State is a small corner dot
  (`tray::badge`): green active, grey paused, amber attention; idle is the
  plain icon.
* **Tooltip** is localised by the frontend: "VoltGet", then "2 active · 3.1 MB/s",
  "Downloads paused" or "Ready".

## 2. The menu

Short, by design:

```text
Open VoltGet
──────────────
Add URL…
Add Torrent…
──────────────
Pause All            ← or Resume All
✓ Clipboard Monitor
──────────────
Exit VoltGet
```

* **Every item is an existing command.** The menu sends ids back to the main
  window, which runs them through the command registry — the toolbar's
  Pause All, the File menu's Exit. The tray contains no download logic.
* **Pause All or Resume All, one item** (`tray::pause_or_resume`): with
  something running, Pause All; with nothing running but something paused,
  Resume All; with neither, Pause All greyed, so the menu keeps its shape.
  Whether each would do anything is the toolbar's own predicate
  (`enabled('pauseAll')`, `enabled('resumeAll')`), so the tray cannot offer
  what the toolbar would refuse.
* **The clipboard check mark is the setting**, `clipboardMonitor` in the UI
  preferences. The tray toggles that preference; Options writes the same
  one; the menu is rebuilt from it. There is no second copy to drift.
* Queues, the scheduler, speed limits, browser integration, Options and
  About live in the window "Open VoltGet" brings back.

## 3. Close, minimise, exit

| Action | Result |
|---|---|
| **Close (×)** | Default: hide to the notification area. The main window and the tool windows it owns hide; Progress and completion windows keep their own state. The Core keeps running. Options › General › *When I close the main window* offers **Exit VoltGet** instead. |
| **First close to the tray** | One desktop notice: "VoltGet is still running". The only thing stored is that it was shown (`closeToTrayNoticeShown`). |
| **Minimise** | A normal taskbar minimise. Options › *Minimize to the notification area* hides instead. |
| **Left click / double click on the icon** | Show, restore and focus the one main window — from hidden or minimised. Never a second window. |
| **Exit** (tray, File › Exit, × set to Exit) | One path. With downloads running, the main window is shown and asks first. Then `app_exit`: the Core pauses running downloads with their progress saved, the clipboard listener is stopped and unregistered, the tray icon is removed, the process ends. |

**Why minimise goes to the taskbar.** Minimise is the button whose behaviour
every Windows user already knows, and the one used to get a window out of the
way for a moment. Close is the one that means "I am done with this window",
and for an application whose work continues without it, that is the one that
goes to the tray. Both are overridable in Options.

## 4. Desktop notices

When VoltGet's window is not on screen, a notice appears in the corner of the
desktop instead.

### Why VoltGet's own window, not a Windows toast

A notice carries an action — *Download* on a copied link — and the action has
to reach the running application. A Windows toast button does that through COM
activation keyed to an AppUserModelID, and that identity exists only once an
installer registers a Start Menu shortcut for it. A development build has
none, and a notification whose button silently does nothing is worse than no
notification. So `notice.rs` draws its own:

* undecorated, always on top, **never focused** (`focused(false)`), no taskbar
  button, **not owned** by the main window (an owned window would hide with
  it);
* bottom corner of the primary work area, sized to its card (grows for long
  text or a larger display scale, shrinks for a one-line notice);
* the app's own theme, language and direction (Arabic reads right to left);
* dismissed after 6 s, or 10 s when it offers an action; × dismisses at once.

### When not to speak

Before showing anything, `notice::quiet()` asks Windows
(`SHQueryUserNotificationState`). Presentation mode, a full-screen
application or focus assist mean **nothing is shown, and nothing is queued**
— a link copied during a presentation is not news afterwards. `notice_show`
returns `false`, and the caller forgets the offer.

Windows decides "full-screen" from any topmost window covering the screen,
click-through overlays included; a desktop running such an overlay reports
busy for as long as it runs. Development builds can be told to speak anyway
with `VOLTGET_DEV_NOTICES_IGNORE_QUIET=1` for QA on such a desktop; release
builds have no such switch.

### The seam

```ts
interface DesktopNotice {
  id: string            // the event, not the notice: same id replaces
  title: string
  body: string
  detail?: string       // a third line, e.g. why a download failed
  kind: 'info' | 'success' | 'warn'
  actions?: { id: string; label: string }[]   // at most 3
  timeout_ms?: number | null
}
```

`showNotice(n)` → `true` if shown, `false` if Windows asked for quiet.

Since the Notifications phase, nothing but the one-time close notice calls
it directly: completions, failures, extractions and the clipboard offer all
go through the notification centre, which decides between this and an
in-app toast — see [NOTIFICATIONS.md](NOTIFICATIONS.md).
Actions come back to the main window as `voltget://notice_action {id, action}`;
what they mean is the caller's business. Nothing in the seam is
Windows-shaped: packaging that gives VoltGet an identity can add a real toast
as a second implementation of `notice_show` without changing a caller.

### Where a clipboard offer goes

The prompt asks the window, not a setting: `isVisible && !isMinimized`.

* **On screen:** the in-app toast, as before.
* **Hidden or minimised:** a desktop notice — "Download link copied" /
  "Magnet link copied" / "3 links copied", with the file name (never the
  link) and a Download button. Download opens the ordinary Add or Add Torrent
  window, pre-filled. Ignored or dismissed: nothing happens.
* **Never both** for one copy. A second copy replaces the notice (same id).

### Rules that are easy to break

* **Commands that create or destroy a window must be `async`.** A
  synchronous Tauri command runs on the event loop; building a window there
  waits for the event loop, and on Windows the whole application stops
  answering. `notice_show`, `notice_action` and `notice_dismiss` are `async`
  for this reason, as `open_window` is (checked by a unit test).
* **A new window label must be in `capabilities/default.json`**, or its page
  gets no IPC at all and shows the start-up error (checked by a unit test).
* **The desktop notice uses `desk-notice*` classes.** `.notice` is the inline
  message in forms and comes later in the sheet (checked by a unit test).

## 5. What was tested, and how

**Automated** — Rust (`tray.rs`, `notice.rs`, `windows.rs` tests): the
pause-or-resume choice; badge pixels; which windows hide with the main window;
the notice window excluded from that; text cleaning and bounds; at most three
actions; fit ratio both ways and nonsense rejected; the window-building
commands are `async`; every window label, the notice included, has IPC.
Frontend (`tray.test.tsx`): the menu's contents and order of labels;
Pause/Resume predicates; the clipboard check mark follows the preference from
either surface; tray commands open the right windows; every id `tray.rs` can
emit is handled; the tray is installed once; visible → toast only; hidden →
notice only, with the file name, magnet and multi-link titles; one id for
repeated copies; ignored creates nothing; Download opens Add / Add Torrent;
a suppressed notice's action opens nothing; the close notice once, and not
when already shown; the notice's class names.

**Manually, on a real desktop (Windows 11, dev build)**, driving the icon
through the messages Explorer sends it (`WM_USER_TRAYICON` posted to the
tray's own window — no input injected anywhere else) and the popup menu read
back with `MN_GETHMENU`:

* one tray window per process, before and after five close/restore cycles;
  one main window throughout;
* the real menu, as above; idle Pause All greyed; with a real download
  running, Pause All live → chosen → the engine paused it → the menu became
  Resume All → chosen → downloading again;
* the tray's Clipboard Monitor toggled the stored preference off; Options
  turned it back on and the tray's check mark followed;
* close hides; left click restores (from hidden and from minimised);
  minimise is a taskbar minimise;
* first close → the close notice; a copy while hidden → the clipboard notice;
  Download → Add window pre-filled; the foreground window never became a
  VoltGet window;
* light/English and dark/Arabic notices, fitted, right to left in Arabic;
* Windows reporting busy (`QUNS_BUSY`) → no notice, `false` returned;
* Exit with a download running: the window came back and asked; Cancel kept
  everything running. Exit with nothing running: VoltGet and all seven
  processes of its tree gone; a paused download came back after restart at
  the same byte count; × set to *Exit VoltGet* exits.

**Not tested here:** the icon's own pixels in the taskbar (Windows 11 puts a
new icon in the overflow flyout, which opens only on a real click); the
physical mouse click on the icon (the posted message takes the same path from
there on); multiple monitors (the notice uses the primary work area).

**Windows toasts:** a real toast, in the Action Center, is used once the
installer has registered VoltGet's AppUserModelID (closure Phase 19, verified
by hand and by the installer QA); without it, VoltGet's own notice window.
See `NOTIFICATIONS.md` §7.

**Deferred:** speed-limit and queue submenus (dropped from the tray on
purpose; they live in the main window); a tooltip that lists downloads.
