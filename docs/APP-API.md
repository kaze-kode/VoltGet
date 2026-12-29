# The UI-facing Core API — contract v1

`voltget-app-api` is the only surface a desktop shell may use. Tauri, Electron,
the CLI and the test harness all enter here and nowhere else.

```
  shell  ─►  VoltGetCore (voltget-app-api)  ─►  voltget-core engine
```

## What "frozen" means

Frozen is about *shape*, not about never growing:

* **Additive changes are free.** New commands, new optional fields, new event
  variants — a shell built against v1 keeps working.
* **Renaming or removing a field, or changing its meaning, is a version bump.**
  `CONTRACT_VERSION` moves, and the persisted job store refuses to load a file
  written by a newer contract rather than guessing at fields it does not know.
* **Engine internals are never in the contract.** `ChunkLedger`, `LinkState`,
  `ResumeManifest` and friends do not derive `Serialize` for the UI's benefit.
  The DTOs in `dto.rs` are a deliberate translation layer, so the scheduler can
  be rewritten without touching a line of React.

## The commands

| Command | Meaning |
| --- | --- |
| `create_download(CreateDownloadRequest) -> DownloadId` | Register, and start unless `start_immediately` is false |
| `start_download(id)` | Begin, or restart a failed download |
| `pause(id)` | Stop transferring, keep the partial file and resume state |
| `resume(id)` | Fresh attempt against the persisted manifest |
| `cancel(id)` | Abandon; partial data and resume state discarded. Refused for a completed download |
| `remove(id, delete_file)` | Forget the record. Without `delete_file` a completed file and a torrent's content (finished or not) are never touched; only an unfinished download's own partial data is discarded. With it, exactly the paths the job owns are deleted |
| `list_downloads() -> Vec<DownloadSummary>` | List view |
| `get_download(id) -> Option<DownloadDetails>` | Details pane |
| `set_global_limit(Option<u64>)` | Bytes/sec across everything downloaded |
| `set_global_upload_limit(Option<u64>)` | Bytes/sec across everything uploaded: what a torrent gives back to its peers |
| `set_download_limit(id, Option<u64>)` | Bytes/sec for one download, a hard cap; reported back as `DownloadSummary.limit_bps` and announced with `configuration_changed` |
| `set_download_priority(id, Priority)` | High, Normal or Low: start order and contended share |
| `set_torrent_files(id, Vec<usize>)` | Which files of a torrent to download; takes effect at once and is remembered |
| `connect_debrid(provider, token) -> DebridAccount` | Validate a token with the service, then seal and keep it. Nothing is stored if it is refused |
| `verify_debrid() -> DebridAccount` | Ask the service who the stored token belongs to |
| `disconnect_debrid()` | Forget the account and its token. Files already downloaded are untouched |
| `set_debrid_enabled(bool)` | Whether the account may be used for downloads. Connecting alone never is |
| `debrid_supports(url) -> bool` | Whether the account covers this link's host, from the cached list; never waits on the network |
| `start_extraction(id, Option<String>)` | Extract what a completed download holds, or try again. The password is used for one attempt and kept nowhere |
| `cancel_extraction(id)` | Stop an extraction. The download and its files are untouched |
| `set_archive_settings(ArchiveSettings)` | Policy, conflict rule, concurrency, delete-after. The engine's own path and version are found by the Core and ignored here |
| `set_interface_policy(InterfacePolicy)` | Default adapter selection. Core only: superseded by the metered-network policy, not reachable from the desktop shell |
| `list_interfaces() -> Vec<InterfaceStatus>` | Adapters, with a reason when unusable |
| `subscribe_events() -> Receiver<CoreEvent>` | Live updates |
| `snapshot() -> CoreSnapshot` | The authority; resynchronise against this |
| `shutdown()` | Pause everything and flush state |

## The events

A torrent is created through `create_download` like anything else, with
`CreateDownloadRequest.torrent` set and a magnet link as the URL; see
`docs/TORRENT.md`.

A debrid-assisted download is created the same way as any other, with
`DownloadPolicy.route` saying which way it should reach its source. Nothing
else about the request changes: the route is resolved when the download
starts, and what comes out is an ordinary download. See `docs/DEBRID.md`.

Extraction is a second operation on a download that has already finished,
not a kind of download and not a download state. A completed job grows an
`archive` facet beside `torrent` and `debrid`, with its own state and its own
progress; the download's own `state`, `downloaded_bytes` and `total_bytes` do
not move again. See `docs/ARCHIVES.md`.

An archive password is the second value this API takes and never returns. It
lives in one live-only map for the length of one attempt.

The token is the one value this API takes and never returns. It has no
getter, appears in no DTO, and is sealed with the OS secret store before it
reaches the job store — the same treatment as the proxy password.

`download_created`, `download_state_changed`, `download_progress`,
`download_completed`, `download_failed`, `download_removed`,
`configuration_changed`. Per-adapter load is part of each download's progress
(`per_interface`); there is no separate adapter event.

Progress is emitted on a cadence (default 250 ms), never per chunk. A subscriber
that falls behind is told it lagged rather than handed stale data; the correct
response is `snapshot()`.

## Rules the boundary enforces

1. **The Core owns state.** Job records, their lifecycle and their persistence
   live in the Core. A shell keeping its own copy is keeping a *cache*. After a
   relaunch the UI is rebuilt from `snapshot()`, not from renderer storage.
2. **The shell's input is untrusted.** Scheme is restricted to `http`/`https` at
   the Rust boundary, and file names are reduced to exactly one path component —
   separators mapped out, `.`/`..` rejected, DOS device names prefixed, trailing
   dots and spaces removed before Windows removes them silently. A frontend
   cannot name a path outside the directory the user chose.
3. **One cancellation mechanism.** Pause and cancel both stop the session the
   same way, so a worker from a superseded attempt still cannot commit. They
   differ only in what happens to the partial file afterwards.
4. **Honest reporting passes straight through.** `multi_link_active` is true only
   when more than one adapter committed bytes in the interval;
   `segmentation_note` carries the engine's own sentence for why a download
   could not be split. The UI shows those strings; it does not invent them.
5. **A store the Core cannot fully read never stops it starting.** The job
   store is read as JSON and then part by part (`recovery.rs`): each download
   on its own, repairing a field only where that is safe (an unknown `state`
   reads as `paused`) and dropping an unreadable optional field; a download
   that still cannot be read is set aside, never taken down with the rest.
   Settings, queues, the schedule and categories are read field by field onto
   their defaults. A store written by a newer contract is read as far as this
   build understands it rather than refused, and what it does not understand
   — top-level sections, settings and download fields a later build added —
   is written back unchanged when this build saves, so going back to the
   newer build finds them again. Fields in a store *older* than this build's
   contract that it does not read were removed on purpose and are let go. Whenever anything was repaired,
   set aside or not understood, the file as it was is copied to
   `voltget-jobs.json.<reason>-<time>.bak` first, the store is saved once in
   this build's form, ids already used are never reissued, and
   `store_recovery()` reports it (the main window says so once). A resume
   manifest that cannot be read is discarded and that download starts over;
   an unreadable browser pairing list is kept aside and browsers pair again.
6. **No desktop dependencies.** This crate compiles and tests with no windowing,
   tray or IPC library present. If it ever needs one, the boundary has moved to
   the wrong place.

## Where the adapter list comes from

`CoreConfig::interfaces` is either `System { refresh }` (enumerate the machine's
adapters on a TTL) or `Fixed(Vec<NetInterface>)`. `Fixed` is what makes the Core
testable without depending on the machine's network, and is also how a headless
deployment pins the adapters it is allowed to use.

## Evidence status

| Item | Status |
| --- | --- |
| DTO contract v1 (`dto.rs`) | IMPLEMENTED + UNIT TESTED |
| `VoltGetCore` lifecycle, events, persistence | IMPLEMENTED + UNIT TESTED |
| Complete download through the public API, hash-verified | IMPLEMENTED + LIVE TESTED (in-process origin) |
| Pause → checkpoint → resume → hash-identical result | IMPLEMENTED + LIVE TESTED |
| Crash recovery (active job returns as Paused) | IMPLEMENTED + LIVE TESTED |
| Frontend input rejection at the Rust boundary | IMPLEMENTED + UNIT TESTED |
| Concurrent job-store writes | IMPLEMENTED + LIVE TESTED (regression test) |
| **Tauri 2 shell** | **NOT YET TESTED** — toolchain now available |

## Windows build toolchain

Tauri 2 on Windows requires MSVC: `wry` and `webview2-com` link against the
Windows SDK, and the `*-pc-windows-gnu` target cannot build them. The Core
itself is toolchain-agnostic and has been verified under both.

Verified on this machine:

```
rustc -vV    host: x86_64-pc-windows-msvc   (rustc 1.98.1)
cargo -V     cargo 1.98.1

vswhere -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64
  C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools   (18.10.1)

cl.exe    ...\BuildTools\VC\Tools\MSVC\14.51.36231\bin\Hostx64\x64\cl.exe
          Microsoft (R) C/C++ Optimizing Compiler Version 19.51.36257 for x64
link.exe  ...\BuildTools\VC\Tools\MSVC\14.51.36231\bin\Hostx64\x64\link.exe
          Microsoft (R) Incremental Linker Version 14.51.36257.0
rc.exe    C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\rc.exe

Windows SDK   10.0.26100.0
WebView2      runtime present (152.0.4191.66)
```

`cargo` links without a Developer Command Prompt — rustc locates the Microsoft
linker itself. A plain shell may still have no `cl`/`link`/`rc` on `PATH`; when
a tool needs them (resource compilation, a C dependency), enter the developer
environment through `VsDevCmd.bat`, located via `vswhere` rather than a
hardcoded path.

Beware: on a `PATH` that includes GNU coreutils (Git Bash), `link` resolves to
coreutils' `link` rather than MSVC's. That produced `link: extra operand ...`
when this was first attempted. The MSVC linker must be the one actually used.

### Toolchain parity

The Core is green on both hosts, so neither is load-bearing for correctness:

| | `x86_64-pc-windows-gnu` | `x86_64-pc-windows-msvc` |
| --- | --- | --- |
| `cargo test --workspace` | 213 passed, 0 failed, 1 ignored | 213 passed, 0 failed, 1 ignored |
| `cargo clippy --all-targets -- -D warnings` | clean | clean |

No MSVC-only failure appeared. Until a Tauri shell has actually been compiled
and run against this API, it is not to be described as working.
