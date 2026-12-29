# Errors

Every failure the user sees carries the same five things, whatever produced
it:

| | What | Where |
|---|---|---|
| **Code** | A stable identifier for the specific failure | `ErrorCode` (Core), `kind` (commands), `ArchiveFaultCode`, `ScanFaultCode` |
| **Sentence** | What the user reads, in their language | `app/errors.ts`, from the code |
| **Detail** | English technical detail, for a tooltip or a support request | `message`, with every URL cut to its host |
| **Retry** | Whether trying again can help | `retryable`, and `retry_after_secs` when a server said how long |
| **Security** | Whether the failure was VoltGet protecting the user | `security`: `warning` or `critical`, when it applies |

The rule that makes this work: **no sentence the Core writes is ever matched
by the UI.** English is detail. The sentence comes from the code. Until the
closure pass the renderer recognised some torrent and debrid failures by the
exact English sentence the Core wrote, so rewording a message quietly turned
a specific sentence into a vague one. Those tables are gone.

## Download failures

`DownloadError` has a `kind`: the broad category that decides the fallback
sentence and the default retry. It also has a `code`, the specific failure:

* **HTTP:** `http_unauthorized`, `http_forbidden`, `http_not_found`,
  `http_gone`, `http_rejected`, `http_range_not_satisfiable`,
  `http_server_error`, `http_throttled`, `http_protocol`.
* **FTP:** `ftp_not_logged_in`.
* **Network:** `dns_failed`, `timeout`, `stalled`, `tls_failed`,
  `connection_failed`, `no_adapter`.
* **Proxy:** `proxy_auth_rejected`, `proxy_failed`. Both offer
  Options › Proxy.
* **Safety:** `insecure_redirect`, `blocked_destination`. These carry
  `security: warning`.
* **The file:** `resource_changed`, `integrity_mismatch` (warning),
  `storage_failed`, `resume_unusable`.
* **Torrents:** `torrent_invalid`, `torrent_unsafe_path` (warning),
  `torrent_no_peers`, `torrent_engine_failed`, `torrent_already_added`.
* **Debrid:**
  * the account: `debrid_not_connected`, `debrid_token_rejected`,
    `debrid_not_permitted`, which offer Options › Integrations;
  * the provider and its hosts: `debrid_unsupported_host`,
    `debrid_host_unavailable`, `debrid_rate_limited`, `debrid_active_limit`,
    `debrid_refused`, `debrid_unreachable`, `debrid_malformed`,
    `debrid_unsupported`;
  * the remote task: `debrid_source_invalid`, `debrid_no_sources`,
    `debrid_malware` (critical), `debrid_content_refused`,
    `debrid_remote_error`, `debrid_task_gone`, `debrid_stalled`;
  * the files and links: `debrid_file_mismatch` (warning),
    `debrid_link_expired`.
* **Streams and helpers** (HLS, DASH, MMS, pages): `media_unsupported`,
  `media_no_audio_track`, `media_unsafe_url` (warning),
  `media_manifest_invalid`, `media_helper_missing`, `media_helper_rejected`,
  `media_helper_failed`, `media_extraction_failed`, `media_not_playable`,
  `media_mixed_content` (warning), `media_not_a_stream`,
  `media_live_nothing_captured` (a live stream ended, stalled or stopped
  answering before any of it was kept; a capture that kept something
  completes instead, and says why it ended).
* **Other:** `cancelled`, `internal`, `invalid_url`, `unsupported_scheme`,
  `unspecified`. The last is what a record written before codes reads as;
  the UI then falls back to the kind.

An attempt whose every link failed reports the failure the links share,
with its code (`http_forbidden`, `http_gone`, `source_sign_in_required`,
`source_unresolved`, `resource_changed`, `connection_failed` …), not
`internal`; the detail names the adapters and their errors, never a URL
(`Error::EveryLinkFailed`, `MULTILINK.md`). An origin that sends the whole
file where a range was asked is `http_protocol`; a page where the file was
is `source_unresolved`.

Each is set where the failure is known:

* `map_engine_error` for every route's transfer;
* `map_media_failure`;
* `torrent_job::map_failure`;
* `debrid::map_error`;
* `no_adapter_error`;
* the few direct failures (a proxy password that cannot be read, a torrent
  engine that does not start).

**A code is never renamed or reused.** It is stored in job records and read
by the UI. A new failure gets a new code; one no longer produced stays.

## The drift check

`debrid.test.tsx` (`the error codes`) reads the Rust enum from `dto.rs` and
fails when:

* a code has no sentence in `ERROR_CODES`, so a new failure cannot reach the
  user as a vaguer sentence by accident;
* a sentence names a code the Core no longer has.

## Other failures

* **Commands** (an IPC call refused by the shell or the Core) are
  `BridgeError { kind, message }`. `kind` is a stable code (`invalid_request`,
  `unknown_download`, `registration`, `window`, ...) that `commandError` maps
  the same way.
* **Archives** report `ArchiveFaultCode` (`wrong_password`, `missing_volume`,
  `unsafe_entry`, ...), and **scans** report `ScanFaultCode`. Each has its own
  table in the window that shows it.
* **The browser extension and the native host** speak the wire protocol's
  typed `RejectReason`.

## Detail is redacted twice

* **In the Core:** `voltget_core::redact::urls` cuts every URL in error text to
  `scheme://host/…` (see `FILE-TRUST.md` §3), and debrid text goes through
  the provider layer's own redactor.
* **In the UI:** `redact` removes credentials, token-like query parameters and
  header values again before a detail is shown or copied.
