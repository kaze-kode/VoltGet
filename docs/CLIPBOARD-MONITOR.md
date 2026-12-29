# Clipboard Monitor

VoltGet notices when you copy a download link and offers to download it. That
is the whole feature, and the word that matters is *offers*.

```text
Ctrl+C in any application
   → Windows posts WM_CLIPBOARDUPDATE
      → read CF_UNICODETEXT (once, briefly)
         → seen this already? did we write it?      ── yes → stop
            → scan the text for links               ── none → stop
               → emit the links, and nothing else
                  → one offer: a toast in the main window when it is in front,
                    a desktop notice when it is not (NOTIFICATIONS.md §3)
                     → the user presses Download    ── ignored → it expires
                        → the ordinary Add window, pre-filled
```

Nothing downstream of the toast happens on its own. A copied link never
becomes a download without someone choosing it.

---

## 1. Where the pieces are

| Layer | File | What it knows |
|---|---|---|
| Win32 listener | `voltget-clipboard/src/windows.rs` | A message-only window, `AddClipboardFormatListener`, reading `CF_UNICODETEXT` |
| What a link is | `voltget-clipboard/src/candidate.rs` | Pure: text in, links out. No Win32, no idea what a download is |
| Not asking twice | `voltget-clipboard/src/recent.rs` | Hashes and times, for seconds. Never text |
| The monitor | `voltget-clipboard/src/lib.rs` | On, off, the policy, and VoltGet's own writes |
| The seam | `apps/desktop/src-tauri/src/clipboard.rs` | Follows the setting; emits the links; takes the self-copy note |
| The setting | `apps/desktop/src-tauri/src/prefs.rs` | One key, `clipboardMonitor` |
| Copying out | `renderer/src/tauri/clipboard.ts` | The one way VoltGet writes to the clipboard |
| The offer | `renderer/src/main/useClipboardPrompt.ts` | The toast, and which window Download opens |
| The switch | `renderer/src/windows/OptionsPanels.tsx` | Options › General |

The boundary runs both ways and is the point of the design. `voltget-clipboard`
has never heard of VoltGet: it does not know there is an engine, a queue, a
torrent session or a debrid account, and it creates nothing. The Core has
never heard of a clipboard. The shell in between turns a list of links into
"open the Add window with this URL", which is the same path a typed URL
takes — so the clipboard adds no second way to start a download, only a
second way to reach the first one.

---

## 2. The listener

`AddClipboardFormatListener` is event-driven: Windows posts
`WM_CLIPBOARDUPDATE` when the clipboard changes and posts nothing when it
does not. **There is no polling and no timer.** An idle clipboard is a thread
blocked in `GetMessageW`.

The listener owns a **message-only window** (`HWND_MESSAGE`) rather than using
VoltGet's main window. The main window is created by the webview, can be
hidden to the notification area, and a window that is destroyed takes its
clipboard registration with it. A message-only window has no pixels, is not
enumerated, and lives exactly as long as monitoring is on.

One thread owns that window, because Win32 requires the thread that created a
window to pump its messages. Stopping posts `WM_CLOSE`, whose handler
unregisters the listener and destroys the window; `WM_NCDESTROY` reclaims the
callback box and ends the loop; `stop` joins the thread. By the time
`set_enabled(false)` returns, there is no window, no registration and no
thread.

### Reading waits its turn

`read_clipboard_text` sleeps 120 ms before its first attempt and then backs
off over seven more. This is not a nicety and not a guess:

> `WM_CLIPBOARDUPDATE` can arrive while the writing application still has the
> clipboard open. .NET's `Clipboard.SetText` — which every PowerShell
> `Set-Clipboard` goes through — verifies its own write by reading the
> clipboard straight back. An unconditional `OpenClipboard` on the
> notification lands in the middle of that and makes **the writer** fail.

That was observed, not theorised: an early build broke `Set-Clipboard`
outright. The opt-in listener test now writes four times in a row and requires
every write to succeed at the first attempt.

Failing all eight attempts is fine and silent. Another application may hold
the clipboard as long as it likes; the next copy posts another message.

The clipboard is held only for the read and is always closed, including on
every early return.

---

## 3. What counts as a link

Three rules, all in `candidate.rs`:

**A link must say what it is.** Only an explicit `http://`, `https://` or
`magnet:?` prefix counts. Bare `example.com` does not, however much it looks
like a host: people copy prose all day, and a monitor that guesses is a
monitor people turn off.

**A link that reads as something it is not is not a candidate.** A
bidirectional override in a host would show the user one name and hand
VoltGet another, so the check is `voltget_core::paths::is_deceptive` — the
same definition file names go through, not a second copy that would drift.

**A link must name a file** (Owner Override 05). Copying a web page, a
video's page, a search result, an article or a post is never an interruption.
A direct link is offered only when the link itself shows it is a file:

- its last path segment names a type of file people download (`FILE_TYPES`:
  archives, disk images, installers and packages, documents other than plain
  text, video, audio, `.torrent`) — `setup.exe`, `ubuntu.iso`, `Report.PDF`,
  `backup.tar.gz`;
- or it carries the answer its server will give: a signed storage link's
  `response-content-disposition` (S3, Google Cloud) or `rscd` (Azure) that
  says `attachment` or names such a file, or a `filename=` naming one (not on
  a page's own address, `view.php?filename=…`).

The word "download" proves nothing: `/download`, `download.example.com`,
`?download=1` and `/files/latest/download` are all silent. Nothing here
contacts the link's server — the clipboard never leaves the machine to be
classified — so a dynamic or extensionless address with no such evidence is
left for the user to add by hand (Add Download probes it then, with Content-
Disposition and Content-Type, and says when it is a web page). A magnet is a
download by definition and is always offered.

| Copied | Offered |
|---|---|
| `https://example.com/file.zip` | that link |
| `Grab (http://example.com/a.iso).` | `http://example.com/a.iso` — brackets and the full stop are not part of it |
| `magnet:?xt=urn:btih:…&dn=Name` | that magnet, to the torrent flow |
| `password=… https://example.com/f.zip token=…` | the link only; see §6 |
| three file links in one paste | all three, in order, once each |
| a page, a file and a video page in one paste | the file only |
| `https://www.youtube.com/watch?v=…`, a search, an article, a post | nothing — a page |
| `https://example.com/download`, `?download=1` | nothing — "download" is not evidence |
| `https://bucket.s3…/abc?…&response-content-disposition=attachment…` | that link — its server will send it as a file |
| `https://example.com/files/8c1d2e3f` | nothing — uncertain; add it by hand |
| `example.com/file.zip` | nothing — no scheme |
| `ftp://example.com/f.zip` | that link, to the Add window (also `ftps`, `ftpes`, `mms`, `mmsh`, `mmst`) |
| `sftp://example.com/f.zip` | nothing — not a scheme VoltGet downloads |
| ordinary prose | nothing |

Bounds: at most 64 KiB of text is scanned and at most 64 links are offered
from one copy. Past that a paste is a document, not a download list.

The schemes offered are exactly the ones the Add window takes (`DIRECT` in
`candidate.rs`, the same list as `batch::SCHEMES`). FTP was left out while
the Core downloaded http and https only; it has downloaded FTP, FTPES and
FTPS since the closure program's Phase 5, and the monitor now offers them.

---

## 4. The offer

One offer, through VoltGet's notification centre: a toast in the main window
when that window is in front (shown, not minimised, focused), a desktop
notice with the same **Download** action when it is not — never both. A link
is nearly always copied in another application with VoltGet behind it, so
the desktop notice is the usual case; until the reliability sprint a window
merely open behind the browser counted as on screen and got a toast nobody
saw. The toast

* does not take focus, and does not call `show_main_window`;
* does not bring VoltGet in front of the application you copied from;
* disappears by itself after ten seconds;
* does nothing at all if ignored, and nothing at all if dismissed;
* creates no download — `Download` opens a window, which the user then has to
  act on.

| Copied | `Download` opens |
|---|---|
| one `http(s)` link | Add Download, URL filled in |
| one magnet | Add Torrent, magnet filled in |
| several links | Batch Download, every link listed |

Several links are never quietly reduced to the first one.

The toast carries the key `clipboard`, so a burst of clipboard notifications
for one copy — or a second link copied while the first notice is still up —
replaces the notice instead of stacking another on it.

The label is the file name (or the host, or a magnet's `dn`), clamped to 44
characters with the middle dropped, and wrapped in an LTR isolate so an Arabic
window cannot reorder it. It is percent-decoded for reading **unless decoding
would reveal something the scan refused in raw form**: `%E2%80%AE` is an
unremarkable token that decodes to a right-to-left override, and a label that
reads `invoice.txt` while the URL says `exe` is exactly what the rule against
deceptive characters exists to prevent. The whole link is in the tooltip.

---

## 5. The setting

**Options › General › Clipboard — "Monitor clipboard for download links".**
Stored as `clipboardMonitor`; **on unless turned off.**

That default is only defensible because the prompt is a toast that takes no
focus and blocks nothing. If it ever becomes a window, the default has to
change with it: they are the same decision, and `clipboard.rs` says so where
the constant is.

Changing the setting starts or stops the listener immediately — no restart.
`prefs::ui_prefs_set` calls `clipboard::apply`, which is the only thing that
turns the monitor on or off, so the switch and the listener cannot drift
apart. Off means unregistered, not quietly running.

| Moment | What happens |
|---|---|
| startup | `clipboard::install` builds the monitor and applies the stored setting |
| on → off | `RemoveClipboardFormatListener`, window destroyed, thread joined |
| off → on | a new message-only window and registration |
| shutdown | `clipboard::shutdown` at `RunEvent::Exit`, before the Core stops |

### Exclusions

Exclusions were first built and then removed as unneeded. The closure
program asked for them, so they are back (Options › General, under the
monitor switch):

| List | Matches | Example |
|---|---|---|
| Domains and hosts | a domain and its subdomains; `=host` is one exact host | `example.com`, `=files.example.com` |
| File types | the link's extension, without the dot | `html` |
| Link patterns | the whole link, case-insensitive, `*` = anything | `*/login*` |

Each list is a preference (`clipboardExcludeHosts`, `…Extensions`,
`…Patterns`), limited to 64 entries of 128 bytes, and applies from the next
copy. **A copy its writer marks private is skipped with no list at all**:
`ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`, or
`CanIncludeInClipboardHistory` = 0, which KeePass, Bitwarden, 1Password and
Windows' own private copies set. Such a copy is not read. That path is
reviewed code, not a machine test: a test would have to overwrite the user's
real clipboard.

---

## 6. Privacy

VoltGet is not a clipboard logger, and this is the part of the design that
was written first.

* **No clipboard history.** `recent.rs` keeps a 64-bit hash and a timestamp,
  at most 32 of them, each for 20 seconds (5 for VoltGet's own writes).
  Nothing else survives a clipboard change.
* **The surrounding text never leaves the listener thread.** `scan` borrows
  it and returns links; the text is dropped when the scan returns. It is not
  emitted, not persisted, not logged.
* **Nothing is written to settings or to disk.** There is one boolean.
* **Nothing is sent anywhere.** No analytics, no network, no crash payload.
* **Logging says how many, never what.** The one line this path can produce
  is `clipboard candidate detected, links = N`.
* **`Debug` is hand-written** on `Monitor` and prints only whether it is on.
  A `derive` there would be one refactor away from putting clipboard text in
  a log line.

The spec's own example, which is a test:

```text
copied:   password=SECRET https://example.com/file.zip token=ABC
offered:  https://example.com/file.zip
retained: nothing
```

The test asserts against the serialised payload — what actually crosses to
the renderer — as well as the debug form.

### VoltGet's own copies

Copy URL writes exactly the URL a download came from. Without suppression,
using it offers to download what you already have.

Suppression is centralised at the writing boundary: `copyText` in
`renderer/src/tauri/clipboard.ts` is the only way VoltGet writes to the
clipboard. It calls `clipboard_self_copy` **first** — the clipboard change is
posted as the write happens, so a suppression registered afterwards would
lose to its own notification — and only a hash of the text is kept, for five
seconds. It is scoped to that exact text, not to a window of time in which
everything is ignored: a link VoltGet copied and the user copies again a
moment later is still offered.

---

## 7. Right to left

The message is translated in all 25 locales. Inside it, the link is wrapped
in U+2066 … U+2069 (`ltr()` in `i18n/format.ts`) so an Arabic line cannot
reorder a Latin file name or put a scheme on the wrong end. Characters rather
than markup, because the isolate has to survive inside a string a translator
wrote, where there is no element to hang `dir` on.

---

## 8. Tests

| Where | What |
|---|---|
| `voltget-clipboard` (23) | what is and is not a link, deceptive text, percent-encoding, Arabic, bounds, a 2 KB URL, duplicate notifications, the same link later, self-copy, the memory's size and lifetime, the spec's password/token example against the wire format, and that `Debug` leaks nothing |
| `voltget-clipboard` (1 more) | twenty on/off cycles leave no handles behind: the observable half of "no leaked threads, windows or handles" |
| `voltget-clipboard`, opt-in (1) | the real listener: registration, delivery, `CF_UNICODETEXT` including Arabic, a magnet, prose, self-copy, **four self-verifying writes that must not fail**, stop, and restart |
| shell (3 of 70) | the setting's default and what a stored or malformed value means; that a monitor watches nothing until the setting is applied |
| renderer (21) | the toast and only a toast, dismissal, expiry, routing to Add / Torrent / Batch, no download created, repeats replacing rather than stacking, `copyText` ordering, the label's clamping and decoding, the Arabic isolate, and the setting round-trip |

The opt-in test writes to the real clipboard, which belongs to whoever is
sitting there, so it runs only when asked:

```bash
cargo test -p voltget-clipboard --test listener -- --ignored --nocapture
```

---

## 9. Known limitations

* **Windows only.** `Monitor::set_enabled` is a successful no-op elsewhere:
  the setting exists, nothing watches, nothing breaks.
* **Unicode text only.** Images, file drops and application-specific formats
  are not read.
* **While the main window is not in front** (minimized, hidden, or behind
  another application), the offer is a desktop notice instead of a toast
  (see [TRAY.md](TRAY.md) §4) — never both. When
  Windows asks for quiet (presentation, full screen, focus assist) nothing is
  shown and the offer is dropped, not queued.
* **Several magnets copied at once** are listed in Batch Download, which
  accepts http and https only and says so per line. Magnets are a
  one-at-a-time flow.
* **`navigator.clipboard.writeText` needs the document focused.** Copy URL
  and Copy path therefore fail while VoltGet's window is not focused — which
  a user cannot reach by hand, since clicking the menu focuses the window,
  but which does make that path unverifiable by automation. This is
  pre-existing web-platform behaviour, not a change of this phase.
