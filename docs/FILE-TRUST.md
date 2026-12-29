# What VoltGet tells Windows, and what it tells nobody

Three things decide how far a downloaded file, and the words written about
it, can be trusted:

1. the **mark** Windows reads to know a file came from the Internet;
2. the **identity** a scan result is tied to, so "No threats detected" is
   never shown for a file the scanner did not see;
3. the **redaction** of error text, so nothing stored, shown or logged can
   carry a signed link, a token or a password.

## 1. Mark-of-the-Web

Browsers write a `Zone.Identifier` alternate data stream on every file they
download. Windows reads it for three things:

* SmartScreen checks the file before it runs;
* Office opens its documents in Protected View;
* the "this file came from another computer" warning appears.

VoltGet writes the same mark (`voltget_core::motw`):

```text
[ZoneTransfer]
ZoneId=3
ReferrerUrl=https://www.example.com/
HostUrl=https://files.example.com/
```

* **Every download is the Internet zone** (`ZoneId=3`). VoltGet does not
  guess that a server is local or trusted.
* **Origins only.** `HostUrl` and `ReferrerUrl` are the scheme and host of
  the download and of the page it came from. A signed link's path and query,
  or a user name and password, would otherwise sit beside the file for any
  program to read, and Windows needs only the origin. A source that is not a
  web or FTP URL (a magnet link, a torrent's peers) gets no URL line. It is
  still marked.
* **When.** An HTTP or FTP download is marked *before it takes its name*:
  the engine writes the mark on the finished part file
  (`DownloadRequest::mark_of_the_web`), and the rename or hard link that
  publishes it carries the mark, which belongs to the file and not to a name.
  A copy to another volume carries it across first. So the name never appears
  without the mark, and nothing can open or run the file in between
  (ENG-067; `tests/motw_publish.rs` watches for the name and reads the mark
  the instant it is there). Every route is also marked on completion
  (`after_completion`): HTTP, FTP, media, native torrent and debrid; for the
  routes that publish their own files (media, torrent, debrid) that is when
  they are marked. Every file of a finished torrent's folder is marked. This happens before a scan is queued, because writing the mark
  moves the file's change time, which the scan records (§2). Marking a file
  that already carries the same mark writes nothing, so a second completion
  cannot make a clean scan look like a change.
* **Extracted files** carry the archive's own mark, as Windows does for a
  ZIP it opens. They are marked in staging, so nothing unmarked is ever in the
  user's folder. An archive without a mark (the user may have removed it)
  gives its files none. VoltGet does not invent one.
* **Best effort.** FAT32, exFAT and many network shares have no alternate
  data streams. A download to one of them still succeeds, without the mark;
  the failure is logged. Only a regular file is marked: never a folder, and
  never through a link or junction.

## 2. File identity

A scan result is tied to what was scanned: file count, total bytes, newest
modification time, and, on NTFS, a fingerprint (`scan_job::Identity`). The
fingerprint is SHA-256 over each file's path, size, modification time,
volume serial, 128-bit NTFS file id, creation time and change time, cut to
64 bits (`voltget_core::file_id`).

It is checked before **Open** (`scan_gate`), before an **extraction**
(`authorise_extraction`) reuses a clean result, and at the end of a scan
(a file that changed during it is `Changed`).

What it catches that size and time did not:

* **a file swapped for another** of the same size with its time put back.
  The replacement has another file id, and NTFS never reuses an id for the
  file that replaces it. Tested: `scan.rs`
  `a_file_swapped_for_one_of_the_same_size_and_time_is_no_longer_called_clean`;
* **a file edited in place** with its time put back. The change time moves on
  every change, a `SetFileTime` included. Tested: `file_id.rs`.

What it does not catch, and why that is accepted:

* **A process running as the user can write the change time back** through
  the file-information API. Only reading every byte again proves content, and
  that is the scan itself: a gate on Open that re-read a 50 GB file would not
  be a gate anyone waits for.
* **The check and the open are separate.** Open checks the identity and then
  asks Windows to open the path. A swap in the few milliseconds between them
  is not caught. Opening by handle would need the shell's file association to
  take one, which it does not.
* **No fingerprint on FAT32/exFAT** (no stable ids): size and time only there.
  A file that had a fingerprint and no longer does counts as changed.
* **A record from before fingerprints** matches on size and time, so an
  upgrade does not turn every clean result `Changed`. The next scan records
  one.

## 3. Error text

Error text is stored in the job record, sent to the UI in events, returned
from commands and logged. A URL in it could carry a signed query string, a
token in its path, or a user name and password.
`voltget_core::redact::urls` cuts every URL in a text to `scheme://host/…`:
enough to say which server answered, never enough to use.

It is applied at every place error text is made or passed on:

* the engine's own errors that can hold a URL (`InvalidUrl`,
  `UnsupportedScheme`, `Status`, `Http`, `Tls`). So a log line that formats
  one is cut too. The probe's "HTTP 403 — probing `<url>`" had carried the
  full signed link into the job record and the UI;
* `map_engine_error`, the one place every route's engine failure becomes a
  `DownloadError`, whatever the variant, including any added later;
* `CoreApiError`, so what a command returns (and the shell passes to the
  window) is cut the same way;
* FFmpeg's last stderr line, which echoes its input. For MMS that can be
  `mmsh://user:pw@host/…?auth=…`;
* the FTP debug log, which no longer shows the `USER` name, as it already
  hid `PASS`.

A link that does not parse is not repeated back at all ("not a valid URL").
It may hold a token after a space, where a URL cut would stop.

Debrid errors have their own, stricter redactor (`voltget_debrid::redact`),
which also masks long token-shaped runs. Media errors cut manifest URLs to
their host (`voltget_media::redact_url`). Cookie and Authorization header
errors never include the value. Proxy credentials never appear in any
message.

Tested: a download of a signed link that is refused fails with the server's
host in its error and in its events, and without the signature
(`retry.rs` `a_refused_signed_link_fails_without_its_signature_anywhere`),
plus unit tests of the redactor.
