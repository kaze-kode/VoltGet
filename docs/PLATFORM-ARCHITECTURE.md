# The download intelligence platform — architecture

Stage B of the A+B program: the layer that remembers, organises, explains
and automates, on top of the download manager in `ARCHITECTURE.md`. Written
before any of it was built (B0), and kept to what is at HEAD since.

Everything here is local. There is no node, no account, no cloud identity
and no AI anywhere in it: every decision the platform makes is a rule a
person can read, and every number it shows was counted on this machine.

## The one job model stays

A download is one `JobRecord` in the Core (`voltget-app-api`), whatever its
route: HTTP, FTP, media, torrent, debrid. Stage B adds to that record; it
does not add a second model beside it. The desktop shell, the local API and
the command line all reach the same `VoltGetCore` methods, so a rule, a tag
or a recovery hint is the same whichever of them asked.

The transfer engine (`voltget-core`, Volt Boost) is below all of it and does
not know it exists. Nothing in this document runs per byte or per range:
rules run when a download is created, the journal is written by a task off
the transfer path, and analytics read what is already recorded.

## Identities

| Thing | Identity | Lifetime |
|---|---|---|
| Download | `DownloadId(u64)`, assigned once, never reused (the store keeps the highest ever issued) | until the user removes it; its daily totals outlive it in the analytics roll-up |
| Source | `SourceId(u32)`, its index in the download's `sources`; source 0 is the address the user gave | with the download |
| Event | `seq: u64`, one sequence for the whole journal, strictly increasing, plus its time | until retention drops it |
| Rule | `RuleId(u32)` plus `version: u32`, raised on every edit | until deleted; a download records the id *and* version that touched it |
| Tag | its normalised name (trimmed, case-folded for comparison, at most 40 characters) | as long as any download or the tag list names it |
| Saved filter | `FilterId(u32)` | until deleted |
| Provider | a stable string id (`real_debrid`, or an installed provider's own id) plus its version | while installed |

## The Vault (B1)

The Vault is not a new store; it is the job store read as a history. Each
record keeps three kinds of data, and only the first is written often:

* **Durable facts**: what was asked (the original address, name,
  destination, the request's context by reference, never its secrets in
  plaintext), what it became (final address, content type, size or
  unknown size, the file name the origin gave), when (created, first
  started, completed), what happened (a bounded state history, a bounded
  retry history, the checksum expected and the result, the scan and
  archive facets, the rules that set anything, the providers that resolved
  it, its sources), and how it is organised (queue, category, tags,
  watch).
* **Bounded summaries**: time spent active, average and peak useful speed,
  peak connections, bytes per adapter. One small set per download, written
  when a run ends.
* **Live telemetry**: speed, per-link rates, Volt Boost's state. Never
  written; `CoreEvent`s carry it to whoever is listening.

Histories are capped (the last 32 state changes, the last 16 retries): the
full story of an old download is in the journal while retention keeps it,
and its outcome in the record forever.

## Persistence (B1.1)

Decided from measurement, in `PERSISTENCE.md`. The starting point: one JSON
document (`jobs.json`), written whole to a temporary file, flushed and
renamed over the old one; read part by part so a damaged record costs only
itself (`recovery`); unknown fields from a newer build kept. New data lives
in the same document unless the measurements show it must not: the journal
is append-only and unbounded by nature, so it is **not** in the job store
(see Observability).

## Sources and mirrors (B2)

`sources: Vec<Source>` on the record. Source 0 is what the user gave; the
others are mirrors the user (or a rule, or a provider) added. A source keeps
its address, how it was added, what it was last seen to be (size, strong
validator, last-modified), when it last worked and last failed, and how
fast it was.

**Bytes from two sources are never combined unless they are known to be
the same file.** Known means one of: a trusted checksum the finished file
will be verified against; the same strong validator (an `ETag` without
`W/`) from both; or the same size *and* the same last-modified time *and*
the user's confirmation. Size alone never is.

Failover (B2.1) happens when the active source fails in a way that another
source could fix (the file is gone, the host cannot be reached, the server
keeps failing): the Core probes the mirrors in order, and resumes from one
whose identity is established; one that cannot be established is offered
as a fresh start, never silently resumed into. The download records which
source it switched to and why.

Multi-source (B2.2) — several mirrors feeding one file at once — is **not
built**. The ledger could take ranges from several origins, but the cost of
being wrong is a silently corrupt file, and nothing in the product needs the
speed yet. Multi-WAN (several local paths to one source) is a different
thing and stays where it is, in the engine.

## Rules (B3)

`IF conditions THEN actions`, deterministic, in a `RuleBook` persisted with
the store. A rule: id, version, name, enabled, priority, match mode (all or
any), conditions, actions, and whether matching it stops the rules after
it.

* **When:** once, as a download is created, before it is registered; the
  result is part of the creation. Conditions that need facts not yet known
  (a MIME type the browser did not report, a size nobody gave) do not
  match.
* **Order:** by priority (lower first), then id. For each field an action
  can set, **the first rule to set it wins**; a later rule's action on the
  same field is recorded as a conflict, not applied. A rule marked *stop*
  ends evaluation. Settings the user made in the Add dialog always win over
  any rule.
* **Safety:** actions produce a request; the request goes through the same
  validation as one the user typed. A destination from a rule is checked
  like any other (absolute, no `..`, not a device path, not the Startup
  folder, no reserved or trailing-dot name; `RULES.md`). No action can run
  a program, change a security setting or skip a scan.
* **Explanation:** the download keeps, per field, the rule id and version
  that set it. The rule tester runs the same evaluation on a sample request
  without creating anything, and shows each rule's matched conditions, its
  actions, the conflicts and the final result.

## Organisation (B5)

Tags on the record; a tag list with colours; saved filters (a named search
query); search over name, address, domain, type, state, category, tags and
dates. Duplicate detection classifies, never deletes: the same request, the
same verified content (equal SHA-256), likely the same content (same name
and size from another address), a different version (same address,
different validator or size), or an unfinished counterpart.

## Providers (B4)

The debrid seam (`voltget-debrid::DebridProvider`, capabilities read by the
UI rather than the provider's identity) becomes one kind of provider in a
registry. Every provider has a descriptor: id, version, contract version,
kind (debrid, URL resolver, metadata), capabilities, the permissions it
needs (which hosts it may reach, whether it holds a secret), health, and a
timeout.

External providers run **out of process**: an executable the user installs
and enables, started with an argument list (never a command string), with a
cleared environment, spoken to over its standard input and output in
length-bounded JSON messages, killed when it overruns its timeout. A
provider that crashes, hangs or answers nonsense fails that one resolution;
it cannot take VoltGet with it. No provider is ever loaded into VoltGet's
process, and none receives a secret it was not given for its own host. The
address an installed provider answers with is fetched with none of the
download's cookie, login, authorization or custom headers, even on the
same site, and the program and what it starts run in a job object that
ends them together (`PROVIDERS.md`).

## Observability (B6)

Three things, kept apart:

* **Live telemetry**: `CoreEvent`s, in memory, as now.
* **The event journal**: durable, bounded. A writer task receives events
  over a channel (never blocking a download) and appends JSON lines to
  daily segment files under `state/journal`. Retention by age and by total
  size, both configurable; the oldest segments go first. Events: created,
  started, paused, resumed, waiting (with its reason), retry scheduled,
  retry started, source changed, network changed, quota and schedule
  blocks, verification started and failed, completed, failed, cancelled,
  removed, scan state, extraction, rule applied, provider used. As built,
  waiting, retry started, network changed and the quota and schedule
  blocks are declared but never recorded (`OBSERVABILITY.md`). Addresses
  in the journal are redacted as log lines are (no query values, no user
  information), and no event carries a password, cookie, token or header.
* **The log**: `tracing`, as now, plus a file layer in the shell: JSON
  lines, the same redaction, rotated daily, bounded.

## Analytics (B7)

Read-only questions over the Vault and a daily roll-up (`analytics.json`:
one row per day of counts and bytes by outcome, route, category and
adapter), which outlives removed downloads and is small enough to keep for
years. Every figure answers a question someone would ask; none is computed
in a download's path.

## Recovery (B9)

A pure function from a download's state, error code, waiting reason, retry
state, sources and destination to one piece of advice: what is wrong, what
VoltGet will do by itself, and the one action that would help. It uses the
typed error codes (`ERRORS.md`), never message text.

## The local API and the command line (B10, B11)

A named pipe, `\\.\pipe\voltget-api-v1-<user SID>`, created with a security
descriptor that admits only the current user, and a random token in the
user's state folder that every request carries. JSON lines, one request
and one answer; a request is at most 1 MiB, and the client reads an answer
of at most 64 MiB. No TCP port, so nothing on the network or in a browser
can reach it. The desktop app serves it; `voltget-cli` (the CLI, installed
next to `VoltGet.exe`, not on `PATH`) is its client for `add`, `list`,
`info`, `pause`, `resume`, `retry`, `cancel`, `remove`, `queue`, `rule`,
`provider`, `stats`, `journal`, `advice` and `version`, with `--json` and
stable exit codes (`LOCAL-API.md`, `CLI.md`). The CLI's existing `get`,
`diag` and `bench` keep running the engine directly for diagnostics.

## Portability (B12, B13)

**Export**: one versioned JSON document (`voltget-export`, version 1) of
history, addresses, categories, queues, rules, schedule and tags. **Never**
a password, cookie or header value; a download that had one says so. An
address is kept as it is (without a user name or password), so a token in
its query is in the export.
**Import**: plain URL lists, and VoltGet exports, previewed before anything
is added.

**Backup**: the same envelope (`voltget-backup`, version 1) around the
whole store and the UI settings. Credentials are left out unless the user
asks; if included they stay sealed by Windows for this user on this machine
(DPAPI), are never decrypted into the file, and cannot be opened anywhere
else. **Restore** validates the document and its schema, shows what would
change, keeps a copy of the current state, and applies the backup at the
next start, so a bad backup is refused before anything is replaced.
Nothing restored starts by itself. A backup another Windows account made,
or one without an owner marker, is restored as untrusted input: rules off,
downloads marked imported, unsafe folders replaced, and this VoltGet's own
folders, proxy, scan settings, providers and secrets kept (`BACKUP.md`).

## Disclosure (B14)

Simple, Advanced and Expert are how much the UI shows, not how the product
behaves. The same Core state underneath; switching never changes a
download, a queue or a setting.

## What is not here

No remote nodes, NAS or cloud workers, no remote control, no multi-device
anything, no AI, no site grabber, no second platform. See the program's
scope limits.
