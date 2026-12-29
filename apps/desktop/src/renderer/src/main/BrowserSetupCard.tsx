// SPDX-License-Identifier: AGPL-3.0-only
/**
 * "Complete browser integration": a small card in the main window's corner,
 * never a modal, while a browser on this PC is not connected.
 *
 *   Complete browser integration                          ×
 *   Let your browsers hand their downloads to VoltGet.
 *   Google Chrome     Setup needed        [Connect]
 *   Microsoft Edge    Connected ✓
 *                                     [Remind me later]
 *
 * Connect opens Browser Integration and starts Connect for that browser
 * there, where the steps and the live status are. "Remind me later" (and ×)
 * hide it for three days. Once every browser is connected it is gone, and
 * it never comes back for a browser the user removed.
 */

import { X } from 'lucide-react'
import { useI18n } from '../i18n'
import { browserName, type TargetBrowser } from '../tauri/browser'
import type { BrowserSummary } from './StatusBar'

/** How long "Remind me later" hides the card. */
export const SNOOZE_SECONDS = 3 * 24 * 3600

/** Whether the card has something to ask. */
export function cardWanted(summary: BrowserSummary, snoozedUntil: number, nowSeconds: number): boolean {
  if (nowSeconds < snoozedUntil) return false
  return summary.state === 'setup' || summary.state === 'partial' || summary.state === 'attention'
}

export function BrowserSetupCard({
  summary,
  onConnect,
  onLater
}: {
  summary: BrowserSummary
  onConnect: (b: TargetBrowser) => void
  onLater: () => void
}): JSX.Element {
  const { t } = useI18n()
  return (
    <section className="bs-card" role="region" aria-labelledby="bs-card-title">
      <div className="bs-card-head">
        <h2 id="bs-card-title">{t('browser.cardTitle')}</h2>
        <button className="icon-btn" aria-label={t('browser.cardLater')} title={t('browser.cardLater')} onClick={onLater}>
          <X size={16} aria-hidden="true" />
        </button>
      </div>
      <p className="muted small">{t('browser.cardBody')}</p>
      <ul className="bs-card-rows">
        {summary.rows.map((r) => (
          <li key={r.browser}>
            <span className="bs-card-name">{browserName(r.browser)}</span>
            {r.state === 'connected' ? (
              <span className="bs-card-ok">
                {t('browser.stateConnected')}
                <span aria-hidden="true"> ✓</span>
              </span>
            ) : (
              <>
                <span className="muted">{r.state === 'repair' ? t('browser.stateNeedsRepair') : t('browser.cardNeeded')}</span>
                <button className="btn btn-sm btn-primary" aria-label={t('browser.connectOne', { browser: browserName(r.browser) })} onClick={() => onConnect(r.browser)}>
                  {r.state === 'repair' ? t('browser.repair') : t('browser.connect')}
                </button>
              </>
            )}
          </li>
        ))}
      </ul>
      <div className="bs-card-actions">
        <button className="btn btn-sm btn-ghost" onClick={onLater}>
          {t('browser.cardLater')}
        </button>
      </div>
    </section>
  )
}
