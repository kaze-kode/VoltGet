# Download lifecycle windows and Cancel All

How a download's Progress window, its completion window and Cancel All
behave, and where each decision lives.

## Commands

| Command | Does | Data |
|---|---|---|
| Pause | Stops the transfer | Kept; the download can resume |
| **Stop** (a Progress window's button) | Pauses the download and closes the window; the download stays in the list, Paused | Kept, exactly as Pause keeps it. Asked first only when the server cannot resume (`restarts_on_resume`), because starting again will then start over |
| Resume | Starts again as its queue allows | Kept |
| Cancel (the main window: toolbar, menu, context menu) | Ends the download | Partial file and resume state deleted; cannot resume. Its tooltip and its red confirmation say so |
| Queue Stop | Stops a queue; its downloads wait | Kept; not a download state |
| Pause All / Resume All / Cancel All | One Core command each | As above |

There is no Stop All and no separate "stopped" state (see
the development records): Stop is Pause plus closing the window, so a stopped
download is Paused — resumable, never the terminal Cancelled.

Until the download-window sprint, a Progress window's button was **Cancel
Download** and ran the main window's Cancel: pressing it at 40 %, 70 % or
95 % deleted the partial file after a confirmation that was easy to accept.
Deleting data is now only ever the main window's explicit Cancel (or Remove
with Delete File).

### Cancel All

- **The Core decides who is eligible.** `cancel_all_candidates` returns the
  downloads the engine is working on: probing, downloading or verifying.
  - **Not included:** paused downloads (parked on purpose), downloads
    waiting in a queue, Download Later items that have never started,
    completed, failed and cancelled downloads.
- **The confirmation counts exactly that list.** Its default button is
  "Keep Downloading", so pressing Enter never cancels anything.
- **`cancel_all(ids)` cancels only confirmed downloads that are still
  active.** A download that started after the user said yes is never
  cancelled, and one that finished or was paused meanwhile is skipped.
- **Configuration is untouched:** queues, categories and settings stay as
  they were.
- **Where it appears:** Downloads menu, after Resume All and Pause All,
  behind a separator. It is not on the toolbar or in the tray.

## One window per download

- **Window identity:** `progress-<download id>`. Asking again focuses the
  window that is already open; it never creates a second one. **Details ▾**
  opens the technical figures in place; Properties (`props-<id>`) is a
  different window, reached from there by **Properties…**.
- **A view, not a copy:** each window has its own `CoreStore`. The main
  window and a Progress window show the same Core job and stay in step
  through Core events, never through messages to each other.
- **Closing with X closes the view only.** The download is not paused,
  cancelled or removed.

## What a Progress window shows

- The name, the status, the bar with its percentage (none without a size),
  and **Downloaded · Speed · Time left · Connections**.
- **Speed — last 60 seconds:** the current speed every surface shows (useful
  bytes over the last three seconds, `VOLT-BOOST.md`), sampled once a second
  into a buffer of at most 60 samples that lives only in the window. Under
  it, on the same time axis, the connections Volt Boost kept, and the last
  levels in words (`8 → 12 → 16`). While paused or waiting nothing is added:
  the history stays, no zeros are invented. The ceiling follows the recent
  peak and never drops by more than a third at once, so the line does not
  jump. Time runs left to right in every language. The numbers are always
  in text too (the chart's accessible name: current, peak, average).
- **Volt Boost** in words (Accelerating, One connection is fastest right
  now, Not available for this server) and the connection count.
- Each network carrying the download, with its speed and measured share.
- **Source** (the host only: never the path, query or a login) and **Save
  to** (the folder, middle-ellipsed; click to open it).
- **Details ▾**: useful and wire speed, transfer efficiency and redundant
  traffic (from `WireTraffic`), connections active / allowed, the last level
  change with its reason and age, whether the server resumes (shown only
  once it has been asked), and retries.
- **Not owned by the main window,** unlike the tool windows. An owned
  window always stays above its owner. In QA, several Progress windows
  covered the main window's Cancel All confirmation. Each is therefore an
  independent top-level window, like IDM's: it has its own taskbar entry
  and stays visible while the main window is in the notification area. The
  shell still closes them when the app exits.
- **Placement:** a new window is centred on the main window and cascades
  28 px per window already open. The cascade restarts after eight, and
  windows are kept inside the monitor's work area.

## When a Progress window opens

The policy is in `apps/desktop/src-tauri/src/lifecycle.rs`.

- **Watched starts:** a download the user starts by itself.
  - Download Now in Add Download.
  - Start or Resume of one selected download.
  - Resume Existing in the duplicate prompt.
  - A single browser hand-off, or one sent after the plain-HTTP prompt.

  Its window opens when the Core reports it transferring. A download
  waiting for its queue gets no window until it runs.
- **Starts that open no window:** Download Later, Resume All, a
  multi-selection, a queue or scheduler start, a batch, and a multi-item
  browser add. The user can still open any of these from the main window.
- **Browser downloads follow the same setting.** There is no separate
  browser option.
- **Reopening:** double-click (or Enter) on a downloading or paused row
  opens or focuses its Progress window. Show Progress in the context menu
  appears only for those states.
  - A completed row still opens the file.
  - Any other row opens Properties.

## Completion

- **Progress window still open:** the same window becomes "Download
  complete". It shows:
  - the size
  - the time taken (the Core's own transfer time, summed over runs)
  - the average speed, only when the Core's time is 1 s or more
  - the destination

  Its buttons are Open, Open Folder and Close. Close closes the window
  only.
- **Progress window closed earlier:** the shell opens a completion window
  if "Show download completion window" is on.
- **In front (2026-12-28):** it opens above other programs without taking
  the keyboard, and stays there until it is closed or minimised.
- **"Don't show this window again"** in the window is the same setting.
  It has nothing to do with the Progress window's.
- **Completion windows off:** an open Progress window closes when its
  download finishes, and the main window shows its compact notice instead.
- **One notification per download.** The main window's notice appears only
  when completion windows are off, or for completions past the window
  limit below. It never appears alongside a window.
- **Several finishing at once:**
  - None takes the keyboard.
  - At most 4 automatically opened completion windows are open at once.
  - Beyond that, the main window counts the rest in one notice.
- **Cancelled:** the window says "Cancelled", then closes itself after
  2.5 s. A removed download's window closes at once.

**When the Progress window opens by itself** (`apps/slint-native/src/present.rs`,
2026-12-28; replaces older rules above): once, when a new download starts,
whatever started it. It is in front of other programs and stays there until
it is minimised or closed, and takes no keyboard. Four of those made together
get one (within 2 s of each other), and at most eight not minimised are up.
VoltGet's own window in use (Options, a file picker, a question) goes over it.

## Settings (Options › Downloads › Download windows)

| Setting | Default |
|---|---|
| Show progress window when a download starts | On |
| Show download completion window | On |
| Completion window: stay open until I close it / close automatically after N seconds | Stay open; N = 5 |

N is chosen from a list (3, 5, 10, 15, 30, 60). The shell refuses anything
outside 3–60, and the renderer ignores a stored value outside that range.

## Protocol extensibility

The Progress window's common part (name, status, progress, transferred,
speed, time left, Pause/Resume/Cancel) is protocol-free. Protocol-specific
information comes from `TRANSFER_FACETS`:

- **HTTP:** active connections, and the networks taking part in the
  transfer, with the Core's figures. A network is listed while it is moving
  bytes or holding connections, and it can show 0 B/s between samples. An
  adapter that is merely present is never listed.
- **A torrent phase:** would add a `torrent` entry with peers, seeds, upload
  speed and ratio, without changing the window.

## Core data added

`DownloadDetails.transfer_millis` and `completed_at_unix` are optional and
additive, so the contract stays at 3.
