# Desktop UX — audit and map

The desktop shell moved from a stacked, dashboard-style single page to a
desktop workspace: a menu bar, a command toolbar, a navigation sidebar, a
virtualised download table and a status bar in the main window, with every
task that is not "look at downloads" in its own Tauri window.

This file records what the previous frontend had, where each working feature
went, and what was hidden because nothing behind it works yet.

## What was there (audit, 2026-09-18)

| Area | Implementation | State under the Core |
| --- | --- | --- |
| Routes | One window; `NavView` state in `App.tsx`: all, active, waiting, completed, failed, scheduled, video, batch, settings, help, about | — |
| Download list | `Dashboard.tsx`: greeting, speed graph, metric cards, link chips, action bar, category chips, then `DownloadRow` (compact, 6 resizable columns, widths in `localStorage['voltget.cols.v2']`) or `DownloadCard` (large cards) | Rendered every row on every progress event; no sorting, no column choice, no keyboard row navigation |
| Title bar | `TopBar.tsx`: logo, search, speed pill, open-folder, theme, **custom caption buttons** | Caption buttons and open-folder called `api.window` / `api.openDownloadsFolder` → `NotMigrated`, drawn under a native title bar |
| Sidebar | `Sidebar.tsx`: status views + Tools (Scheduled, Video, Batch) + Help/About/Settings | Video and legacy Scheduled views unusable |
| Row actions | `DownloadRow`: open/folder/pause/resume/properties/`rowMenu` | `openFile`, `openFolder`, `rowMenu`, `moveToTop`, `move` → `NotMigrated` |
| Context menu | Electron native `rowMenu` | `NotMigrated` |
| Add | `AddDialog.tsx` (modal): URLs, mirrors, patterns, page grab, playlist, start time, hash, limit | Only `api.add` works; `readClipboard`, `grabPage` → `NotMigrated` |
| Batch | `BatchGrabber.tsx` view | Used `api.add` per line and `grabPage`; the Core's `create_batch` was not used |
| Queues | `QueuesPanel` inside Settings › Downloads | Works |
| Categories | `CategoriesPanel` inside Settings › Downloads; sidebar used five hard-coded buckets | Works |
| Scheduler | `SchedulePanel` inside Settings › Scheduler; `ScheduledView` legacy view | Panel works; legacy view did nothing |
| Proxy | `ProxyPanel` in Settings › Connection | Works; password write-only (`has_password`) |
| Acceleration | `AccelerationPanel` in Settings › Connection | Works (contract 3) |
| Browser integration | `BrowserIntegrationPanel` in Settings › Browser; `BrowserPrompts` (pairing, plain-HTTP holds) | Works |
| Per-download Volt Boost | `BoostPopover` from the row's ⚡ icon | Works |
| Settings | `SettingsView.tsx`, 8 sections | Most rows were Electron settings that throw `NotMigrated` (autostart, tray, notifications, auto-clear, updates, segments, torrent, extract, video, cookies, security, debrid, import/export, restore defaults, instant mode) |
| Modals | ConfirmDialog, PromptDialog (refresh URL / mirror → `NotMigrated`), CommandPalette, Onboarding, InstantCard (clipboard; never fires) | — |
| Windows | Tauri `main` only; capability scoped to `main`; **the Core shut down when any window was destroyed** | — |
| Theme | `theme.css` tokens, `data-theme` dark/light/green/system; theme in `ui-preferences.json` via `prefs.rs` | Works |
| UI preferences | `prefs.rs`: theme, language, onboarded, listStyle, instantMode, notifyOnDone, soundOnDone. `localStorage`: column widths | Works |
| Shortcuts | Ctrl+N, Ctrl+K, Ctrl+F, Ctrl+A, Ctrl+V, Space, Delete, Esc | Ctrl+V used `readClipboard` → `NotMigrated` |
| Resync | Bridge re-reads `get_snapshot` on lifecycle events and `configuration_changed` (coalesced, 80 ms) | Works |

## Where everything went

| Feature | Before | Now |
| --- | --- | --- |
| Download list | Dashboard + rows/cards | Main window: virtualised table, sortable, resizable, reorderable, show/hide columns |
| Filters | Sidebar views + category chips | Sidebar: Downloads (All, Active, Queued, Paused, Completed, Failed), Categories (from the Core), Queues (from the Core), with counts; collapsible |
| Search | Top bar | Toolbar search field (Ctrl+F) |
| Row actions | Hover buttons | Toolbar, Downloads menu, context menu, shortcuts — one command model, one enable rule |
| Add | Modal | **Add Download** window (Ctrl+N) |
| Batch | View | **Batch Download** window (Ctrl+B) on the Core's `create_batch`; File › Import URLs fills it from a text file |
| Properties / Volt Boost popover | Popover | **Properties** window per download: General, Transfer, Connections, Network (Volt Boost, adapters, metered answer, single-connection choice), Sources & Mirrors (or Origin for a stream), Security & Content, History |
| Metered prompt | Popover | Status column note + context menu "Use metered network" + Properties › Network |
| Queues | Settings card | Sidebar (filter) + **Queue Manager** window, headed by a summary (active, waiting, at once, speed limit, next rule) |
| Scheduler | Settings card | **Scheduler** window: the schedule (or "No scheduled actions yet." with Add Schedule), then When all downloads finish |
| Categories | Settings card + buckets | Sidebar (filter), context menu "Category ›", Options › Categories |
| Proxy | Settings card | Options › Proxy |
| Acceleration / ceiling / metered | Settings card | Options › Connections; status bar shows `Volt Boost · Automatic` |
| Speed limit | Top-bar popover, Settings | Status bar popover (binary presets 512 KB/s–50 MB/s + Custom… dialog) + Options › Connections |
| Browser integration | Settings section | **Browser Integration** window (Tools: setup, health, Repair) and Options › Browser Integration (policy only); one aggregate summary in the status bar ("Browsers: 2/3 connected", per-browser tooltip); `BrowserPrompts` unchanged |
| Theme / language | Top bar, Settings | View › Theme; Options › General |
| About / Help | Views | **About** window (version, channel, architecture); Help menu → **VoltGet Guide** (offline, searchable: Getting Started, How VoltGet Works, topics, troubleshooting), Copy Support Information, Keyboard Shortcuts |
| Download folder | Settings text field | Options › Downloads, with the native folder picker |
| Pause / Resume All | — | Toolbar (Pause All), Downloads menu, tray: one Core command each (`pause_all`, `resume_all`), respecting Download Later items and stopped queues |
| Completion | — | Toast "Finished: name · Open · Open Folder · Close" (default); optional completion dialog (Options › Downloads) |
| Close / tray | — | Close (×) hides to the notification area; Minimize goes to the taskbar; File › Exit or tray › Exit quits (asks if downloads run); single instance. The tray menu itself is described in [TRAY.md](TRAY.md) |
| Destination | Text field | Add window shows the Core-resolved name (numbered when taken, never overwritten); category folders: automatic / download folder / custom subfolder |

## Window sizes

Default logical sizes (100% scale; each window is centred on the main window
and kept on its monitor):

The source is authoritative: `apps/desktop/src-tauri/tauri.conf.json` (main) and
`apps/desktop/src-tauri/src/windows.rs` (`spec`, `PROGRESS_MIN`, `COMPLETION`). This table follows them
(V1 master register GUI-116, checked against `075f796`, again against `8c36b77`).

Every window but Main and Progress carries VoltGet's own title bar (`TITLE_BAR_H`, 34 px) above its page: the
window is that much taller than the sizes below, its floor too. The Progress window's header is its title bar,
inside its own sizes.

| Window | Default | Minimum | Notes |
| --- | --- | --- | --- |
| Main | 1180 × 690 | 960 × 560 | Size, position and maximised state restored; a maximise does not overwrite the normal size; fitted to the monitor on restore |
| Add Download | 544 × 372 | 480 × 340 | One size with a link or without (GUI-001), so opening with a link moves nothing; grows downwards to fit its content (Show Details, Advanced, longer languages, larger scale) and shrinks back. Download Now (Smart Quick Add) turns it into that download's Progress window in place |
| Progress | 736 × 404 | 720 × 388 | One per download; More Details grows it downwards |
| Completion (the Progress window, finished) | 508 × 285 | | Lowers its own floor to this |
| Batch Download | 680 × 484 | 560 × 400 | Link box and preview share the height |
| Properties | 640 × 484 | 540 × 400 | One per download |
| Options | 736 × 520 | 660 × 440 | |
| Scheduler | 620 × 424 | 560 × 360 | |
| Queue Manager | 700 × 464 | 600 × 380 | |
| Browser Integration | 660 × 504 | 560 × 420 | |
| Network Inspector | 796 × 540 | 640 × 420 | |
| Watched Downloads | 756 × 504 | 620 × 400 | |
| Insights | 834 × 580 | 680 × 460 | |
| RSS | 796 × 540 | 640 × 420 | |
| Create Torrent | 600 × 600 | 520 × 480 | |
| Add Torrent | 680 × 524 | 560 × 420 | |
| VoltGet Guide (Help) | 834 × 580 | 640 × 440 | Article list and search beside the article |
| About | 420 × 360 | fixed | Grows to fit |

## Hidden until their phase (no working backend)

Clipboard monitor and Instant Download card, video grabber, page grabber,
mirrors and URL refresh, torrents (sidebar section, columns and Properties
tabs are declared, gated off), debrid, auto-extract, Defender / VirusTotal
scanning, auto-clear, updater, **start with Windows** (not migrated from
Electron), restore defaults, list export/import of the Electron format,
onboarding, command palette entries that pointed at those. None is shown as a
working control.

## Torrent extension points

One switch: `PROTOCOLS.bittorrent.available` in `model/transfer.ts`. Everything
below reads it (through a protocol's capabilities or its group), so nothing
else needs changing to show BitTorrent:

* `model/columns.tsx`: `seeds`, `peers`, `ratio` declare the capability they
  need (`peers`, `upload`) and are offered only when an available protocol has
  it.
* The sidebar has no protocol sections: torrents are found in the same
  Downloads views as everything else, narrowed by the type filter, with
  Seeding offered above the table for the Torrents type.
* `windows/PropertiesWindow.tsx`: `PROPERTY_TABS` declare the capability each
  tab needs; a transfer shows the tabs its protocol supports (HTTP(S):
  General / Transfer / Connections / Network / Source / Log).
* `model/status.ts`: the torrent states (Fetching Metadata, Checking, Seeding,
  Waiting for Peers) are already in the status table, marked `future`.

## Reserved: site authentication

No backend yet, so no UI. When the Core gains per-site credentials they go
here, and nowhere else:

* **Options › Site Logins**: a list of sites (host pattern, user name,
  "password saved" state) with Add / Edit / Remove. The password field is
  write-only, like the proxy password: the renderer never reads a stored
  secret back, and nothing is kept in `localStorage`.
* **Properties › Source**: which saved login a download used, if any.
* **Add Download**: when an origin answers 401/403, the Add window offers
  "Sign in to this site…" instead of a generic failure.

The Core stores and seals the secret (as it does the proxy secret); the
shell and the renderer only pass it through once, on save.
