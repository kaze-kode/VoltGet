// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The error presentation layer: how anything that went wrong reads to the
 * user.
 *
 *   machine code (domain + kind)  →  message key  →  localised sentence
 *                                 →  optional action (a registry command)
 *                                 →  redacted technical detail
 *
 * Nothing in React turns a Core or shell message into UI text itself. Raw
 * messages are English and may carry a URL, so they only ever travel as
 * `detail` for a tooltip or a "technical details" line, and only after
 * `redact` has removed credentials and tokens.
 *
 * Domains: `download` (a transfer's own failure, `CoreError`, read by its
 * stable `code` and then its `kind`), `command` (an IPC call the shell or
 * Core refused, `BridgeError`, read by its `kind`). Archives and malware
 * scans report their own typed fault codes (`ArchiveFaultCode`,
 * `ScanFaultCode`), read the same way where they are shown. No sentence the
 * Core writes is ever matched: English text is detail, never the key.
 *
 * The Core also reports a few fixed notes (why a link is unusable, why Volt
 * Boost uses one connection). `coreNote` translates those it knows and keeps
 * any other as detail, never as the sentence.
 */

import type { MessageKey, T } from '../i18n'
import type { CommandId } from '../model/commands'
import { isBridgeError, type CoreError } from '../tauri/contract'

/** A follow-up the user can take, run through the command registry. */
export interface ErrorAction {
  command: CommandId
  arg?: string | number
}

export interface Presented {
  text: string
  /** Technical detail, redacted. Empty when there is none. */
  detail: string
  action?: ErrorAction
  /** The failure was VoltGet protecting the user. */
  security?: 'warning' | 'critical'
}

interface Entry {
  key: MessageKey
  action?: ErrorAction
}

const DOWNLOAD_ERROR: Record<CoreError['kind'], Entry> = {
  network: { key: 'error.download.network' },
  rejected: { key: 'error.download.rejected' },
  auth_required: { key: 'error.download.authRequired' },
  resource_changed: { key: 'error.download.resourceChanged' },
  storage: { key: 'error.download.storage' },
  integrity: { key: 'error.download.integrity' },
  no_interface: { key: 'error.download.noInterface', action: { command: 'network' } },
  invalid_request: { key: 'error.download.invalidRequest' },
  unsupported: { key: 'error.download.unsupported' },
  needs_helper: { key: 'error.download.needsHelper' },
  cancelled: { key: 'error.download.cancelled' },
  internal: { key: 'error.download.internal' }
}

const COMMAND_ERROR: Record<string, Entry> = {
  unknown_download: { key: 'error.command.unknownDownload' },
  invalid_transition: { key: 'error.command.invalidTransition' },
  invalid_request: { key: 'error.command.invalidRequest' },
  store: { key: 'error.command.store' },
  engine: { key: 'error.command.engine' },
  awaiting_confirmation: { key: 'error.command.awaitingConfirmation' },
  missing_file: { key: 'error.command.missingFile' },
  open: { key: 'error.command.open' },
  io: { key: 'error.command.io' },
  too_large: { key: 'error.command.tooLarge' },
  window: { key: 'error.command.window' },
  registration: { key: 'error.command.registration', action: { command: 'browser' } },
  tray: { key: 'error.command.generic' },
  preview_not_ready: { key: 'error.command.previewNotReady' }
}

// ── redaction ──────────────────────────────────────────────────────────────

const SECRET_PARAM = /([?&;](?:[\w.-]*(?:token|key|sig|signature|secret|password|passwd|pwd|auth|session|credential)[\w.-]*)=)[^&#\s"']*/gi

/**
 * Remove what must never be shown or copied from an error: a password in a
 * URL (`https://user:pass@host`), token-like query parameters, and header
 * values that carry credentials.
 */
export function redact(text: string): string {
  return text
    .replace(/\b([a-z][a-z0-9+.-]*:\/\/)[^/\s@"']+@/gi, '$1***@')
    .replace(SECRET_PARAM, '$1***')
    .replace(/\b(authorization|proxy-authorization|cookie|set-cookie)(\s*[:=]\s*)[^\r\n]*/gi, '$1$2***')
}

// ── presenting ─────────────────────────────────────────────────────────────

const presented = (t: T, e: Entry, detail: string): Presented => ({ text: t(e.key), detail: redact(detail), action: e.action })

const INTEGRATIONS: ErrorAction = { command: 'options', arg: 'integrations' }
const PROXY: ErrorAction = { command: 'options', arg: 'proxy' }

/**
 * Every specific failure the Core reports, by its stable code (Core
 * `ErrorCode`). The sentence comes from the code, never from the Core's
 * English: "no peer answered" and "the connection failed" are both network
 * failures and not the same problem, and "the token was not accepted" and
 * "the site is not covered" send the user to different places. A test reads
 * the Rust enum and fails when a code here is missing, so a new failure
 * cannot reach the user as a vaguer sentence by accident.
 */
export const ERROR_CODES: Readonly<Record<string, Entry>> = {
  unspecified: { key: 'error.download.internal' },
  cancelled: { key: 'error.download.cancelled' },
  internal: { key: 'error.download.internal' },
  invalid_url: { key: 'error.download.invalidRequest' },
  unsupported_scheme: { key: 'error.download.invalidRequest' },
  http_unauthorized: { key: 'error.download.authRequired' },
  http_forbidden: { key: 'error.http.forbidden' },
  http_not_found: { key: 'error.http.notFound' },
  http_gone: { key: 'error.http.gone' },
  http_rejected: { key: 'error.download.rejected' },
  http_range_not_satisfiable: { key: 'error.download.rejected' },
  http_server_error: { key: 'error.http.serverError' },
  http_throttled: { key: 'error.http.throttled' },
  http_protocol: { key: 'error.download.network' },
  ftp_not_logged_in: { key: 'error.download.authRequired' },
  dns_failed: { key: 'error.net.dns' },
  timeout: { key: 'error.download.network' },
  stalled: { key: 'error.download.network' },
  tls_failed: { key: 'error.net.tls' },
  connection_failed: { key: 'error.download.network' },
  no_adapter: { key: 'error.download.noInterface', action: { command: 'network' } },
  proxy_auth_rejected: { key: 'error.proxy.auth', action: PROXY },
  proxy_failed: { key: 'error.proxy.failed', action: PROXY },
  insecure_redirect: { key: 'error.security.insecureRedirect' },
  blocked_destination: { key: 'error.security.blockedDestination' },
  resource_changed: { key: 'error.download.resourceChanged' },
  integrity_mismatch: { key: 'error.download.integrity' },
  storage_failed: { key: 'error.download.storage' },
  resume_unusable: { key: 'error.download.storage' },
  torrent_invalid: { key: 'error.torrent.invalid' },
  torrent_unsafe_path: { key: 'error.torrent.unsafePath' },
  torrent_no_peers: { key: 'error.torrent.metadata' },
  torrent_proxy_no_discovery: { key: 'error.torrent.proxyNoDiscovery', action: PROXY },
  torrent_multi_wan_no_discovery: { key: 'error.torrent.multiWanNoDiscovery' },
  torrent_engine_failed: { key: 'error.torrent.engine' },
  torrent_already_added: { key: 'error.torrent.alreadyAdded' },
  torrent_secret_unavailable: { key: 'error.torrent.secretUnavailable' },
  debrid_not_connected: { key: 'error.debrid.notConnected', action: INTEGRATIONS },
  debrid_token_rejected: { key: 'error.debrid.badToken', action: INTEGRATIONS },
  debrid_not_permitted: { key: 'error.debrid.forbidden', action: INTEGRATIONS },
  debrid_unsupported_host: { key: 'error.debrid.unsupportedHost' },
  debrid_host_unavailable: { key: 'error.debrid.hostUnavailable' },
  debrid_rate_limited: { key: 'error.debrid.rateLimited' },
  debrid_active_limit: { key: 'error.debrid.activeLimit' },
  debrid_refused: { key: 'error.debrid.refused' },
  debrid_unreachable: { key: 'error.debrid.unreachable' },
  debrid_malformed: { key: 'error.debrid.malformed' },
  debrid_unsupported: { key: 'error.debrid.unsupported' },
  debrid_source_invalid: { key: 'error.debrid.failedInvalid' },
  debrid_no_sources: { key: 'error.debrid.failedNoSources' },
  debrid_malware: { key: 'error.debrid.failedMalware' },
  debrid_content_refused: { key: 'error.debrid.failedRefused' },
  debrid_remote_error: { key: 'error.debrid.remoteFailed' },
  debrid_task_gone: { key: 'error.debrid.gone' },
  debrid_stalled: { key: 'error.debrid.stalled' },
  debrid_file_mismatch: { key: 'error.debrid.mismatch' },
  debrid_link_expired: { key: 'error.debrid.linkExpired' },
  media_unsupported: { key: 'error.download.unsupported' },
  media_drm_protected: { key: 'error.media.drmProtected' },
  media_no_audio_track: { key: 'error.download.unsupported' },
  media_unsafe_url: { key: 'error.media.unsafeUrl' },
  media_manifest_invalid: { key: 'error.media.manifest' },
  media_helper_missing: { key: 'error.download.needsHelper' },
  media_helper_rejected: { key: 'error.download.needsHelper' },
  media_helper_failed: { key: 'error.media.helperFailed' },
  media_extraction_failed: { key: 'error.download.rejected' },
  media_not_playable: { key: 'error.media.notPlayable' },
  media_mixed_content: { key: 'error.media.mixedContent' },
  media_not_a_stream: { key: 'error.media.notAStream' },
  media_choice_gone: { key: 'error.media.choiceGone' },
  media_live_nothing_captured: { key: 'error.media.nothingCaptured' },
  provider_failed: { key: 'error.provider.failed' },
  source_unresolved: { key: 'error.source.unresolved' },
  source_sign_in_required: { key: 'error.source.signIn' },
  source_needs_browser: { key: 'error.source.needsBrowser' }
}

/**
 * A TLS failure the Core flags as a security matter is a certificate it
 * refused (ENG-051's revocation and trust checks): said as that, not as a
 * connection that merely failed (P4-F3).
 */
const CERTIFICATE_REFUSED: Entry = { key: 'error.net.certificate' }

/** A transfer's own failure (`CoreError`): by its code, else by its kind. */
export function downloadError(e: CoreError, t: T): Presented {
  const byCode = e.code && e.code !== 'unspecified' ? ERROR_CODES[e.code] : undefined
  const entry = (e.code === 'tls_failed' && e.security ? CERTIFICATE_REFUSED : byCode) ?? DOWNLOAD_ERROR[e.kind] ?? { key: 'error.download.internal' }
  return { ...presented(t, entry, e.message), security: e.security ?? undefined }
}

/** A command the shell or Core refused, for a toast. */
export function commandError(e: unknown, t: T): Presented {
  if (isBridgeError(e)) return presented(t, COMMAND_ERROR[e.kind] ?? { key: 'error.command.generic' }, e.message)
  return presented(t, { key: 'error.command.generic' }, e instanceof Error ? e.message : String(e))
}

// ── fixed Core notes ───────────────────────────────────────────────────────

/**
 * Sentences the Core reports verbatim (`voltget-core` session and probe,
 * `voltget-app-api` interface status). A test checks each still exists in
 * the Rust sources, so a reworded note is caught rather than shown raw.
 */
export const CORE_NOTES: Readonly<Record<string, MessageKey>> = {
  'link is down': 'note.unusable.linkDown',
  'no IP address': 'note.unusable.noAddress',
  'no default gateway — cannot reach an origin': 'note.unusable.noGateway',
  'not usable': 'note.unusable.other',
  "This server doesn't support segmented downloads.": 'note.boost.noSegments',
  'Using a single connection.': 'note.boost.oneConnection',
  'Single connection was chosen for this download': 'note.link.singleChosen',
  'Small enough that one connection is fastest': 'note.link.small',
  'Only one network adapter is available': 'note.link.oneAdapter',
  'Multi-Link unavailable: server does not support resumable byte-range requests': 'note.link.noRanges',
  'Multi-Link unavailable: server did not report a content length': 'note.link.noLength'
}

/** A Core note in the user's language; an unknown one reads generically, its text kept as detail. */
export function coreNote(note: string, t: T): Presented {
  const key = CORE_NOTES[note]
  return key ? { text: t(key), detail: '' } : { text: t('note.unknown'), detail: redact(note) }
}
