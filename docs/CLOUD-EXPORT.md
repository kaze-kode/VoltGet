# Cloud Export

Cloud Export sends a **completed** download to a place the user keeps
files: Google Drive, OneDrive, Dropbox, Amazon S3 (or an S3-compatible
service), or a Telegram chat. It is a stage after the download, not part of
it.

```text
  download ─► completed, checked ─► export (queued) ─► upload ─► remote check ─► done
                                         │                                   │
                                         └─ own slots, own states,           └─ local copy removed only
                                            own progress, own retries           if asked AND checked by content
```

| Where | What |
|---|---|
| `crates/voltget-cloud` | The providers, OAuth, SigV4, the provider checksums, the upload driver (`Export`). Opens no socket: every request goes through a `CloudTransport` the Core supplies. |
| `crates/voltget-app-api/src/cloud.rs` | Destinations, sealed secrets, `ExportJob` on a job record, the export pump, retries, removing the local copy. |
| `apps/desktop/src-tauri/src/bridge.rs` | The window commands (`cloud_*`, `export_download`, `cancel_export`, `retry_export`). |
| `windows/CloudPanel.tsx` | Options › Cloud. |
| `windows/PropertiesWindow.tsx` | A download's Exports section. |
| Row menu › Export to | One item per destination, for completed downloads. |
| Rules › Export to | An action: export what the rule matches once it completes. |
| Local API / CLI | `cloud.destinations`, `cloud.providers`, `export`, `export.cancel`, `export.retry` ([LOCAL-API.md](LOCAL-API.md), [CLI.md](CLI.md)). |

## An export is not the download

* It starts only from a download in state `completed`. A torrent of several
  files is a folder and is refused; Cloud Export sends single files.
* It has its own states: `waiting`, `preparing`, `authenticating`,
  `uploading`, `verifying`, `retrying`, `completed`, `failed`,
  `auth_required`, `quota_exceeded`, `cancelled`.
* Its progress is the bytes the provider has accepted. It is never added to
  the download's progress, speed, or the Progress window's four metrics.
* It has its own slots: at most `max_concurrent` exports at once (default 2,
  1 to 4), apart from download slots, and its own upload speed cap.
* A failed or cancelled export leaves the download, and the local file,
  exactly as they were.
* An export started by a rule waits for the malware scan's verdict, as
  extraction does ([MALWARE-SCAN.md](MALWARE-SCAN.md)); one the scan refuses
  is not sent.

## Providers

| Provider | Sign-in | Upload | Resumes | Checked by | Largest file |
|---|---|---|---|---|---|
| Google Drive | OAuth device code (`drive.file`: only files VoltGet created) | Resumable session, 8 MiB chunks | Yes, from the session | Size and Google's `sha256Checksum` | 5 TiB |
| OneDrive | OAuth device code (`Files.ReadWrite offline_access`) | Upload session, 10 MiB chunks | Yes, from `nextExpectedRanges` | Size and `quickXorHash` | 250 GiB |
| Dropbox | OAuth with PKCE; the user pastes the code the page shows | Upload session, 8 MiB chunks | Yes, from the session offset | Size and Dropbox `content_hash` | 350 GiB |
| Amazon S3 / S3-compatible | Access key and secret, and a session token for temporary (STS) keys | Multipart, parts of 8 MiB or more (at most 9,000), each signed with its own SHA-256 (SigV4) | Yes, from the accepted parts | Size; each part's SHA-256 checked by the service (`s3_part_sha256`) | 5 TiB |
| Telegram | A bot token from @BotFather | One `sendDocument` | No: it starts again | **Size only** | 50 MB (Bot API) |
| MEGA | Not available in this build (see below) | | | | |

Telegram is a **delivery to a chat**, not storage. The Bot API takes a
document of at most 50 MB from a bot; a larger file is refused before
anything is sent. Nothing in VoltGet describes it as unlimited storage.
`cloud.providers` says so for every provider (`facts`: `class` is
`storage` or `chat_delivery`, with `resumable`, `verification`,
`max_file_bytes`, `conflict_fail` and `shipped`), so no window has to
know it by heart.

Name conflicts: on OneDrive (`rename`), Dropbox (`autorename`) and S3
(VoltGet looks first and picks `name (2).ext`), "Keep both" gives the new
file another name, and "Fail" stops the export with a conflict error.
Google Drive holds two files of the same name side by side and never
overwrites: "Keep both" keeps both under the same name; "Fail" looks in the
folder first and stops if a file of that name is there. VoltGet's
`drive.file` access sees only the files VoltGet created, so those are what
"Fail" fails against; a file the user put in that folder some other way is
not seen, and then both are kept. A chat keeps every message, so a
Telegram destination never takes "Fail" (the Core refuses the setting).

### S3-compatible services

One driver serves them all; a preset (`cloud.providers` › `s3` ›
`presets`) only fills in the endpoint, the region and the addressing style:

| Preset | Endpoint | Region | Addressing |
|---|---|---|---|
| Amazon S3 | `https://s3.{region}.amazonaws.com` | `us-east-1` suggested | virtual-host |
| Cloudflare R2 | `https://{account}.r2.cloudflarestorage.com` | `auto` | path |
| Backblaze B2 | `https://s3.{region}.backblazeb2.com` | the bucket's (e.g. `us-west-004`) | virtual-host |
| Wasabi | `https://s3.{region}.wasabisys.com` | `us-east-1` suggested | virtual-host |
| Google Cloud Storage (HMAC keys) | `https://storage.googleapis.com` | `auto` | path |
| MinIO / another service | typed by the user (`https://` only) | `us-east-1` suggested | path |

A region or account id is refused unless it can only be part of a host
name, so a value can never move the address elsewhere. None of these
services has been tried for real from here: **EXTERNAL VALIDATION PENDING**
for each. Bucket names follow S3's rules (3 to 63 lower-case letters, digits,
`-` and `.`); a Cloud Storage bucket with `_` in its name cannot be used.

Keys are checked before they are kept: a signed `GET` of a name that does
not exist. `NoSuchKey` means the keys, the bucket, the region and the right
to look names up are all right. Otherwise the Core says why, in the words an
export would use: the keys were refused (or temporary keys expired), the
bucket does not exist, the bucket is in region X (from the service's own
answer, and only ever a region name), or the keys may write but not look
names up. An export needs `s3:PutObject`, `s3:GetObject`,
`s3:ListBucket` (without it S3 answers `403` for a free name, and "keep
both" could not tell free from taken) and `s3:AbortMultipartUpload`. A
service that cannot be reached at that moment does not stop the keys being
kept; the export says why if it stays so.

Temporary credentials (AWS STS): the session token is sealed with the key
and secret and sent, signed, as `x-amz-security-token`. When it expires the
service answers `ExpiredToken`; the export waits (`auth_required`) and the
destination asks for new keys.

### Done means verified

An export is `completed` only after the provider's own record of the file
was compared with the local file:

1. The local file is unchanged since the export started (size and
   modification time), so what was sent is this file.
2. The provider's size equals the local size.
3. Where the provider keeps a checksum, VoltGet computes the same checksum
   locally and compares it (`checked_by`: `sha256`, `quick_xor`,
   `dropbox_content_hash`). S3 checks each part's SHA-256 as it arrives
   (`s3_part_sha256`).

A mismatch is `failed` with the code `mismatch`; the local file stays.

### Removing the local copy

Only a rule's **Export to** action can ask for it (the row menu and
`export` with no flag never do; the CLI needs `--delete-local`). It
happens only when all of these hold:

* the export is `completed`;
* the destination vouched for the **contents**, not just the size
  (`checked_by` is set). Telegram, and a Drive reply without
  `sha256Checksum`, confirm only the size, so the local copy stays and the
  export says `local_kept: size_only`;
* the local file is still exactly the file that was sent; otherwise
  `local_kept: changed`;
* the delete succeeds; otherwise `local_kept: not_removed`.

Properties shows which of these happened, in the user's language.

## Secrets

* Destinations (settings, backups, the local API) hold **no secret**: a
  provider, a place, a label, the account name the provider reported.
* OAuth refresh and access tokens, S3 keys, bot tokens and upload-session
  addresses (a OneDrive upload URL needs no token: it *is* one) are sealed
  with Windows DPAPI for the current user and kept in
  `state\cloud-secrets.json`. A backup does not carry that file.
* `Credentials` and `UploadSession` print nothing of themselves in `Debug`.
  Every message that came from the network passes through
  `voltget_cloud::redact`, which cuts every address to its host, before it
  is stored, logged or shown. A bot token is part of Telegram's request
  path, so a Telegram address is never logged whole.
* No command returns a credential. A key or token goes from the window to
  the Core, which checks it with the provider before sealing it.
* Sign-in happens on the provider's own page. The window opens only the
  `https` page the Core started the sign-in with (`cloud_open_sign_in`),
  never an address the window supplies.
* The OAuth app registrations (`VOLTGET_GOOGLE_CLIENT_ID`,
  `VOLTGET_GOOGLE_CLIENT_SECRET`, `VOLTGET_MICROSOFT_CLIENT_ID`,
  `VOLTGET_DROPBOX_APP_KEY`) come from the build environment, or from a
  `KEY=value` file named by `VOLTGET_OAUTH_FILE` that is kept outside the
  repository (the environment wins). `apps/desktop/src-tauri/build.rs`
  rebuilds the app when any of them changes, and with
  `VOLTGET_REQUIRE_OAUTH=1` (the release pipeline) refuses to build without
  the three providers' IDs. A desktop app's client id is not a secret
  (RFC 8252). A build without one offers that provider as unavailable and
  says so (`cloud.providers` → `sign_in: unavailable`).
* An OAuth destination records whose account it is, as the provider names
  it: the email for Google (`about`) and Dropbox (`users/get_current_account`),
  the drive owner's display name for OneDrive (Graph gives no email under
  `Files.ReadWrite`). Asked once after the sign-in; a provider that does not
  answer only leaves the name out.

## Network

Every request goes through the Core's own client, with the user's proxy
settings and VoltGet's normal certificate checks and no exceptions to them.

* Redirects are not followed (Drive's resumable `308` is an answer, not a
  redirect), so a provider cannot send an upload elsewhere. A WebDAV or
  Nextcloud server that answers with one is named to the user: the scheme,
  host, port and path it points to, never its query, fragment or a user
  name written into it, and VoltGet does not go there.
* One narrow exception, for **a WebDAV form not yet saved**, tested with
  Test Connection or checked by Finish without a test
  (`voltget_cloud::connect::check_new`, RC2 issue 08): when the
  typed address is not itself a WebDAV folder, VoltGet may test, in full, in
  its place, (a) the address of a redirect to the same scheme, host and port
  over `https` (a trailing slash, a canonical path; at most three, no
  loops), or (b) the account's WebDAV folder on the Nextcloud the typed
  address belongs to (`…/remote.php/dav/files/{user id}/`), found from its
  public `status.php`, asked with no credentials, then its account API at
  the typed origin. The address found is shown to the user and put into the
  form; Save stores what was tested, and Finish without a test stores the
  address its check found the same way. The password goes only to the typed
  origin. A redirect to another origin or to plain HTTP is never contacted,
  only named. Saved destinations (a reconnect's test included), exports and
  the explorer follow nothing, and a saved destination's address is never
  changed by what a server answers. A Nextcloud address copied from the browser
  (`…/index.php/apps/files/?dir=/`) is cut to the server's own address for
  a new form only.
* Only `https`. An S3-compatible endpoint and a self-hosted Bot API server
  must be typed as `https://` addresses. An address a provider answers
  with (an upload session, a `Location`) that is plain HTTP is refused.
* This computer is reachable only at the address the user typed for that
  same destination: the same host, or a bucket under it, and the same port.
  A provider's answer pointing at this computer is refused, and so is any
  other destination's request (`reach` in `cloud.rs`, with its own
  tests).

## Speed limit

"Upload limit for exports" is one limit for every export together: the
exports share a pacer (`voltget_cloud::Pacer`), so two at once send at the
limit between them, not each at it. A new limit applies to running exports
from their next chunk. Idle time earns at most one second of credit, so a
pause never turns into a burst over the limit. A Telegram send is one
request and cannot be paced as it goes; it is counted, so the others keep to
the limit.

## Editing and removing a destination

* **Edit** (`cloud_update_destination`): the name and the conflict policy
  change at once. A new place (bucket, endpoint, prefix, folder, chat) is
  checked with the account's stored credentials first (S3, Telegram), as a
  new destination's is; nothing changes if they are refused there. Exports
  to it that have not finished start their upload again at the new place
  (an upload session belongs to the place it was opened at); an S3
  multipart at the old place is abandoned. One that failed because the old
  place could not be used goes again by itself. While an export to the
  destination is running, its place cannot change. No sign-in is asked for.
* **Check** (`cloud_check_destination`): what a form holds that the Core
  would refuse, and the field it is in, without saving or asking the
  provider. The S3 bucket rules are S3's own: 3 to 63 lower-case letters,
  digits, dots and hyphens, starting and ending with a letter or digit, no
  `..`, not an IP address.
* **Remove**: the dialog can name the rules that export there
  (`cloud_destination_rules`). A rule that still names a removed
  destination is listed by `cloud_rules_without_destination`, and a download
  it matches gets a failed export that says so (`destination_removed`)
  instead of nothing; Retry on that export is refused. Removing a Google or
  Dropbox destination gives VoltGet's grant back to the provider (RFC 7009
  revocation; Dropbox `token/revoke`), except a Google one while another
  destination may be signed in to the same Google account (Google ends all
  of a user's tokens to an app at once). Microsoft has no revocation for a
  public client, S3 keys and bot tokens are the user's: `facts.on_remove`
  says what the user can do at the provider.
* **Attention**: "Storage full" and "Sign in again" clear after the next
  verified export to that destination.
* **Sign-ins**: `cloud_cancel_all_sign_ins` ends every sign-in under way
  (the window that showed them closed); a device code entered afterwards
  connects nothing. Finished sign-ins are let go after ten minutes, any after
  an hour.

## Notifications

When an export comes to rest the Core sends `ExportEnded` (`voltget://export_ended`):
verified, failed for good, waiting for a sign-in, or out of room, with the
destination's name, the file's name there and the error code. Retries to
come, a shutdown and the user's own cancel are not announced.

## Retries

A transient failure (network, `5xx`, `429`) retries after 30 s, 1 min,
2 min, 5 min and 10 min, and honours a longer `Retry-After`; then it is
`failed`. `auth_required` waits for the user to sign in again (Options ›
Cloud › Sign in again); `quota_exceeded` waits for space and a Retry.
`Retry-After` is read in both of its forms (seconds, or an HTTP date), and a
`503` that names a wait is treated as a request to slow down, so that wait
is kept to rather than guessed at.

Retry goes on from the provider session when there is one. A session the
provider no longer has starts the upload again from the first byte: Drive
and OneDrive find that out by asking the session; Dropbox (`not_found`) and
S3 (`NoSuchUpload`: aborted, or expired by a lifecycle rule) by the refusal
of the next chunk, and they start again once in the same attempt. An S3
upload whose completion went through while VoltGet stopped before recording
it is found by its key at the right size and is not sent again; nothing saw
its parts' checks pass into that object, so it counts as checked by size
only (the local copy then stays). Exports that were running at shutdown go
on at the next start.

Cancel stops an export for good. A cancelled S3 export, and every unfinished
export of a destination the user removes, also abandons its multipart upload
(`AbortMultipartUpload`). Without that, the bucket would go on keeping, and
billing, parts that nothing will complete. A shutdown never abandons an
upload; it goes on next time. Drive, OneDrive and Dropbox sessions expire by
themselves and hold no file, so they are left to expire.

## MEGA: not available (blocker)

MEGA encrypts on the client: an upload is AES-encrypted in chunks with a
per-file key, and the account login derives keys from the password. The
only Rust library is the `mega` crate. Its last release, 0.8.0, came out on
2024-10-09. It brings its own `reqwest` 0.12 client and sends a file in one
request. Using it would mean:

* a networking path outside the Core's client (proxy, adapter and
  confinement rules);
* a password-derived login VoltGet would have to hold;
* client-side cryptography with no maintained upstream.

Writing that cryptography in-house, and validating it without a MEGA
account, is not something to ship unproven. **Decision: DEFER.** The
provider is listed so the user knows it was considered. Options shows it
as "Not available in this version of VoltGet", and the Core refuses a
MEGA destination.

Re-evaluated for MASTER PROMPT 3 (2026-10-03): crates.io still lists 0.8.0
(2024-10-09) as the newest `mega` release, nearly two years without one, so
nothing maintained and auditable has appeared. **Still DEFER.**
`cloud.providers` marks it `shipped: false`, so a window can leave it out
(the planned Cloud page shows only shipped providers).

## Validation

| What | How | Status |
|---|---|---|
| SigV4 | The AWS published example signature, reproduced exactly | Unit test |
| QuickXorHash, Dropbox content hash | Published test vectors | Unit tests |
| Each provider's protocol, resume, conflict, verification, size and checksum mismatch, rate limits, expired auth | `FakeCloud`: a transport that answers as each provider documents, opening no socket | `crates/voltget-cloud/tests/exports.rs` |
| A session the provider forgot (all four resumable providers), an S3 completion whose answer was lost, Drive "Fail", STS keys and their expiry, the key check and its refusals (missing bucket, wrong region, no `s3:ListBucket`), `Retry-After` as a date | The same fakes, with those faults | `crates/voltget-cloud/tests/exports.rs` (Cloud Export V2 section) |
| S3-compatible presets build only addresses a target accepts | Unit test | `voltget_cloud::s3` |
| Export as a stage: all providers end to end from a real local download; sealed secrets; restart resume; rules; local copy removed only after a content check | `crates/voltget-app-api/tests/cloud_export.rs` | Integration tests |
| Keys refused before they are kept, with the reason; temporary keys export and then ask for new ones; a chat refuses "Fail"; provider facts and presets from the Core | `crates/voltget-app-api/tests/cloud_export.rs` | Integration test |
| The shared upload limit; Storage full clearing; editing a place without signing in again; account names; revocation; rules of a removed destination; field checks; sign-ins ended with their window; the export notification | `crates/voltget-app-api/tests/cloud_v1.rs`; `Pacer` unit tests in `upload.rs`; `Target::check` unit test | Integration and unit tests; four of them shown to fail with their fix withheld |
| Window surfaces | `apps/desktop/src/renderer/src/test/cloud.test.tsx` | Renderer tests |
| A WebDAV or Nextcloud redirect named, the address a new form's test found, a Nextcloud's WebDAV folder from `status.php` (RC2 issue 08) | `FakeCloud` (in memory, no socket) in `crates/voltget-cloud/tests/providers.rs` and `crates/voltget-app-api/tests/cloud_connection.rs` | Integration tests |
| Against a real Nextcloud (its redirects, `status.php`, the account API, Login Flow v2) and a real WebDAV server | Needs a real server and account | **PENDING (owner)** |
| Against the real Google Drive, OneDrive, Dropbox, AWS S3 (and STS keys) and Telegram | Needs real accounts and registered OAuth apps | **EXTERNAL VALIDATION PENDING** |
| Against Cloudflare R2, Backblaze B2, Wasabi, Google Cloud Storage (HMAC) and MinIO | Needs accounts (or a MinIO instance over `https`) | **EXTERNAL VALIDATION PENDING** |

The fake is not a provider. Passing against it shows VoltGet follows the
providers' documented protocols. It does not show those services accept
VoltGet's requests today.
