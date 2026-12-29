# Cloud File Explorer (Nextcloud and Generic WebDAV)

Once a Nextcloud or WebDAV account is connected on the Cloud page, its
files are managed in VoltGet: browsed, searched, downloaded, uploaded,
renamed, moved, deleted and new folders made — without a browser. The
browser is needed only for Nextcloud's own sign-in (Login Flow v2, two-factor
included) or to make an app password, when the server asks for one.

Opened with **Browse files** on the account's row (Options › Cloud). One
window; the account it shows is switched in its header. The other eight
Cloud Export providers are unchanged; they have no explorer.

| Where | What |
|---|---|
| `crates/voltget-cloud/src/explore.rs` | WebDAV file management on the shared adapter (`webdav::Dav`): list, stat, MKCOL, MOVE, DELETE, Nextcloud SEARCH, capabilities. |
| `crates/voltget-app-api/src/cloud_explorer.rs` | The Core: browse calls, the upload queue (`cloud-transfers.json`), downloads as ordinary downloads (`CreateDownloadRequest::cloud_file`). |
| `apps/desktop/src-tauri/src/explorer.rs` | The window's commands, the system pickers, files dropped from Windows. |
| `windows/CloudExplorerWindow.tsx`, `model/explorer.ts`, `tauri/explorer.ts` | The window. |

## What the window does

* **Browse:** folders first, natural name order, sortable by name, size,
  modified and type; breadcrumb, Back/Forward/Up; a virtual list (a 20 000-item
  folder draws only what is in view; listings are read up to 50 000 entries
  and 32 MiB, beyond which the window says so).
* **Select:** click, Ctrl+click, Shift+click (from the last clicked row, as
  Windows Explorer), checkboxes, Select All / Deselect All, and the keyboard:
  arrows, Home/End, PageUp/PageDown (Shift extends, Ctrl moves without
  selecting, Space toggles), Ctrl+A, type-ahead.
* **Act:** Enter opens a folder or downloads a file; F2 renames; Delete
  deletes after asking; Backspace or Alt+↑ goes up; Alt+←/→; F5; Ctrl+F;
  Shift+F10 or the menu key for the context menu.
* **Details:** type, location, size, modified, what this account may do
  (Nextcloud's permission letters or RFC 3744 privileges), sharing, a
  checksum a client recorded, Nextcloud's file id.
* **Search:** the open folder is filtered as you type; on Nextcloud, Enter
  searches every folder below it on the server (`SEARCH`, at most 500
  results). A generic WebDAV server has no search; the window says so.
* **Transfers:** this account's uploads and downloads, each with progress,
  speed, time left, Cancel and Retry, and one total; a notice when a batch of
  uploads ends, with the failures listed.

## Uploads

* Files come from the system picker (files or a folder) or are dropped on
  the window from Windows. The page never names a local path: the shell opens
  the picker, and a drop reaches the shell from Windows, which gives the page a
  single-use token for that window (two minutes). A folder uploads with its
  structure; links and junctions are not followed; at most 10 000 files and 32
  levels at once.
* When a name is taken: **Keep both** (the new one numbered), **Skip**, or
  **Replace** (asked before, done as one `MOVE` with `Overwrite: T`).
* At most the Cloud setting's number at once (1–4), sharing the exports'
  upload limit; one chunk in memory each; three automatic retries for what
  may pass, then the user decides.
* **Resume, honestly:** an interrupted Nextcloud upload goes on from the
  chunks the server holds (chunked upload v2, kept about a day). A generic
  WebDAV upload starts again — a standard `PUT` cannot be resumed — and the
  window says "restarts if interrupted". The queue and each upload's session
  (sealed) are kept across a restart.

## Downloads

Each file becomes an ordinary VoltGet download, so resume (HTTP Range,
validated), staging, free-space checks, the queue's slots and the completion
notice all apply. The download's record holds which account and which file —
never a password: the `Authorization` is made from the account's sealed
credentials each time it starts, and goes to that server's origin only. A
download whose account now points at another server or user is refused.
Folders download with their structure. A checksum a Nextcloud client
recorded (SHA-256 or MD5) is checked.

## Safety

* HTTPS only; Basic only to the origin the user typed; no redirect followed
  by the explorer's requests: one is named to the user (scheme, host, port
  and path, never its query), and a download's redirect never carries the
  password to another origin. Checking a new WebDAV form (Test Connection,
  or Finish without a test) is the only place a same-origin `https` redirect
  may be used (`CLOUD-EXPORT.md`,
  Network); a saved account's address never changes by itself.
* A server on this computer or the local network only with "This is my own
  server on my network", and then only the address typed; every resolved
  address is checked (DNS rebinding included).
* XML read with no DOCTYPE or entities, bounded depth and size; every `href`
  confined to the folder asked for plus one segment (others are hidden and
  counted); every name checked (no `.`/`..`, `/`, `\`, control characters,
  over 255 bytes).
* `MKCOL` and `MOVE` never overwrite; Delete only after the question, which
  says whether the server keeps deleted items (Nextcloud's trash bin, from its
  capabilities); a partial folder delete names what stayed.
* A refused password marks the account "sign in again"; nothing is retried
  with it.

## Testing against a local server

`qa-trust-roots` (desktop, debug builds only; a release build refuses to
compile with it) trusts the certificate in `VOLTGET_DEV_TRUST_DER`, so the
real app can be tested against a local HTTPS WebDAV/Nextcloud fixture. It adds
a trust anchor; verification is never weakened or skipped.

The explorer and RC2 issue 08's checks of a new WebDAV form (a redirect
named, a Nextcloud's WebDAV folder found) have been tested against the
in-memory `FakeCloud` only. Against a real Nextcloud or WebDAV server:
**PENDING (owner)**.
