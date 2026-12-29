# Full-application QA

The workspace and shell suites test the Core, the engine and the shell's
pieces. This is the layer above: the **running desktop app** (the debug
Tauri build, its real webview, its real Core) driven through the same
commands its windows call, against servers that behave the way the scenario
needs. Every finished file is hashed by the harness, independently of the
app's own verification.

| Script | What it drives |
|---|---|
| `test-support/app-qa/full-app.mjs` | HTTP, FTP, MMS, torrent, many downloads, resource samples, an optional soak |
| `test-support/app-qa/browser-shell.mjs` | the real extension in headed Chrome, Edge, Brave and Firefox, handing downloads to the app through the real native host. **Not runnable since ENG-081** (owner decision, 2026-10-19): a development build serves no browser pipe, so the debug app it drives cannot take the host's connection. Kept unchanged, with its earlier results below, until the owner decides how browser integration is checked |

Servers: `voltget-testserver`'s `qa_scenarios` example (one origin per
behaviour, plus an HTTP and a SOCKS5 proxy, an FTP server and an MMS server,
controlled over stdin) and `voltget-torrent`'s `qa_seed_torrent` (a seeder,
with `--tracker-on <ip>` for a magnet link). Everything listens on the
machine's LAN address: the running app binds every socket to a real adapter
and cannot reach loopback.

## Safety

* The app runs with `VOLTGET_DEV_DATA` pointing at a scratch folder under
  `%TEMP%`, which a debug build honours and a release build ignores. The
  script refuses a scratch folder inside the real app data. Every download
  names its destination explicitly.
* Beside an installed VoltGet that is running, a QA instance also needs:
  * its own WebView2 profile (`WEBVIEW2_USER_DATA_FOLDER`). Without one,
    WebView2 refuses to join the installed app's browser with a debug port
    (`0x8007139F`);
  * its own local-API pipe (`VOLTGET_DEV_PIPE_SUFFIX=<tag>`, letters,
    digits and `-`; a debug build honours it, a release build ignores it).
    Without it, the QA instance cannot take the installed app's pipe, so it
    runs without it. A debug build serves no browser pipe at all, with or
    without the tag (ENG-081).
* The browser script registers the native host with the app's own command,
  removes it at the end whatever happens (the host's `--unregister` as a
  fallback), and removes the manifest folder if it created it. Browser
  profiles are throwaway folders.
* Nothing is downloaded from outside the machine.

## Running it

```
cargo build                                           (in apps/desktop/src-tauri)
cargo build -p voltget-testserver --example qa_scenarios
cargo build -p voltget-torrent --features test-support --example qa_seed_torrent
node test-support/app-qa/full-app.mjs                 [--only a,b] [--soak rounds]
node test-support/app-qa/browser-shell.mjs            [chrome,edge,brave,firefox]
```

`VOLTGET_DEV_HELPERS` (the approved FFmpeg/yt-dlp cache) turns the MMS
scenario on. Vite is started on port 5174 by the scripts.

## Results, 2026-09-25

Windows 11 Pro 26200, one Ethernet link, debug build of the app at the
closure program's Phase 25 (after `7a30aaa`).

### Protocols and failure handling: 21 of 21 (over the runs of the day)

| Scenario | Result |
|---|---|
| Known length, ranges | 32 MiB, SHA-256 ok; 40 ranged requests, up to 7 connections |
| Unknown length (no `Content-Length`, no ranges) | 12.0 MiB, SHA-256 ok; the size is known once it ends |
| No ranges, paused and resumed | SHA-256 ok; no range ever sent; the pause restarts from 0 (20.2 MB sent for 16.8 MB) |
| Resume across a crash (the app killed at 12.7 MB) | back as downloading at 11.5 MB (the last checkpoint); SHA-256 ok; **1.12×** the file sent in total |
| Outage (every response reset, then restored) | waits as *retrying* with its next attempt time, then completes; SHA-256 ok |
| 429 with `Retry-After: 2` | *retrying* (`http_rejected`), then completes; SHA-256 ok |
| 503 with `Retry-After: 3` | *retrying* (`http_server_error`), then completes; SHA-256 ok |
| Basic login | 1 challenge, SHA-256 ok |
| Digest (SHA-256) login | 1 challenge, SHA-256 ok |
| Wrong password | fails at once as `http_unauthorized`, not retried |
| Cookie required on every request | 10 ranged requests, all carried it; SHA-256 ok |
| Redirect (302) to another origin | 12 ranged requests to the target; SHA-256 ok |
| HTTP proxy with login | 7 connections through it; SHA-256 ok |
| SOCKS5 proxy with login | 8 connections through it; SHA-256 ok |
| 5 GiB, offsets past 4 GiB | paused at 4.62 GB and resumed; 5,368,709,120 bytes, SHA-256 ok (checked by the app and by the harness) |
| FTP, first data connection dropped at 3 MiB | resumed with `REST 3145728`; SHA-256 ok |
| MMS (a WMV served over MMSH, recorded by the approved FFmpeg) | 103 KB `.wmv` |
| Torrent from a `.torrent` file | 2 files identical to the seed; *complete*, not seeding (the default) |
| Torrent from a magnet link (local tracker) | 2 files identical to the seed; *complete*, not seeding |
| 20 downloads at once | 4 run, the rest wait (`queue_full`); 20 of 20 complete, SHA-256 ok |
| Soak: 20 rounds of 10 downloads | 200 of 200 SHA-256 ok (resources below) |

### Browsers through the desktop app: 4 of 4

Each browser: the app registers the host → the extension says hello → the
user's pairing approval in the app (codes compared) → a plain-HTTP download
handed over → held for "Connection isn't secure" → "Download anyway, trust
this site" → VoltGet completes it (SHA-256 ok) and the browser keeps no copy →
a second download from the now-trusted site runs with no prompt → the app
unregisters the host.

| Browser | Version | Result |
|---|---|---|
| Chrome | 153 | pass (held, then allowed and trusted) |
| Edge | 153 | pass |
| Brave | 154 | pass |
| Firefox | 156 | pass |

The site trust is the app's, so after Chrome the other three were not
prompted, as intended. The wider browser behaviour (cookies, private
windows, per-site rules, media, the popup) is covered by
`test-support/e2e` against the Core and bridge (`BROWSER-INTEGRATION.md`).

### Resources (the app process; the webview is its own child process)

| Moment | Working set | Private | Handles | Threads | TCP |
|---|---|---|---|---|---|
| Idle after start | 57 MiB | 11 MiB | 480 | 43 | 0 |
| 20 downloads running | 85 MiB | 40 MiB | 818 | 53 | 33 |
| Idle after all protocols | 79 MiB | 33 MiB | 686 | 39 | 1 |
| Soak, idle after rounds 1 / 10 / 20 | 65 / 73 / 74 MiB | 24 / 32 / 34 MiB | 637 / 681 / 693 | 48 / 45 / 45 | 0 |

Start to a usable main window: 0.9–1.9 s. Quit (`app_exit`) to process gone:
0.1–1.1 s. The only child processes are the webview and the console host;
FFmpeg is started for the MMS recording and gone afterwards. The one idle
TCP socket after the torrent scenarios is the torrent engine's listener.

Handles grew by 44 over the first 10 rounds of the soak and by 12 over the
next 10: the growth is slowing, the shape of pools and caches filling rather
than a per-download leak, but 200 downloads do not prove a plateau. The
longer run is recorded with the Phase 28 results in `PERFORMANCE.md`.

### Not covered here, and why

* **A public swarm, DHT and public trackers:** they download third-party
  content over the user's connection, which needs the user's permission.
  Pending. The local seeder covers the `.torrent`, magnet and tracker paths;
  priorities, limits, the SOCKS5 proxy and restarts are in the automated
  torrent suites (`voltget-app-api/tests/torrent.rs`, `voltget-torrent`).
* **A real debrid account:** no credential. The provider mock covers the
  flows (`DEBRID.md`).
* **A real FTP/MMS service on the Internet:** the controlled servers above
  stand in; a public test server would again be a third-party download.

## Visual QA (closure Phase 29)

`test-support/app-qa/visual.mjs` fills the running app with a library in
every state (running, paused, failed, waiting to retry, queued, completed, a
torrent, a 90-character name, a five-level path) and photographs the main
window in the light and dark themes, in Arabic (right to left), with forced
colours (High Contrast), and at 900 × 480 CSS pixels at 150 % (a 1366 × 768
display), then every tool window and two Properties windows. Screenshots go
to `%TEMP%\voltget-visual\shots`.

What the 2026-09-25 pass found and fixed:

| Where | Before | After |
|---|---|---|
| Status filters | "Failed" hidden at the default window width: the search box, meant to give way first, shrank less than the chips | the search box yields first; all seven fit at 1100 px; the wheel scrolls them when they do not; the edge fade only when they overflow |
| Status column | "Waiting to r…" | 140 px default (Name 24 px narrower), "Waiting to retry" fits |
| Column headers in longer languages | Arabic "Time left", "Connections", "Queue" cut off | a column nobody has sized is at least as wide as its own header; Name gives way; a width the user chose is kept |
| Network window | the last column (Connections) clipped off; "The link is down" on two lines | the grid fits the window, scrolls rather than clips, states on one line with the reason as a tooltip |
| Properties of a failed download | the reason was the last row, below the fold | the reason, and the next retry, right after Status |

### A+B program, A11 (2026-09-25)

`full-app.mjs`: **21/21**. The *wrong login* scenario now proves the A8
behaviour in the running app: the refused login waits for a login
(`queued/credentials`, `http_unauthorized`), the origin is not asked again in
the next 1.5 s, and the right login given to the waiting download
(`set_download_login`) finishes it, hash-checked.

`visual.mjs` now also builds a data quota, a watched address and a download
waiting for a login, and photographs the Watch window, Options › Data
Quotas (English and Arabic) and Properties of the waiting download. Found and
fixed from the shots:

| Where | Before | After |
|---|---|---|
| Watch window | what the last look found was cut off by its time | result and time on two lines |
| Data Quotas | "Monthly, from day 1" cut off; the scope a yellow link, hard to read on white; in Arabic the Edit/Remove buttons pushed off the edge | narrower minimum columns that fit an Arabic page, the scope plain text with an Edit button, the reset time as a tooltip when cut |
| Properties of a download waiting for a login | its reason labelled "Next retry", telling the user to open the Properties they were in; the login box below the fold | the login box first, and no retry row for a login wait |

Checked and left as they are: the forced-colours rendering (every control
outlined, selection and focus visible), the completion window, Queues,
Options, Scheduler, Browser, Batch, Add and About.
