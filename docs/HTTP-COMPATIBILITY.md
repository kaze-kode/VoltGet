# HTTP/HTTPS compatibility matrix

Every row is proven against the deterministic test origin
(`crates/voltget-testserver`), not an Internet service, so it runs the same
on every machine and in CI. "Intact" means the finished file's SHA-256
equals the origin's; "refused" means the download stops with a reason and
nothing under the final name.

| Origin behaviour | Outcome | Test |
|---|---|---|
| HTTP/1.1, known length, ranges | intact, segmented | `voltget-core/tests/multilink.rs::ranged_download_produces_a_byte_exact_file` |
| HTTP/2 (ALPN over TLS), one adapter | intact, h2 negotiated | `app-api/tests/compat_matrix.rs::http2_over_tls_downloads_intact_on_one_adapter` |
| HTTP/2 over two adapters | own bound connection per link | `proxy.rs::http2_over_two_adapters_uses_its_own_bound_connection_per_slot` |
| Unknown length, chunked | intact, length known at the end | `compat_matrix.rs::an_unknown_length_chunked_body_completes` |
| No range support | intact, one stream, reason shown | `multilink.rs::origin_ignoring_range_falls_back_to_a_single_stream`, `volt_boost.rs::an_origin_without_ranges_reports_volt_boost_unavailable` |
| Ranges work but are not advertised | intact, segmented | `multilink.rs::ranges_are_used_even_when_accept_ranges_is_not_advertised` |
| `Accept-Ranges: bytes` advertised, `Range` ignored | intact, one stream, reason shown | `compat_matrix.rs::an_origin_that_advertises_ranges_but_ignores_them_still_gives_an_intact_file` |
| Range length capped by the origin | intact | `multilink.rs::an_origin_capping_range_length_still_completes` |
| Wrong `Content-Range` | refused, never written | `multilink.rs::a_wrong_content_range_is_refused_rather_than_written` |
| 416 | fatal, not retried | `multilink.rs::range_not_satisfiable_is_fatal_not_retried_forever` |
| Strong ETag unchanged / changed on resume | resumed / started over | `multilink.rs::resume_reuses_progress_when_the_etag_is_unchanged`, `resume_refuses_a_changed_etag` |
| Last-Modified only | intact; a change mid-download is caught | `compat_matrix.rs::last_modified_alone_is_enough_to_download_intact`, `multilink.rs::a_last_modified_change_mid_download_is_caught` |
| No validator at all | intact; a change of size is caught on every response, and a change under the same size is sampled (IDM-REA feature 1, the Volt Integrity Guard): a segmented download (or a resume) without a strong validator, Last-Modified or digest compares 16 KiB at request boundaries while it runs and four 64 KiB windows before the file takes its name, each over another adapter; a difference lets every byte go and the ladder restarts it (segmented, then one stream, then stop). A same-size edit no comparison covers is not seen; the file is reported `Sampled`, not verified | `compat_matrix.rs::an_origin_with_no_validator_at_all_still_downloads_intact`, `multilink.rs::a_change_is_caught_even_without_a_strong_validator` (weak ETag), `one_version.rs::a_validator_less_file_replaced_mid_download_is_caught_and_fetched_again_whole`, `hybrid_integrity.rs` |
| Redirect chain, every 3xx status | followed to the file | `multilink.rs::redirects_are_followed_to_the_real_resource`, `every_redirect_status_is_followed_to_the_real_resource` |
| Redirect loop | stops at the hop budget | `multilink.rs::a_redirect_loop_stops_at_the_hop_budget`, `the_hop_budget_is_exactly_max_redirects` |
| Cross-origin redirect chain | intact; credentials and custom headers not carried | `compat_matrix.rs::a_redirect_chain_to_another_origin_ends_at_the_real_file`, `multilink.rs::a_redirect_to_another_origin_does_not_carry_the_credentials`, `http_auth.rs::credentials_and_custom_headers_never_follow_a_redirect_to_another_host` |
| HTTPS → HTTP redirect, non-HTTP scheme | refused for every download, typed or from the browser (a plain `http://` address the user gives is followed) | `compat_matrix.rs::a_typed_https_download_is_never_downgraded_to_http`, `update.rs::an_https_to_http_redirect_is_refused`, `multilink.rs::a_redirect_to_a_non_http_scheme_is_refused` |
| Body cut short on every response | intact, no backoff after a useful cut | `compat_matrix.rs::a_body_cut_short_on_every_range_still_completes_intact`, `multilink.rs::an_origin_that_cuts_every_response_after_a_useful_amount_is_not_slowed_by_backoff`, `a_dropped_connection_is_retried_and_the_file_still_completes` |
| Stream cut short with no ranges | failed, never called complete | `core_api.rs::a_stream_cut_short_fails_and_is_never_called_complete` |
| Slow body | intact | `compat_matrix.rs::a_slow_body_completes_intact`, `multilink.rs::a_very_slow_link_does_not_stall_completion` |
| Stalled body (open, silent) | taken over, intact | `compat_matrix.rs::a_body_that_stalls_once_is_taken_over_and_completes`, `multilink.rs::a_stalled_range_is_taken_over_by_a_healthy_worker_without_duplicate_bytes` |
| 401 Basic, Digest (nonce per request) | answered to a challenge only | `http_auth.rs::a_saved_site_login_answers_a_basic_challenge_and_is_never_sent_unasked`, `digest_is_answered_per_request_across_a_segmented_download` |
| Custom `Authorization` | on every range | `multilink.rs::authorization_reaches_the_origin_on_every_range` |
| Wrong login | fails once, never retried | `http_auth.rs::a_refused_login_fails_once_and_is_never_retried` |
| A cookie set on the way (`Set-Cookie` on a redirect or a response) | kept in the download's own jar (memory only, never written) and sent by RFC 6265: `Domain` only if it domain-matches and is not a public suffix (vendored PSL, `crates/voltget-core/data/public_suffix_list.dat`), `Path`, expiry, `Secure` (never set over HTTP), `__Secure-`/`__Host-`, partitioned within the download's top-level site; never to another site; the browser's own cookies keep their own-origin rule | `voltget-core/tests/cookie_jar.rs`, `net/cookies.rs` tests (ENG-039) |
| Cookie required | on every range; a missing one fails loudly | `multilink.rs::every_ranged_request_carries_the_session_cookie`, `a_missing_cookie_fails_loudly_instead_of_downloading_a_login_page` |
| Referer required on every range | intact; refused without it | `compat_matrix.rs::a_site_that_checks_the_referer_on_every_range_is_answered` |
| Custom header / User-Agent required | on every range; reserved headers refused | `compat_matrix.rs::a_custom_header_a_site_requires_reaches_every_range`, `http_auth.rs::user_agent_and_headers_reach_the_origin_and_reserved_headers_are_refused` |
| 408, 429, 500, 502, 503, 504, Retry-After | waits, then completes | `retry.rs::every_passing_server_answer_waits_and_then_completes`, `a_retry_after_is_obeyed_before_asking_again` |
| 503 without `Retry-After` | a temporary overload: the link backs off 2 s and completes; not a refusal (Volt Boost's level and the request size stay) unless three come within 60 s; 429 and 503 with `Retry-After` unchanged | `voltget-core/tests/server_compatibility.rs::a_bare_503_burst_is_an_overload_not_a_refusal`, `a_503_with_retry_after_is_still_a_refusal`, `scheduler/policy.rs::a_bare_503_is_an_overload_and_only_a_pattern_is_a_refusal` (ENG-010) |
| Certificates: expired, another name, untrusted, revoked, or sent without its intermediate | webpki and Windows both check every certificate (HTTP/1.1, HTTP/2, HTTP/3, FTPS): a refused one fails at once with its reason (`Error::Certificate`, never retried); Windows fetches a missing intermediate (AIA) and checks revocation; revocation it cannot establish within 150 ms is accepted for that handshake (soft-fail) while the check carries on and its answer applies to the next connections. Measured on 12 public origins: warm p95 +0.4 ms, cold p95 +44 ms (5 runs, 60 cold samples); an unreachable CRL costs 150 ms, not Windows' 10 s | `voltget-core/tests/certificates.rs` (6 tests), `tls_latency.rs` (live, opt-in) (ENG-051) |
| Dual-stack host whose IPv6 (or IPv4) path is broken | Happy Eyeballs v2 for TCP: families alternate, the next address starts 250 ms after the last or at once when it fails, the first connection wins, at most 4 at once; the address that connected is tried first next time on that adapter; TLS runs on the winner only. A refused `::1` used to cost 2 s on Windows and a blackholed address the 15 s connect timeout | `net/eyeballs.rs` tests (`a_blackholed_first_address_costs_one_attempt_delay_not_a_timeout`, …), `server_compatibility.rs::the_family_that_connected_is_tried_first_next_time` (ENG-048) |
| Signed link that says when it expires (`Expires=`, `X-Amz-Expires`, `se=`, …) and is refused after | its next link is asked for ahead of expiry (`source::expiry`: a fifth of its life ahead, 30 s–5 min, never before half its life), proven against the bytes on disk and put in place while the old one still works; no request meets the expired link. A link it could not renew is refreshed on the refusal, as before | `voltget-core/tests/source_refresh.rs::j_a_link_that_says_when_it_expires_is_renewed_before_it_is_refused` (ENG-044) |
| Relative `Location` (`?q`, `./`, `../`, `//host`, a fragment) | resolved as RFC 3986 §5.2 says, dot segments removed; scheme checks unchanged | `probe/http.rs::relative_redirects_resolve_as_rfc_3986_says` (the §5.4 examples), `a_query_only_redirect_keeps_the_path_and_the_signed_query_changes` (ENG-037) |
| `Content-Disposition` with raw UTF-8 or latin-1 bytes (Arabic, CJK) | the name is kept: UTF-8 when the bytes are UTF-8, latin-1 otherwise; `filename*` still wins | `probe/content_disposition.rs::a_raw_utf8_filename_is_read_not_discarded`, `a_raw_latin1_filename_is_read_as_latin1`, `server_compatibility.rs::a_raw_utf8_content_disposition_name_reaches_the_probe` (ENG-038) |
| `Content-Encoding` gzip, br, deflate, zstd or compress although `identity` was asked for | refused at the probe, on a range or on one stream, nothing written, not retried; a coding that names the file's own format (a `.tar.gz` sent as gzip, Apache's `AddEncoding`) is the file and is kept intact; labels that transform nothing (`identity`, `binary`) are ignored | `server_compatibility.rs::a_compressed_body_is_never_written_as_the_file`, `a_coding_that_names_the_files_own_format_or_no_transform_is_downloaded_exactly` (ENG-036) |
| HTTP proxy, SOCKS4a, SOCKS5, system/PAC | through the proxy only | `proxy.rs` (whole file) |
| HTTPS through a proxy (CONNECT) | TLS end to end; the proxy sees the authority only | `proxy.rs::an_https_download_runs_end_to_end_through_a_proxy` |
| Offsets beyond 4 GiB | exact | `voltget-core/tests/large_offsets.rs`, `core_api.rs` virtual 5 GiB tail |
| HTTP/3 (QUIC), when turned on and the origin offers it (`Alt-Svc`) | exact; ranges, resume, preview and cancel as over TCP; TCP when UDP does not get through; never through a proxy; off unless turned on. RC2: one UDP socket per QUIC connection; the origin's addresses raced 250 ms apart, the one that answered first next time; a handshake gets a head start (1.5 × the TCP setup, 0.3–1 s), past it that connection uses TCP while the handshake carries on and is adopted later | `voltget-core/tests/http3.rs` (whole file), `http3_connections.rs` |
| Ranges served, but any request with `If-Range` answered 200 (Wikimedia's media servers, 2026-10-12) | intact, segmented: asked again without `If-Range` once a 200 carries the probed validator; every 206 still held to it; a file replaced meanwhile is never spliced | `voltget-core/tests/if_range_ignored.rs` (FPP-B1) |
| Probe answered `206` with `Content-Range: bytes 0-0/*` (GitHub's API) | intact, one stream of unknown length | `voltget-core/tests/unknown_total_range.rs` (FPP-B2) |
| Redirected, no `Content-Disposition`, no name given | saved under the last address's name (`…/download` → `7z2408-x64.exe`), unless that names nothing better (an opaque object id keeps `report.pdf`); the Add window shows the same name | `app-api/tests/redirect_names.rs` (FPP-B3) |

Not supported, and so not in the matrix: HTTP/3 discovered any way other
than `Alt-Svc` (DNS HTTPS records, prior knowledge). An `https://` proxy (TLS
to the proxy) is supported since ENG-053 (`voltget-core/tests/https_proxy.rs`;
`docs/PROXY.md`).

Origin authentication is supported: Basic and Digest when the server
challenges, and NTLM, Negotiate and Kerberos through Windows SSPI with
channel binding and connection-bound pooling (`voltget-core/src/net/sspi.rs`,
`voltget-core/src/net/auth.rs`, `voltget-core/tests/windows_auth.rs`).
Credentials go only to the origin they were given for, never across a
redirect. Kerberos proper (not NTLM inside SPNEGO) against a real domain
server is still to be validated on a domain-joined machine.

## Found while building the matrix

* **An origin that cuts every response partway was nearly stalled.** Several
  connections cut at the same moment put five errors on the link between two
  commits, and it was benched for its 15-second rejoin wait while it was
  delivering; each cut was also followed by the error backoff. A 3 MiB file
  took over a minute. A link that committed bytes in the last second is now
  at most Degraded (`LinkState::PRODUCTIVE_WINDOW`), and a response that
  delivered 64 KiB or more before breaking is followed at once
  (`PRODUCTIVE_CUT`): the same file takes under half a second. A link that
  has stopped delivering still goes offline as before, at most a second
  later.
* **The test origin dropped what it had "sent".** Erroring a body at once let
  hyper discard its unflushed buffer, so a client saw far less than the byte
  count the test configured. A cut now waits a moment for the bytes to reach
  the wire, except for `fail_sources` (an adapter that does not work), which
  still resets before the headers.
