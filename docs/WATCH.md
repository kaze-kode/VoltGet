# Watched downloads (Watch/Sync)

Implementation: `crates/voltget-app-api/src/watch.rs`.

A watch is one address VoltGet looks at on a schedule, fetching it again
when what it serves has changed. One address, one file: nothing is crawled,
no link is followed.

## Looking

Every *N* minutes (5 minutes to 30 days), and at once when added or when the
user asks, VoltGet sends the request a download starts with — the site's
saved login, the proxy, the usual adapter — and compares the answer with
what the current version was fetched from:

1. both have a **strong ETag**: changed exactly when it differs;
2. else both have **Last-Modified**: changed when it (or the size, when both
   give one) differs;
3. else both have a **size**: changed when it differs; the same size is
   reported as **unreliable** and nothing is fetched on a guess;
4. else it **cannot tell**, and says so.

A weak ETag is not evidence. While Windows reports no network nothing is
looked at, and that is not a failure. A look that fails is recorded with its
reason and tried again at the next interval.

## Fetching

A change becomes an ordinary download in the watch's queue, linked to the
watch: its retries, the schedule, quotas, the malware scan and Mark of the
Web all apply. When it finishes, the watch's **version policy** decides what
happens to the file it replaces:

| Policy | Result |
|---|---|
| **Replace** | The new version is fetched beside the current file as `name (new version).ext` and then takes its place in one rename (`MoveFileExW`, replace existing, same folder so same volume): the file is never missing or half-written. Only the file this watch fetched is replaced. |
| **Keep both** | Every version stays; later ones are named with when they were fetched, `name (2026-09-25 14.30).ext`. |
| **Keep the last N** (2–50) | As keep both, then the oldest versions beyond N are deleted — only paths recorded as this watch's versions, inside its folder. |

A fetch that ends without a version (removed, cancelled, failed for good)
leaves the watch as it was; it looks again at its next interval.

## What is never deleted

* Removing a watch keeps every file it fetched.
* Removing a fetched download's record keeps the watch's versions. After a
  **Replace**, an older record still names the file that now holds the newer
  version; it is marked *superseded*, and "remove with file" on it deletes
  nothing.
* "Keep the last N" deletes only its own recorded versions inside its folder;
  anything else in the folder is untouched.

## Persistence

Watches, what each current version was fetched from, the versions and a
fetch in flight are in the job store (`watches`), so a restart continues
where it was: an unchanged file stays unchanged, a fetch in flight finishes
into the watch.

**Ended between the download and taking it in.** A new version's download is
recorded as completed before its version is taken in (renamed into place,
pruned, recorded). VoltGet ended in that moment used to leave the watch
waiting for that download for good: nothing takes in a download that has
already completed, and a watch with a fetch pending is never looked at
again. Now the watch tick takes in any completed download its watch is still
waiting for. Taking a version in is one at a time and idempotent, so the
tick and the normal completion path can both ask; the second finds nothing
pending. A Replace whose rename had already happened is recognised (the
working copy is gone and the file in its place is the size the download
finished at) and recorded as done, not redone or reported as a failure. A
version whose file is gone altogether is reported as failed and the old one
stays current.

## Limits

At most 500 watches; http and https only; cookies from the browser are not
kept for watches (they expire) — a site that needs a login uses a saved site
login.

## Tests

Unit (`watch.rs`): the order of evidence, version names, pruning only inside
the folder, refused input and a repaired book. Integration
(`tests/watch.rs`): first version, unchanged means only a probe, a changed
ETag fetches a second version kept beside the first; Replace swaps the file
in place with no working copy left and the superseded record cannot delete
it; keep-last deletes only its oldest version and nothing else in the
folder; Last-Modified decides without an ETag and a size alone is reported,
not trusted; a restart keeps the watch and its knowledge, and removing the
watch keeps its files; a version VoltGet was ended before taking in is taken
in at the next start, a Replace rename that had already happened is
recognised rather than redone, and a version whose file is gone is reported
while the old one stays current.
