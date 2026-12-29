# Sources, failover and checksums

Implementation: `crates/voltget-app-api/src/sources.rs` (sources, the
identity judgement, the failover plan), `add_source`, `check_sources`,
`use_source`, `fail_over`, `remove_source`, `judge_source`,
`reference_of` and `vault_parts` in `vault.rs` (the observer starts
failover on `DownloadFailed`), `start_download` in `lib.rs` (which source
is fetched, `resume_key`, `identity_vouched`), `crates/voltget-core/src/session/mod.rs`
(`identity_vouched`, `resume_key`, `ExpectedDigest`, `verify_part`),
`ChecksumSpec`, `ChecksumRecord` and `ChecksumTrust` in `dto.rs`; in the
renderer `windows/VaultTabs.tsx` (`SourcesTab`, `checksumRows`).

One download can have more than one address. Without a trusted SHA-2
checksum VoltGet uses one at a time: the whole download moves from one
source to another. With one, its sources feed the file at once (see
*Several sources at once*, below; engine side in
`crates/voltget-core/src/session/mirrors.rs`).

## Sources

Source 0 is the address the download was created with. Mirrors are other
addresses said to hold the same file. They come from:

* the request's `mirrors` when it is created (the local API's `add` takes
  them too);
* **Add address** on the Sources tab (`add_source`), on an existing
  download.

An address is checked as it is added: `http`, `https`, `ftp`, `ftps` or
`ftpes` with a host, and not one the download already has (compared
without the fragment and without a user name or password). A torrent or a
stream cannot have mirrors.

A mirror is removed with `remove_source`; the original address and the one
in use cannot be removed.

A user name and password written into the main address are moved to the
sealed store (`HTTP-AUTH.md`). One written into a **mirror's** address is
that mirror's own login: it is taken out of the address (which is stored,
listed and exported without it) and sealed with the download's other
secrets, by source id (`credentials::lift_mirror_userinfo`,
`JobRecord::mirror_logins`, `Secrets::mirrors`). No secret is ever kept in
the source list.

## Is it the same file

Saying a mirror holds the same file is not enough. Before its bytes may
join a partial file, its identity has to rest on evidence VoltGet can
check. The download itself is the reference: the size and the validator
its own source was seen with, and whether a checksum the **user** gave will
check the result.

| Compatibility | UI | When |
|---|---|---|
| `unknown` | Not checked yet | Not probed yet, or the probe failed. |
| `same_by_validator` | Yes, by the server's version tag | Both have the same **strong** ETag. |
| `same_by_checksum` | Yes, by checksum | The user gave a checksum, and both report the same known size. |
| `same_by_fingerprint` | Yes, by comparing its content | The same known size, and samples of what is already on disk, fetched from the mirror, matched byte for byte (below). |
| `same_by_size_and_date_confirmed` | Yes, by size and date | The same known size and the same `Last-Modified`, and the user confirmed it. |
| `unproven` | Cannot be proven | None of the above. |
| `different` | No: a different file | Both know the size and it differs, or a compared sample differed. |

The checks run in that order after the size: a different size settles it,
whatever else matches. A weak ETag (`W/`) proves nothing and is not kept.
Size alone never proves anything. Two different strong ETags alone make a
mirror `unproven`, not `different`; its content then decides.

**The content fingerprint** (`vault::fingerprint`). When nothing above
proves or disproves a mirror, it has the same size and it serves ranges,
up to four windows of 64 KiB are taken from what the download already has
on disk (committed ranges, the written journal included), spread evenly
over them with a random offset so a server cannot know in advance which
bytes will be compared, fetched from the mirror with its own context, and
compared byte for byte with the part file. All equal: `same_by_fingerprint`.
One different: `different`, whatever else it claims (another build of "the
same" file). Fewer than two windows on disk, a mirror without ranges, or a
failed fetch: it stays `unproven`. It costs at most 256 KiB from the mirror.

The first four can **resume**: their bytes may continue what another
source wrote. The rest cannot.

**Confidence**, in the plan's terms (`Compatibility::confidence`):

| Confidence | Compatibility | May continue another source's bytes |
|---|---|---|
| `verified_identical` | `same_by_checksum` | yes |
| `strongly_compatible` | `same_by_validator`, `same_by_fingerprint`, `same_by_size_and_date_confirmed` | yes |
| `possibly_compatible` | `unproven` | no: only from the start, on the user's word |
| `incompatible` | `different` | never |
| `unknown` | `unknown` | no |

Only `verified_identical` also holds against a mirror that **lies**: the
result is checked against a checksum the user gave. A strong `ETag`, a
content fingerprint and a confirmed date are strong evidence against a
*different version* (the mistake mirrors make), and the engine still
refuses a response that contradicts what it started from; a mirror that
deliberately serves other bytes than it showed is caught only by a
checksum. That is why a checksum is offered first wherever the file comes
from more than one place.

There is no call that sets the user's confirmation, so
`same_by_size_and_date_confirmed` cannot currently be reached.

## Probing a mirror

A mirror is looked at by **Check addresses** (`check_sources`: every source
but the one in use, one after another, nothing downloaded, nothing
switched) and by failover. The probe is the one a download starts with: a
`GET` with `Range: bytes=0-0`, racing every usable adapter (the first to
succeed answers, `MULTILINK.md`), through the
configured proxy, with a 20 s limit.

It is sent with the mirror's **own** request context
(`vault::mirror_context`), so:

| Sent | Not sent |
|---|---|
| `User-Agent: VoltGet/<version>`, `Accept: */*`, `Accept-Encoding: identity`, the range; the mirror's own login (from its address, else one saved for its site) in answer to its challenge, and Windows sign-in where the policy offers it there (`HTTP-AUTH.md`) | the download's cookie, login, `Authorization`, custom headers, referer, or custom User-Agent |

What the probe saw (size, strong ETag or `Last-Modified`, when) is kept on
the source (`seen`) and shown on the Sources tab.

When the download came from a browser (or anything with a `source`), the
probe also may not reach an address on this computer and may not be
redirected from HTTPS to HTTP.

Only `http` and `https` can be probed. An FTP mirror stays `unknown`: it is
never chosen automatically, and the user can use it only by starting over.

## Metalink

An address ending in `.meta4` (Metalink 4, RFC 5854) or `.metalink`
(Metalink 3) is a document, not the download (`metalink.rs`,
`voltget_media::metalink`). It is fetched like any typed address (the
proxy, the adapters, the local-address and downgrade rules), at most
1 MiB, and read within fixed bounds: no DOCTYPE, the XML tree's own limits,
at most 1,000 files and 64 addresses a file, names reduced to a plain file
name (directories dropped; `..`, control and reserved characters refused),
`http`, `https`, `ftp` and `ftps` addresses only.

Each file becomes a download of its own, created together: the best
address (lowest `priority`, Metalink 3's `preference` mapped onto it, HTTPS
first between equals) is source 0, the others are its mirrors, the name is
the document's, the stated size is its size hint, and the strongest digest
(SHA-512, then SHA-256) is its checksum with `User` trust, so it can vouch
for the mirrors the same document lists. An MD5 alone is kept with
`SameSource` trust: it catches a damaged transfer and vouches for nothing.
`create_download` returns the first file's id; the others are announced as
any new download.

Nothing in the document is trusted beyond that: every mirror is still
judged before it serves a byte, and the digest decides whether the result
is the file. When the first address never answered (so the download knows
no size of its own), a trusted checksum lets the stated size stand in for
it in the judgement, so a mirror of that size can start it
(`reference_of`). Metaurls (a torrent of the same file) are ignored.
Tests: `voltget-media` `metalink` units (v4, v3, hostile documents) and
`app-api/tests/metalink.rs` (named and checked by its digest; a dead first
address fails over to the listed mirror; a mirror serving other bytes ends
`integrity_mismatch` and never takes the name; a non-Metalink document
creates nothing; a local document makes the fetched one's download but its
loopback address ends `blocked_destination`; an oversize local document
creates nothing).

A local `.meta4` file opens by drag and drop onto the main window or with
`voltget-cli add <file.meta4>` (see "Several sources at once" below).
Not yet: an Explorer file association, or picking a `.meta4` file in the
Add dialog (a URL works everywhere: the Add dialog, the browser, the CLI).

## Failover

When a download ends **Failed** with one of these codes, the observer looks
for another source (`worth_failing_over`):

`http_not_found`, `http_gone`, `http_forbidden`, `http_rejected`,
`http_server_error`, `http_throttled`, `http_unauthorized`, `dns_failed`,
`connection_failed`, `timeout`, `stalled`, `tls_failed`.

"Failed" means a failure that is final. A failure the retry layer will try
again is Queued and waiting, not Failed, so it is retried on the same
source first; failover comes only after retries run out or are off
(`RETRY.md`). A refused login usually waits for a login instead of failing
(`HTTP-AUTH.md`), and then there is no failover either.

Failover goes through the other sources in the order they were added. It
probes one, records what it found, and asks the plan; it stops at the first
answer. The plan looks at every source's recorded compatibility, in the
order they were added, and picks the first that:

* is not the one that just failed;
* is not `different`;
* did not itself fail with the same code since its last success. When a
  download completes, the source in use records a success
  (`last_success_unix`), so a source that failed with a code earlier and
  has since finished a download can be chosen again for that code;
* **can resume**. An `unproven` or `unknown` source is never chosen
  automatically.

When one is found the download switches to it, keeps what is on disk and
starts again. The switch is recorded (from, to, the failure, the
compatibility, whether it resumed), the failing source gets the failure
code and time, and the journal gets `source_changed` with the code and the
new host (no host for a download from a private window: its event has no
detail). When none is found the download stays Failed.

If the download stopped being Failed in the meantime (the user retried
it), failover does nothing.

## Choosing a source by hand

**Use** on the Sources tab (`use_source`):

* The download must not be probing, downloading or verifying. The UI
  disables the button only while it is downloading; the Core refuses the
  other two.
* A `different` source is refused.
* A source that can resume, and the original address, continue from what
  is on disk.
* Any other source is used only from the start: the UI asks *Start over from
  this address?*, and on yes the part file and resume state are deleted and
  the download starts from zero. The Core refuses it without that
  confirmation (`restart`).

The journal gets `source_changed` ("the user chose another source", with
"starting over" when it did).

## What the engine checks

Whichever source serves it, a download with sources has one partial file,
known by the address it was created with (`resume_key`). On every start the
engine compares what the source says now with what the partial file was
started from:

* the same size and validator: it resumes;
* otherwise it starts over, unless the Core set `identity_vouched`, which it
  does only when the source in use is `same_by_checksum`,
  `same_by_fingerprint` or `same_by_size_and_date_confirmed`. Then the same
  size under another validator is accepted: the checksum will check the
  result, or VoltGet compared the content itself.

`identity_vouched` is never set from anything an origin says. So a mirror
judged the same earlier that has since changed starts over rather than
mixing bytes (or, when vouched for by a checksum, fails its verification).

**Credentials while downloading from a mirror.** The download's cookie,
login, `Authorization` and custom headers are scoped to the origin of the
address it was created with, and are withheld from any other origin. A
mirror on another host gets none of them: it is fetched with its own
context, its own login (from its address, or saved for its site) and
Windows sign-in where the policy offers it there, so **each mirror can have
a login of its own**. The referer and a custom User-Agent are not
credentials and are sent to it.

**Bytes per source.** When a download moves to another source, the one
left is credited with what it delivered since it took over; on completion
the source in use is credited with the rest (`Sources::active_since_bytes`).

When an installed provider (B4) or the debrid route resolves the original
address, the resolved link is fetched instead of the mirror in use. A link
an installed provider resolved is fetched with none of the download's
cookie, login, `Authorization` or custom headers, even on the same site
(`PROVIDERS.md`).

## Checksums

A download can carry one expected checksum (`ChecksumSpec`):

| Algorithm | Digits | Note |
|---|---|---|
| SHA-256 | 64 | also what `expected_sha256` means, the older field; the Add window sends this one |
| SHA-512 | 128 | |
| MD5 | 32 | for old checksum lists only: it catches damage, not tampering |

The value is hex, any case, stored in lower case; anything else of the
wrong length is refused. A checksum on a torrent or a stream is refused:
torrents check every piece themselves and a stream is assembled from
segments.

| Trust | Meaning |
|---|---|
| `user` | The user typed or pasted it. It can vouch for a mirror (`same_by_checksum`). |
| `same_source` | Published by the same site as the file. It catches a damaged transfer, not a compromised site, and never vouches for a mirror. |

VoltGet itself never sets `same_source`; only a caller of the Core or the
local API can.

The engine hashes the finished part file **before it takes its name**
(`verify_part`). On a match the file is finished and the record says
`verified: true` with the time. On a mismatch the download fails with
`integrity_mismatch`, the file stays a part file and never takes its name,
the record says `verified: false` with the value the file hashed to, and
the journal gets `verification_failed`. An integrity failure is not retried
and does not start failover. Its advice offers *Use another address* when a
mirror can resume, otherwise a fresh download (`RECOVERY.md`).

The SHA-256 of the finished file is kept on the record only when a SHA-256
was asked for (and always for streamed media).

## The UI

Properties, **Sources** tab, for a plain HTTP, HTTPS or FTP download on the
native route. It is shown at the advanced detail level, or at any level
when the advice's *Add another address* or *Use another address* button
opens it (`RECOVERY.md`):

* each address, with *In use* on the active one; *Same file* (*The original
  address* for source 0, otherwise the compatibility); the last failure and
  its reason;
* **Use** (hidden for a different file) and remove (not for the original or
  the one in use);
* **Add address** (http, https, ftp, ftps, ftpes) and **Check addresses**;
* **Switches**: each switch, why (a failure, or *Switched by you*), and
  whether it carried on or started over.

Properties, **General**, shows a checksum when there is one: the expected
value and algorithm, the verdict (*Checked when the download finishes*,
*Matched*, *Did not match*), what the file hashed to when it did not match,
and where the value came from.

## Limits

At most 16 addresses for one download, the original included
(`MAX_SOURCES`); the last 32 switches are kept.

## Several sources at once (MP3 Phase F)

The checksum-required mode the competitive sprint called for. A download's
other sources feed its file at once only when its result is checked
against a **SHA-2** checksum the user supplied or the document they chose
named (`ChecksumTrust::User`; `sha2_trusted` in `lib.rs`). The engine
checks the same thing again (`mirrors_usable`). An MD5, or a checksum from
the file's own site (`SameSource`), never vouches for mirrors: they fail
over, one at a time, as before.

* **No second engine.** A mirror is a *lane*: an adapter downloading from
  that mirror (`InterfaceId::lane`), a link like any other, with its own
  Volt Boost controller, health, benching and origin coordination, on the
  one ledger, part file and resume state. A byte is committed once and
  credited once.
* **Proven before it writes.** Each mirror is followed through the
  adapter (redirects, under the download's destination policy: a mirror a
  remote document named never reaches this computer). It must have the
  same length and serve ranges, and byte windows at random offsets inside
  what is already on disk must equal the same ranges from it
  (`verify_mirror`). A name, a size or an address that looks alike is never
  enough.
* **Its own HTTP identity.** A proven mirror's `ETag` or date is its own:
  its `If-Range` and its "the file changed" checks use it, never the
  download's or another mirror's. Byte-identical mirrors may tag the file
  differently. A mirror whose own validator changes, or that stops serving
  ranges, is out on every adapter. One that answers "not found" is benched
  and checked again later.
* **Slow or failing mirrors never cost the download.**
  - A mirror joins already measured (its check's transfer rate), so a slow
    one stands down before the tail instead of holding it.
  - Measured: a 128 KiB/s mirror beside a 6 MiB/s source is neutral. Flaky,
    vanishing and returning mirrors are covered by tests.
* **A mirror that lies.**
  - Every byte a mirror writes is recorded as the mirror's, in the resume
    state and the written journal.
  - If the finished file fails its SHA-2 check, exactly those ranges stop
    being committed, mirrors are off for that download, and the next
    attempt (automatic: `MirrorBytesDiscarded` is retryable) fetches only
    them from the download's own source.
  - A journal from before the failure is never applied after it.
  - If the file fails again without mirrors, nothing on disk is kept.
* **A Metalink file on this computer** (dropped on the main window,
  `drop_metalink_file`; `voltget-cli add <file.meta4>`, the local API's
  `add` with `metalink`; `create_from_metalink_document`) is read like one
  fetched from elsewhere: being on this PC says nothing about where it came
  from, so its addresses never reach this computer. Its SHA-2 digest, in a
  document the user chose to open, vouches for its mirrors.
* **Not used at once:** mirrors with their own login (they fail over), FTP
  mirrors, links from a debrid account or an installed provider, at most 4
  mirrors at once (`MAX_MIRRORS`). Per-source bytes are credited to each
  source when the download finishes (`Sources::credit_mirrors`).

## What is not done
* A mirror cannot be confirmed by size and date: nothing in the UI, the
  Core API or the local API sets `confirmed`, so *Yes, by size and date*
  (`same_by_size_and_date_confirmed`) is never shown, although the UI has
  words for it. The content fingerprint covers the case it was meant for.
* FTP mirrors are not probed (and so are never fingerprinted).
* A rule, a provider or a browser cannot add mirrors; every mirror is
  recorded as added by the user.
* No checksum file (`.sha256`, `SHA256SUMS`) is fetched or read; the value
  is given by hand or by the API.

## Tests

Unit (`sources.rs`): size alone never proves a mirror, and a confirmation
needs a date too; a strong validator, a checksum or a confirmed date do,
and a checksum does not excuse another size; failover resumes only on
proof and never picks an unproven source by itself; a source that just
failed the same way is not tried again; addresses are checked as they are
added (scheme, the same address, the limit, the original cannot be
removed); a damaged list is repaired. No test covers a success clearing
an earlier failure.

Unit (`vault::fingerprint_tests`): samples lie inside what is on disk,
cover every committed range, differ by seed; too little on disk gives too
few to judge. (`sources.rs`): each source credited with what it delivered;
a fingerprint resumes and is strong, not verified.

Integration (`tests/vault.rs`): a primary that serves half the file and
then answers 404 moves to a mirror with the same strong ETag, keeps what it
had (the mirror sends less than the whole file) and finishes with the right
bytes, with one `source_changed` in the journal; a mirror with another ETag
but the same bytes is `same_by_fingerprint`, the download resumes on it
(the mirror sends less than the file, what it was seen as is kept, and the
two sources' credited bytes add up to the file); a mirror of the same size
with other bytes is `different`, costs at most the probe and the samples,
and is refused even from the start; a mirror without ranges stays
`unproven`, is never used by itself, is refused without `restart` and
finishes correctly from the start with it; a mirror behind a Basic login of
its own signs in with the login written into its address, which is stored
without it (and not in the store in plain text), while the first site's
cookie never reaches it; a SHA-256 the user gave makes a mirror with another ETag
`same_by_checksum`, the download resumes on it and the checksum is verified.
Checksums: SHA-512 given in upper case matches and is stored in lower case;
a wrong MD5 fails with `integrity_mismatch`, keeps what it hashed to and
never takes its name; a malformed value, and a checksum on a stream, are
refused.
