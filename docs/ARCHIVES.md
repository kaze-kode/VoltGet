# Archives

VoltGet extracts archives it has just downloaded. This is a download-manager
feature, not an archive manager: there is no browsing, no creating, no
editing, and no opening an archive that VoltGet did not fetch.

The shape of it in one line:

```text
download completes → detection → (policy) → inspect → vet → extract → place
```

Every arrow is a place VoltGet can stop, and most of them are.

---

## 1. Where the pieces are

| Layer | Crate / file | What it knows |
|---|---|---|
| Vocabulary | `voltget-archive/src/lib.rs` | `ArchiveFormat`, `ArchiveTask`, `ArchiveInfo`, `ExtractionState`, `ExtractionProgress`, `ExtractionResult`, `ArchiveError`, the `ArchiveEngine` trait |
| Detection | `voltget-archive/src/detect.rs` | Names, volume schemes, magic bytes, grouping a job's files into tasks |
| Safety | `voltget-archive/src/safety.rs` | Which entries may be written, and that what landed is where it was meant to |
| Limits | `voltget-archive/src/limits.rs` | What VoltGet will not extract unattended |
| **The 7-Zip adapter** | `voltget-archive/src/sevenzip.rs` | **Everything 7-Zip-shaped, and nothing above it does** |
| Path rules | `voltget-core/src/paths.rs` | The same rules a torrent's file list goes through |
| Lifecycle | `voltget-app-api/src/archive_job.rs` | States, staging, placement, deletion, progress weighting |
| Core | `voltget-app-api/src/lib.rs` | When it starts, which slot it takes, what a restart makes of it |
| Shell | `apps/desktop/src-tauri/src/bridge.rs` | Three commands |
| UI | `model/status.ts`, `model/columns.tsx`, `windows/OptionsPanels.tsx`, `windows/PropertiesWindow.tsx` | Rows in registries |

**Where 7-Zip stops.** Command-line switches, the shape of `-slt` output, the
progress tokens, the exit codes and the executable's location exist only
inside `sevenzip.rs`. Above it an archive has a format, entries, a state, a
percentage and a normalised error. A second engine would be a second module
in `voltget-archive` and no change anywhere else.

---

## 2. The 7-Zip integration

### Which 7-Zip

Never `PATH`. `PATH` is writable by the user's own profile and by every
installer that has ever run, so a lookup there is a lookup for whatever got
there last. `sevenzip::locate` asks four deterministic places, in order:

1. `VOLTGET_SEVENZIP` — **development builds only**, so QA can point at a
   particular copy. A release build ignores it, so nothing on the machine can
   redirect the executable VoltGet runs.
2. `7-Zip\7z.exe` beside VoltGet's own executable — the copy an installer
   places, when it does.
3. The path 7-Zip's own installer recorded in the registry:
   `HKLM\SOFTWARE\7-Zip\Path`, its 32-bit view, and `HKCU`.
4. `%ProgramFiles%\7-Zip\7z.exe`, `%ProgramFiles(x86)%`, `%ProgramW6432%`.

Whatever is found must be an **absolute path to a regular file** —
`symlink_metadata`, so a reparse point pointing at something else is refused —
and must then say what it is. VoltGet runs it once with no arguments and reads
the banner: it has to name 7-Zip and a version at or above **16.02**, which is
where the output-control switches this adapter depends on arrived. A copy that
fails any of that is reported as unavailable, with the reason, in
Options → Archives, rather than run.

**A 7-Zip the user chooses.** Options › Archives › *Choose 7-Zip…* points
VoltGet at a particular `7z.exe` (a portable copy, an unusual install). The
Core checks it before anything changes (`set_archive_engine_path`): it must be
an absolute path, named `7z.exe`, a regular file, and pass the same banner
check. Anything else is refused with the reason, and the 7-Zip in use stays in
use. A chosen one is remembered (`ArchiveSettings::custom_engine`) and used
instead of searching, in release builds too, because the user chose it. If it
later disappears, Options says so; VoltGet does not quietly search for another.
*Find automatically* goes back to the search. An extraction already running
keeps the engine it started with. A chosen copy may sit somewhere
user-writable, which the search's locations are not; it is trusted because the
user picked it, and the banner check still applies.

The console build (`7z.exe`, beside its `7z.dll`) is what VoltGet wants. The
reduced builds read fewer formats — `7za.exe` cannot read RAR at all — and
nothing notices until an extraction fails, so shipping one of those is a
packaging mistake rather than a runtime condition.

### How it is run

Through `voltget_helpers::process`, the same confined runner the media helpers
use:

* the executable is an already-verified absolute path and the arguments are an
  array handed to the OS — **there is no shell anywhere**, so a path with
  spaces, Arabic, quotes or `&` in it is just a path;
* the environment is cleared down to `SystemRoot` and a private `TEMP`, so no
  `PATH` lookup and no inherited configuration reach it;
* no console window appears;
* stdout and stderr are read concurrently with hard caps;
* the process lives in a **job object** that kills it and everything it starts
  on cancellation, timeout or drop.

`run_streaming` was added for this: 7-Zip reports progress while it works, and
a runner that only returns at the end cannot show it.

### The switches

| Switch | Why |
|---|---|
| `x` | Keep the paths inside the archive. `e` would flatten them. |
| `-o<dir>` | The destination. One argument, no space, absolute. |
| `-y` | Answer every prompt yes — with no console there is nobody to ask. |
| `-sccUTF-8` | Make the listing UTF-8, and the password read on stdin. |
| `-snl-` | Never create a symlink. |
| `-bsp1` | Progress on stdout. |
| `-bse1` | Errors on stdout too, so one stream carries the story in order. |
| `-aou` / `-aos` / `-aoa` | The conflict policy, inside staging. Staging is always empty, so the setting itself is applied when the result is moved out (below). |
| `--` | End switch parsing, so an archive called `-x` is an archive. |

Three of those are not optional, and each was established by running 7-Zip
22.01 rather than by reading about it:

* **No `-p`, ever: the password goes in on stdin.** A command line can be
  read by any other process of the same user, so `-p<password>` would hand
  the password to anything that lists processes. 7-Zip's stdin is always a
  pipe: one line with the password, or an empty line when there is none, and
  then it is closed. With no `-p`, 7-Zip asks for the password when an archive
  needs one and reads the answer from that pipe. This was checked with 7-Zip
  22.01 for a header-encrypted 7z, a 7z with only its data encrypted, a ZIP
  that asks per file, the listing as well as the extraction, and a non-ASCII
  password. An empty line makes a 7-Zip that wants a password fail as a wrong
  one, which is reported as "needs a password". It never waits on a console,
  which is why `-p` used to be passed even when empty. A closed stdin gives
  "Break signaled", not a hang, but the empty line keeps the answer one
  VoltGet already classifies. A password containing a line break cannot be
  sent as one line: the Core refuses it with a message, and the adapter
  refuses it again as a wrong password.
* **`-sccUTF-8`.** It also governs the password read on stdin: without it a
  non-ASCII password never matches. Without it too, `مجلد عربي\ملف.txt` comes back from the listing
  as `____ ____\___.txt` and an Arabic archive is unreadable.
* **`-snl-`.** A `.tar` holding a symlink to `C:\Windows\System32` otherwise
  produces a *live reparse point* inside the output folder. That was tried.

### Two passes for a compressed tar

`.tar.gz`, `.tgz`, `.tar.bz2`, `.tar.xz` are a tar inside a single-stream
compressor. The first pass leaves the `.tar`; the second extracts it and the
intermediate is removed. Both happen inside the adapter, and the Core never
learns the intermediate existed.

---

## 3. Supported formats

| Format | Extensions | Detected by | Validated |
|---|---|---|---|
| ZIP | `.zip` | `PK\x03\x04`, `PK\x05\x06`, `PK\x07\x08` | end to end, in CI |
| 7z | `.7z` | `7z\xbc\xaf\x27\x1c` | end to end, in CI |
| RAR | `.rar` | `Rar!\x1a\x07` (RAR4 and RAR5) | end to end, in CI |
| TAR | `.tar` | `ustar` at offset 257 | end to end, in CI |
| GZIP | `.gz`, `.tgz`, `.tar.gz` | `\x1f\x8b` | end to end, in CI |
| BZIP2 | `.bz2`, `.tbz`, `.tbz2`, `.tar.bz2` | `BZh` | end to end, in CI |
| XZ | `.xz`, `.txz`, `.tar.xz` | `\xfd7zXZ\x00` | end to end, in CI |

A format VoltGet does not name is not extracted, even where 7-Zip could read
it, because nothing has been tested against it.

### What "validated" means here

Three different claims get made about format support, and they are worth
keeping apart.

**Supported and tested end to end.** Every row above. A real archive of that
format is detected, inspected, extracted by real 7-Zip, and the files that
land are compared byte for byte with what went in. The fixtures for ZIP and
TAR are written byte by byte by `testing::zip` / `testing::tar`; the `.7z` and
the password-protected ones are built by 7-Zip's own `a` command; and BZIP2,
XZ and RAR are committed under `crates/voltget-archive/tests/fixtures`,
deliberately made by *other* tools — Python's libbz2 and liblzma, and WinRAR,
which is the only thing that writes a RAR at all. See that folder's
`README.md`.

**Supported through 7-Zip but not CI validated.** Two of the four multi-volume
naming schemes. `name.7z.001` (a raw split) and `name.partN.rar` are taken
through a real extraction; `name.r00` (RAR's older numbering) and
`name.zip.001` are covered by detection and grouping unit tests only, because
neither installed tool will produce one. They are believed to work, on the
grounds that the adapter hands 7-Zip only the first volume in every scheme and
7-Zip finds the rest itself — but believed is not measured.

**Unsupported.** Everything not in the table. `zstd`, `cab`, `iso`, `lzh`,
`arj` and the rest are not extracted even where the installed 7-Zip could read
them.

### Detection, in order

1. **What does the name claim?** A name with no archive extension is not an
   archive and is not read. This is the false-positive guard: a download
   manager that extracts a `.bin` because its first two bytes happen to be
   `PK` is worse than one that misses an oddly-named ZIP.
2. **What is its role in a set?** Decided by the name alone, because every RAR
   volume carries the RAR signature and the bytes cannot say which one is
   first.
3. **What is it really?** The first volume's leading bytes decide the format
   and can overrule the extension. A `.zip` that is a RAR is extracted as a
   RAR; a `.zip` that is a JPEG is not extracted at all.

### Multi-volume sets

| Scheme | First volume | The rest |
|---|---|---|
| Split | `Name.7z.001`, `Name.zip.001`, `Name.tar.001` | `.002`, `.003`, … |
| RAR (new) | `Name.part1.rar`, `Name.part01.rar` | `.part2.rar`, … |
| RAR (old) | `Name.rar` | `Name.r00`, `Name.r01`, … |
| Spanned ZIP | `Name.zip` | `Name.z01`, `Name.z02`, … |

A set is **one task**. A torrent holding `Game.part1.rar` … `Game.part6.rar`
and a `readme.nfo` produces exactly one extraction, not six, and the other
five parts grow no archive facet of their own. A set whose **first volume is
absent** produces nothing at all: an extraction that cannot start is better
than one that starts and fails halfway. A set with a *hole* in it is caught by
the engine at inspection (`ERROR = Missing volume : …` in the archive header)
and reported as `MissingVolume` with the missing file's name.

---

## 4. Policy, and what happens after a download

`Options → Archives`:

| Setting | Default | What it does |
|---|---|---|
| After downloading | **Ask** | `Off` / `Ask` / `Auto` |
| If a file already exists | **Keep both** | `Rename` / `Skip` / `Overwrite` |
| Extract at once | **1** | 1–4 |
| Delete the archive after extracting it | **off** | — |

Every default is the cautious one, and deliberately: **finishing a download
must never write, replace or delete anything the user did not ask for.**

* **Off** — detection still runs, so Properties can say what a file is and the
  user can extract it by hand later. Nothing starts on its own.
* **Ask** — the default. The row says *Archive ready*, and `Extract` is in the
  context menu, the Downloads menu and the Archive tab. There is no modal
  popup: a prompt after every archive download would be worse than a row that
  says what it found.
* **Auto** — extraction starts as soon as the download has completed
  *successfully*. Never after a failure, a cancellation or a pause.

Detection runs on **every** completed download regardless of policy, walking
the destination (a file for HTTP, a folder for a torrent or a debrid job).
That walk is bounded at 50 000 entries and 12 levels, does not follow reparse
points, and only reads the leading bytes of files whose names claim to be
archives.

---

## 5. Where the files go

Everything is written into a **staging folder** beside the archive —
`.<Name>.vgextract`, the same dot-prefixed shape the media engine's parts
folder uses — and moved into place only once it has all arrived and been
checked. So:

* a cancelled or failed extraction leaves the user's folder exactly as it was;
* a half-written tree is never mistaken for a finished one;
* the move is a rename on the same volume, not a copy.

What appears beside the archive:

| The archive holds | What appears |
|---|---|
| One file, no folders | That file, under its own name |
| Everything under one folder | That folder |
| Anything else | A folder named after the archive |

The middle row is what stops `Release/Release/Release`: an archive that
already carries its own top folder keeps it rather than being put inside
another one named the same way.

A name that is already taken is **numbered**, not replaced — `Release`,
`Release (1)`, `Release (2)` — through `voltget_core::naming::first_free`, the
same function that numbers a second download of the same name. That is the
conflict model VoltGet already had, and archives reuse it rather than
inventing a second one.

The destination is shown in Properties → Archive, with a button that opens it.

---

## 6. Security

Every archive is untrusted input, including one that arrived through a paid
Debrid account or a torrent with a thousand seeders.

### Paths

The rules are `voltget_core::paths` — the same ones a torrent's file list goes
through. What is specific to archives is *why* they must be applied here
rather than left to the engine, and the answer is that **7-Zip does not refuse
a hostile entry, it rewrites it**:

| In the archive | What 7-Zip writes |
|---|---|
| `..\..\escaped.txt` | `escaped.txt` |
| `C:\Windows\Temp\abs.txt` | `C_\Windows\Temp\abs.txt` |
| `\etc\passwd` | `etc\passwd` |
| `evil<U+202E>gpj.exe` | `evil<U+202E>gpj.exe` |

Three of those are contained, and all four are **silent**: the file on disk is
not the file the archive named, and nothing says so. The last is not contained
in the sense that matters — the override is written through intact, so
Explorer, VoltGet and every file dialog show the user `evilexe.jpg`.

So VoltGet reads the listing first and **refuses the archive whole** if any
entry is one of these, before a byte is written. Refusing rather than skipping
is the same choice the torrent code makes: a file silently missing from an
extraction is a bug report; a file silently written somewhere else, or under a
name that reads as something else, is an incident.

Refused: `..` and `.` components, absolute paths in either notation, drive
letters, UNC paths, `<>:"|?*` and control characters, Windows device names
(`CON`, `NUL`, `COM1`… with any extension), names ending in a space or a dot,
over-long names, and the deceptive characters — bidirectional overrides and
isolates (`U+202A`–`U+202E`, `U+2066`–`U+2069`), zero-width characters
(`U+200B`–`U+200F`) and the byte-order mark.

**Ordinary international names are not affected.** `الموسم 1/حلقة.mkv`,
`日本語のファイル.mkv` and `Mötley Crüe/01 – Kickstart.flac` all extract
normally; there are tests for each.

### Links

A link entry — a symlink, a reparse point, a hard link — is refused for a
different reason. Every other entry is inert once written; a link still points
somewhere. 7-Zip *will* create one: a `.tar` holding a symlink to
`C:/Windows/System32` produced a live reparse point inside the output folder
when this was tried, and a `.tar` holding a hard link produced a second name
over bytes the extraction never wrote.

The listing is read first, and any entry with a link target, an `l…` mode
string, the reparse attribute bit, or a non-empty `Hard Link` field refuses
the whole archive. What backs that up differs by kind, because the engine
treats the two differently — all of this measured against 22.01 rather than
assumed:

| | symlink | hard link |
|---|---|---|
| refused from the listing | yes | yes |
| engine switch that also blocks it | `-snl-` | **none** — `-snh-` is accepted and does nothing |
| 7-Zip refuses an escaping target itself | yes | yes (`Dangerous link path was ignored`) |
| caught after the fact | `symlink_metadata` in the walk | name count in the walk |

7-Zip's own refusal of a target that leaves the tree is its choice, not a
contract, so VoltGet does not lean on it in either case. For hard links, where
there is no switch, `verify_contained` counts the names on each extracted file
and refuses anything with more than one. A count that cannot be taken is left
alone: it is not evidence of anything, and the listing refusal is the defence
that carries the guarantee.

### After the fact

`safety::verify_contained` walks what was written before anything is moved
into place: every path must be under the staging root, and nothing under it
may be a symlink. It uses `symlink_metadata`, so a reparse point is seen
rather than followed out of the tree. An extraction that cannot be verified is
not a successful one.

### Archive bombs

Checked against the listing, before anything is written, so a refusal costs
nothing:

| Guard | Limit | Why this number |
|---|---|---|
| Total written | **64 GiB** | Large but reachable by hand; above it VoltGet stops rather than filling a disk on its own |
| File count | **200 000** | Some game and source archives hold tens of thousands; none hold hundreds of thousands, and a file-count bomb holds millions |
| Expansion ratio | **1000 : 1** | Video, audio and game archives sit between 1:1 and 1.1:1; text and logs reach 20:1; a disk image of mostly zeros reaches the low hundreds. A zip bomb is 10⁶:1 upwards |
| Ratio floor | **1 MiB** | Below this the ratio has no meaning: a 300-byte archive of a 1 MB file is an ordinary archive |
| Free space | **needed + 256 MiB** | Windows behaves badly on a full system volume |

The thresholds are deliberately far above anything legitimate rather than
close to it: a false refusal is a support ticket, and the bombs are nowhere
near the line. A free-space probe that fails reports *unknown*, not *no* —
refusing work over a failed probe is worse than trying.

**Nesting is not guarded, because it cannot happen.** A bomb like `42.zip` is
dangerous only because each layer contains more archives; its first layer
expands to a few megabytes, under every limit above. VoltGet never extracts an
extracted archive, so there is no second layer to reach. That is a property of
the design rather than a check, which is why it cannot be got around by tuning
a number.

### Passwords

* Held in one live-only map in the Core, keyed by download, and removed the
  moment an attempt ends.
* Not in any job record, settings blob, event, log line or snapshot. There are
  tests that read the job store back and a snapshot back and assert the
  password is not in either.
* `ExtractionRequest` and `archive_job::Run` have hand-written `Debug`
  implementations that print `<supplied>`, so a password cannot reach a panic
  message or a diagnostic dump.
* There is **no command that returns one**. The renderer's password field is
  cleared on every attempt.
* **Never on a command line.** It reaches 7-Zip on its stdin (see *The
  switches*), through `voltget_helpers::process::StdinSecret`. That wrapper's
  `Debug` prints `<redacted>`, and it overwrites its bytes when dropped. So
  the password is in no process's arguments, and a listing of processes shows
  nothing of it.
* A wrong password is `WrongPassword`, never `Corrupt` — 7-Zip says
  `Wrong password?` for both the header case and the data case, and the
  adapter tells the two apart by whether a password was supplied.

---

## 7. States and restart

```text
Pending ─┬─► Inspecting ──► Extracting ──► Complete
         │        │              │
         │        ▼              ▼
         │   WaitingForPassword  Cancelling ──► Cancelled
         │        │              │
         └────────┴──────────────┴──────────► Failed
                                  │
                                  └──(VoltGet closed)──► Interrupted
```

* **`Pending`** — detected. Nothing read, nothing written.
* **`WaitingForPassword`** — a question, not a failure. The user answers it in
  Properties → Archive.
* **`Interrupted`** — what a restart finds when VoltGet was closed
  mid-extraction. Not complete, not failed. Nothing of it reached the user's
  folder, so there is nothing to undo.

**A restart never resumes an extraction by itself.** Starting a
possibly-destructive operation unasked, on every launch, is how a crash
becomes a loop. The job says *Extraction interrupted* and offers to try again.

A completed extraction survives a restart and is **not run a second time**:
the task's `done` flag and its output folder are in the job store, and
`start_extraction` refuses a job with nothing left to do.

**Moved, but not yet recorded (MP3 Phase L, IR-5).** The move into the
user's folder is one rename to a name that was free, and that name is saved
in the job store (`TaskRecord::placing`) just before the rename. A process
ended between the rename and the record (a crash, a power cut, a shutdown
that stops the extraction) is recognised at the next start: if that name
exists the rename happened, all of it, so the task is done with that
output, and when nothing else is left the extraction is *complete*, and
what came out is scanned. Asking again extracts nothing, so there is no
`Release (1)` beside the first copy. If the name does not exist, the
rename never happened and the extraction is simply interrupted. Nothing is
deleted by this, and the archive is kept even when the settings delete it
after extracting: a restart that had to work out what happened keeps what
it is unsure about. A merge into a folder that already existed (Skip or
Overwrite) records no name, because the folder's existence proves nothing;
running it again merges again under the same policy. Tests:
`archive_job` unit test `a_restart_counts_a_move_that_happened_and_only_that`,
`tests/scan.rs`
`an_extraction_cut_off_after_moving_its_files_is_complete_and_never_copied_twice`.

Shutdown ends running extractions rather than waiting for them: nothing of one
has reached the user's folder yet, so there is nothing to lose, and a 7-Zip
still writing after VoltGet has gone would be worse. The staging folder is
left behind and is cleaned up when the extraction is started again.

**Abandoned staging folders.** A shutdown, a crash or a killed process leaves
`.Name.vgextract` beside the archive. The next extraction of that archive
removes it before it makes its own (`archive_job::reclaim_orphans`, called
from `run`). Until MP3 Phase L this was only claimed: the next attempt took
`.Name (1).vgextract` and the old folder stayed in the user's folder for
good. What is removed is narrow: only a real folder (never a link or
junction) named exactly `.Name.vgextract` or `.Name (N).vgextract` for that
archive's own name, and never one an extraction in this process is writing
(a process-wide register of live staging folders, consulted under the same
lock that creates and registers a new one, so two archives with the same
name in one folder cannot remove each other's). The malware scan's identity
of a torrent's folder leaves these folders out too (`scan_job::Exclusions`),
so a folder being extracted into, or left by an ended run, is not a change
to what was scanned. An archive that is never extracted again keeps its
abandoned folder until a start-up sweep is added (not done yet).

---

## 8. Queueing and progress

Extractions queue against **their own limit**, never the download dispatcher's.
One contends for the disk, the other for the line, and an extraction must not
occupy a slot a download could use. There is a test for exactly that: a
download starts normally while an extraction is running.

The default is **one at a time**, and the ceiling is four. Two 7-Zip processes
reading and writing the same disk finish later than the same two run in order;
the setting exists for a machine where that is not true.

Several archives in one download run **one after another as one job**.
Progress is weighted by what each will write, once each has been read;
until then they weigh the same, because guessing would make the bar jump
backwards the moment the real number arrived.

**The two progresses never meet.** A download's own `downloaded_bytes`,
`total_bytes` and `state` do not move once it has completed — a test asserts
this on every frame while an extraction runs. Extraction has its own
`permille`, its own bar (chevrons, accent colour, labelled *Extracting*) and
its own status. Nothing anywhere adds them.

---

## 9. Torrent and Debrid

Neither has any archive-specific code, and that is the point.

```text
HTTP / Torrent / Debrid  →  completed local files  →  detection  →  extraction
```

`archive_job::completed_files` walks the download's destination rather than
reconstructing each protocol's layout: an HTTP download's destination is a
file, a torrent's and a debrid torrent's is the folder its files went into,
and a walk is the same answer for all three without any of them having to say
so.

For a torrent, the interesting case is a release split across volumes, and the
answer is the grouping in §3: `Game.part1.rar` … `Game.part6.rar` plus a
`readme.nfo` and an `extras/cover.jpg` is one extraction task whose first
volume is `Game.part1.rar`.

Torrent networking and peer behaviour are untouched by this phase.

---

## 10. Tests

| Suite | Count | What it covers |
|---|---|---|
| `voltget-core` (`paths`) | 8 | The path rules, including entry-shaped strings and containment |
| `voltget-core` (`naming`) | 13 | Sanitising, percent-decoding, deceptive characters, device names |
| `voltget-archive` unit | 25 | Detection, volume schemes, signatures, set membership, safety, limits, listing parsing, error mapping, progress parsing, the search order |
| `voltget-archive` integration | 13 | **Real 7-Zip, real archives** |
| `voltget-app-api` unit | 9 | Progress weighting, recovery, placement, the walk, grouping |
| `voltget-app-api` integration | 23 | The whole lifecycle against a scripted engine |
| Frontend | 14 | The settings page, the row, the bar, the tab |

The integration tests in `voltget-archive` build their fixtures three ways:
plain ZIPs and TARs are written byte by byte by `testing::zip` / `testing::tar`
— which is how a ZIP whose entry is called `..\..\escaped.txt` exists at all,
since no ordinary tool will make one — and anything needing a compressor or a
password is made by running 7-Zip's own `a` command, which VoltGet itself
never does. The third way is `tests/fixtures/`, committed: BZIP2 and XZ from
Python's libbz2 and liblzma, and a RAR and a three-volume RAR set from WinRAR,
because 7-Zip cannot write one and because a test that reads another tool's
output proves more than one that reads its own. They skip with a printed
reason where there is no 7-Zip; the unit tests, which parse captured output,
run everywhere. A skip is not proof: a run that must exercise the real
integration sets `VOLTGET_REQUIRE_SEVENZIP=1`, and then a missing 7-Zip fails
these tests (and the Core's chosen-7-Zip test) instead of passing them
unexercised. On the closure machine they ran against 7-Zip 22.01 with the
flag set.

The Core's tests drive a scripted engine rather than 7-Zip, deliberately: what
is under test there is *when* extraction starts and *what a restart makes of
it*, and none of that should depend on a process being installed or take
seconds to find out.

---

## 11. Known limitations

* **RAR is read-only.** 7-Zip reads RAR but cannot write one, so VoltGet
  cannot produce a RAR and the automated suite cannot build a fixture on the
  fly. A small RAR and a three-volume set made with WinRAR are committed under
  `tests/fixtures` instead, and both are taken through a real extraction in
  CI. What remains untested automatically is the `.r00` scheme, which no tool
  on the build machine will produce.
* **A pre-POSIX (v7) tar has no `ustar` marker** at offset 257 and is not
  recognised. Every tar written since 1988 has one.
* **`zstd`, `cab`, `iso`, `lzh`, `arj` and the rest are not handled**, even
  where the installed 7-Zip could read them. Adding one is a row in
  `detect::EXTENSIONS` and `detect::SIGNATURES` plus a test.
* **7-Zip is not bundled, and is a prerequisite.** VoltGet uses an installed
  one. On a machine without it the application still starts, Options says
  `7-Zip was not found` rather than a version, a finished download is still
  recognised as an archive, and asking to extract one fails as
  `archive.fault.unavailable` — a written sentence, never a raw spawn error.
  Nothing is spawned and nothing waits: availability is settled once at
  startup, so the failure is immediate. The downloaded archive is left exactly
  as it was, with no staging folder beside it. A build that ships its own copy
  would place it beside the executable, where `locate` already looks; that is
  a packaging decision, not a code one, and has not been made.
* **The approved-build model is not applied to 7-Zip.** FFmpeg and yt-dlp are
  pinned by SHA-256 because VoltGet downloads them into a user-writable cache;
  7-Zip comes from a location the OS protects, and is accepted on its reported
  version instead.
* **bzip2 does not record what it expands to.** Its listing carries no size,
  so an archive's "extracts to" is unknown until the extraction has run, and
  the row omits the figure rather than showing `0 B`. Nothing can
  therefore be checked for a `.bz2` before it starts; the expansion-ratio,
  file-count, total-size and free-space guards act while the files are
  written, as they do for every format (what an archive says of itself is not
  relied on), and the size is filled in from what the engine counted once it
  is done. xz and every other
  supported format do record it.
* **Cancelling races a fast extraction.** A small archive can finish in the
  moment between Stop being pressed and the flag being read. The work is then
  done and the files are in place, so the state says `Complete` rather than
  `Cancelled` — a cancel that arrived too late does not undo what already
  happened, and does not rewrite the reason an extraction failed either. What
  it cannot do is un-extract; a folder the user did not want is theirs to
  delete.
* **No per-entry conflict prompt.** 7-Zip cannot be asked per entry without a
  console prompt, and a modal per file would be unusable. The setting decides
  instead, when the result is moved out of staging (`place`): **Keep both**
  numbers the new file or folder; **Skip** keeps what is there and adds what
  is new; **Overwrite** replaces files and merges into an existing folder. A
  file never replaces a folder, and nothing is written through a link or
  junction found in the user's folder. (Before, staging being empty meant the
  setting never met a conflict and everything was kept both ways.)
* **Nothing is extracted recursively.** An archive inside an archive comes out
  as an archive. This is deliberate — see §6.

---

## 12. Manual QA

`docs/ARCHIVE-QA.md` is not a separate document; the pass is recorded in the
phase report. What it covered, and the trap worth knowing:

**A running VoltGet cannot reach `127.0.0.1`.** Every socket is bound to a real
adapter, so a loopback stand-in fails with `os error 10049`. Driving the real
app against real downloads needs a server on the machine's own LAN address.
The automated tests are unaffected — they use `InterfaceSource::Fixed` with a
127.0.0.1 adapter.

**Three bugs came out of that pass, and none of them could have come from
anywhere else:**

1. A multi-volume set is several downloads, and the one holding the archive
   finishes first. Extraction started against files the others were still
   writing. See §3 and the `volumes_settled` check.
2. A cancel that arrived after a fast extraction had already finished
   overwrote `Complete` with `Cancelled`, while the extracted files sat in
   the folder.
3. `7-Zip` read as `Zip-7` in Arabic and Persian: a name beginning with a
   digit is reordered by the bidi algorithm inside an RTL sentence. The
   strings that carry it now isolate it with U+2066/U+2069.

### The closure pass

A second by-hand pass, after the phase was closed, found a fourth — and it
is the same shape as the first, which is worth noticing.

4. **A volume that has not been added yet is not a missing one.** The first
   pass added six `.partN.rar` downloads and let them finish; this one added
   all six at once and let them race. Part one finished while parts three to
   six had no job yet, `volumes_settled` had nothing to wait for, and 7-Zip
   was pointed at a set of two. It failed with `Missing volume`, correctly,
   and then stayed failed.

   Waiting longer cannot fix it: nothing in the names says how many parts a
   set has. So the verdict is revisited instead — a set that failed for a
   missing volume returns to the queue the moment that file is on disk, and
   the trigger already exists, because the missing part is itself a download
   and every completion pumps the queue.

Both bugs are the same lesson twice: **a multi-volume set is the one case
where a download's own completion is not the event that matters**, and only
a real run with real timing produces the ordering that shows it.

What else the pass exercised, all of it in the running app: a segmented
download over two interfaces; a plain archive; the set above; a password
asked for, refused and accepted; a cancel; a magnet and its two files; a
hoster link and a magnet through the debrid stand-in; dark mode; Arabic
right-to-left; Properties showing each download the facets it actually has;
and a job interrupted mid-transfer by killing the process.
