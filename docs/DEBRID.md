# Debrid in VoltGet

A debrid account is a paid service that turns a link VoltGet cannot use — a
one-hoster page, a magnet — into plain HTTP links it can. So debrid is not a
protocol and not a mode: it is a **route**, and the download at the end of it
is an ordinary VoltGet download with the same queue, destination, speed
limits, resume, persistence and notifications as everything else.

```text
  a link ──► route_for ─┬─► Native ──► the engine, straight to the source
                        └─► Debrid ──► provider.unrestrict ──► the engine

  a magnet ─► Debrid ──► provider fetches it ──► links ──► the engine
```

## The provider layer

`crates/voltget-debrid`. Provider-neutral, with Real-Debrid as the first
implementation.

Everything a service calls its own stops at that crate's boundary: its JSON,
its numeric file ids, its `status` words, its error slugs are private to
`realdebrid.rs`. What leaves is `Account`, `DirectLink`, `RemoteTorrent` and
`RemotePhase` — words VoltGet already has. A second provider is a second
file, not a second pass through the Core, and nothing above the trait may
branch on `ProviderId`.

The crate opens no sockets. The Core passes an `HttpTransport`, so the
product's proxy, TLS, adapter policy and timeouts apply unchanged and a test
can answer from a table.

### Why Real-Debrid first

It is the service with a documented public REST API that covers everything
this phase needs — accounts, the hoster list, link unrestriction, magnets,
`.torrent` upload, remote file selection — with a stable token scheme and no
browser step. Every call is from that published API. Nothing scrapes a page,
drives the website, reads a browser cookie, or uses an endpoint the service
does not document.

### What a provider can do is declared, not assumed

`Capabilities` — unrestrict links, torrents, cached lookup, file selection,
host list — is what the UI reads. Real-Debrid withdrew its
instant-availability endpoint, so `cached_lookup` is **false** and
`cached()` returns `Unsupported` rather than guessing or calling something
undocumented. VoltGet learns a torrent was cached by watching it become ready
without ever being seen fetching, which is an observation rather than a claim.

## Credentials

The token is handled exactly as the proxy password is: sealed with Windows
DPAPI (`voltget-app-api/src/secret.rs`) for this Windows account, written to
the job store as ciphertext under `debrid_secret`, and read only to build a
provider.

It is **not** in `GlobalSettings`, not in a snapshot, not in an event, not in
a job record and not in a log line. There is no command that returns one. A
token that cannot be unsealed on this account means the settings load as *not
connected*, because offering a Verify button that can only fail is worse than
saying so.

A `.torrent` job that goes through the account stores the provider's task id,
which is not a secret and is useless without the account. It never stores a
token.

## Routing

`DownloadPolicy.route` is `Auto`, `Native` or `Debrid`, per download,
persisted, and resolved when the download **starts** rather than when it is
created — the account can be connected, turned on or disconnected in between,
and what the user sees must be what happens.

| Route | What it does |
| --- | --- |
| `Auto` (default) | The account when it is on **and** serves this host; direct otherwise |
| `Native` | Direct, whatever is configured. The provider is not called at all |
| `Debrid` | Through the account, or a failure that says why |

Two things have to be true before Auto ever spends the account: a token is
connected, and the user has turned it on. Connecting alone changes nothing.

**Auto going direct is the policy, not a fallback.** A host the account does
not serve was never going to go through it; the job records
`DebridNote::HostNotSupported` and downloads normally. When the provider *was*
asked and could not help, Auto still goes direct and records
`ResolutionFailed`, because the source is a link VoltGet can fetch itself and
failing would be worse.

**An explicit choice is honoured or refused, never swapped.** `Debrid` on a
host the account does not serve fails with `Unsupported` — not retryable,
because retrying the same thing cannot help. This matters most for magnets and
`.torrent` files, where native and debrid have materially different networking
and privacy behaviour: VoltGet will not quietly put a user in a swarm they did
not ask to join, and it will not quietly send a magnet to a paid account
either. **Auto never routes a torrent through the account**; the user asks for
that by name.

### The hoster list

Fetched once and kept for six hours (`voltget_debrid::hosts`). Two
consequences, both deliberate:

* **A stale list is still used.** When a refresh fails the previous answer
  goes on being used. A list a day old is a far better guide than none, and
  being wrong costs one download the native path.
* **No list means no routing.** An empty cache matches nothing, so Auto
  quietly stays native until the list arrives. Guessing would spend the
  account on a call that was going to fail.

The list belongs in the Core. A hard-coded list of hosters in React would be
wrong the week after it was written. The Add window asks `debrid_supports`,
which answers from the cache and never touches the network.

## A direct link

`spawn_session` asks the provider, uses the returned URL for the engine
request, and takes the provider's file name when the user has not named one —
a hoster URL usually says nothing useful about the file.

The generated link is a secret **and** a perishable one. It is never
persisted, never reported as `final_url` (Properties shows the source the user
gave us and the hoster name instead), and fetched fresh on every start. The
job's own `url` stays what the user typed.

**Resuming across fresh links.** The engine's resume file used to record the
URL it downloaded from, and matched on it. For a debrid download that is the
signed link: it was written to disk next to the partial file, and since every
start gets a new one, a paused or interrupted download started again from
zero. Debrid downloads now pass a resume key (`DownloadRequest::resume_key`):
`debrid:<the link the user gave>` for a direct link, and
`debrid-torrent:<info hash>:<file path>` for each file of a debrid torrent.
The resume file is matched on the key, records the key in place of the URL,
and records no final URL. The file's own identity (size and validator) is
still checked before a byte is reused. So a download resumes across fresh
links, and no signed link reaches the disk.

**A link that runs out.** A 401, 403, 404 or 410 from the hoster, whether at
the first request or mid-transfer, is a link that has run out, not a failed
download. It goes back for a fresh link at once (a retry with a zero wait,
counted like any retry). It resumes from what is on disk, and the download
notes that its link was renewed. A torrent's files do the same inside the
job: one fresh link per file, then the failure is real.

## A debrid torrent

One torrent is one job, as a native torrent is one job. VoltGet has no
parent-and-children model for downloads and this phase was not the place to
invent one: the queue, the scheduler, the speed limits and the table all work
in rows.

```text
  submit ─► (metadata) ─► choose files ─► the provider fetches it
                                                 │
       ┌──── links, one per chosen file ◄────────┘
       ▼
  the Core's own engine, one file at a time, into the torrent's folder
```

Each file is downloaded by `DownloadSession` — the same segmented, resumable,
rate-limited engine every download uses. Progress is the bytes of the chosen
files; the job is complete when all of them are.

* **The remote task id is written to disk before the first poll**, and the
  job waits for the write. A VoltGet that stops a second later comes back to
  the task it made instead of submitting a second one. There is a restart
  test for exactly this.
* **Submitting is safe to repeat.** A submission is sent once and never
  retried by the provider layer: if its answer is lost (a timeout, a gateway
  error, VoltGet closing), the service may still have made the task. Before
  any submission the job asks the account for a task with the same info hash
  that has not failed (`find_torrent`, the account's 100 most recent) and
  adopts it. Not being able to ask is a reason to wait and retry, never to
  risk a second task.
* **Polling is bounded**: never faster than the provider's own floor (3 s),
  slower as a task drags on, capped at 12 s, and interruptible.
* **A provider having a bad moment is waited out.** Up to five failed polls
  in a row, each already retried by the provider layer, are waited out before
  the job fails. A task can take hours, and a minute of 503s should not end
  it.
* **A task that never moves stops being waited for.** If the phase, the
  progress and the size all stay the same for three hours
  (`CoreConfig::debrid_stall`), the job fails with "no progress". That is not
  retried by itself, because a dead torrent stays dead. The task id is kept,
  so Retry waits on the same task again.
* **A task the provider no longer has** (deleted on the website, expired)
  answers 404. That is `RemoteGone`: the job forgets the id and, since
  submitting again can work, retries, which finds or submits a task afresh.
  A task the provider gave up on (`dead`, `virus`, `magnet_error`) is
  forgotten too, so a Retry submits it again rather than asking about a
  failed task.
* **Where the files go.** The Core plans one path for the torrent and numbers
  it if something is there, exactly as `report.pdf` becomes `report (1).pdf`.
  One file lands at that path; several land inside it, with the provider's
  shared top-level folder dropped so the torrent's own name is not nested
  twice.
* **File selection** comes from the `.torrent` the user gave us, at add time,
  through the tree the Add Torrent window already shows. See *Limitations*.
* **A chosen file is matched by what it is, not where it is.** The provider
  lists a torrent's files its own way: it may leave out padding files, put
  them in another order, or carry the torrent's top folder in the path. Each
  chosen file is found in the provider's list by path and size (either path
  may carry the top folder). Its link is found by its place among the files
  the provider says it is fetching, and the unrestricted link's size must
  equal the file's. Anything that does not line up fails as "the provider's
  copy of this torrent does not match" and nothing is fetched: wrong bytes
  under a file's name would be worse than no file. A magnet has no
  `.torrent` list, so a choice made against the provider's own list is taken
  by position. A provider that packs a torrent's files into one archive
  (fewer links than files) cannot be matched and fails the same way.

### Phases

`DebridPhase`, additive to contract 3:

```text
Submitting → FetchingMetadata → PreparingRemotely → Resolving → Downloading → Complete
└────────────── the provider's work ─────────────┘ └──── VoltGet's ────┘
```

The download **state** stays what the queue and the user understand, so
nothing else in VoltGet had to learn a new state.

### Progress means one thing at a time

Remote progress and local progress are never added together. While the
provider is fetching, `downloaded_bytes` is the truth — zero — and the row's
bar shows `DebridSummary.remote_progress_permille` on a striped bar with the
status *Preparing*. The status column says whose progress it is. When the
local transfer starts, the ordinary numbers take over and mean what they
always mean.

### Queue slots

A job in `Submitting`, `FetchingMetadata` or `PreparingRemotely` is running
but downloading nothing here, so it **does not** hold a slot in its queue.
Three uncached torrents must not stop everything else in a queue of three. It
counts again the moment VoltGet starts fetching its files. Tested.

### Identity

One job per torrent **per route**. A native torrent and a debrid torrent of
the same info hash are not the same download — one joins a swarm from this
machine, the other asks a paid account — so someone who has one and
explicitly asks for the other gets it, under a destination of its own, because
destinations are deduped like any other. Asking for the same one twice still
returns the first.

## Security

* **The token**: see *Credentials*. Never logged, never returned, never in a
  job.
* **Generated links**: never persisted, never shown, never in an error.
  `voltget_debrid::redact` reduces any URL in a message to `scheme://host/…`
  and blanks long opaque runs that look like credentials, and the Core
  redacts again on the way out.
* **Path safety**: a provider is authenticated, not trusted. Two different
  names arrive from one, and they are handled differently on purpose.

  A **path inside a torrent** must be exact — the download means nothing if a
  file is quietly written somewhere else — so it is *refused*.
  `debrid_job::safe_destination` puts it through `voltget_core::paths`, the
  same rules a native torrent's file list gets: absolute paths, `..`, Windows
  device names, characters Windows cannot store (including `:`, which would
  open an alternate data stream), trailing spaces and dots, and bidirectional
  overrides and zero-width characters, which exist in a file name only to make
  it read as something it is not. One bad name refuses the whole torrent.

  A **file name for a direct link** is only a suggestion, and refusing it
  would refuse a download the user asked for, so it is *defused* instead:
  `naming::sanitise_file_name`, the same function every origin-supplied name
  goes through. Until the closure pass it went through neither, and was joined
  to the download folder as given; `paths::is_deceptive` is now shared between
  the two so the character set cannot drift apart again.
* **Bounded answers**: an API response larger than 4 MB is refused; a
  `.torrent` over 32 MB is not uploaded.
* **Scoped credentials**: the `Authorization` header is attached to the API's
  own origin. A redirect anywhere else carries none of it.

## Errors and rate limits

`DebridError` distinguishes what the user has to fix (a bad token, an account
without a subscription, an unsupported host) from what waiting fixes (a rate
limit, a timeout, a 5xx), and `retryable()` is what decides whether Retry
appears — nothing reads a message to work that out.

Retries are bounded in every direction: three attempts, exponential backoff
capped at 8 s, and a ceiling of 30 s on what a provider's own `Retry-After`
may ask for. Beyond that the call fails and says so rather than holding a job
for an hour. A 5xx whose body names a settled fact — `unsupported_hoster`,
`file_unavailable` — is taken at its word and not retried. Submissions are
the exception: they are sent once (see above).

A job that fails in a way waiting fixes goes back to its queue as
*retrying*, on the Core's own retry schedule (Options › Downloads). The
provider's `Retry-After`, when it gave one, sets the wait. (Until this was
fixed, a debrid or native torrent's retry was planned and then overwritten by
"its queue was stopped", which the retry schedule never restarts: the
download sat in its queue for ever.)

The frontend maps the Core's exact sentences to messages
(`DEBRID_ERRORS` in `app/errors.ts`), because "your token was not accepted"
and "that site is not covered" are both *auth required* and *unsupported* to
the error layer, and sending a user to the wrong place is worse than a vague
message. A token problem offers to open Options → Integrations.

The provider's own words stay out of the UI. A remote task that fails is
reported as one of VoltGet's fixed reasons: the link or torrent file is not
valid (`magnet_error`, or error code 30), nobody is sharing it any more
(`dead`), the provider flagged it as malware (`virus`), the provider will not
fetch it (code 35), or it reported an error (`error`). Each has a translated
message. The status word goes to the debug log only, and the job record and
Properties no longer carry it. An error the provider names that VoltGet does
not know is mapped by Real-Debrid's documented numeric code, the stable part
of its API: token (8), not permitted (9, 14, 15, 20), unsupported host (16),
host unavailable (17–19, 23, 24, 36), too many active downloads (21, retried
as `ActiveLimit`), rate limit (5, 34), service unavailable (25).

**An account the provider refuses while in use** (a revoked token, a
subscription that ended) is recorded on the account (`attention`), not just
on the one download. Options › Integrations says what to do in place of
"Connected". Nothing more is routed through it: Auto goes direct and notes
why ("the debrid account needs attention"), and a download that names the
account fails at once without asking the provider again. Checking the
connection successfully, or connecting again, clears it.

## Cancelling, and the user's account

Cancelling or pausing stops VoltGet: the local transfer ends and polling
stops, including a provider call already in flight. A pause never waits out
a slow answer or a `Retry-After`. **The remote task is left alone.** Nothing in VoltGet deletes anything
from the user's account, ever — it is theirs, they may still want it, and a
download manager quietly deleting things from a paid account is not a
behaviour anyone should have to discover.

That means a cancelled debrid torrent leaves an entry in the account, which
the user removes on the service's own site if they want to. Remote-account
management can be added later if it is wanted; guessing was not the safe
choice.

## Offline, and never a dependency

VoltGet works exactly as before without an account, with an expired token, and
with the provider unreachable. Nothing waits on it at startup, nothing fails
because of it, and native HTTP, streams and torrents do not know it exists.
Tested.

## The proxy

Debrid API calls are HTTP(S) and go through the configured proxy like every
other request, over the adapter a download would use. The generated links are
downloaded by the ordinary engine and inherit its ordinary behaviour.

Native torrents follow their own proxy rules (only a SOCKS5 proxy carries
them; see `docs/TORRENT.md`). A debrid torrent is not bound by them: there is
no peer traffic from this machine at all, only HTTP(S), which any proxy kind
carries.

## Testing

No test needs an account, a payment or the Internet.

`voltget_debrid::testing::MockProvider` (feature `test-support`) is one state
machine reachable two ways: as an `HttpTransport` for the provider's own
tests, and as a real HTTP server on loopback for the Core's, so the Core's own
transport, its JSON and the files it hands out all take part.

For looking at the app by hand:

```text
cargo run -p voltget-debrid --features test-support --example qa_debrid_provider
```

It prints an API base and a token. A **debug** build reads
`VOLTGET_DEV_DEBRID_API` and points the provider there — the same shape as
`VOLTGET_DEV_DATA`, and ignored by a release build. `--slow N` makes the
torrent take N polls to become ready, which is the uncached case and the only
way to see *Preparing* by hand.

## Limitations

**Provider / API**

* No cached-availability check before submitting: Real-Debrid withdrew that
  endpoint. Cached and uncached are told apart by observation, and reported
  after the fact in Properties.
* A torrent's own speed limit and a hoster's own throttling are the
  provider's; VoltGet's limits apply to the local transfer.

**Implementation**

* File selection for a debrid torrent is made at add time, from a `.torrent`.
  A magnet takes every file, because the provider's selection step happens
  once and VoltGet does not hold a job waiting for input. Unticking files in
  Properties is a native-torrent operation; for a debrid torrent the list is
  shown and not edited.
* One provider. The layer is provider-neutral and a second one is a second
  file, but three half-finished providers would have been worse than one
  complete one.
* Local files are fetched one at a time, not several at once. Each one gets
  the full segmented engine, so this is a pacing choice rather than a speed
  ceiling, and it keeps one torrent's progress honest.

**Deliberately deferred**

* Remote-account management (listing or deleting the provider's tasks from
  inside VoltGet).
* Any provider beyond the first.
* Anything to do with buying, renewing or advertising an account.

**Manual QA**

* Live validation against a real paid account. Every automated test runs
  against a stand-in; the real service has not been contacted, because no
  credential was available in this environment. Recorded as a release-QA item.
