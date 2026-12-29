# Recovery advice

Implementation: `crates/voltget-app-api/src/advice.rs` (the decision),
`advice_facts`, `advise_with` and `advice` in `vault.rs` (the facts the Core
fills in), `get_download` in `lib.rs` (fills `advice` on the details); in
the renderer `AdviceBanner` in `windows/VaultTabs.tsx`, shown by
`windows/PropertiesWindow.tsx`.

For a download that is not simply going, the advice says three things:
what the situation is, what VoltGet will do about it by itself, and the one
thing the user could do that would help. It does not act; retries, waits
and failover are done elsewhere (`RETRY.md`, `HTTP-AUTH.md`, `QUOTAS.md`,
`SCHEDULER.md`, `SOURCES.md`) and the advice describes them.

## What it is decided from

The advice is a pure function of facts. It never reads an error's message
text; it reads its code (`ERRORS.md`).

| Fact | Where it comes from |
|---|---|
| state | the download's state |
| error code, retryable, security level | the download's last error |
| waiting reason, waiting until | the download's wait (`WaitReason`), as its row shows it |
| online | whether Windows reports a network (the same check the retry layer uses) |
| folder available | whether the **root** of the destination (the drive, or the share) exists |
| short of space | free space on the destination folder's volume (or its root) is less than what the download still needs; when the size is unknown, only a volume with no free space at all counts |
| compatible mirror | another source, not the one in use, whose identity allows resuming (`SOURCES.md`) |
| resumable | bytes on disk, and the origin accepted ranges (or it is a torrent) |
| threat | the malware scan found a threat in the file or in what was extracted from it |
| scan failed | the malware scan of the file failed |

The same facts always give the same advice.

## The advice

Checked in this order; the first that applies is the answer.

**Before anything else, in any state:**

| Situation | Automatic | Action |
|---|---|---|
| A threat was found in the file (by the scan): `threat_found` | nothing | Open the Security Center |

**By state:**

| State | Situation | Automatic | Action |
|---|---|---|---|
| Completed, and its scan failed | `scan_failed` | nothing | Open the Security Center |
| Completed, Downloading, Probing, Verifying | `fine` | nothing | none |
| Paused | `paused` | nothing | Resume when resumable, otherwise Download it again from the start |
| Cancelled | `cancelled` | nothing | Download it again from the start |
| Queued, not waiting | `fine` | nothing | none |
| Queued, waiting | see the next table | | |
| Failed | see the failure table | | |

**Queued and waiting** (the time, when known, is given as `at_unix_ms`):

| Wait | Situation | Automatic | Action |
|---|---|---|---|
| No network (`offline`) | `waiting_for_network` | carries on when the network is back | none |
| The schedule (`scheduled`) | `waiting_for_schedule` | starts at the scheduled time | none |
| A data quota (`quota`) | `waiting_for_quota` | starts when the quota resets | none |
| Its queue is full, or the global limit (`queue_full`, `global_limit`) | `waiting_for_slot` | starts when a slot frees | none |
| Its queue is stopped (`queue_stopped`) | `queue_stopped` | nothing | Start the queue |
| A retry at a set time (`retrying`) | the failure's own situation (below); `waiting_to_retry` when that would be `permanent_failure` or `fine` | tries again at the time | the failure's own action |
| A login was refused (`credentials`) | `login_required`, or `proxy_login_required` when the proxy refused | carries on once the login is saved | Enter the login, or the proxy login |
| Held for the user's decision (`user`) | `needs_decision` | nothing | Answer the question it is waiting on |

**Failed**, by the error code. First two checks that come before the code:

| Condition | Situation | Automatic | Action |
|---|---|---|---|
| A network failure (`dns_failed`, `timeout`, `stalled`, `connection_failed`, `tls_failed`) while Windows reports no network | `failed_offline` | nothing | Try again |
| The error is marked critical for safety (today only a debrid provider reporting malware) | `threat_found` | nothing | Open the Security Center |

Then:

| Code | Situation | Action |
|---|---|---|
| `http_not_found`, `http_gone` | `mirror_available` when there is a compatible mirror, else `source_gone` | Use another address, else Add another address |
| `http_forbidden`, `http_rejected` | `mirror_available`, else `source_refused` | Use another address, else Add another address |
| `source_unresolved` (the address led to a page and no link on it could be taken safely as the file) | `mirror_available`, else `source_refused` | Use another address, else Add another address |
| `http_unauthorized`, `ftp_not_logged_in`, `source_sign_in_required` | `login_required` | Enter the login |
| `proxy_auth_rejected` | `proxy_login_required` | Enter the proxy login |
| `resource_changed`, `resume_unusable`, `http_range_not_satisfiable` | `mirror_available`, else `file_changed` | Use another address, else Download it again from the start |
| `integrity_mismatch`, `debrid_file_mismatch` | `integrity_failed` | Use another address when there is a compatible mirror, else Download it again from the start |
| `storage_failed` | `destination_unavailable` when the root is missing; `disk_full` when short of space; else `storage_failed` | Choose a folder / Free some space / Choose a folder |
| `debrid_not_connected`, `debrid_token_rejected`, `debrid_not_permitted` | `provider_not_connected` | Connect the account |
| `debrid_unreachable`, `debrid_rate_limited`, `debrid_active_limit`, `debrid_host_unavailable`, `debrid_remote_error`, `debrid_stalled`, `debrid_link_expired`, `debrid_task_gone`, `provider_failed` | `provider_unavailable` | Try again |
| `media_helper_missing` | `helper_missing` | Set up helpers |
| `insecure_redirect`, `blocked_destination`, `media_unsafe_url`, `torrent_unsafe_path` | `blocked_for_safety` | none: there is no way around a safety refusal |
| `debrid_malware` | `threat_found` | Open the Security Center |
| `torrent_no_peers` | `no_peers` | Try again |
| `no_adapter` | `no_adapter` | Check network adapters |
| `cancelled` | `cancelled` | Download it again from the start |
| `http_server_error`, `http_throttled`, `dns_failed`, `timeout`, `stalled`, `connection_failed`, `tls_failed`, `http_protocol`, `proxy_failed` | `temporary_failure` | Try again |
| any other code, retryable | `temporary_failure` | Try again |
| any other code, not retryable | `permanent_failure` | none |
| no code, retryable / not retryable | `temporary_failure` / `permanent_failure` | Try again / none |

For a Failed download the automatic part is always *nothing*: a failure
VoltGet will try again is not Failed but Queued with the `retrying` wait
(`RETRY.md`), and it is described by the table above that one. Failover to
another source (`SOURCES.md`) starts as a download fails, and the advice
does not mention it; if it switches, the download is started again and the
advice follows its new state.

## Where it is shown

`get_download` fills `advice` on the details every time they are read. It is
also its own call (`download_advice`, and `advice` in the local API).

Properties shows it as a banner above the tabs (`AdviceBanner`), except for
`fine` and `paused`:

* the situation, in the user's language, keyed on its code;
* what VoltGet does by itself, with the time when there is one;
* the action. Where the help is one click it is a button:

| Action | The button |
|---|---|
| Try again, Resume | resumes the download (starts it, when it is queued) |
| Start the queue | starts its queue |
| Add another address, Use another address | opens the Sources tab |
| Enter the login | opens the General tab |
| Open the Security Center | opens Insights at Security |
| Connect the account | opens Options at Integrations |
| Set up helpers | opens Options at Media |
| Check network adapters | opens the Network window |

Download it again from the start, Choose a folder, Free some space, Answer
the question and the proxy login are shown as text, not buttons. A
`threat_found` or `blocked_for_safety` banner is marked as bad.

Properties reads the details again when the download's state changes, and
every 3 s while it transfers, so the banner follows.

## Limits

* The folder check looks at the root of the destination only: a missing
  folder on a present drive is `storage_failed`, not
  `destination_unavailable`.
* The space check compares with what is still to come; with an unknown size
  it can only see a full volume.
* `failed_offline` is a Failed download that failed for want of a network.
  It is not waiting: it does not carry on by itself when the network is
  back, and the banner offers Try again. `waiting_for_network` is only a
  Queued download waiting for the network. A scheduled retry (`retrying`)
  of such a failure shows `failed_offline` with the time of the retry.
* `threat_found` says *A threat was found in this file.* It does not name
  who found it: the malware scan, or a debrid service's malware report
  (`debrid_malware`, or an error marked critical).
* *Add another address* and *Use another address* open the Sources tab. A
  tab opened from the advice's button is shown whatever the detail level
  (otherwise Sources is shown only at the advanced level), but Sources
  exists only for a plain HTTP, HTTPS or FTP download on the native route.
  Where it does not exist, the button leaves Properties on General.
* The advice is in Properties only: the list and its tooltips do not show
  it.

## Tests

Unit (`advice.rs`): waits say what VoltGet does by itself and when (offline,
quota with its time, a stopped queue); a login wait asks for the right
login, site or proxy; a scheduled retry keeps the failure's situation and
says when; a gone file points to a mirror when there is one; storage
failures are told apart (a missing drive, no space); a network failure
while offline is `failed_offline`; safety comes first, and a safety refusal
offers nothing; a checksum failure offers a fresh download; every error
code not named still gets advice that is not `fine`.

Integration (`tests/vault.rs`): a download whose origin answers 404 ends
with `source_gone` and Add another address; a paused download is `paused`;
a download that failed its checksum is `integrity_failed`.
