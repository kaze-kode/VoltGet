// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What the updater's status means to the user, in one place: the update
 * dialog, Options, About and the notifications all read it from here.
 *
 * Two rules the wording keeps. A failed check is never "up to date": being
 * offline is not the same as having the newest version. And a rejected
 * package offers no way to install it — only to close, or to check again
 * later for a release that verifies.
 */

import type { MessageKey } from '../i18n'
import type { UpdateFault, UpdateStatus } from '../tauri/update'

const FAULT: Record<UpdateFault, MessageKey> = {
  not_configured: 'update.notConfigured',
  offline: 'update.fault.offline',
  timeout: 'update.fault.timeout',
  server_error: 'update.fault.server',
  rate_limited: 'update.fault.rateLimited',
  not_found: 'update.fault.notFound',
  malformed_manifest: 'update.fault.malformed',
  manifest_too_large: 'update.fault.malformed',
  no_windows_asset: 'update.fault.malformed',
  insecure_url: 'update.rejected.body',
  untrusted_host: 'update.rejected.body',
  signature_missing: 'update.rejected.body',
  signature_invalid: 'update.rejected.body',
  version_mismatch: 'update.rejected.body',
  not_an_installer: 'update.rejected.body',
  package_too_large: 'update.fault.size',
  size_mismatch: 'update.fault.size',
  disk_full: 'update.fault.disk',
  storage: 'update.fault.storage',
  cancelled: 'update.fault.storage',
  install_failed: 'update.fault.install'
}

export const faultText = (f: UpdateFault): MessageKey => FAULT[f]

/** The one line a compact surface (Options, About) says about the updater. */
export interface UpdateLine {
  key: MessageKey
  tone: 'neutral' | 'active' | 'ok' | 'warn' | 'error'
  /** Offer to open the update dialog. */
  view: boolean
}

export function updateLine(s: UpdateStatus | null): UpdateLine | null {
  if (!s) return null
  if (!s.configured) return { key: 'update.notConfigured', tone: 'neutral', view: false }
  switch (s.state) {
    case 'idle':
      return null
    case 'checking':
      return { key: 'update.checking', tone: 'active', view: false }
    case 'up_to_date':
      return { key: 'update.upToDate', tone: 'ok', view: false }
    case 'available':
      return { key: 'update.available', tone: 'active', view: true }
    case 'downloading':
      return { key: 'update.downloading', tone: 'active', view: true }
    case 'verifying':
      return { key: 'update.verifying', tone: 'active', view: true }
    case 'ready':
      return { key: s.waiting_for_idle ? 'update.waiting' : 'update.ready', tone: 'active', view: true }
    case 'installing':
      return { key: 'update.installing', tone: 'active', view: false }
    case 'failed':
      if (s.security) return { key: 'update.rejected.title', tone: 'error', view: true }
      if (s.release) return { key: 'update.failedDownload', tone: 'warn', view: true }
      return { key: 'update.unableToCheck', tone: 'warn', view: false }
  }
}

/** Whether a Retry makes sense for this failure, and what it retries. */
export function retryOf(s: UpdateStatus): 'download' | 'check' | null {
  if (s.state !== 'failed' || s.fault === 'not_configured') return null
  if (s.security) return 'check'
  return s.release ? 'download' : 'check'
}

/** A fraction for a progress bar, or null while the size is unknown. */
export function progressOf(s: UpdateStatus): number | null {
  if (s.state !== 'downloading' || !s.total) return null
  return Math.max(0, Math.min(1, s.received / s.total))
}
