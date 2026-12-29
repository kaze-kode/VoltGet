# Security Center

Implementation: `crates/voltget-app-api/src/security.rs` (`security_overview`,
`disguised`, `has_mark`), `apps/desktop/src-tauri/src/platform.rs`
(`security_overview` command), `apps/desktop/src/renderer/src/windows/InsightsWindow.tsx`
(the Security Center tab and the dashboard card).

The Security Center puts in one place what VoltGet already knows about the
safety of what it downloaded. It adds no detection of its own beyond two
cheap checks (a program under another name, a missing Mark of the Web), and
it is not an antivirus. The malware scan itself is described in
[MALWARE-SCAN.md](MALWARE-SCAN.md); the Mark of the Web, scan identity and
redaction in [FILE-TRUST.md](FILE-TRUST.md). This page describes only how
their results are gathered and shown.

## What it lists

`CoreState::security_overview()` builds a `SecurityOverview` each time it is
asked, from the download records in memory, the files on disk and the
journal. Each list holds `SecurityItem`s: the download's `id`, its file
`name`, a `code`, and sometimes a `detail`.

| List | A download is in it when | `code` | `detail` |
|---|---|---|---|
| `threats` | Its scan state, or the scan of what was extracted from it, is `threat`; or it failed with `debrid_malware` (the debrid service's remote task failed reporting malware). Listed once, whoever found it: when the scan found a threat, that entry is the one listed. | `threat`, or `debrid_malware` | The scanner's threat name, when it gave one. |
| `awaiting_scan` | Its scan is `queued` or `scanning` (and it is not a threat). | the scan state | none |
| `scan_failures` | Its scan is `failed`, `unavailable`, `changed`, `interrupted` or `cancelled` (and it is not a threat): the file has no verdict. | the scan state | The scan fault, when there is one. |
| `checksum_failures` | It has a checksum and the check came out `verified == false`. | `integrity_mismatch` | The algorithm, in Rust's debug form (`Sha256`). |
| `refused` | It failed with `insecure_redirect`, `blocked_destination`, `torrent_unsafe_path` or `media_unsafe_url`, or with any error the Core marks as a security warning (`DownloadError.security == Warning`). | the error code | The error message, with every address cut to its host (`redact::urls`). |
| `archive_findings` | Its archive's fault is `unsafe_entry`, `suspicious` (expands like a bomb), `too_large` or `too_many_entries`. | the fault code | none |
| `disguised` | The server's `Content-Type` is a Windows program and the file name does not end like one (see below). | `executable_content` | The content type. |
| `unmarked` | It is completed, not a torrent, among the 200 most recently completed, still a file on disk, and has no `Zone.Identifier` stream. | `no_mark` | none |

A download can be in more than one list, but is in `threats` only once.

Two more fields:

* `marks_checked`: how many of those 200 most recent completed files were
  still on disk and were looked at for the mark.
* `recent`: up to 50 journal events, newest first, from the last 500 events
  of these kinds: `scan_state_changed` (every verdict except `clean`),
  `verification_failed`, `extraction_failed`, and `failed` with one of the
  codes `insecure_redirect`, `blocked_destination`, `integrity_mismatch`,
  `debrid_malware`, `torrent_unsafe_path`, `media_unsafe_url`.

The scan state that is **not** listed anywhere is `clean`. A cancelled scan
(the user stopped it, or turned scanning off) is listed with the scan
failures, since it left the file without a verdict. A download that was
never scanned (scanning off when it finished) has no scan state and is not
listed.

## The two checks of its own

### A program under another name (`disguised`)

`disguised(content_type, name)` is true when:

* the content type, before any `;` and in lower case, is one of
  `application/x-msdownload`, `application/vnd.microsoft.portable-executable`,
  `application/x-dosexec`, `application/x-msdos-program`,
  `application/x-msi`; and
* the file name's extension (after the last `.`, any case) is none of `exe`,
  `msi`, `dll`, `scr`, `com`, `cpl`, `sys`, `msix`, `appx`, `bat`, `cmd`,
  `ps1`.

It reads the content type the **server** sent, as recorded on the download.
It does not look at the file's bytes. A server that sends a program as
`application/octet-stream`, or sends no content type, is not noticed. It is
evaluated for every record that has a content type, in any state, and only
reports: it blocks nothing and does not change how the file opens.

### Mark of the Web (`has_mark`)

`has_mark(path)` is true when `<path>:Zone.Identifier` exists. It does not
read the stream, so a mark with any zone counts. VoltGet writes the mark on
completion ([FILE-TRUST.md](FILE-TRUST.md) section 1); a finished file
without one is on a drive that cannot hold alternate data streams (FAT32,
exFAT, many network shares), or was copied or moved in a way that dropped
it, or had it removed. Torrents are not checked. The check runs off the
async runtime (`spawn_blocking`).

## Where the evidence comes from

| List | Written by |
|---|---|
| Scan states and threat names | The scan job ([MALWARE-SCAN.md](MALWARE-SCAN.md)); each verdict is also recorded as `scan_state_changed`, with the state as its code and, for a threat, the scanner's family name as its detail (prefixed "in what was extracted:" for the extracted scan). |
| Checksum failures | The verification step in `vault.rs`: `checksum.verified = false`, the file stays a partial file, and `verification_failed` then `failed` are recorded with code `integrity_mismatch`. |
| Archive findings | Extraction: the fault is stored on the record and `extraction_failed` is recorded with the fault code. `extraction_started` and `extraction_completed` are also journal events, but the Security Center does not show them. |
| Refused | The download's error, as the engine or the Core set it. |

The lists come from the records VoltGet still has. Removing a download from
the list removes it from the Security Center; only its journal events stay,
in `recent`, until the journal's retention drops them.

## UI

* **Tools > Security Center...** opens the Insights window on its **Security
  Center** tab (`focus: 'security'`); the same tab is reachable from the
  other Insights tabs.
* The tab shows a line saying it does not replace an antivirus, a
  **Refresh** button, then one section per list that is not empty, in this
  order: threats, checksum failures, disguised, refused, archive findings,
  scan failures, awaiting scan, unmarked. Each section has a count, a line
  of help, and up to 50 entries (file name and what was found). "Nothing to
  report." when every list is empty. Then the count of files checked for the
  mark, and the recent security events.
* The tab loads once when opened and on **Refresh**; it does not update by
  itself.
* The Insights **Dashboard** has a "Security alerts" card: the number of
  threats plus checksum failures plus disguised files, and an **Open**
  button to the tab. The dashboard asks for the overview every 5 seconds
  while it is shown, and each time the Core looks for the mark on up to 200
  files.

## Limits

* It reports; it does not act. Opening a file is governed by the scan gate
  ([MALWARE-SCAN.md](MALWARE-SCAN.md)), not by anything here.
* `disguised` trusts the server's content type and nothing else.
* The mark is looked for on the 200 most recently completed downloads only,
  and only its presence is checked.
* Not available through the local API or the command line.
* No history of its own: a list reflects the records as they are now.

## Not done

* No content sniffing (magic bytes) for disguised programs.
* No check of the mark's zone or origin lines.
* No notification when something new appears; the user opens the tab.
* No way to dismiss or acknowledge an entry.

## Tests

Unit (`security.rs`): a program content type under a `.pdf` or `.mp3` name is
noticed, parameters after `;` are ignored, a program under `setup.exe`, a
PDF type and no type are not; the mark is read from a file VoltGet marked
and is absent from one it did not. Integration
(`crates/voltget-app-api/tests/vault.rs`,
`the_security_center_gathers_what_voltget_already_knows`): a file served as
`application/x-msdownload` under `invoice.pdf` is the only `disguised`
entry; a download with a wrong SHA-256 is the `checksum_failures` entry;
at least one finished file was checked for the mark and none is unmarked;
`recent` holds the `verification_failed` event of the bad download.
