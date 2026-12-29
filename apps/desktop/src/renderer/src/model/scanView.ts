// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What a download's malware scan says, in one place: the list, the
 * completion window, Properties and notifications all read it from here.
 *
 * The wording is deliberate. `clean` is "No threats detected" — never
 * "safe" — because all VoltGet knows is that the scanner reported none in
 * this scan. A scan without a verdict is never shown as if it had one.
 */

import type { MessageKey } from '../i18n'
import type { CoreScanSummary, ScanFaultCode } from '../tauri/contract'

export type ScanTone = 'active' | 'ok' | 'warn' | 'error' | 'neutral'

export interface ScanView {
  tone: ScanTone
  label: MessageKey
  /** A second line: why, or what happened to the file. */
  reason?: MessageKey
  /** VoltGet's Open may be offered (it may still ask). */
  canOpen: boolean
}

const FAULT: Record<ScanFaultCode, MessageKey> = {
  access_denied: 'scan.fault.accessDenied',
  missing: 'scan.fault.missing',
  process_failed: 'scan.fault.processFailed',
  timeout: 'scan.fault.timeout',
  unknown: 'scan.fault.unknown'
}

/** `null`: nothing to say (scanning is off, or the download is not finished). */
export function scanView(s: CoreScanSummary | null | undefined): ScanView | null {
  if (!s) return null
  if (s.state === 'threat' || s.extracted === 'threat') {
    return {
      tone: 'error',
      label: s.state === 'threat' ? 'scan.threat' : 'scan.extractedThreat',
      reason: s.removed ? 'scan.threatRemoved' : undefined,
      canOpen: false
    }
  }
  switch (s.state) {
    case 'queued':
    case 'scanning':
      return { tone: 'active', label: 'scan.scanning', canOpen: false }
    case 'clean':
      if (s.extracted === 'queued' || s.extracted === 'scanning') return { tone: 'active', label: 'scan.scanningExtracted', canOpen: true }
      return { tone: 'ok', label: 'scan.clean', canOpen: true }
    case 'failed':
      return { tone: 'warn', label: 'scan.failed', reason: s.fault ? FAULT[s.fault] : undefined, canOpen: true }
    case 'interrupted':
      return { tone: 'warn', label: 'scan.interrupted', canOpen: true }
    case 'changed':
      return { tone: 'warn', label: 'scan.changed', canOpen: true }
    case 'unavailable':
      return { tone: 'neutral', label: 'scan.unavailable', canOpen: true }
    case 'cancelled':
      // No verdict: Open is offered, and asks.
      return { tone: 'neutral', label: 'scan.notScanned', canOpen: true }
    default:
      return null
  }
}
