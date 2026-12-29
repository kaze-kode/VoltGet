// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The status bar: what VoltGet is doing, in one line.
 *
 *   Ready · v1.4.0 · 7 queued        Browsers: 2/3 connected   Volt Boost · Automatic   Speed: 10 MB/s ▾
 *   3 active · 84.2 MB/s ↓ · Ethernet + Wi-Fi · v1.4.0 ...
 *
 * "Volt Boost · Automatic" is a diagnostic, not a switch. The speed control
 * is the Core's global bandwidth limit — a separate thing from acceleration.
 * The browser item is one summary of every browser on this PC; its tooltip
 * names each, and a click opens Browser Integration where each is fixed.
 */

import { useEffect, useRef, useState } from 'react'
import { getVersion } from '@tauri-apps/api/app'
import { AlertTriangle, ArrowDown, ChevronDown, Globe, ListOrdered, Network, Power, Shield, Zap } from 'lucide-react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { completionLabel } from '../windows/SchedulerWindow'
import { limitSpeed, rate } from '../i18n/format'
import { isRunning } from '../model/downloads'
import { browserApi, browserEvents, browserName, needsRepair, type ConnectedBrowser, type IntegrationStatus, type TargetBrowser } from '../tauri/browser'
import type { CoreView } from '../tauri/store'
import { redact } from '../app/errors'
import { productVersion } from '../app/version'
import { Glyph, ICON } from '../ui/icons'
import { useOverflowLevel } from '../ui/useOverflowLevel'
import { pollWhileShown } from '../ui/usePoll'

/** One browser as the Browser Integration Center's row says it. */
export type BrowserRowState = 'connected' | 'ready' | 'notSetUp' | 'repair'

export interface BrowserSummary {
  /** unknown: not read yet (or the shell could not say). */
  state: 'unknown' | 'connected' | 'partial' | 'setup' | 'connecting' | 'attention' | 'none'
  connected: number
  /** Browsers on this PC VoltGet can work with. */
  total: number
  rows: { browser: TargetBrowser; state: BrowserRowState }[]
}

export const UNKNOWN_BROWSERS: BrowserSummary = { state: 'unknown', connected: 0, total: 0, rows: [] }

/**
 * Every browser on this PC in one state, from the same facts the Browser
 * Integration Center's rows use: whether it is set up, whether its setup
 * still fits, and whether its extension has paired. Browsers not on this PC
 * are not counted — "1/6 connected" for someone with one browser would be a
 * worry about browsers they do not have.
 */
export function summarizeBrowsers(status: IntegrationStatus[], clients: ConnectedBrowser[], pending: number): BrowserSummary {
  // On this PC, and one VoltGet works with: a browser the user removed, or
  // an untested one they never set up, is not something to ask about.
  const present = status.filter((s) => s.registered || (s.browser_installed !== false && !s.removed && s.verified !== false))
  const rows = present.map((s) => ({
    browser: s.browser,
    state: (needsRepair(s.health) ? 'repair' : !s.registered ? 'notSetUp' : clients.some((c) => c.kind === s.browser) ? 'connected' : 'ready') as BrowserRowState
  }))
  const connected = rows.filter((r) => r.state === 'connected').length
  const total = rows.length
  const state: BrowserSummary['state'] = rows.some((r) => r.state === 'repair')
    ? 'attention'
    : pending > 0
      ? 'connecting'
      : total === 0
        ? 'none'
        : connected === total
          ? 'connected'
          : connected > 0
            ? 'partial'
            : 'setup'
  return { state, connected, total, rows }
}

/** The browser summary, read at start, on every pairing change and every 30 s. */
export function useBrowserSummary(): BrowserSummary {
  const [summary, setSummary] = useState<BrowserSummary>(UNKNOWN_BROWSERS)
  useEffect(() => {
    let alive = true
    const read = async (): Promise<void> => {
      try {
        const [status, clients, pending] = await Promise.all([browserApi.status(), browserApi.clients(), browserApi.pendingPairings().catch(() => [])])
        if (alive) setSummary(summarizeBrowsers(status, clients, pending.length))
      } catch {
        if (alive) setSummary(UNKNOWN_BROWSERS)
      }
    }
    const offs: (() => void)[] = []
    for (const on of [browserEvents.onClientsChanged, browserEvents.onPairingRequested, browserEvents.onPairingResolved]) {
      void on(() => void read()).then((u) => (alive ? offs.push(u) : u()))
    }
    // Read now and every 30 s, but not while the main window is hidden (GUI-070).
    const stop = pollWhileShown(() => void read(), 30_000)
    return () => {
      alive = false
      offs.forEach((u) => u())
      stop()
    }
  }, [])
  return summary
}

const ROW_STATE: Record<BrowserRowState, MessageKey> = {
  connected: 'browser.stateConnected',
  ready: 'browser.stateReady',
  notSetUp: 'browser.stateNotSetUp',
  repair: 'browser.stateNeedsRepair'
}

/** The status bar's words for the summary. */
export function browserLabel(b: BrowserSummary, t: T): string {
  const only = b.total === 1 ? browserName(b.rows[0].browser) : null
  switch (b.state) {
    case 'unknown':
      return t('statusbar.browser')
    case 'attention':
      return t('statusbar.browsersAttention')
    case 'connecting':
      return t('statusbar.browsersConnecting')
    case 'none':
      return t('statusbar.browserNone')
    case 'connected':
      return only ? t('statusbar.browserOneConnected', { browser: only }) : t('statusbar.browsersSome', { connected: b.connected, total: b.total })
    case 'partial':
      return t('statusbar.browsersSome', { connected: b.connected, total: b.total })
    case 'setup':
      return only ? t('statusbar.browserOneSetup', { browser: only }) : t('statusbar.browsersSetup')
  }
}

/** One line a browser, then what a click does: the tooltip. */
export function browserTip(b: BrowserSummary, t: T): string {
  const lines = b.rows.map((r) => `${browserName(r.browser)} — ${t(ROW_STATE[r.state])}`)
  return [...lines, t('statusbar.browserTip')].join('\n')
}

export interface StatusBarProps {
  view: CoreView
  browser: BrowserSummary
  onSpeedMenu: (at: DOMRect) => void
  onBrowser: () => void
  /** About VoltGet, from the version beside Ready. */
  onAbout?: () => void
  onProxy: () => void
  onBoost: () => void
  /** The Scheduler, where "when all downloads finish" is set. */
  onScheduler?: () => void
}

export function StatusBar({ view, browser, onSpeedMenu, onBrowser, onAbout, onProxy, onBoost, onScheduler }: StatusBarProps): JSX.Element {
  const { t, locale } = useI18n()
  const [version, setVersion] = useState('')
  useEffect(() => {
    let alive = true
    void getVersion()
      .then((v) => alive && setVersion(v))
      .catch(() => undefined)
    return () => {
      alive = false
    }
  }, [])
  const running = view.downloads.filter(isRunning)
  const total = running.reduce((a, d) => a + d.speed, 0)
  const queued = view.downloads.filter((d) => d.state === 'queued').length
  const links = [...new Set(running.flatMap((d) => d.sources.filter((s) => s.speed > 0).map((s) => s.name)))]
  const limit = view.settings.global_limit_bps
  const single = view.settings.acceleration === 'single_connection'

  // Too narrow for everything (a long language, a small window): what goes
  // first is decided here, in order, never by where the bar happens to be
  // cut. 1: the version and the network names; 2: the browser and proxy
  // captions (their icons stay, named for screen readers); 3: the queued
  // count. Activity and speed, Volt Boost and the limit always stay.
  const bar = useRef<HTMLElement>(null)
  const drop = useOverflowLevel(bar, 3, `${locale}|${queued > 0}|${links.length > 1}|${!!view.settings.proxy}|${view.completionAction.kind}|${running.length > 0}|${!!version}`)
  // One divider between items, never at the ends: the approved design's
  // hairlines.
  const sep = <span className="sb-sep" aria-hidden="true" />
  return (
    <footer ref={bar} className="statusbar" data-drop={drop} role="region" aria-label={t('statusbar.label')}>
      <span className="sb-item sb-state">
        {running.length > 0 ? (
          <>
            <span>{t('statusbar.active', { count: running.length })}</span>
            <span className="sb-dot" aria-hidden="true">·</span>
            <Glyph icon={ArrowDown} size={ICON.inline} />
            <span className="num" dir="ltr">{rate(total, locale)}</span>
          </>
        ) : (
          <span>{view.ready ? t('statusbar.ready') : t('statusbar.starting')}</span>
        )}
        {version && (
          <>
            <span className="sb-dot sb-version-dot" aria-hidden="true">·</span>
            <button className="sb-btn sb-version" onClick={onAbout} title={t('statusbar.versionTip')} aria-label={t('statusbar.version', { version: productVersion(version) })}>
              <span className="num" dir="ltr">V{productVersion(version)}</span>
            </button>
          </>
        )}
      </span>
      {queued > 0 && (
        <>
          <span className="sb-sep sb-queued-sep" aria-hidden="true" />
          <span className="sb-item sb-queued">
            <Glyph icon={ListOrdered} size={ICON.inline} />
            {t('statusbar.queued', { count: queued })}
          </span>
        </>
      )}
      {links.length > 1 && (
        <>
          <span className="sb-sep sb-links-sep" aria-hidden="true" />
          <span className="sb-item sb-links" title={t('statusbar.networksTip')}>
            <Glyph icon={Network} size={ICON.inline} />
            <bdi>{links.join(' + ')}</bdi>
          </span>
        </>
      )}
      {sep}
      <button
        className={'sb-btn sb-browser' + (browser.state === 'attention' || browser.state === 'setup' || browser.state === 'none' ? ' attention' : '')}
        onClick={onBrowser}
        // Named by its words even where a narrow window shows only the icon;
        // the tooltip (each browser's state) is its description.
        aria-label={browserLabel(browser, t)}
        title={browserTip(browser, t)}
        data-state={browser.state}
      >
        <Glyph icon={browser.state === 'attention' ? AlertTriangle : Globe} size={ICON.inline} />
        <span className="sb-label">{browserLabel(browser, t)}</span>
      </button>
      {view.error && (
        <>
          {sep}
          <span className="sb-item error" title={redact(view.error)}>
            {t('statusbar.stale')}
          </span>
        </>
      )}
      <span className="sb-spacer" />
      {view.completionAction.kind !== 'none' && (
        <>
          <button className="sb-btn attention" onClick={onScheduler} title={t('completion.title')}>
            <Glyph icon={Power} size={ICON.inline} />
            {t('statusbar.then', { action: completionLabel(view.completionAction, t) })}
          </button>
          {sep}
        </>
      )}
      {view.settings.proxy && (
        <>
          <button className="sb-btn sb-proxy" onClick={onProxy} aria-label={t('statusbar.proxy')} title={t('statusbar.proxyTip', { host: `${view.settings.proxy.host}:${view.settings.proxy.port}` })}>
            <Glyph icon={Shield} size={ICON.inline} />
            <span className="sb-label">{t('statusbar.proxy')}</span>
          </button>
          <span className="sb-sep sb-proxy-sep" aria-hidden="true" />
        </>
      )}
      <button className="sb-btn sb-boost" onClick={onBoost} title={t('statusbar.boostTip')}>
        <Glyph icon={Zap} size={ICON.inline} className="sb-volt" />
        {single ? t('statusbar.boostSingle') : t('statusbar.boostAutomatic')}
      </button>
      {sep}
      <button
        className="sb-btn sb-limit"
        aria-haspopup="menu"
        onClick={(e) => onSpeedMenu(e.currentTarget.getBoundingClientRect())}
        title={t('statusbar.speedTip')}
      >
        <span className="sb-label">{limit ? t('statusbar.limitValue', { limit: limitSpeed(limit, locale) }) : t('statusbar.limitUnlimited')}</span>
        <Glyph icon={ChevronDown} size={ICON.inline} />
      </button>
    </footer>
  )
}
