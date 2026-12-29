# VoltGet browser integration

Phase C design record. Starts with the audit of the 2.0.0 extension
baseline, then the preservation/migration map, then the target architecture.
The security reviews live in the development records.

## 1. Audit of the 2.0.0 baseline

Source: `extensions/browser/` (tracked; the VoltGet reskin of the untracked 2.0.0
build, identical in behaviour).

| Area | 2.0.0 behaviour | Problems found |
| --- | --- | --- |
| Manifest | MV3, v2.0.0. `background.service_worker` + `background.scripts` (Firefox). Gecko id `voltget@voltget.app`, min Firefox 121. | `tabs` permission unused beyond URL access that host permissions already give. `webNavigation` used but never declared, so navigation clean-up never ran. |
| Permissions | downloads, storage, activeTab, scripting, tabs, cookies, webRequest, contextMenus; hosts `http://127.0.0.1:16789/*`, `http://*/*`, `https://*/*` | Loopback host permission exists only for the unauthenticated bridge. |
| Transport | `fetch` to `http://127.0.0.1:16789` (`/ping`, `/add`, `/add-many`). Electron `bridge.ts` accepted any request with no `Origin` or any `*-extension://` origin. | **Unauthenticated localhost control API.** Any local process, and any other installed extension, could queue downloads with arbitrary cookies/referers. No pairing, no allowlist. |
| Download interception | `downloads.onCreated` → POST `/add` → `cancel` + `erase`. In-memory `handled` Set. | Cancel happened after a fire-and-forget add: the app never confirmed a *durable* job. SW restart loses `handled`. No pause while handing off, so the browser kept downloading. |
| Cookies | `cookies.getAll({url})` from the **default** store, joined into one header. | Incognito/private downloads got the *normal-profile* cookies (cross-profile leakage) or none. Firefox containers ignored. Cookie values were then persisted in plaintext in the job store (`voltget-jobs.json`). |
| Media sniffing | `webRequest.onCompleted`, regex on m3u8/mpd/mp4/webm/mkv/m4s/ts/mp3/m4a, 20 per tab, in-memory Map. | Lost on SW restart. `.mpd` detected but nothing could download DASH. |
| Page media | `content.js` on every page: `<video>/<audio>` srcs, media/archive links, video-host page URL (yt-dlp). | Injected into every page although only the popup reads it. |
| Floating grabber | `grabber.js` on all frames; quality menu Best/2160p…360p/audio/mp3; `innerHTML` for static markup; page CSS can bleed in. | Page scripts can read/alter the bar (no Shadow DOM). |
| Popup | 340 px, media list with Grab, Download all, per-site intercept switch, offline hint, injects content script if missing. | Row markup via `innerHTML` (static, but pattern of risk). Always dark. |
| Context menu | "Download with VoltGet" on link/image/video/audio/selection/page; selection URLs extracted. Falls back to browser download when app is down. | — (preserve) |
| Per-site controls | `storage.local.intercept[host]`, default on. | — (preserve) |
| Chrome/Edge/Firefox | One codebase via `browser ?? chrome`. | No Firefox-specific handling of opt-in host permissions (MV3), `cookieStoreId`, or event-page background. |
| App side | Electron `bridge.ts`, yt-dlp/ffmpeg sidecars in Electron main. | Electron-only; the Tauri shell has no browser path at all. The Rust Core has no HLS/DASH support. |

Core findings that Phase C has to fix beyond the extension:

* Global and per-download **speed limits are stored but never enforced**
  (`set_global_limit`, `set_download_limit`), and `max_concurrent_downloads`
  is stored but unused — there is no queue.
* The job store persists `CreateDownloadRequest.cookie` in plaintext.

## 2. Preservation / migration map

| Baseline feature | Decision |
| --- | --- |
| Loopback HTTP bridge (`127.0.0.1:16789`) | **Remove.** Replaced by Native Messaging → per-user named pipe → Tauri. No listening socket anywhere. |
| Download interception | **Improve.** Pause → durable handoff → acknowledge → cancel. Idempotent, survives SW and app restarts. |
| Per-site intercept switch | **Keep**, plus global switch, minimum-size threshold, file-type filter, private-window policy. |
| Cookie forwarding | **Redesign.** Cookie store of the originating profile/container only; scoped to the final URL's origin; encrypted at rest (DPAPI). |
| Context menu | **Keep** (link/image/video/audio/selection/page). |
| Batch "Download all" | **Keep.** |
| Media sniffing | **Keep + persist** per tab in `storage.session`; add DASH, dedupe variants, clear on navigation. |
| Page media collection | **Keep**, injected on demand from the popup (`activeTab` + `scripting`) instead of into every page. |
| Floating grabber + quality menu | **Keep and rebuild** in a closed Shadow DOM, DOM APIs only, VoltGet styling. Quality choices come from real HLS/DASH variants when known. |
| Video-host page URLs (yt-dlp) | **Keep** as a media kind; resolved by trusted Rust code with a fixed sidecar path and validated arguments. |
| Offline fallback to browser download | **Keep** (context menu); interception simply leaves the browser download alone. |
| Popup | **Redesign** in the VoltGet system: light/dark, pairing state, media list with variants, site controls. |
| `tabs` permission, loopback host permission | **Drop.** |

## 3. Legacy identifier classification

Settled by the namespace migration. The decisive fact is that **nothing here
was ever published**: no store listing on any channel, no updater endpoint and
no signing key for the Tauri product, so no installed copy anywhere depends on
the old names. They were renamed rather than carried forever. The one-time
cleanup and data move for machines that ran a pre-migration build existed
for a while and was then removed with every trace of the earlier product
name, for the same reason.

| Identifier | Where | Outcome |
| --- | --- | --- |
| `kiko@kiko.app` → `voltget@voltget.app` | Firefox `gecko.id`, and the manifest's `allowed_extensions` | **Renamed.** The usual reason to freeze a `gecko.id` is AMO continuity; there is no AMO listing, so there is none to break. |
| earlier product name → `voltget` | Native Messaging host (`com.voltget.native`), Tauri identifier and app-data directory (`com.voltget.desktop`), job store, resume manifests, crates, shell events and the bridge global, environment variables, `localStorage` keys, context-menu id | **Renamed.** No migration or cleanup remains for the old names. |
| Chromium extension id `bfgekemdofecmkneooondlpeaonfockl` | derived from the manifest `key` | **Kept.** Regenerating the key changes the id for no benefit and would have to be coordinated with the host allow-list, the E2E harness and these docs at once. Store-assigned ids must be added to `allowed_origins` when published. |
| `storage.local.intercept` | per-site settings | Migrated once into the `sites` object, then the old key is deleted. |

## 4. Target architecture

```text
 Browser extension (MV3)                     VoltGet desktop (Tauri)
 ┌──────────────────────────┐   stdio, 4-byte   ┌──────────────────┐  named pipe  ┌──────────────────────────┐
 │ service worker / event pg │── length-prefixed ─│ voltget-nm-host   │── per-user ──│ voltget-browser-bridge     │
 │ popup · grabber · menus   │   JSON (browser     │ (spawned by the  │   ACL, JSON  │  pairing · handoff ·      │
 └──────────────────────────┘    launches host)    │  browser)        │   frames     │  validation → app-api →   │
                                                  └──────────────────┘              │  Rust Core                │
                                                                                     └──────────────────────────┘
```

* **No network listener.** The browser starts the host through the per-user
  registry key; the host talks to the app over `\\.\pipe\voltget-browser-v1-<SID>`,
  whose DACL admits only the current user and which rejects remote clients.
* **Who may connect:** the browser admits only allowlisted extension IDs to
  the host (host manifest). The host re-checks the caller origin the browser
  passes on its command line and forwards it; the app checks it again and
  binds pairing tokens to it.
* **Pairing:** a new browser profile asks to pair; VoltGet shows the request
  with a short confirmation code that the popup also shows; the user approves
  in the app. The extension receives a 256-bit token once; the app stores only
  its SHA-256 and compares in constant time. Clients are listed and revocable.
* **Durable handoff:** see §5.

## 5. Durable handoff

```text
downloads.onCreated ─► record pending handoff (storage.local, no cookies) ─► pause browser download
      ─► handoff{handoffId,…} ─► host ─► app validates ─► Core creates job and fsyncs the job store
      ─► handoff_accepted{downloadId} ─► cancel + erase browser download ─► clear pending record
```

* `handoffId` is a UUID generated before anything is sent and persisted with
  the job, so a retry after any crash returns the original download instead
  of creating a second one.
* If the app rejects or is unreachable, the browser download is **resumed**
  and left alone.
* If the service worker dies after acceptance but before cancelling, the
  next start finds the pending record, asks `handoff_status`, and completes
  the cancel.
* If the browser finished the file before it could be cancelled, the
  extension sends `handoff_release` and VoltGet cancels its copy, so the user
  never ends up with two.
* Handoffs belong to the paired profile that made them: status and release
  look them up by install id and handoff id together.
* Downloads that come from a browser may not reach this computer: the Core
  refuses loopback and link-local addresses after DNS resolution and on every
  redirect, not only in the URL text.

### What the browser saw succeed (`observed`, MP3 Phase H)

An app that lists the `observed` feature gets two things in a handoff.
`url` is the address the browser was asked for, before any redirect. The
`observed` block holds where the bytes actually came from: the final URL,
the method, how the request related to the download, the type, the length
and the cookies for that URL's own origin.

* **What is kept.** The job keeps `url` only. The final URL is often a
  signed, expiring link, and it lives in memory only. Neither it nor its
  cookies are written down, logged or shown.
* **When it is used.** The bridge turns `observed` into the engine's
  `BrowserEvidence`, carried with the request in memory
  (`CreateDownloadRequest::browser_evidence`, skipped by serde). It is used
  when the asked address leads only to a page VoltGet cannot read a link
  from, such as a page only a script gets through.
  The bridge keeps no copy of its own (API-D5): the evidence, its cookies
  included, lives only with that request.
* **How it is checked.** The engine's resolver tries the browser's link
  first, through the network that will download, and takes it only if it
  serves the file. It never trusts the browser's answer as given.
* **Cookies and lifetime.** The transfer then sends the browser's cookie to
  that link's origin alone. When that origin is not the download's own,
  none of the download's own credentials go with it. Evidence is good for
  at most 10 minutes, less when the link says it expires sooner, and is
  gone after a restart.
* **Only a GET is repeated.** A download a form POSTed is refused with
  `not_repeatable` and stays in the browser.
* **Not yet:** a link that expires mid-download is refreshed from evidence
  only when it is on the download's own origin. The refresh shares the
  download's context, and cross-origin evidence is not used there. There is
  also no refresh ahead of the link's own expiry (`source::expiry` decides
  when; nothing schedules it yet), and the app does not ask the browser for
  fresh evidence.

Test: `what_the_browser_saw_succeed_is_used_when_the_address_leads_only_to_a_page`
(`crates/voltget-browser-bridge/tests/bridge.rs`).
- With the evidence, the file comes from the signed link, which wants the
  browser's cookie on its own origin.
- Without it, the page is saved as before.
- Neither the signed link nor the cookie reaches the job store.
- Two mutations fail it: evidence not passed to the engine, and the
  browser's link asked without the browser's context.

## 6. Real-browser validation

`test-support/e2e/e2e-browser.mjs --browser chrome|edge|brave` runs a
throwaway profile (never the user's), loads the unpacked extension over the
DevTools pipe, and drives it against the real native host and a real Core and
bridge (`voltget-browser-bridge/examples/e2e_app.rs`). Every scenario checks
both sides: what the browser did and what VoltGet recorded.

Edge 153's `msedge.exe` is a launcher: it starts the browser and exits with
code 0, which closes the DevTools pipe. For Edge the driver asks for a random
local DevTools port instead and reads it from `DevToolsActivePort` in the
throwaway profile. Nothing else differs; `Extensions.loadUnpacked` works the
same over the port.

Firefox has its own driver, `test-support/e2e/e2e-firefox.mjs`, over WebDriver
BiDi (Firefox has no DevTools protocol). It installs the unpacked extension as a
temporary add-on with its real id, reaches the background through the
extension's own `runtime.getBackgroundPage()`, and uses browser-scope
evaluation only for what a user does in about:addons (allow private windows),
for terminating the idle event page, and for the colour-scheme override in
popup screenshots. Both drivers share `fixtures.mjs` (stand-in app, pages,
servers), so a difference in results is a difference in the browser.

Firefox findings that changed the extension:

* **Pause is not pause.** Firefox implements `downloads.pause()` as a cancel
  that is resumable only with partial data from a range-capable server;
  otherwise the download is gone. Firefox also reports a paused download as
  `interrupted` + `paused`. Pausing during handoff could therefore lose the
  user's download when VoltGet refused it or was not running. In Firefox the
  browser keeps receiving until VoltGet accepts, and is cancelled only then.
* **`downloads.resume()` settles when the download finishes**, not when it
  resumes; awaiting it stalled reconcile. Browser download calls are bounded.
* **Event pages stay alive** while an extension page or a native messaging
  port is open; termination in tests uses Firefox's own forced form.

### Browser matrix (competitive maturity sprint)

Run on 2026-09-26 at `9eec3f5`, each browser with a throwaway profile
against the real native host and a real Core (`test-support/e2e`). The
harness removed its native-host registrations afterwards.

| Browser | Version validated | Extension | Native host | Full e2e | Packaging |
|---|---|---|---|---|---|
| Chrome | 153.0.8010.53 | yes | own key | 24/24 | Chrome Web Store (`…-chromium.zip`) |
| Edge | 153.0.4234.48 | yes | own key | 24/24 | Edge Add-ons (`…-chromium.zip`) |
| Brave | 154.1.96.59 | yes | own key | 24/24 | Chrome Web Store |
| Firefox | 156.0 | yes | own key | 23/23 | AMO (`…-firefox.zip`) |
| Opera | not installed | yes (detected by `OPR/` or brand) | Chrome's key | pending: not installed (exit 3) | Opera Add-ons (`…-chromium.zip`) |
| Vivaldi | not installed | yes (detected by brand) | Chrome's key | pending: not installed (exit 3) | Chrome Web Store |

The first Brave and Firefox attempts stopped at start-up with "could not
serve the pipe: Access is denied": a VoltGet debug build started for
real-app QA held the same named pipe. Run with no other VoltGet running,
both passed. A gate must not run the e2e harness beside a running VoltGet.

## 7. Plain-HTTP downloads

A browser download over plain HTTP from a site the user has not trusted is
accepted durably (so the browser's copy can be cancelled) but **held**: nothing
is fetched until the user answers "Connection isn't secure — This download uses
HTTP instead of HTTPS. [Download anyway] [Cancel]" in VoltGet's window.
"Download anyway" can also trust the site. Only VoltGet's window can release a
hold or trust a site; browser-sourced downloads refuse HTTPS → HTTP redirects,
so a server cannot skip the question. The prompt is `main/BrowserPrompts.tsx`;
trusted sites are listed and can be forgotten in Options › Browser.

## 8. Media from the browser

The extension detects HLS, DASH and direct media and offers qualities in the
popup and the floating grabber. VoltGet downloads them itself:

### The popup's "This page" panel (MP3 Phase I)

The popup groups what it found into **Media detected** (streams, video,
audio) and **Files detected** (file links the page shows), one row per
resource (`sources.dedupe`). For each HLS or DASH manifest it reads the
manifest once, when the popup opens, and shows what VoltGet can actually
download from it (`extensions/browser/lib/panel.js`, tested in
`extensions/tests/panel.test.js`):

* **Download best** — `quality: best`, always offered unless the stream is
  marked as not downloadable.
* **Choose quality** — the variants as "1080p · H.264 · AAC", and
  "Audio only · AAC" when the manifest has an audio rendition or an
  audio-only variant. The protocol carries one quality per item (`best`,
  `p2160` … `p360`, `audio`) and the Core chooses the variant
  (`pick_video`, `select_hls`, `plan_dash` in `voltget-media/src/plan.rs`);
  the panel mirrors that choice and lists a variant only when sending its
  quality makes the Core pick exactly it. A 540p variant between 720p and
  360p cannot be asked for (`p480` picks 360p): it is not listed, and the
  panel says how many such qualities exist. Audio language and subtitles are
  counted, not offered: choosing a track needs a protocol field (lane B3).
* **Not offered**: DRM (`EXT-X-KEY`/`SESSION-KEY` key formats, DASH
  `ContentProtection`), live (media playlist without `EXT-X-ENDLIST`, dynamic
  MPD) and multi-period DASH, which the Core refuses on this path; the row
  says why. A master playlist does not say whether it is live; that is only
  found when VoltGet reads a variant.
* **Send to VoltGet** — files and direct media, as `kind: file`.
* **Send all to VoltGet** — files as they are, streams at Best, never one
  marked as not downloadable, never one already sent.

Nothing in the panel shows a URL's query: the row's tooltip is
`sources.displayUrl` (origin and path, `?…`), variant, audio and subtitle
URLs from the manifest are never rendered, and signed or expiring links say
so ("Link expires in 5 min", "Signed link").

Reading a manifest: one `GET` from the popup, at most 8 per opening,
`credentials: 'omit'`, `cache: 'no-store'`, `referrerPolicy: 'no-referrer'`,
6 s timeout, 1 MiB cap (`Content-Length` and streamed). No cookies travel,
so a manifest that needs the session's cookies is not read; the row then
offers Download Best only, and VoltGet still receives the cookies with the
item. Nothing is read in a private window (the popup's request would leave
the private session); those rows offer Download Best only. No permission was
added: the existing `http(s)://*/*` host access covers the read.

A signed, expiring or token-carrying manifest address is never read by the
popup (`panel.mayRead`, owner decision 2026-10-05): it may be single-use or
short-lived, and the popup's read could spend it before VoltGet's own. Its
row says "Signed link: VoltGet reads its qualities when the download starts"
and offers Download Best; VoltGet fetches the manifest when the download
starts. "Signed" is what `sources.analyse` finds in the address (a
signature, token or expiry parameter, an Akamai path token) or what was
recorded when the request was seen.

How it downloads:

* **Direct media** — the Core's segmented engine.
* **HLS / DASH** — native: manifest parsed and planned (`voltget-media`),
  segments and keys fetched and decrypted by the Core, joined into `.ts`,
  `.mp4`, `.m4a`, `.webm`.
* **Separate video and audio / MP3** — tracks downloaded natively, then FFmpeg
  (stream copy; MP3 is the only encode), validated before `Complete`.
* **Video-site pages** (Video Intelligence V1.0) — the floating video tab
  and the *Download video with VoltGet* menu item send `media_analyze` with
  the page and the media the tab saw. The Core reads the page (yt-dlp, run
  confined and approval-checked) or the manifest itself, and answers with
  *choices* only: qualities, audio languages, subtitles, MP3 presets, each
  with an Exact, Estimated or Unknown size and an opaque option id. No URL
  leaves the Core; `media_download` names an option id from an analysis the
  Core still holds (15 minutes). The tab's menu downloads the choice at
  once; the context menu opens VoltGet's Add Download window with the
  choices for the user to confirm (`ConfirmDownload`, held 10 minutes).
  A `media_page` item in a plain `add` is still refused: a video site's page
  is never added blindly as a link. The full contract and the engine router
  are in `VIDEO-INTELLIGENCE.md`.
  Which sites count as video sites is one list, `VG.VIDEO_SITES` in
  `extensions/browser/lib/videosites.js` (a site and every name under it):
  the extension offers the video menu item on those pages, and the Core reads
  the same file when it is built to send them to the site reader first
  (`media_analysis.rs`).

Helpers, their verification and licensing: `MEDIA-HELPERS.md`. Security:
the development records, reviews 11–13.

Findings from running it that shape the product, not just the tests:

* **Brave reads Chrome's registry key.** Brave 1.95 on Windows ignores
  `HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts` and reads
  `HKCU\Software\Google\Chrome\NativeMessagingHosts` (validated both ways).
  Chrome and Brave are still separate targets with separate state: each has
  its own manifest (`com.voltget.native.<browser>.json`) and its own key, and
  setting up Brave also makes sure Chrome's key exists. That key is shared
  like a reference: removing Chrome or Brave deletes it only when the other
  is not set up, and otherwise points it at the other's manifest, so setting
  up or removing one never changes the other's row. A build that kept one
  `…chromium.json` for every Chromium browser is migrated on first use: each
  browser whose own key pointed at it gets its own manifest (Brave had no key
  of its own then, so that registration becomes Chrome's).
* **Opera and Vivaldi read Chrome's key too** (A+B A7). Neither has a key of
  its own on Windows; both keep Chromium's default location
  (`HKCU\Software\Google\Chrome\NativeMessagingHosts`). Each is its own
  target with its own manifest and row, registered under Chrome's key by the
  same reference rule: a key that already works is left where it points,
  and removing one hands the key to another browser still set up or deletes
  it with its last user. The migration from shared family manifests only
  counts browsers whose key is their own, so an old Chrome registration never
  makes Opera or Vivaldi look set up. The extension names Opera from `OPR/`
  or its brand, and Vivaldi from its brand when it gives one (some versions
  do not, and are reported as another Chromium browser, which works the
  same). **Supported; real-browser run pending**: neither browser is
  installed on the validation machine (installing one is a third-party
  download that waits on the owner's go-ahead), so they are covered by the
  registration unit tests (`opera_and_vivaldi_share_chromes_key_and_are_set_up_on_their_own`),
  the detection tests (`test-support/extension/compat.test.js`) and the
  Browser Settings health rows (`test/browsers.test.tsx`). The e2e harness
  runs them as soon as one is installed
  (`node test-support/e2e/e2e-browser.mjs --browser opera|vivaldi`: it finds
  a per-user or per-machine install, attaches to Opera's launcher as it does
  to Edge's, and exits with code 3, *not installed*, when there is none).
* **IDM coexistence.** Internet Download Manager's Advanced Integration hooks
  into the browser process and takes HTTP downloads of the file types it
  watches before any extension sees them (it answers the browser with
  `204 Intercepted by the IDM Advanced Integration`). With IDM installed and
  set to catch a type, VoltGet never gets those downloads. That is IDM's
  setting to change, not something the extension can or should defeat; the
  test files use a `.vgtest` extension IDM does not watch.
* **Chrome holds plain-HTTP downloads silently.** Chrome 153 blocks an insecure
  (http) download without telling extensions: the item stays `in_progress`
  with `danger: "safe"` while `chrome://downloads` shows it blocked. With
  capture on, the handoff happens at creation, so VoltGet downloads such a file
  without Chrome's warning — as IDM and other download managers do; VoltGet
  then asks itself (section 7). The tests mark only their own LAN test origins
  as secure.
* **Chrome and private-window downloads.** After a download in a normal
  window, Chrome 153 holds a following private-window download at full size
  behind its own save UI. Edge and Brave finish it. This is the browser's
  behaviour when VoltGet capture is off for private windows; the test checks
  that the extension leaves such a download alone, not that Chrome finishes it.
* **Automatic downloads.** Chrome asks before a site's second download without
  a gesture; the test profile pre-allows that, as a user would.

Last run 2026-09-24 (closure Phase 12, 23 scenarios each, headed): Chrome
153, Edge 153, Brave 153 and Firefox 156 pass every scenario. Headless Chrome
fails `private_window` (the Incognito download never starts), with the
extension before and after this phase alike: run the suites headed.

## 9. Packaging: what reaches the user's machine

The extension can only talk to VoltGet if three things are true on the
installed machine: the Native Messaging host executable exists, a registry key
points at a manifest naming it, and that manifest allows the extension's id.
Until this phase the Tauri package delivered none of it — the code was right
and nothing carried it to the user.

| Piece | Where it comes from | Where it lands |
| --- | --- | --- |
| `voltget-nm-host.exe` | built by `apps/desktop/scripts/stage-sidecars.mjs`, staged as `apps/desktop/src-tauri/binaries/voltget-nm-host-<triple>.exe`, declared as `externalBin` | beside `VoltGet.exe` in the install directory, which is exactly where `shipped_host()` looks |
| Extension files | `extensions/browser`, declared as a bundle resource | `resources/extension/` beside the app, for "load unpacked" (Options › Browser › Open extension folder) |
| Registry key + manifest | written by the **app at runtime**, per user, under HKCU | `…\NativeMessagingHosts\com.voltget.native` → manifest in the app-data browser folder |
| Removal | NSIS `NSIS_HOOK_POSTUNINSTALL` in `apps/desktop/src-tauri/installer/hooks.nsh` | deletes only VoltGet's own key under Chrome, Edge, Brave and Firefox |

Registration stays a runtime, per-user action rather than an installer step:
it needs no elevation, it is each Windows user's own choice under the
per-machine install (one copy of the host in Program Files, a key per user),
and the user can
turn integration on and off per browser without reinstalling. The installer's
job is only to put the host somewhere the app can find and to clean up after
itself.

The staging script builds the host every time and verifies the staged copy
against what it just built, and `tauri-build` refuses to compile when the
sidecar is missing. A package that ships without a working host is therefore a
build failure rather than a silent one.

### Extension ids

| Channel | Id | Status |
| --- | --- | --- |
| Chromium (Chrome, Edge, Brave, Opera, Vivaldi) — unpacked/development | `bfgekemdofecmkneooondlpeaonfockl`, fixed by the manifest `key` | **in use**, allow-listed by the host |
| Firefox | `voltget@voltget.app` | **in use**, kept from 2.0.0 for compatibility |
| Chrome Web Store (also Brave and Vivaldi) | none yet | not published |
| Microsoft Edge Add-ons | none yet | not published |
| Opera Add-ons | none yet | not published |
| Firefox Add-ons (AMO) | `voltget@voltget.app` (the manifest's) | not published |

A published extension is assigned a **different** id by each Chromium store.
Those ids have one home: **`extensions/store-ids.json`**. The native host's
`Allowlist::builtin` reads it at build time (`include_str!`), alongside the
development id, so a build made after an id is filled in allows that store's
extension; a `null` id adds nothing and a malformed one is ignored (and
fails `store_ids_join_the_allowlist_only_when_set_and_well_formed`). No store
id is guessed or reserved: every one is `null` until a store assigns it.

## 10. Capture rules, health and release preparation (closure Phase 12)

### Which downloads the extension hands over

`extensions/browser/lib/policy.js` decides, as pure functions tested in Node
(`test-support/extension/policy.test.js`). In order, a download stays with the
browser when:

| Rule | Where it is set | Notes |
| --- | --- | --- |
| **Snooze** ("let the browser download for 10 min") | popup | at most a day; "Capture again now" ends it |
| **Site rule** | popup switch per site; settings page lists, adds, removes | a rule on `example.com` covers its subdomains unless one has its own; the page's site decides, else the file's |
| **Capture off** | popup | a site rule "always" still captures there |
| **Private window** | popup | off by default in the extension; VoltGet's own switch also refuses them |
| **Minimum size** | settings page | only when the browser knows the size at creation |
| **File types** | settings page: "always leave" and "only these" | from the browser's file name; Chromium often has none at creation, so with type rules set the extension waits up to ~1.5 s for it, else uses the address |
| **Alt+Shift+click** a link | the page itself (A+B A7) | this link, this time: the browser downloads it |

**Force VoltGet.** *Alt+click* on a link sends it to VoltGet whatever the
rules above say (capture off, a site rule, a file type or size rule), the
same way as the context menu's "Download with VoltGet"; VoltGet's own checks
still apply (plain HTTP is held for the user, a private window follows
VoltGet's switch). *Alt+Shift+click* is the opposite: the browser downloads
it, marked so capture leaves it. (Round 93 removed the extension's own
"Download with the browser" menu item; the browser's own "Save link as…" and
this shortcut remain, and a VoltGet that is unavailable still leaves every
download with the browser.) Both are on
by default and share one popup switch ("Alt+click shortcuts"); with it off,
or before the extension is paired, Alt+click is the browser's own.

`clicks.js` is a content script in every frame. It acts only on a click the
user made (`isTrusted`, left button, Alt, no Ctrl or Meta) on an `http(s)`
link, then stops the page and the browser from acting on the same click; it
sends only the link's address, which the background checks again
(`VG.isHttp`, length) before using the context menu's own paths. A page
script cannot produce a trusted click, and what a forced click does is what
a right-click on the same link could already do.

Evidence: `alt_click_force_and_bypass` in the real-browser suite (Chrome,
Edge and Brave, trusted input through CDP: capture off and Alt+click reaches
VoltGet with the right hash while the browser keeps nothing; Alt+Shift+click
stays in the browser with capture on; a page-made Alt+click does nothing),
and `test-support/extension/compat.test.js`. The Firefox suite (23/23 after
the change) does not click with modifiers; there the shortcut is covered by
the unit tests only.

**Own downloads.** Chromium 153 does not fill `byExtensionId` when
`downloads.onCreated` fires, so a download the extension starts itself
("Download with the browser", or the fallback when VoltGet is unavailable) was
captured anyway — found by the real-browser run, and it affected the existing
fallback too. The extension now marks the address in `storage.session` for 15
seconds before starting such a download, and capture takes the mark.

**VoltGet's side.** Options › Browser › *Take downloads from these browsers*:
a browser switched off there has its handoffs refused
(`RejectReason::BrowserNotAccepted`) and its "Download with VoltGet" requests
answered *forbidden*, so the browser keeps them whatever its extension says.
Kept in `browser-policy.json` beside the private-window switch; a policy from
before loads with none refused.

### Context actions

* **Download Link / Media** — as before.
* **Download Selected Links** — the links inside the selection, from the page's
  own DOM (`Selection.containsNode`), plus any addresses written in the text.
  Nothing is fetched or followed.
* **Send all to VoltGet (popup)** — the page's media and the file links it
  *shows* (visible anchors only), capped at 60, without streams the panel
  marks as DRM, live or unsupported. There is no crawler and no recursion.
* **Download all links with VoltGet** (page and frame menu, ENG-085) — every
  link the clicked frame already holds (`document.links`: `<a href>` and
  `<area href>`), in page order, once each, `http`, `https` or `ftp`, without
  the fragment. They go to VoltGet's Batch window as a `review` add: nothing
  is created until the user chooses there. Nothing is fetched, followed or
  opened to find them, and no cookies are read for them (a link chosen in the
  Batch window is fetched as a pasted one is, with the page as referrer). At
  most 1000 links when the app lists `review_many`, else 200, and at most
  512 KiB of addresses, inside one native message. A page the browser does
  not let extensions script gives nothing. No new permission: `scripting` and
  `activeTab` were already reviewed.

### A `.torrent` from the browser (ENG-087)

A `.torrent` the browser hands over is downloaded like any file, and once it
has finished the Core announces it (`CoreEvent::TorrentCaptured`, shell event
`voltget://torrent_captured`) only when all of these hold: it came from a
browser hand-off; it is named `.torrent` or was typed
`application/x-bittorrent`; it is at most 32 MiB
(`voltget_torrent::input::MAX_TORRENT_BYTES`); and it parses as torrent
metadata. A site's login page saved as `x.torrent` stays a plain download,
and so does a `.torrent` the user added in VoltGet itself (they chose to keep
the file). The download stays Completed and the file stays where it was
saved. The shell keeps a copy, as for a dropped `.torrent`, and opens it in
the Torrent window, where the user chooses what to download as for a file
they opened; nothing starts by itself.

Tests: `crates/voltget-app-api/tests/torrent_capture.rs` (a real torrent by
name and by type from the browser is announced; a page named `.torrent` and a
`.torrent` added in VoltGet are not; the file is the one downloaded). The
Torrent window opening from a real browser click: real-browser e2e, pending
owner approval.

### The floating grabber at rest (ENG-084)

A frame that is not showing the grabber does as little as possible:

* no timer: the page address (a single-page app's next video) is compared
  when the tab is about to show, not every second;
* no hit test under the pointer in a frame without a `<video>` element (a
  live collection, so a video added later is still found) or with the grabber
  turned off;
* the tab's host element leaves the page 400 ms after the tab has faded, so
  a page cannot find it while it is not shown;
* only a tab that is showing follows its video into fullscreen.

Tests: `extensions/tests/grabber.test.js`.

### Session context

* **Cookies** — as before: read for the exact URL from the download's own
  cookie store, re-checked by VoltGet against the URL, sent only to that
  origin (scheme, host and port equal), dropped on any redirect elsewhere.
* **Referer** — the download's referrer or the tab.
* **User-Agent** — the browser's own, printable ASCII up to 512 bytes, so a
  site that serves by browser sees the same one. It is not a secret; it is
  stored with the download like the Referer.
* **Feature negotiation.** Every protocol message refuses unknown fields, so a
  newer extension must not send a field an older VoltGet does not know.
  `hello_ok` now lists `features` (`user_agent`, `client_state`,
  `more_browsers`); the extension sends `user_agent` and the `client_state`
  report only to an app that lists them, and names itself `opera` or
  `vivaldi` only to an app listing `more_browsers` (an older one is told
  `other_chromium`, which it knows). An older app lists nothing and gets
  exactly protocol 1.

### Setup with as little by hand as the browsers allow

What VoltGet does by itself, and what is left to the user:

| Step | Who | How |
|---|---|---|
| Find the browsers | VoltGet | App Paths per user and per machine, then the usual folders. Only browsers on this PC get a row; the others are named once ("Not found on this PC: …"). |
| Native host: manifest, key, host path, allowed extension ids | VoltGet | An installed VoltGet registers every **verified** browser on this PC at start (`browser::provision_on_start`), per user, idempotent, VoltGet's own key only. A browser the user removed (`browsersRemoved`) is not set up again. |
| The extension | the user, once per browser | **Connect** opens the extension's store page when it is published (`browser::store_url`), else the folder VoltGet ships, and the row shows the three steps for that browser (Chromium: extensions page, Developer mode, Load unpacked; Firefox: about:debugging, Load Temporary Add-on). |
| Pairing | VoltGet, with one approval | The extension starts, asks to pair, the row says Connecting… and the main window asks for approval; once paired the row turns **Connected ✓** by itself. Connect watches for ten minutes; nothing asks the user to click Done. |

No enterprise policy is used to force the extension in: that would mark a
consumer's browser "Managed by your organization". `store_url` is the one
place a published listing goes; every entry is empty until the extension is
in the stores (store publication is externally blocked, see below), and an
invented id would send users to someone else's extension. A managed
deployment would add its policy route beside it.

**Verified** means tested end to end: Chrome, Edge, Brave, Firefox. Opera
and Vivaldi load the Chrome extension, but no release has been verified in
them: they get a row marked **Untested** when installed, are never set up
automatically, and are never counted or asked about in the status bar or
the first-launch card unless the user sets them up.

**The Integration Center** (Browser in the toolbar, the status bar's browser
item, Tools) has one row a browser: Extension (Connected, Connecting…,
Waiting for the extension, Not added), Native host (Configured, Not set up,
Repair required, Removed, Not installed with VoltGet) and Status, with
Connect, Repair and Remove. **Repair All** (`browser_repair_all`) clears a
previous build's keys and writes every verified browser on this PC afresh,
plus any other the user set up; browsers the user removed are left alone and
pairings are kept (they live in the bridge, not the registration).

**The first-launch card**, in the main window's corner and never modal,
lists the browsers not connected with Connect (which opens the Center and
starts Connect for that browser) and Remind me later (three days,
`browserCardSnoozedUntil`). It is gone once every browser is connected.

### Health and repair (Options › Browser)

Each browser row shows, from `IntegrationStatus`:

* whether the browser is **installed** (App Paths per user and per machine,
  then its usual folders — informational, setting up never depends on it);
* the **registration health** (`RegistrationHealth`): `ready`, `absent`,
  `host_missing` (the manifest names a host that is gone), `other_host`
  (another VoltGet's host — moved or reinstalled), `allowlist_changed` (this
  build allows different extension ids), `broken` (a key missing or the
  manifest unreadable);
* for each **connected** browser, what its extension reported
  (`client_state`): no access to websites, or not allowed in private windows.

**Repair** registers again only the browsers that are set up and need it. An
installed (release) VoltGet also does this silently at start-up, so an update
that moves the host keeps working; a development build never does, because it
would point the user's browsers at a build folder.

### Release preparation (nothing published or signed)

* `node scripts/pack-extension.js` writes `dist/voltget-extension-<v>-chromium.zip`
  (service worker, no Firefox settings; for the Chrome Web Store, Edge
  Add-ons and Opera Add-ons), `…-firefox.zip` (background scripts, add-on id),
  a `.sha256` file, and **`…-stores.json`**, the release manifest: for each
  store in `extensions/store-ids.json`, its package, SHA-256, size, version,
  store id and the browsers it serves. Neither zip carries `key`; the zips
  are deterministic, so a checksum names a build.
* **`--release`** refuses to pack while any store's id is unassigned or
  malformed: a published extension the host would not allow is a broken
  release. Without it (development) the missing ids are reported and packing
  goes on (`test-support/extension/pack.test.js`).
* `node scripts/check-extension.js` checks both extension pages, the reviewed
  permission set, and that the Chromium and Firefox script lists agree.
* **Versions.** The extension carries the release version, the same number
  as the app and the native host (`scripts/version.js`, `docs/VERSIONING.md`).
  Compatibility between an extension and an app is still by the wire
  protocol's number and `features`, never by comparing release numbers, so an
  extension from one release works with an app from another.
* **Install guidance** is in Options › Browser (*Add the extension*, with
  *Open extension folder*): load unpacked in Chrome, Edge, Brave, Opera or
  Vivaldi; in Firefox an unsigned add-on loads only for one session from
  `about:debugging` until it is signed through AMO.

### Store submission (STORE PUBLICATION / SIGNING EXTERNALLY BLOCKED)

Publishing needs each store's developer account and, for Firefox, AMO
signing; none exists for VoltGet, so nothing is published or signed and no
credential is invented. When the accounts exist:

1. `node scripts/version.js` and `node scripts/check-extension.js` pass;
   `node scripts/pack-extension.js` builds the packages.
2. Submit `…-chromium.zip` to the **Chrome Web Store**, **Microsoft Edge
   Add-ons** and **Opera Add-ons**, and `…-firefox.zip` to **AMO** (listed or
   self-distributed signing). Brave and Vivaldi users install from the Chrome
   Web Store. Each store reviews the permission set (`check-extension.js`
   holds the reviewed list) and the privacy disclosure: the extension talks
   only to the VoltGet on the same computer, through native messaging.
3. Copy each assigned id into `extensions/store-ids.json`, rebuild the app
   (the native host then allows them) and the installer.
4. `node scripts/pack-extension.js --release` must now pass; its
   `…-stores.json` records exactly which package went to which store, with
   its checksum.
5. Never disable a browser's extension security to sideload a production
   package: a published extension comes from its store, a development one
   loads unpacked.

## 11. Protocol contract (v1)

The contract both ends are tested against. The Rust types are
`crates/voltget-browser/src/protocol.rs`; one example of every response, the
host preface and every enumeration is in
`crates/voltget-browser/tests/fixtures/protocol-v1-wire.json`, which
`tests/protocol_matrix.rs` (Rust) and `extensions/tests/native.test.js`
(extension) both check. A wire name or shape cannot change without one of
them failing.

### What listens, and where

Nothing in the browser path listens on a network socket.

| Hop | Transport | Who may connect | Checked where |
|---|---|---|---|
| browser → `voltget-nm-host` | the browser spawns the host; stdio | extensions in the host manifest's `allowed_origins` / `allowed_extensions` (exact ids, per-user `HKCU` key) | the browser; then `CallerOrigin::from_host_args` + `Allowlist::builtin()` in the host (`voltget-nm-host/src/main.rs`) |
| host → VoltGet | named pipe `\\.\pipe\voltget-browser-v1-<user SID>` | DACL `O:<sid>D:P(A;;GA;;;<sid>)` (this user only), `FILE_FLAG_FIRST_PIPE_INSTANCE`, remote (SMB) clients rejected, at most 64 instances | `pipe.rs`: the client refuses a pipe not owned by its own SID before writing; the server (`server.rs`) accepts only the `voltget-nm-host.exe` beside `VoltGet.exe` (process image of the pipe client), at most 32 connections |
| VoltGet → Core | in-process `voltget-app-api` | — | `service.rs`; the Core re-checks addresses after DNS and on every redirect |

On anything but Windows the bridge does not serve at all (`serve` is
`cfg(windows)`; the shell logs that browser integration is Windows-only).
In a debug build with no `voltget-nm-host.exe` beside the app, the server
accepts any same-user pipe client (logged as a development build); a release
build always names the expected host. The other listeners VoltGet has are
not part of this path: the local API is also a per-user named pipe
(`voltget-api-v1-<SID>`), the media-helper egress proxy binds `127.0.0.1:0`
with a per-run token (`voltget-helpers/src/proxy.rs`, the token-guarded
loopback MP3 allows), and the torrent engine listens for peers.

### Framing and size limits

| Limit | Value | Where |
|---|---|---|
| frame | 4-byte native-endian length + UTF-8 JSON; 1 ≤ length ≤ 1 MiB, refused from the length before allocating | `frame.rs`, `MAX_FRAME_BYTES` |
| request id | 1–64 of `[A-Za-z0-9_-]`; never echoed when invalid | `validate::request_id` |
| install id, handoff id | lower-case UUID `8-4-4-4-12` | `validate::uuid` |
| token | exactly 64 lower-case hex (256 bits) | `validate::token` |
| URL | ≤ 8192 bytes, http/https, no user info, no whitespace or control characters; loopback, unspecified, link-local, `0.0.0.0/8`, `*.localhost`, numeric shorthands and IPv4-mapped/-compatible IPv6 forms refused | `validate::download_url` |
| file name hint | ≤ 255 bytes, not blank, no control characters (the Core sanitises again) | `validate::file_name_hint` |
| MIME | ≤ 127 bytes | `validate::MAX_MIME_BYTES` |
| User-Agent | ≤ 512 bytes, printable ASCII | `validate::user_agent` |
| versions (browser, extension) | ≤ 32 bytes | `validate::MAX_VERSION_BYTES` |
| cookies | ≤ 64 per request, name ≤ 256, value ≤ 4096, header ≤ 16 KiB; each must domain-, path- and `Secure`-match the URL (RFC 6265) | `validate::cookie_header_for` |
| batch (`add`) | 1–200 items | `validate::MAX_BATCH_ITEMS` |
| review (`add` with `review: true`) | 1–1000 items (`review_many`) | `validate::MAX_REVIEW_ITEMS` |
| JSON nesting | serde_json's recursion limit (128); deeper input is `bad_request`, never a stack overflow | `tests/protocol_matrix.rs` |
| rate | 300 requests per connection per 10 s, then `rate_limited` | `server.rs` |
| preface | must arrive within 5 s | `server.rs` |
| pairing | 120 s per request; 2 pending per origin, 8 overall; a token is delivered once | `pairing.rs` |

### Envelope and versioning

```text
request   {"v":1,"id":<request id>,"auth"?:{"install_id","token"},"launch"?:true,"body":{"type":…,"data"?:…}}
response  {"v":1,"id":<the same id, or empty when unreadable>,"body":{"type":…,"data"?:…}}
preface   {"host_v":1,"origin":{"family":"chromium"|"firefox","extension_id":…}}   host → app, first frame
```

* Every object refuses unknown fields, at every level. A field a later
  version adds is therefore never half-understood by an older one.
* `v` must be exactly 1, else `unsupported_version` — but only for a frame
  that otherwise parses: a frame whose body this build does not know is
  `bad_request`, whatever its `v`. Evolution therefore goes through
  **features**, not `v`: `hello_ok.features` lists what the app understands
  beyond the v1 base (`client_state`, `user_agent`, `more_browsers`,
  `review` for links confirmed in Add Download, `review_many` for a review
  of up to 1000 links (ENG-085; an add that creates downloads keeps its 200),
  `media_v2` for
  `media_analyze` / `media_download`, `partitioned_cookies` for a cookie's
  `partition` (a CHIPS cookie's top-level site; kept by the app only for a
  handoff from a page of that site, ENG-040), `media_embedder` for the page
  a player's frame is in, `media_progress` for answers before the last and
  for telling players apart, `media_cancel`, `media_output` for the file a
  quality becomes (`original`, `mp4`, `mkv`), and `ffmpeg` when FFmpeg is
  ready), and
  the extension sends a newer field or request only when it is listed. A breaking change is `v: 2` and a new pipe
  name (`voltget-browser-v2-…`).
* Requests: `hello`, `pair_request`, `pair_poll` (no auth needed);
  `unpair`, `status`, `handoff`, `handoff_status`, `handoff_release`, `add`,
  `client_state`, `media_analyze`, `media_download`, `media_cancel` (auth
  required, else `unauthorized`).
* Responses: `hello_ok`, `pair_pending`, `paired`, `pair_denied`,
  `pair_expired`, `unpaired`, `unauthorized`, `status`, `handoff_accepted`,
  `handoff_rejected`, `handoff_state`, `handoff_released`, `added`,
  `client_state_ok`, `media_progress` (same id, more to come),
  `media_analysis`, `media_cancelled`, `media_queued`, `app_unavailable`
  (sent by the host), `error`
  (`bad_frame`, `bad_request`, `unsupported_version`, `forbidden`,
  `rate_limited`, `internal`, `cancelled`, `busy`).
* Error messages never repeat the frame: a frame can carry cookies.

### Origin and identity

* The caller's identity is what the **browser** put on the host's command
  line; nothing an extension writes in a message is trusted for it. The
  host checks it against the allowlist (exit code 2, `forbidden`, pipe never
  touched), stamps it in the preface, and the app checks it again.
* A token is bound to its install id **and** that origin: the same token on
  a connection the browser opened for another extension, or with another
  install id, is `unauthorized`.
* Handoffs are keyed by install id + handoff id: another paired profile
  cannot see or release them.

### Replay

* `handoff` is idempotent by `handoff_id`: a replay returns the same
  download with `duplicate: true` (the extension relies on this to resend
  after a timeout).
* `pair_poll` delivers a token once; a replay is `pair_expired`.
* `add` is **not** idempotent: replaying an `add` frame creates the
  downloads again. The extension never retries an `add`, and a replay needs
  the token (same-user access), but it is a known gap (MP3 lane I handoff,
  the development records, item P7).
* There is no per-message nonce or timestamp: everything is inside one
  user's session, behind the pipe ACL, the host-image check and the token.
  Same-user malware can open the pipe as the host does; no local IPC can
  prevent that, which is why pairing exists.

### Test matrix

| Area | Tests |
|---|---|
| Request corpus (76 frames: well-formed, unknown fields, versions, ids, auth shape, hostile URLs, cookies, header injection) | `crates/voltget-browser/tests/fixtures/requests-v1.txt` via `tests/protocol_matrix.rs` |
| Frames that do not fit a line (non-UTF-8, 100 000-deep nesting, 201-item batch, 65 cookies, 8 KiB + 1 URL) and frame boundaries (exactly 1 MiB, 1 MiB + 1, cut-short length, one-byte reads) | `tests/protocol_matrix.rs` |
| Wire contract (every response, preface, enumerations) | `tests/fixtures/protocol-v1-wire.json` via `tests/protocol_matrix.rs` and `extensions/tests/native.test.js` |
| Host: caller allowlist, local refusal of malformed frames, a hostile first frame never reaches the pipe, an oversized frame mid-session ends the relay, `app_unavailable` | `crates/voltget-nm-host/tests/host.rs` (real binary) |
| Bridge connection: preface (missing, late, wrong version, extra field, foreign or wrong-family origin, oversized), hostile frames, rate limit, pairing replay and origin binding, handoff replay and profile isolation — no LAN needed | `crates/voltget-browser-bridge/tests/connection.rs` |
| Bridge with real downloads (cookies, redirects to this machine, plain-HTTP hold, release) — needs a LAN adapter | `crates/voltget-browser-bridge/tests/bridge.rs` |
| Extension message boundary, media detection, native client, durable handoff — no browser | `extensions/tests/*.test.js` (`node --test extensions/tests/*.test.js`) |
| Real browsers | `test-support/e2e/e2e-browser.mjs`, `e2e-firefox.mjs` (§6) |
