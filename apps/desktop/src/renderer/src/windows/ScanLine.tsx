// SPDX-License-Identifier: AGPL-3.0-only
/**
 * One line saying what the malware scan found, for the completion window
 * and Properties. The threat's name, when the scanner gave one, is shown as
 * the scanner's own identifier: left to right, never translated.
 */

import { ShieldEllipsis, ShieldQuestion, ShieldX, Shield } from 'lucide-react'
import { useI18n } from '../i18n'
import { scanView, type ScanView } from '../model/scanView'
import type { CoreScanSummary } from '../tauri/contract'
import { Glyph, ICON, STATUS_ICON } from '../ui/icons'

const SCAN_ICON = { active: ShieldEllipsis, ok: STATUS_ICON.clean, warn: ShieldQuestion, error: ShieldX, neutral: Shield }

/** What the line says when there is no scan record and scanning is off: the file was not scanned. */
const NOT_SCANNED: ScanView = { tone: 'neutral', label: 'scan.notScanned', canOpen: true }

/**
 * `unscanned`: the caller knows scanning is off, so no record means the file
 * was not scanned, and the line says so. Without it, no record says nothing
 * (the scan may be about to start).
 */
export function ScanLine({ scan, className = '', size = ICON.inline, unscanned = false }: { scan: CoreScanSummary | null | undefined; className?: string; size?: number; unscanned?: boolean }): JSX.Element | null {
  const { t } = useI18n()
  const v = scanView(scan) ?? (unscanned && !scan ? NOT_SCANNED : null)
  if (!v) return null
  const Icon = SCAN_ICON[v.tone]
  return (
    <div className={`scan-line ${v.tone} ${className}`} data-scan={scan?.state ?? (v === NOT_SCANNED ? 'off' : '')}>
      <p className="scan-line-main" role="status">
        <Glyph icon={Icon} size={size} className="scan-line-icon" />
        <span>{t(v.label)}</span>
      </p>
      {scan?.threat && v.tone === 'error' && (
        <p className="scan-line-sub">
          <bdi dir="ltr">{scan.threat}</bdi>
        </p>
      )}
      {v.reason && <p className="scan-line-sub">{t(v.reason)}</p>}
    </div>
  )
}
