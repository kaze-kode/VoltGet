# Real-browser e2e: W3 rules (owner decisions 2026-10-22)

The owner decided ENG-081 R1-R4 = "Release QA build only", and approved D16 as "backup → test → restore → verify".

## What changed

| Item | Before | Now |
|---|---|---|
| App side of `e2e-browser.mjs` / `e2e-firefox.mjs` | `e2e_app` example (debug Core + bridge, pairing auto-approved, stdin commands) | **W3-QA release build of the real app only** (R2). `fixtures.startApp` refuses. The W3-QA app mode replaces it (in progress, S1) |
| `test-support/app-qa/browser-shell.mjs` | debug Tauri shell + real browsers | **retired** (R3); it exits 2 at start. Kept in the tree until it is removed on purpose |
| Native-host registration (`fixtures.registerHost`) | registered `target/debug/voltget-nm-host.exe`, no guard | **only inside the D16 session**, and only the W3-QA host (see below) |
| Test pipes | — | only in test binaries (R1/R4); nothing here opens a VoltGet pipe directly |

`e2e_app` (`crates/voltget-browser-bridge/examples/e2e_app.rs`) has no other user. Only these two drivers started it
(through `fixtures.startApp`). It stays until it is removed on purpose. Its docs still describe the old flow:
`README.md` (lines ~104-108), `docs/TESTING.md` (~129, ~145), `docs/BROWSER-INTEGRATION.md` (~169),
the development records (~181).

## Registering the native host: the D16 guard

`registerHost` writes the user's HKCU native-messaging keys and manifests. It refuses, and writes nothing, unless all
of these hold:

- `VOLTGET_D16_MARKER` is the marker that `s3-scratch/s3-nm-guard.ps1 -Mode backup` wrote. Its text must be exactly
  `backup ok` (BOM/CRLF tolerated), and it must be less than 12 h old.
- `VOLTGET_D16_BACKUP` is that backup's folder, holding `snapshot.txt`.
- `VOLTGET_W3QA_HOST` is the W3-QA build's `voltget-nm-host.exe` (absolute path, not the debug host).
- `VOLTGET_W3QA_HOST_SHA256` is that host's expected SHA-256.

The D16 session runs the whole sequence through `v2-scratch/v2-wmi-run.ps1`, outside the Claude package, so HKCU and
AppData are the owner's real ones:

1. backup
2. test
3. `VoltGet-lanes/s1-scratch/s1-d16-guard.ps1 -Mode restore` (the extended copy: also the two VoltGet data folders; S3 Q1)
4. `-Mode verify` (must say `verify identical`)

Self-test (2026-10-22, `d16Host()` only, nothing registered):

- refuses without env;
- refuses a `restore ok` marker, a wrong SHA-256, a missing host and a marker over 12 h old;
- accepts when every input is valid.

## The W3 driver (S1, 2026-10-22; source only, not run yet)

| File | What it is |
|---|---|
| `w3-browser.mjs` | Chrome/Edge driver for the 4 W3 scenarios against the W3-QA release build: `install_and_pairing`, `download_all_links_200`, `torrent_link_opens_add_torrent`, `recapture_x5`, `partitioned_cookie_handoff` (verdict-limited). Writes `w3-<browser>.log`, `.flags.json` (the exact browser flags, incl. the one SPKI trusted) and `.results.json` to `--evidence` |
| `w3qa-app.mjs` | The W3-QA app side. Preconditions: exe SHA-256, no VoltGet running, D16 in force, provenance working, owner idle. Then real MARK-tagged clicks only (void on physical input), exit through the tray, the job store read after exit, the shipped CLI only for live checks |
| `w3-origins.mjs` | The test origins and their served logs |
| `win/uia-drive.ps1`, `win/input-provenance.ps1`, `win/tray-cmd.ps1` | Copies of the W2 harness helpers from `VoltGet-lanes/v1-w2-scratch/` (2026-10-22; line endings may differ after a Git checkout), source sha256 `1a487140…`, `9847af52…`, `908e4cfd…` |

**Trust.** No certificate is installed anywhere. The browser trusts only the fixture certificate's key, via
`--ignore-certificate-errors-spki-list`, in its throwaway profile. VoltGet keeps its own verification, so the CHIPS
file-over-HTTPS half is BLOCKED — OWNER, by design.

**Steps marked `UI PATH TO CONFIRM`.** These are the VoltGet controls the source names but that no run has yet
confirmed: "Download Anyway", "Allow", and the route to "Refresh Download Address…" (the row, then the menu bar's Downloads menu; not the list's F5 "Refresh"). They fail loudly instead of passing. `download_all_links_200` is not a real context-menu click: it checks that the item is registered and calls its handler; the click itself is covered by `extensions/tests/menus.test.js`.

## ENG-079 regression on W3-QA: `w3-regress.mjs`

A copy of `e2e-browser.mjs`, with the scenarios' own checks kept. Only the app side changes:

- **App:** `w3qa-app.mjs` `eventsShim` replaces `e2e_app`.
  - Events come from polling `voltget list/info`, with the file's SHA-256 read from disk.
  - "Connection isn't secure" is answered by real clicks.
  - Pairing: VoltGet must show the extension's code, then "Allow" is a real click.
- **Origins:** the ones `e2e_app` served, now from `w3-origins.mjs` `startE2eOrigins`. Same sizes, throttles and
  cookie rules as `voltget-testserver`.
- **URLs:** compared with `sameUrl`, because the local API redacts secret-like query values.
- **Trust:** without `plain_http_warning`, a one-off `w3_trust_test_host` step trusts the test host by the user's
  answer.

Since 2026-10-22 all 24 scenarios are ported (none reports **NOT PORTED** any more). `context_menu_link`, `floating_grabber` and `stream_quality_download` read VoltGet's Add Download window by UIA: the link field, or the media confirmation's host and choice, answered by a real click; the referrer check is covered by `menus.test.js`. Before that, they reported **NOT PORTED**. They stay OPEN (S3: ENG-080 on 4 browsers, ENG-085), to be ported with ENG-080 before the D16 session; until then the verdict reads "21/24 run, 3 not run". They report (`ok: null`, never a
pass). They need the Add Download review or the media confirmation answered in VoltGet. The exit code is 1 on any
FAIL and 4 on a VOID run.

## GUI-008 and GUI-009 in `w3-browser.mjs` (S1, 2026-10-22; source, not run)

- **`tray_add_foreground_x10` (GUI-008).** Ten trials, each with this sequence:
  1. Main goes to the tray (WM_CLOSE: `closeAction` 'tray' is the default).
  2. The browser comes to the front by a tagged real click on its page.
  3. "Download with VoltGet" on a link, through the menu's handler (not a real menu click).
  4. The foreground window and the UIA focus are sampled every ~40 ms through `win/uia-drive.ps1 foreground`, an op
     S1 added to this copy (read-only).

  Pass: 10/10 with the Add window in front and focused within 1 s.
- **`cold_start_review_x20` (GUI-009).** Twenty starts, each with this sequence:
  1. VoltGet exits through the tray.
  2. "Download with VoltGet" on a link: the native host finds no VoltGet and launches it with `--from-browser`. Main
     stays hidden, and the review arrives while the app boots.
  3. The driver attaches to that process (`retarget`).

  Recorded per start: click → process seen → Add window seen. Pass: 20/20 Add windows.

`win/uia-drive.ps1` now differs from the `v1-w2-scratch` original by the `foreground` op only.

## Firefox on W3-QA: `w3-regress-firefox.mjs` (S1, 2026-10-22; source, not run)

A copy of `e2e-firefox.mjs` (BiDi), ported the same way as `w3-regress.mjs`: the events shim, `startE2eOrigins`,
`sameUrl` for all 12 URL checks, pairing by real "Allow" (both profiles), the media confirmation and review read
from VoltGet's Add Download window, and the same verdict + semantics summary.

**Expectation changed, flagged:** `context_menu_link`. The Firefox suite expected the menu to create and complete a
download directly. Since Owner Override 05 the menu opens VoltGet's Add Download window and creates nothing until
the user confirms, which is what the Chromium suite and `menus.test.js` expect. The port judges it that way.

The targets for ENG-080's 4 browsers are `w3-regress.mjs --browser chrome|edge|brave` and
`w3-regress-firefox.mjs`. All four are installed on this PC.
