# Unfinished downloads and how they are finished

Implementation: `crates/voltget-core/src/storage.rs` and `partial.rs` (the
engine's side), `crates/voltget-app-api/src/staging.rs` (where each download
is staged, moving earlier builds' data, clean-up).

## Where the bytes go

The folder the user chose only ever holds finished files. While a download
is unfinished nothing of it is there: no `.voltget-part`, no
`.voltget-resume.*`. Its data is split by size and by what it needs:

| What | Where | Why there |
|---|---|---|
| Resume state: manifest, its backup, the written journal | `<data>\downloads\<id>esume.json`, `resume.bak`, `written.json` | small; belongs to the app, like the job store |
| Payload (the part file), destination on the data folder's volume | `<data>\staging\<id>.part` | same volume: finishing is a rename |
| Payload, destination on another volume | `<volume>\.VoltGet\staging\<owner>\<id>.part` | same volume as the destination, never `C:` for a `D:` download |
| Payload, when that volume's root cannot be written | `<folder>\.VoltGet\staging\<owner>\<id>.part` | still the destination's volume |
| A media download's segments | `<id>.media\` beside where its payload would be | same volume as the output |

`<data>` is the Core's state folder (`%APPDATA%\com.voltget.desktop\state`),
already per-user. `<id>` is the download's immutable id, so a rename, a
category or folder change, or two downloads with the same name never confuse
one download's data with another's. `<owner>` is a stable hash of the data
folder: two Windows users, or a development copy beside an installed one,
never share a staging folder on a shared volume.

Why the payload is not simply put in `<data>`: a 100 GB download to `D:`
staged on `C:` could fill the system drive though `D:` has room, and would
finish with a 100 GB copy instead of a rename.

Folders VoltGet makes at a volume root are **Hidden + System**, so Explorer's
default view does not show them, and the `<owner>` folder gets a **protected
ACL**: full control for the user running VoltGet, SYSTEM and Administrators,
nothing inherited, so a volume root's broad ACL (often every user on a data
drive) does not reach it. Hidden is presentation; the ACL is the control. A
folder that cannot be made private is not used.

The payload path is chosen when the download first starts, and kept in its
record (`staging`), so the payload is found by the download's id and record,
never by looking for a file beside the destination. If no staging folder can
be made (the volume is not there, nothing on it is writable) the download is
kept beside its destination, as earlier builds did: no data is risked for a
tidy folder. The next start tries staging again.

Measured (`tests/staging_storage.rs`, against a counting origin): a download
paused at 40 % leaves its folder empty; after VoltGet quits and starts
again, Resume fetched 7.32 MB for the 7.26 MB it lacked; a download to `D:`
from a data folder on `C:` staged at `D:\.VoltGet\staging\<owner>`
(`icacls`: the user, SYSTEM, Administrators, nothing inherited) and finished
by a rename.

## Earlier builds' partials

Builds before staging left `<name>.voltget-part` and
`<name>.voltget-resume.*` beside the file. At
start, before anything runs, each such download is moved:

1. its resume files are copied into `<data>\downloads\<id>`, with an intent
   file naming both places (all `fsync`ed);
2. the payload is renamed into staging (same volume: no copy; never over a
   file);
3. the payload path is saved in the download's record;
4. the old resume files and the intent are removed.

A crash at any step is resolved from what is on disk: the payload moved
means go forward, the payload still beside the file means go back (the
copies are dropped; nothing beside the file was touched before the rename).
A move that fails leaves the download where it was, and it resumes from
there. The build before this one also moved what it found under the final
name, which may be a person's own file: a move of that kind that was cut off
is undone, the file going back to its name or to the first free one beside
it. Resume files whose part file is gone are removed once the download goes
on in staging. Only a download whose resume manifest is there is moved: a file that
merely ends in `.voltget-part` is never taken, and VoltGet never deletes
unknown `.voltget-part` files. A media download already started beside its
output keeps that folder, so its segments are not fetched again.

## Clean-up

* **Completed**: the payload became the file; the metadata folder is removed.
* **Cancel, Remove, Delete**: the payload, the resume state and the metadata
  folder go; a finished file is never touched by this.
* **Pause, Stop** (the Progress window's Stop is a pause): everything stays.
* **Orphans**: at start, `<id>.part` files and `<id>.media` folders in this
  data folder's own staging folders, and `downloads\<id>` folders, whose id
  is no download's are removed (a record removed while its data was kept, a
  crash between the two). Only those names, only in those folders; a
  metadata folder with an unfinished move in it is never swept.
* **Uninstall** keeps the data folder unless the user chooses to remove it
  (`INSTALLER.md`).

## Destination moves and volumes

* The destination changes on the same volume (a category chosen from the
  origin's name): the payload stays where it is and finishes by a rename.
  The destination folder is made when the file arrives.
* The destination is on another volume than the payload (a folder change
  after the download started): finishing copies to a new file that never
  replaces one, syncs it, and removes the payload only once the copy is
  whole; a failed copy is removed and the payload kept. It runs on a
  blocking thread, never the UI's. Verified C: to D:.
* The destination's drive is gone: the payload's volume is gone with it, so
  the download fails with the drive's own error and waits; nothing falls
  back to `C:`.
* Open Folder opens the folder the user chose (the nearest one that exists
  if a category folder is still to be made), never staging.

The command-line tool (`voltget-cli`) is standalone and keeps its part file
beside its output.

## Finishing

When the last byte is on disk the writer is closed (sync, handle released),
the file is checked, and the part file (the staged payload, or the part
beside the destination) takes its name.

**The checks before the name, in one read** (ENG-062, ENG-063, C1). Every
write leaves a CRC-32 claim of the bytes it put there (`integrity.rs`).
While the file downloads, its gap-free start is read in order beside the
transfer (`session/prefix_hash.rs`). That read checks each block it has read
whole against its claims and, when the download has a checksum to meet (the
user's, or the server's digest), hashes the same bytes. At the end only what
that read could not vouch for is read again: the rest of the file, any block
an engine write touched after the read passed it, and any block whose
claims changed since. A block that does not match its claims is fetched
again, and only it; a checksum that does not match fails the download, and
the file keeps its `.part` name. No other program can write the part file
meanwhile: the writer's handle shares reading and deleting, never writing,
and a guard handle holds that from the writer's close until the name is
taken. A part another program already holds open for writing is opened as
before and then read whole before it is published
(`DownloadSummary::integrity`, `tests/block_integrity.rs`,
`tests/prefix_hash.rs`). That never overwrites anything: the name is taken with a hard link,
which fails atomically if a file appeared there meanwhile, and the part name is
then removed. On volumes without hard links (FAT32, exFAT, some shares) the
part file is renamed with `MoveFileExW` without `REPLACE_EXISTING`, one call
that fails rather than replace, so the name never holds an empty placeholder.
If the name was taken, the file finishes as `name (1).ext` and the job record
says so. Just before the name is taken the manifest records which file is
being published (volume, file id and length; `resume::PublishedFile`), and
only after it is the manifest cleared. A crash between the two leaves a
finished file plus a manifest naming it: the next attempt finds that very
file at the destination or one of its numbered names and is done, with
nothing fetched and no `name (1).ext` beside it. A file at the destination
that is not the one recorded (same name, another file) is never taken for
the download nor written over; the download starts over under a free name
(ENG-061, `voltget-core/tests/published_crash.rs`).

A crash between taking the name and removing the part name leaves one file
under both names. The next attempt sees the destination is the part file
itself (same volume and file index) and only removes the part name; it does
not finish it again as `name (1).ext`
(`partial::a_finish_interrupted_after_taking_the_name_is_completed_not_duplicated`).
Media outputs are published through the same step (`partial::place_new`).

**Any path length** (ENG-064). A destination past the old 260-character
`MAX_PATH` is published like any other. The standard library's calls take a
long path themselves; the raw Win32 calls (the no-replace `MoveFileExW`, the
free-space check, the volume lookup, hiding and protecting a staging folder)
take theirs from `long_path::wide`, which normalises a long path and gives it
the verbatim `\\?\` prefix, as the standard library does; a shorter path is
passed as before (`tests/long_paths.rs`; `proof_filesystem` requires an exact
publish at 330 characters).

Scanning, archive detection and extraction start after this, from the
finished path; Open only ever opens a completed download.

## Checkpoints, and what a crash costs

Progress is recorded in two ways, for two kinds of crash
(`resume/mod.rs`, the supervisor loop in `session/mod.rs`):

| Record | When | Costs | Answers for |
|---|---|---|---|
| **Durable checkpoint**: `fsync` of the part file, then the manifest (itself written atomically and `fsync`ed) | at the start of a new download; every 10 s (`checkpoint_interval`; `checkpoint_bytes` is no byte trigger, RC2 issue 11: a flush every 2 s or 64 MiB held a 4 GiB download to a 5,400 rpm disk at 61 s, by time every 10 s it took 45 s, the disk's own time), or sooner once flushing what is unsynced would take more than 4 s on this disk (`checkpoint_flush_budget`, below); and when the download stops (a pause, a network wait, a failure, completion; not a cancel, whose files are deleted next) | two `fsync`s | a crash of Windows: power loss, a blue screen |
| **Written journal**: the ranges written so far, stamped with this boot of Windows | every 100 ms (`journal_interval`, its own timer, not the supervisor's tick) that has written at least 1 MiB more | one small file written and renamed, no `fsync`; the workers never wait on it | a crash of VoltGet alone: killed, crashed, the machine still running |

On Linux the disk writer also asks the kernel to start writing the part file
every 32 MiB (`sync_file_range`, `disk::start_writeback`), so that a
checkpoint's `fsync` finds little left to write and the connections behind it
do not stand still. It makes nothing durable: only the `fsync` does.

A crash of VoltGet alone cannot lose a write Windows has accepted: it is in
the system cache and reaches the file. So on resume the journal's ranges are
added to the manifest's **only when it names the same download and Windows
has not started since it was written**: the boot counter Windows raises at
every start (`BootId`) must match and the boot times agree within an hour
(without a counter, within ten seconds). After a restart, or with any doubt,
it is ignored and only the `fsync`ed ranges are believed. A journal that
cannot be read, names another download, or claims bytes past the end of the
file is ignored too. It can only add progress.

Measured (`tests/checkpoints.rs`, `crash_loss_benchmark`, release, a 48 MiB
file at 8 MB/s over two connections, the session dropped as a process kill
drops it; "lost" is against what the origin had sent before the crash, so it
includes what was still in flight and is an upper bound; durable checkpoints
then every 2 s or 64 MiB, so the first column is larger at today's 10 s):

| Crash at | Durable checkpoints only | With the journal (production timings) |
|---|---|---|
| 25 % | 12.53 MiB lost | 1.66 MiB |
| 50 % | 9.45 MiB | 0.47 MiB |
| 75 % | 6.59 MiB | 0.25 MiB |

A crash of VoltGet alone now costs at most about 1 MiB or a tenth of a
second of transfer, whichever is more, plus what was in flight; before, up
to two seconds of transfer (16 MB at 8 MB/s, 200 MB at 100 MB/s). A crash
of Windows costs what the last finished sync did not cover: up to one
checkpoint interval of transfer (10 s), or, where the flush budget asks for
checkpoints sooner, about 4 s of flushing at the rate the download's
syncs were measured at (some 800 MiB on a 5,400 rpm disk; before the first
sync is measured, up to the 1 GiB probe), plus what was
written while a sync ran (the interval runs from when a sync is asked for;
one due while another runs waits for it). So does a crash of VoltGet alone
when there is no journal: with `written_journal` off, or when this boot of
Windows cannot be told (`BootStamp::current`).

**The flush budget** (RC2 issue 11 stop latency, `issue11/STOP-LATENCY.md`).
By time alone, every 10 s, a Pause, a cancel and the application's shutdown
each ended with a final sync of up to 10 s of writes: on a 5,400 rpm disk
Pause took 8.3–9.1 s, cancel 11.3–11.6 s and shutdown 7.9–10.3 s at 4 GiB
(one shutdown reached the 10 s it waits before aborting the download),
against 0.4–1.4 s at 2 s or 64 MiB; an NVMe drive stayed under 1.3 s. So
the session measures what a sync costs on the download's disk: each
periodic checkpoint's sync, timed by itself (not the manifest after it),
over the bytes it newly covered, samples of less than 8 MiB ignored, a
dearer sample believed at once and a cheaper one only halfway. A checkpoint
is due once the bytes unsynced, at that cost, would take 4 s
(`checkpoint_flush_budget`) to flush, and at least 8 MiB of them; before
any sync is measured, once 1 GiB is unsynced (`checkpoint_probe_bytes`).
On an NVMe drive (0.3–0.5 s per GiB by the stops in `STOP-LATENCY.md`) the
budget is 8–13 GiB, more than the 10 s interval covers at 300 MiB/s, so the
interval decides; on the slow disk (about 5 s per GiB) the budget does, so
a stop's final sync stays about that short, at the price of a sync every
800 MiB or so there. A disk that turns
slower between two samples (another program writing to it) is seen only at
the next one. A sync's cost per byte also says how much of what it covered
Windows had already written back (a first 1 GiB written slowly while the
connections ramp, a throttled stretch), so a cheap sample is trusted for one
doubling at a time: whatever the measured cost, a checkpoint waits for no
more than twice the bytes the last sync newly covered, or 1 GiB if that
is more. The segmented path, FTP on one session and on several apply the
same rule. FTP on several sessions applies it to the file's bytes written
since the last sync any session asked for, and measures each sync over
those: a session's `sync_data` flushes every session's writes, so timed
over its own bytes a sync just after another's read cheap and pulled the
shared cost down. A session claims its own bytes in the manifest at its own
next checkpoint (its interval at the latest). A single stream cannot be
resumed and has no checkpoint.

**The budget's tuning** (RC2 issue 11, `issue11/tune-c`, `tune-d`,
`stop-latency2.jsonl`, `stop-latency3.jsonl`; `tests/i11-tune-*.log`; the
same experiment build at 09c9d63, the flush on the writer's thread). The
budget was 1.5 s with a 256 MiB probe; measured against 4 s with a 1 GiB
probe, the default now, and against time only (the budget off):

| | Time only | 1.5 s, 256 MiB probe | 4 s, 1 GiB probe (default) |
|---|---|---|---|
| 5,400 rpm disk, 4 GiB at a 250 MB/s line | 54.3–54.8 s | 64.6 s | 59.9–60.8 s |
| 5,400 rpm disk, 1 GiB | 12.7–13.3 s | 15.1–15.7 s | 13.1–13.3 s |
| NVMe drive | | up to 20 % slower, occasional 2x outliers | level with time only |
| A stop on the 5,400 rpm disk 8 s in, before the first sample | 7.9–10.3 s (one shutdown hit the 10 s deadline) | 0.7–1.8 s | 5.2–6.7 s |

At 1.5 s the syncs were more and dearer: a sync right after the writes
flushes the data itself, where a later one finds Windows has written much of
it back already. At 4 s a stop costs up to about 4 s once a sync was
measured, and 5–7 s before the first measurement on a 5,400 rpm disk, under
the 10 s the application's shutdown waits; by time only it reached that
deadline. A power loss or a crash of Windows costs what the last finished
sync did not cover: up to one interval (10 s) of transfer, on the slow disk
about 4 s of flushing (some 800 MiB), before the first sync is measured up to
the 1 GiB probe, plus what was written while a sync ran.

**The flush beside the writer: tried, measured, removed** (RC2 issue 11).
A durable sync runs on the disk writer's one thread, so every write queued
behind it waits until the device has drained its cache: on the slow disk,
gaps of 6.8–9.6 s with nothing committed at 4 GiB. 608ebee handed each sync
to a thread of its own, flushing on a clone of the writer's handle while the
writer went on with the writes behind it. On Windows that gained nothing:
with 512 MiB cached, a sync and 32 writes of 64 KiB made meanwhile, no write
was acknowledged before the flush returned, beside the writer or on its
thread, on the NVMe drive (flush 0.21–0.23 s) or on the 5,400 rpm disk
(4.0–5.4 s: beside 5.38 and 3.97 s, inline 4.16 and 4.01 s;
`tests/i11/one-stopfix-flush-hdd-full.log`). The clone is the same file
object, opened for synchronous I/O, and the documentation says all I/O on
such a file object is serialized across threads (`ZwCreateFile`): the
writes waited in the kernel instead of in the writer's queue. And it hurt:
a write waiting behind the flush was timed as a slow write, so Volt Boost
read the window as disk-bound, and the cdn1g scenario ran at 9–10
connections instead of 17–18 (`issue11/fin2-*`, `tests/i11-fin2-*.log`).
So it was removed: the flush runs on the writer's thread again, with no
knob to move it. A second handle of its own would need write access the
writer's sharing refuses (C1), and measured before (`PERFORMANCE.md`,
Advanced C) it made writes 26–159 % slower.

What recording cost over the whole 48 MiB download, measured at the old
cadence (every 2 s or 64 MiB): 5 durable checkpoints either way; 28 journal
saves (none without the journal); 64 ms spent recording in all (30 ms
without), off the workers' path. At 10 s by time the 6 s download takes only
its start and final checkpoints; not re-measured.

A pause, and the application's shutdown, which is a pause given 10 s
before the job is aborted, still end with a final sync of what Windows has
not yet written back: with the flush budget about 4 s of it by the last
measured rate, plus what was written since the last checkpoint was asked
for (5.2–6.7 s for a stop before the first measurement on a 5,400 rpm
disk, above). A job aborted at that deadline still resumes from its journal, unless
Windows starts again first: then from its last periodic manifest.

The Preview of a download in progress reads the journal too (`PREVIEW.md`).

FTP downloads keep their own checkpoint (a flush and `sync_data` every
`checkpoint_interval`, 10 s, or sooner by the flush budget as above, and
when the transfer ends, is paused or stopped (not a cancel whose files are
deleted, below), stalls, or its data connection fails; a split download's
sessions on every exit of a segment but that cancel)
and have no journal, so a crash of VoltGet alone during one costs up to
what a crash of Windows does. A dropped data connection costs
nothing: the retry resumes from what was read before it. A single stream
cannot be resumed at all.

## Pause, cancel, remove

* Pause keeps the part file and manifest, after a durable checkpoint.
* Cancel deletes them, and makes nothing durable first (RC2 issue 11 stop
  latency): no final checkpoint, no sync of the part file, which is let go
  unsynced (`SessionHandle::cancel_discard`). On a 5,400 rpm disk that
  final sync was most of a cancel's 11 s. A periodic checkpoint already
  running is still waited for. Only a stop whose files are deleted next
  goes this way: Cancel, Cancel All, Remove or Delete of an unfinished
  download, and a cancel that lands while the download starts. A Pause, a
  shutdown, a queue stopped, a removal that keeps the data (Undo) and an
  error all keep the final checkpoint. A cancel already under way outranks
  a pause or a removal for Undo that comes after it: the download ends
  cancelled, its files deleted. A download already complete when
  the cancel lands is finished, synced, as before.

### Resuming: when the partial file is reused

Every Resume starts a new session, which asks the server again and compares
what it says with what the manifest recorded before a single committed
range is reused:

| The server shows | Resume |
|---|---|
| The same size and the same strong `ETag` | Reuses the partial file (the ranges the manifest lists, the rest fetched with `If-Range`) once two 64 KiB windows of the committed ranges are found unchanged on disk (ENG-062: a sync tool or another program may have written over the part since); a difference starts over, "could not tell" resumes (`tests/resume_check.rs`) |
| The same size and the same `Last-Modified` or weak `ETag` | Reuses it **once the bytes on disk are shown to be the bytes the server serves now**: up to four 64 KiB windows of the committed ranges, at a random offset, fetched and compared byte for byte (`weak_resume_proof`, the fingerprint mirrors are judged by). Any difference starts over |
| The same size, byte ranges, and no validator at all (file hosts such as MediaFire) | Reuses it on the same condition: the sampled windows must match byte for byte. Any difference starts over |
| No byte ranges, or no length | Starts over. Said before Resume is pressed: the list shows **Paused — will restart** and Properties › Resume says why (`restarts_on_resume`) |
| A changed size or validator | Starts over; never splices two versions |

Until the reliability sprint, only a strong `ETag` counted: a server that
offers only `Last-Modified` or a weak `ETag` — many do — turned every Pause
into a restart from zero, silently. Measured by the bytes the origin sent
(`tests/resume_matrix.rs`, 16 MiB, paused at about 40 %): **17.4 MB re-sent
before, 10.8 MB after** (the remaining 9.7 MB plus what was in flight at the
pause). The same file replaced under the same date and size is caught by the
samples and downloaded afresh, exact.

Tests (`tests/resume_matrix.rs`, production checkpoint timings): strong
`ETag`, `Last-Modified` alone, weak `ETag`, a file replaced under the same
date, a changed `ETag`, no validator (resumed; and a file replaced under
the same size, started over), a server without ranges, three pauses in one download (17.9 MB
sent for a 16.8 MB file), and a pause that survives quitting and restarting
VoltGet.
* Cancel, and Remove of an unfinished download, discard the part file and the
  manifest. They never delete a file with the final name.
* Remove of a completed download never touches its file unless Delete File
  was asked for.

## Downloads from earlier builds

The oldest builds wrote in place. A manifest, a file under the final name and
no part file look the same as a download whose part file was deleted and
another file saved under its name, so that file is never taken for the
download's (A-02): it stays as it is, and the download starts over and
finishes beside it.

## What is not staged

* Torrents: libtorrent writes each file in place in the torrent's own folder and
  checks every piece against the torrent's hashes; a folder torrent is its own
  staging area. Files that are there already and are not shown to be the
  torrent's are looked into first, only reading (`torrent_job::Look`): one that
  is the torrent's file, whole, is used as it is; one the torrent may have been
  writing when it was cut off is gone on with if pieces of the torrent, or
  nothing at all, are in it; for any other the torrent's file is saved beside
  it as `name (1)`.
* A torrent fetched through a debrid service: each file is an ordinary
  download, part file and all, and is written down as the torrent's the moment
  it has its name. Only a file written down is not fetched again.
* HLS/DASH: segments are kept in a parts folder and joined into a `.tmp` file
  that is moved into place without replacing anything (`media_job.rs`).
