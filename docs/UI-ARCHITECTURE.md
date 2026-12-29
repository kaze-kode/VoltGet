# Desktop UI architecture

How the VoltGet desktop renderer (`apps/desktop/src/renderer/src`) is put
together, and the rules that keep it one system as protocols are added. The
Core owns every fact about a download; the UI presents those facts and sends
commands. Nothing here decides policy (priority, queues, bandwidth, schedule):
it shows what the Core decided and asks it to change.

```
Core (voltget-app-api)  ──events──▶  Tauri shell (src-tauri)  ──voltget://…──▶  CoreStore  ──▶  windows
        ▲                                   ▲                                                   │
        └──────────── IPC commands ◀────────┴──────── useCommands / window APIs ◀────────────────┘
```

## Registries

Each registry is one table the surfaces read. A surface that needs a label, an
icon, a rule or a width asks the registry; it never declares its own.

| Registry | File | Owns |
|---|---|---|
| Commands | `model/commands.ts` | id, label/short/tip keys, icon, shortcut, selection mode, confirm policy, danger, tray id, eligibility |
| Command executor | `app/useCommands.ts` | the one place a command runs; confirmations; failure toasts with the error's action |
| Status presentation | `model/status.ts` | per status: label, icon, tone, progress mode, filter bucket, allowed state commands, sort order, `future` |
| Transfer model | `model/transfer.ts` | protocols, their group, their capabilities, `available` |
| Columns | `model/columns.tsx` | title, width/min/max, alignment, default visibility, `needs` capability, text, sort, render, `live`, persistence |
| Properties tabs | `windows/PropertiesWindow.tsx` (`PROPERTY_TABS`) | id, label, `needs` capability, renderer |
| Progress facets | `windows/ProgressWindow.tsx` (`TRANSFER_FACETS`) | rows the Progress window shows, each with `needs` |
| Windows | `app/windows.tsx` (`WINDOWS`) + `src-tauri/src/windows.rs` | frontend: view, title, instances, live progress; shell: size, ownership, placement, one-per-label |
| Errors | `app/errors.ts` | machine code → message key → optional command action; redaction; Core notes |

### The toolbar

Default: **Add URL ▾** | **Resume · Pause · Pause All** | **Remove · Clear
Completed** | **Scheduler · Queues** | **Browser · Insights · Network ·
Options** (`DEFAULT_TOOLBAR`), a subtle separator between groups: adding,
transfers (selected and global), managing the list, planning (`group:
'plan'`), tools.

**Reset Toolbar** (Options › Interface) forgets every saved version of the
toolbar (`voltget.toolbar.v3`, `.v2`, `.v1`), so the canonical default comes
back rather than an older layout being upgraded again; an open main window
takes it at once through the `storage` event, as it does for Reset Columns.

Nothing on the toolbar deletes a file or discards downloaded data, and
nothing on it is red. **Remove** takes the selected downloads off the list
and leaves finished files on disk (`remove_download` with `deleteFile:
false`; an unfinished download's hidden partial goes with its entry, and the
confirmation says so). **Clear Completed** is `remove_completed`: every
completed entry, whatever is selected, files kept. **Cancel** (which
discards a partial download) and **Remove and Delete File** stay in the
context menu, the Downloads menu and the Progress window (whose Stop keeps
the data), behind their confirmations. A toolbar saved before this layout
(`voltget.toolbar.v2`) that is still exactly the old default takes the new
one; a customised one loses Cancel and gains Clear Completed once, after
Remove.

The last two groups are global destinations: they act with
nothing selected, each opens its one window (the shell focuses it if it is
already open), and each has a tooltip (Insights: "View download activity,
performance and recent issues"; Network: "View Volt Boost, adapters and
Multi-WAN status"). Network opens the existing Network Inspector (engine,
adapters with their metered state and live throughput, each download's
links) and Insights the existing Insights window; neither duplicates
anything. Every other Stage B feature stays where it belongs: Rules,
Providers, Quotas, Local API, Backup and data under Options; Tags and saved
filters in the filter bar; Sources in Properties; Security, Watch,
Import/Export and the Event Journal in their menus and Insights.

The toolbar is one tab stop (arrows, Home, End move along it); a button that
cannot act is `aria-disabled`, and in High Contrast it is drawn in
`GrayText`. Labels hide below 860 px; at the window's 720 px minimum the
twelve icons still fit. A toolbar saved before Insights and Network existed
keeps its choice and gains the two once, before Options.

Toolbar tooltips and context-menu labels say how much of a selection a
command acts on (`reach`): "Resume the selected downloads — 2 of 5
selected", "Pause (4 of 5)".

### The sidebar and the list's filters

Three sections, in this order (in the DOM too), 184 px wide:

* **Downloads** — All, Active, Queued, Paused, Completed, Failed
  (`NAV_STATUSES`), for every kind of transfer.
* **Library** — the categories: Documents, Video, Audio, Archives,
  Applications, Other.
* **Organize** — queues, then tags and saved filters once there are any,
  each group after a hairline.

**Torrents are downloads.** There is no Torrents section and no protocol
scope: a torrent is in All, Active, Paused and Completed like any other
download, and the **type** menu narrows to it. A seeding torrent has
finished downloading, so it is Completed (and counted there); **Seeding**
narrows Completed, offered above the table only when the type is Torrents
(`refinements`). While Seeding is on, the sidebar lights Completed.

The row above the table does not repeat the sidebar: it holds the search,
the type menu and, only where they refine the scope, status chips — none in
the Downloads views (the sidebar owns status there; Seeding for torrents is
the exception), all of them in a category, queue, tag or saved filter.

What the list shows is one query, computed once (`applyFilter`): **scope**
(the sidebar item) AND **status** (a Downloads item, or a chip) AND **type**
(the "All types" menu) AND **search**. Nothing refines the list unless it
is on screen:

* A category is matched by its stable id (`documents`), never by its label,
  so a translated or renamed category keeps its downloads.
* Clicking a **category**, queue, tag or saved filter starts it at status
  All: a status chosen in the Downloads section (Failed) does not follow it
  there. A Downloads item sets its own status. The search and the type
  menu, both visible, stay as they are; a type other than Torrents drops a
  Seeding status.
* **Clear Filters** keeps the scope and resets search, status and type.
* **Empty:** a category with no downloads says "No downloads in this
  category." with Add URL; "No downloads match the current filters." with
  Clear Filters appears only when the category has downloads and a visible
  refinement hides them.
* **Counts:** a sidebar category's number is how many downloads belong to
  it, whatever the tabs, search or type say; the count above the list is the
  rows shown, of the rows in scope ("3 of 8"), from the same dataset as the
  table.

A category or queue adds its bar above the filters; the pane then has four
rows, and the table is still the one that takes the height.

### Selection

Windows list semantics (`model/selection.ts`), no checkboxes: click selects
one; Ctrl+click toggles; Shift+click extends from the anchor; Ctrl+A selects
the rows the filtered list shows (never hidden ones); a click on empty table
space clears; a right-click inside the selection keeps it, outside selects
that row first. From the keyboard: arrows, Shift+arrows, Ctrl+arrows move
the focus without selecting, Ctrl+Space toggles the focused row.

A plain press on a row that is already selected does not narrow the
selection until release, and not at all if a drag began: dragging several
selected downloads to a queue takes all of them.

Commands that act on each selected download declare which ones they apply
to (`eligible`). A mixed selection is valid: Resume resumes the ones that
can, Pause pauses the ones that can, and a command is available while any
selected download qualifies. The panel under the table sums several:
"4 downloads selected · 8.6 GB total" ("at least" when a size is unknown).
Selection survives commands that keep the rows; a row a filter hides after
a command leaves the selection.

### Drag and drop, and Ctrl+V

The main window takes drops itself: Tauri's native drop handler is off for
it (`dragDropEnabled: false`), because that handler turns away every drop
that is not a file — a link dragged from a browser among them. What a drop
adds is decided in one place (`model/drop.ts`) and added through the windows
that already add things:

| Dropped | Goes to |
|---|---|
| One http(s) link (from a browser, or text containing one) | Add Download |
| Several links, or a `.txt` file of them | Batch Download, to review |
| `.url` Internet Shortcut | its link, as above (a `file:` target is refused) |
| Magnet link | the Torrent window (`drop_magnets`) |
| `.torrent` file | the Torrent window (`drop_torrent_file`) |
| Any other file | named back: it is already on this PC |

A web view never sees a dropped file's path, so a torrent arrives as bytes:
the shell checks them with the Core's parser, keeps them under their info
hash in `<data>\dropped`, and queues that path on the launch queue — from
there it is a torrent opened from Explorer (`dropped.rs`). Copies are tidied
after a day. Both drop commands are async: a window built from a synchronous
command hangs on Windows.

While something from outside is dragged over the window, an overlay covers
the table ("Drop to add to VoltGet"); it takes no pointer events and no
space otherwise, and it is a live region. A drag that starts inside the
window (a row, a column header) fires `dragstart` there first, so it never
shows the overlay and its drop is never taken. Ctrl+V in the list (not in a
field) runs the same import: the keyboard's way to drop. An empty library
says "Drop something here to download" with Add URL and Open Torrent.

### The status bar and speed limits

```
Ready  v1.4.0 · 7 queued            ◉ Browsers: 2/3 connected   ⚡ Volt Boost · Automatic   Speed: 10 MB/s ▾
```

* **Left:** Ready (or "3 active · 84.2 MB/s ↓"), then the version from the
  shell (`getVersion`, the same one About shows). The version is a button
  that opens About.
* **Browsers** is one summary (`summarizeBrowsers`) built from the same
  facts as the Browser Integration Center's rows: setup, setup health
  (`needsRepair`) and paired extensions, plus pairings in progress. Only
  browsers on this PC count, so someone with one browser never reads
  "1/6". In priority order it says: *attention needed* (a setup that no
  longer fits), *connecting…* (a pairing waiting), *{Chrome} connected* or
  *{Chrome}: setup needed* for one browser, and otherwise *c/n connected* or
  *setup needed*. The tooltip has one line per browser, and a click opens
  Browser Integration. It is read at start, on every pairing or client
  event, and every 30 s.
* **Speed limits:** every limit menu (status bar, a download's context
  menu, Properties, Queues, Options) offers the same presets, `SPEED_PRESETS`:
  512 KB/s, 1, 2, 5, 10, 20 and 50 MB/s. They are **binary** (`MB = 1024 ×
  1024`), the unit every size and speed in VoltGet is shown in, so a preset
  reads back exactly as chosen. (They used to be decimal, `MB = 1 000 000`,
  and the 1024-based formatter showed them as 977 KB/s, 1.91 MB/s and
  9.54 MB/s.) Limits are formatted by `limitSpeed`, which drops trailing
  zeros ("7.5 MB/s"); live rates keep fixed decimals so their width does not
  jitter.
* **Custom…** opens `SpeedLimitDialog`: a number and a KB/s or MB/s unit,
  checked as it is typed (`parseLimit`). It accepts the locale's decimal
  separator and digits (Arabic-Indic, Persian) and a range of 1 KB/s–10 GB/s.
  Apply is enabled only for a valid value, Enter applies and Escape changes
  nothing. A limit no preset names is checked in the menu as "Custom:
  7.5 MB/s", so the menu never hides what the Core holds. A limit stored
  before the change (e.g. 10 000 000 B/s) shows honestly as "Custom:
  9.54 MB/s" until a preset is picked.
* **Narrow windows:** under 760 px the version and Volt Boost's diagnostic go
  first; under 560 px the browser item shrinks to its icon. It keeps its
  accessible name, and the speed control always stays.

### One VoltGet title bar (Owner Override 04)

Every VoltGet window draws its own title bar; none has the system caption.
The main window and every tool window (Settings, About, Add Download,
Properties, Network, Batch, Scheduler, Help, Torrent, RSS, …) use the same
`main/TitleBar.tsx` — the main window directly, a tool window through
`Frame` — over the same `--topbar` surface (#070D10 Dark, #F5F8FE Light),
with the Volt V, the window's localised title ("Options — VoltGet"), the
same caption buttons (`ProgressChrome.WindowControls`) and the same signature
edge (`.app::after, .tool.has-titlebar::after`). The Progress window keeps
its approved header (`ProgressHeader` / `CompactHeader`). The notice card
has no title bar.

What a native caption does, it still does: the whole bar drags the window
(`data-tauri-drag-region="deep"`); a double-click maximizes or restores a
resizable window; a right-click or Alt+Space opens the window's system
menu (`caption.rs`); the maximize button offers Windows 11's Snap Layouts
(`caption::install`, on the UI thread, for every window that can maximize); a
window that keeps its size (About) has no maximize button, and neither has
Add Download: it resizes (a long link) but is a form whose height follows its
content, so `windows.rs::maximizable` leaves out the maximize box — no button,
no double-click or Win+Up maximize. Windows keeps the
frame — rounded corners, shadow, resize borders, Win+arrows
(`windows.rs::own_frame`). A tool window is `TITLE_BAR_H` (34) taller than its
page's sizes, so its page keeps the room it had under the system caption.
The window capability `capabilities/progress.json` (`window-chrome`) gives
these windows dragging, minimize and maximize, to themselves only.

The theme below still matters: it is the frame's (High Contrast) and the
system menu's.

### Native frames follow the theme

Windows' frame and system menu follow VoltGet's theme, so Snap Layouts,
minimise, maximise, close, the Alt+Space menu, high DPI and multi-monitor
behaviour are all Windows'. Only its colour is set, through
Tauri's window theme, which calls `DwmSetWindowAttribute(
DWMWA_USE_IMMERSIVE_DARK_MODE)` (tao skips builds before 1809). The rule is
in `src-tauri/src/theme.rs`:

| Preference | High Contrast off | High Contrast on |
|---|---|---|
| Dark | dark title bar | Windows' High Contrast frame |
| Light | light title bar | Windows' High Contrast frame |
| System | follows Windows, live | Windows' High Contrast frame |

It is applied when a window is built, while it is still hidden, so a new
window never flashes white (tool windows, the Progress window, dialogs, and
the main window at setup). It is applied to every open window when the theme
preference changes (`ui_prefs_set`), and again when the renderer sees
`forced-colors` change (`refresh_native_theme`). Before this, VoltGet in Dark
on a light Windows had white title bars: with no preferred theme, tao follows
Windows' setting, not the app's.

### Command registry

* Toolbar, menu bar, context menu, tray, keyboard and the Shortcuts dialog all
  read the same `COMMANDS[id]`. `commandForKey` resolves a key chord,
  `commandForTray` a tray id, `shortcutText` prints a chord in the user's
  language (always LTR).
* Eligibility that depends on a transfer's status comes from the status table
  (`allows(d, 'pause')`); what depends on the protocol comes from its
  capabilities (`hasCapability(d, 'sourceUrl')`). A command never checks a
  Core state or a protocol id itself.
* `selection`: `each` (every eligible selected item), `one`, `none`.
  `confirm`: `always`, `partialData`, `running`. The executor applies both.
* View commands (Refresh, Find, Select All) are registered like the rest; the
  main window supplies how they run (`ViewHandlers`).

Adding a command: a `CommandId`, a `COMMANDS` entry, a `case` in
`useCommands` (the switch is exhaustive, so the build fails until it exists),
and its message keys in every locale.

### Status presentation

`statusOf(d)` maps Core state + flags (retrying, waiting reason, held for
confirmation) to a `StatusKey`; `STATUS[key]` says everything about showing it.
The table, the status bar, filters, Properties, the Progress window and the
Queue Manager all read it. States a future protocol produces (Connecting,
Fetching Metadata, Checking, Seeding, Waiting for Peers) are already rows,
marked `future`, so a torrent download can be shown without touching any
component.

Transfer status and the malware scan are two questions. `transferStatusOf(d)`
answers the first (a scanned file is **Completed**, never "Scanning" in its
place); `securityOf(d)` the second (`scanning`, `threat`, `scanUnverified`, or
nothing for a clean or unscanned file). The Status column shows the transfer
label with a small badge beside it ("Completed · Not verified"), the progress
bar takes the transfer's tone unless a threat was found, and Properties heads
with the transfer status and keeps the scan in **Security & Content**.

### Transfer model and capabilities

`PROTOCOLS` lists `http`, `https`, `media` (HLS/DASH, video pages) and
`bittorrent` (`available: false`). A protocol is a set of capabilities:
`connections`, `multiLink`, `sourceUrl`, `httpDetails`, `priority`, and — for
BitTorrent — `files`, `peers`, `trackers`, `pieces`, `upload`.

* A row's protocol comes from the Core (`DownloadSummary.media` and the URL
  scheme), never from guessing in a component: `protocolFor(url, media)`.
* `anyProtocolHas(c)` decides whether a column or tab is offered at all;
  `hasCapability(d, c)` whether it applies to a given row.
* `availableGroups()` drives the type filter. There are no protocol
  sections in the sidebar: a protocol is a type of download, not a place.

### Columns

`COLUMNS` is the whole table definition; `DownloadTable` lays out whatever it
lists. `availableColumns()` hides columns whose `needs` no available protocol
has; `appliesTo` blanks a cell on a row whose protocol lacks it. A first run shows
Name, Size, Progress, Status, Speed and Time left; Connections, Queue, Source,
Priority and the rest are one right-click on the header away.
Priority is an
optional column (hidden by default). `live` columns (speed, progress, ETA,
downloaded, connections, network) re-sort every progress frame when sorted
by; others re-sort only when the library's structure changes.

The layout (order, visibility, widths, sort) is stored per column id under
`voltget.table.v1`. An older widths-only value is upgraded on read. Unknown ids are
dropped and new columns get their defaults, so adding a column never corrupts
a saved layout.

### Properties tabs

`PROPERTY_TABS`: General, Transfer, Connections (`connections`), Network
(`multiLink`), Files, Peers, Trackers (BitTorrent), Debrid (its route), then:

* **Sources & Mirrors** for a download that can have mirrors (`hasMirrors`: an
  HTTP, HTTPS or FTP link on the native route): the origin address and its
  details, then the other addresses of the same file. There is no separate
  Source tab beside it, so "Source" and "Sources" never sit side by side.
* **Origin** for everything else that has a `sourceUrl` (a stream, a video
  page): where it came from, with no mirror table.
* **Security & Content** once there is something to say (completed, scanned,
  or holding an archive): the scan result or "not scanned", the checksum
  answer or "no checksum given", and the archive.
* **History**: the summary (what the Core reports, with lifecycle events this
  window saw; it invents nothing) and the Vault's journal for this download.

`tabsFor(d)` returns the tabs that apply to the row.

### Menus

The **Downloads** menu (and the context menu, in the same order) goes by
intent: transfer (Resume, Pause, Retry Now) | the file (Open, Open Folder,
Download Again) | organise (Priority, Speed Limit, Move to Queue, Category,
Tags, Queue Order) | content (Scan Again, Cancel Scan, Extract, Stop
Extracting) | Properties, Show Progress | Resume All, Pause All | Remove,
Remove Completed from List | and last, marked `danger`: Cancel Download,
Cancel All…, Remove and Delete File….

The **Help** menu: VoltGet Guide, Getting Started, How VoltGet Works, Topics ›,
Keyboard Shortcuts | Troubleshooting, Copy Support Information | Check for
Updates…, About VoltGet.

### Who owns what

* **Browser Integration** (the window) is setup and health: the browsers
  table, Repair, Connect, connected browsers. **Options › Browser
  Integration** is policy: what VoltGet accepts (private windows, sites over
  HTTP), with a button to the window instead of a second setup table.
* **Options** groups its pages under headings (General, Network, Organization
  & automation, Content, Integrations, Data & developer) in a `<nav>` of
  `role="group"` blocks, the current page `aria-current="page"`. The layout
  page is **Interface** (Reset Columns, Reset Toolbar); an old `advanced`
  focus still finds it (`RENAMED`).
* **Scheduler** keeps the schedule (a table, or "No scheduled actions yet."
  with Add Schedule) apart from **When all downloads finish**, which happens
  once and is not a rule.
* **Queue Manager** heads the selected queue with a summary: active, waiting
  to start, downloads at once, speed limit, and the next scheduled rule; each
  queue in the list counts what it holds, as the sidebar does.
* **Insights** has a dashboard (what matters now: downloading, waiting,
  failed, completed today, speed, quotas with a Set a data quota action,
  security alerts, a one-line last-7-days summary, recent failures with
  Retry) and Analytics (the long view, 7–365 days). Waiting counts every
  queued download, the same number as the sidebar's Queued.
* The list's **empty states** say which case it is: nothing at all (drop
  something here, Add URL, Open Torrent); an empty category ("No downloads in
  this category." with Add URL); an empty Downloads status view ("No
  completed downloads yet.", no button, since nothing is filtered); or a
  search, type or chip that hides everything ("No downloads match the
  current filters." with Clear Filters, which keeps the scope).

### The VoltGet Guide

`help/articles.ts` holds the offline Help Center: 19 articles in three
sections (Getting started, Using VoltGet, Troubleshooting), each a title and
a body message key, so every article is translated like any other string.
Bodies are plain text with a small grammar (`blocks`): a blank line starts a
paragraph, `§ ` a heading, `- ` a bulleted and `1. ` a numbered list; no HTML
is ever rendered from a message. `searchArticles` ranks title matches before
body matches. `ARTICLE_ACTIONS` gives an article a button to the window it is
about ("Open Browser Integration").

The Help window (`WindowKind::Help`, a singleton) opens at the article it is
asked for (`args.article`), and a later request with another article moves
the open window to it. Troubleshooting articles end with **Copy Support
Information**, as does the window's footer.

`help/support.ts` builds that text in English whatever the interface
language: VoltGet version and channel, Windows version and architecture
(from client hints; nothing is guessed without them), language, detail
level, contract, downloads counted by status, browsers, whether a proxy is
set, quotas, and recent error *codes* (only `[a-z0-9_.-]{1,48}`). It never
includes a link, a file name, a path, a password, a cookie or a token.

An effect in this renderer never returns an expression by accident: WebView2's
`scrollTo` now returns a promise, and an arrow body such as
`useEffect(() => el.scrollTo(...))` hands React that promise as a cleanup
("destroy is not a function"). Effects that only act use a block body.

### Window manager

Two halves:

* **Shell** (`windows.rs`): one window per label; singleton kinds focus
  instead of duplicating; Properties and Progress are one per download
  (`props-<id>`, `progress-<id>`); tool windows are owned by the main window,
  centred on it and kept on its monitor; Progress windows are not owned and
  cascade. Arguments to an open window arrive as `voltget://window_args`.
* **Frontend** (`app/windows.tsx`): `openTool(kind, t, opts)` is the only way
  a component opens a window; `windowTitle` localises "Options — VoltGet".

Tray and visibility (`tray.rs`), explicitly:

* X on the main window hides it and the tool windows it owns
  (`windows::follows_main`). Progress and completion windows keep their own
  lifecycle: they are never hidden, shown, raised or recreated by the main
  window going to or coming back from the tray.
* `show_main` is the one show path (tray icon, tray Open, second launch, a
  browser prompt through `show_main_window`).
* A second launch is routed to the running instance: links on its command
  line open Add (one) or Batch (several) there (`launch.rs`).

### Data flow and performance

`CoreStore` (`tauri/store.ts`) holds the Core's view for one window:

* One snapshot on start and on resync; events patch it.
* Progress is coalesced: an event is a map insert; patches are applied and
  published once per animation frame.
* `structure` is bumped only when rows appear, go or change state. The main
  window re-filters and re-sorts on `structure`, the filters and the sort — or
  every frame only when sorting by a `live` column.
* The table is virtualised: a viewport's rows plus overscan are in the DOM.

Measured on 10,000 rows, 40 active (jsdom, `test/perf.test.tsx`): about
0.001 ms per progress event in the store, about 30 ms median per progress
frame for the main window, 26 rows in the DOM.

### Error presentation

`downloadError(e, t)` and `commandError(e, t)` return `{ text, detail,
action }`. The sentence always comes from a message key; the raw Core or
shell message only ever travels as `detail`, after `redact` has masked
credentials in URLs, secret-looking query parameters (tokens, keys,
signatures) and authorization or cookie headers. An action is a command id (for example
"No usable network adapter" → open the Network Inspector). `coreNote`
translates the fixed notes the Core reports and keeps anything else as detail.

## Internationalisation rules

Details and the locale list are in `LOCALIZATION.md`. For UI code:

* No English in components. Every visible string is a message key present in
  every locale; the locale test fails otherwise, and flags strings left equal
  to English beyond a short allow-list.
* Numbers, sizes, speeds, dates and durations go through `i18n/format`.
* RTL is layout, not a special case: logical CSS properties, `dir="ltr"` only
  on URLs, paths and shortcut chords.
* A key that no source can produce is removed from every locale.

## Persistence

| What | Where | Owner |
|---|---|---|
| Downloads, queues, schedule, categories, settings | Core state directory | Core |
| UI preferences (language, theme, density, window behaviour) | `ui-preferences.json` via `ui_prefs_get/set` | shell |
| Table layout, toolbar customisation | `localStorage` (`voltget.table.v1`, `voltget.toolbar.v2`; a `v1` toolbar is read once and gains Insights and Network) | renderer |
| Main window bounds | shell `window_state` | shell |

Nothing authoritative lives in `localStorage`, and no secret is ever stored in
the renderer: the proxy password is write-only.

## BitTorrent, added without redesigning the shell

This section was a plan. It is now a record of what happened, which is the
same list: the shell gained torrents by filling in tables it already had.
`docs/TORRENT.md` describes the engine and the Core; this is the shell's half.

1. **Core and contract.** The Core reports a torrent's phase, peers, upload
   and info hash on the summary, and its files, trackers and totals on the
   details — all additive to contract 3, all optional.
2. **Protocol.** `PROTOCOLS.bittorrent.available` became true and
   `protocolFor` returns `bittorrent` for what the Core marks as one. That
   one switch produced the protocol filter entry and the capability-gated
   columns (and, until the unified Downloads model, a Torrents sidebar
   section).
3. **Statuses.** `statusOf` maps the engine's phase onto rows that already
   existed — Fetching Metadata, Checking, Waiting for Peers — and their
   `future` marks came off. The table, the filters, the status bar and the
   menus followed. Seeding stays `future`: nothing seeds on purpose yet, and
   a filter that is always empty is worse than no filter.
4. **Columns.** Seeds, Peers and Ratio were declared with `needs: 'peers'`
   and `'upload'`; they gained `text`/`sort` and nothing else changed. They
   are offered and hidden by default, as agreed.
5. **Properties.** Files, Peers and Trackers are rows in `PROPERTY_TABS` with
   the capability they need. An HTTP row never sees them; a torrent never
   sees Connections or Network, which are the file engine's.
6. **Progress window.** Unchanged: a torrent's extra facts are in Properties,
   where there is room for them.
7. **Commands.** `torrent` is a `COMMANDS` entry (Ctrl+T) with a `useCommands`
   case, in the File menu and the Add button's menu. The Add window's magnet
   notice became a button that opens the torrent window with the link.
8. **Windows.** `torrent` is a `WindowKind` in `windows.rs`, a row in
   `WINDOWS`, and a line in `capabilities/default.json`. It opens through
   `openTool` like every other window, and from the command line.
9. **Errors.** Torrent failures the Core words itself have their own table in
   `app/errors.ts`, read before the error kind: "no peer answered" and "the
   connection failed" are the same kind and not the same problem.
10. **Strings.** Every new key in all 25 locales; the locale test enforces it.
11. **Bandwidth.** Uploads are charged to the upload budget that already
    existed (`settings.global_upload_limit_bps`), and the overall limit
    reaches the engine when the user changes it.

What did not change: the main window, the table component, the sidebar
component, the filter bar, the menus, the context menu, the tray, the window
manager, the error layer and the store. The one new component is the Add
Torrent window, because choosing files needs room that no existing window
had.

## Debrid, which is a route and not a protocol

The same exercise again, one axis over. A debrid-assisted download is the
same protocol reached a different way, so it is not a fifth row in
`PROTOCOLS`: `TransferRoute` says which capabilities a route takes away and
which it adds, and `hasCapability` reads both. `docs/DEBRID.md` has the Core
half.

1. **Capabilities.** `debrid` removes `peers`, `trackers`, `pieces` and
   `upload` — there is no swarm on this machine — and adds `remote`. One
   table entry removed the Seeds, Peers and Ratio columns and the Peers and
   Trackers tabs from a debrid torrent, and gave it a Debrid tab, with no
   component learning what a debrid transfer is.
2. **Statuses.** One new row, `preparingRemotely`, with a new progress mode
   (`remote`) that reads the provider's own progress rather than the
   download's zero bytes. The label says whose progress it is; the two are
   never added together. `submitting` and `fetching_metadata` map onto the
   Fetching Metadata row a torrent already had.
3. **Settings.** `options.page.integrations` is a row in `OPTIONS_PAGES`.
   The token field is write-only: the Core has no command that returns one.
4. **Add and Add Torrent.** `RouteSelect` is one control that renders
   nothing at all when no account is connected and turned on, placed where
   each window already puts choices of that kind. No mode selector, no
   redesign.
5. **Errors.** `DEBRID_ERRORS` is a second table beside the torrent one,
   matched on the Core's exact sentence, with a prefix list for the ones that
   end in something the provider wrote. A token problem carries an action
   that opens Options → Integrations.
6. **Strings.** 61 keys in all 25 locales, enforced as ever.

## Archives, which are something a download *has*

A third exercise, and the first where the new thing is not a way of
transferring at all. Extraction happens to a download that has already
finished, so nothing about it belongs on the protocol or route axes.
`docs/ARCHIVES.md` has the Core half.

1. **Statuses.** Six rows — Archive ready, Reading archive, Extracting,
   Password needed, Extraction failed, Extraction interrupted — and every one
   of them belongs to a download whose own state is `completed`. They all sit
   in the `completed` filter bucket, so a row does not leave the Completed
   list and come back because a second operation started on it, and
   `statusOf` reads the archive's state only for a completed download.
2. **A third bar.** `progressMode` returns `extract`, drawn with chevrons in
   the accent colour and labelled *Extracting*, filled from
   `archive.permille`. The download's own fraction and the extraction's are
   never added, and never appear in the same expression.
3. **A tab gated on data, not capability.** `TabDef.when` is new: the Archive
   tab appears for a download that holds an archive, which is not something
   a protocol *can do*. `needs` was the wrong axis and adding a fake
   capability for it would have been worse than adding the right one.
4. **Settings.** `options.page.archives` is a row in `OPTIONS_PAGES`. The
   engine's path and version are shown, never set: VoltGet finds 7-Zip, and
   a build it will not use says why here rather than at the first archive.
5. **Errors as codes.** Unlike the debrid tables, which match the Core's
   exact sentence, an archive failure arrives as `ArchiveFaultCode` plus the
   numbers it carries. The sentence the user reads is built here, in their
   language — an English string from a console tool is not one.
6. **The one place a password is asked for** is the Archive tab, because a
   password belongs to one archive. The field is cleared on every attempt and
   there is no command that reads one back.
7. **Strings.** 56 keys in all 25 locales, enforced as ever.

What did not change: everything in the previous list, plus the Torrent
window's structure, the Properties window itself, and the columns.
