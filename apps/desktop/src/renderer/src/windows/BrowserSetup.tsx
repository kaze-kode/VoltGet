// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Browser setup, as the Browser Integration Center shows it:
 *
 *   Browser          Extension               Native host       Status
 *   Google Chrome    Connected               Configured        Connected ✓      [Remove]
 *   Microsoft Edge   Waiting for extension   Configured        Add extension    [Connect]
 *   Firefox          Not added               Not set up        Not set up       [Connect]
 *
 * One row a browser on this PC, from the shell's facts: whether VoltGet's
 * native host is registered for it and still fits (`health`), whether its
 * extension is paired, and whether a pairing is waiting. Nothing is assumed:
 * after every action the rows are read again.
 *
 * Connect does everything VoltGet can do by itself and waits for the rest:
 * it registers the host (no user step), opens the extension's store page
 * when the extension is published there, else the folder VoltGet ships, and
 * then watches for the extension to start and pair, turning the row
 * Connected without the user coming back to confirm. Until the extension is
 * in the browser stores, adding it is the one manual step, and the row says
 * exactly how (see `Guide`).
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { browserApi, browserEvents, browserName, needsRepair, type ConnectedBrowser, type IntegrationStatus, type PendingPairing, type TargetBrowser } from '../tauri/browser'

export type ExtensionState = 'connected' | 'connecting' | 'waiting' | 'missing'
export type HostState = 'configured' | 'missing' | 'repair' | 'removed' | 'unavailable'
export type RowStatus = 'connected' | 'connecting' | 'addExtension' | 'repair' | 'notSetUp' | 'removed'

export interface BrowserRow {
  browser: TargetBrowser
  verified: boolean
  registered: boolean
  extension: ExtensionState
  host: HostState
  status: RowStatus
}

const FAMILY_ORDER: TargetBrowser[] = ['chrome', 'edge', 'brave', 'firefox', 'opera', 'vivaldi']

/**
 * The rows, for the browsers on this PC (and any set up whose browser has
 * since gone). `connecting` is the browsers whose Connect is under way here.
 */
export function browserRows(status: IntegrationStatus[], clients: ConnectedBrowser[], pending: PendingPairing[], connecting: ReadonlySet<TargetBrowser>): BrowserRow[] {
  return FAMILY_ORDER.flatMap((b) => {
    const s = status.find((x) => x.browser === b)
    if (!s || (s.browser_installed === false && !s.registered)) return []
    const paired = clients.some((c) => c.kind === b)
    const asking = pending.some((p) => p.browser === b)
    const extension: ExtensionState = paired ? 'connected' : asking ? 'connecting' : connecting.has(b) ? 'waiting' : 'missing'
    const host: HostState = !s.host_installed ? 'unavailable' : needsRepair(s.health) ? 'repair' : s.registered ? 'configured' : s.removed ? 'removed' : 'missing'
    const status_: RowStatus =
      host === 'repair' ? 'repair' : paired && s.registered ? 'connected' : asking ? 'connecting' : host === 'removed' ? 'removed' : s.registered ? 'addExtension' : 'notSetUp'
    return [{ browser: b, verified: s.verified !== false, registered: s.registered, extension, host, status: status_ }]
  })
}

/** Supported browsers not on this PC, for the one line under the table. */
export function absentBrowsers(status: IntegrationStatus[]): TargetBrowser[] {
  return FAMILY_ORDER.filter((b) => {
    const s = status.find((x) => x.browser === b)
    return s !== undefined && s.browser_installed === false && !s.registered
  })
}

const EXT: Record<ExtensionState, MessageKey> = {
  connected: 'browser.ext.connected',
  connecting: 'browser.ext.connecting',
  waiting: 'browser.ext.waiting',
  missing: 'browser.ext.missing'
}
const HOST: Record<HostState, MessageKey> = {
  configured: 'browser.host.configured',
  missing: 'browser.host.missing',
  repair: 'browser.host.repair',
  removed: 'browser.host.removed',
  unavailable: 'browser.host.unavailable'
}
const STATUS: Record<RowStatus, MessageKey> = {
  connected: 'browser.stateConnected',
  connecting: 'browser.ext.connecting',
  addExtension: 'browser.status.addExtension',
  repair: 'browser.stateNeedsRepair',
  notSetUp: 'browser.stateNotSetUp',
  removed: 'browser.host.removed'
}

export const extensionLabel = (e: ExtensionState, t: T): string => t(EXT[e])
export const hostLabel = (h: HostState, t: T): string => t(HOST[h])
export const statusLabel = (s: RowStatus, t: T): string => t(STATUS[s])

/** How long Connect keeps watching for the extension before it stops asking. */
export const CONNECT_WATCH_MS = 10 * 60 * 1000
const POLL_MS = 2000

export interface BrowserFacts {
  status: IntegrationStatus[] | null
  clients: ConnectedBrowser[]
  pending: PendingPairing[]
  error: string
  reload: () => Promise<void>
}

/**
 * The shell's facts, read at mount, on every pairing and client event, when
 * the window comes back, and every two seconds while a Connect is waiting.
 */
export function useBrowserFacts(watching: boolean, onError: (e: unknown) => string): BrowserFacts {
  const [status, setStatus] = useState<IntegrationStatus[] | null>(null)
  const [clients, setClients] = useState<ConnectedBrowser[]>([])
  const [pending, setPending] = useState<PendingPairing[]>([])
  const [error, setError] = useState('')
  const errRef = useRef(onError)
  errRef.current = onError
  const reload = useCallback(async () => {
    try {
      const [s, c, p] = await Promise.all([browserApi.status(), browserApi.clients(), browserApi.pendingPairings().catch(() => [])])
      setStatus(s)
      setClients(c)
      setPending(p ?? [])
      setError('')
    } catch (e) {
      setError(errRef.current(e))
    }
  }, [])
  useEffect(() => {
    void reload()
    let live = true
    const offs: (() => void)[] = []
    for (const on of [browserEvents.onClientsChanged, browserEvents.onPairingRequested, browserEvents.onPairingResolved]) {
      void on(() => void reload()).then((u) => (live ? offs.push(u) : u()))
    }
    const onFocus = (): void => void reload()
    window.addEventListener('focus', onFocus)
    return () => {
      live = false
      offs.forEach((u) => u())
      window.removeEventListener('focus', onFocus)
    }
  }, [reload])
  useEffect(() => {
    if (!watching) return
    const h = window.setInterval(() => void reload(), POLL_MS)
    return () => window.clearInterval(h)
  }, [watching, reload])
  return { status, clients, pending, error, reload }
}

/**
 * Which browsers have a Connect under way, and for how long: each is
 * dropped once its extension pairs, or after `CONNECT_WATCH_MS`.
 */
export function useConnecting(clients: ConnectedBrowser[], now: () => number = Date.now): {
  connecting: ReadonlySet<TargetBrowser>
  opened: ReadonlyMap<TargetBrowser, 'store' | 'folder'>
  start: (b: TargetBrowser, via: 'store' | 'folder') => void
} {
  const [since, setSince] = useState<ReadonlyMap<TargetBrowser, { at: number; via: 'store' | 'folder' }>>(new Map())
  useEffect(() => {
    if (!since.size) return
    const done = [...since].filter(([b, s]) => clients.some((c) => c.kind === b) || now() - s.at > CONNECT_WATCH_MS)
    if (done.length) {
      setSince((m) => {
        const next = new Map(m)
        done.forEach(([b]) => next.delete(b))
        return next
      })
    }
  }, [clients, since, now])
  return {
    connecting: new Set(since.keys()),
    opened: new Map([...since].map(([b, s]) => [b, s.via])),
    start: (b, via) => setSince((m) => new Map(m).set(b, { at: now(), via }))
  }
}

/** The address of a browser's extensions page, for the guide. */
export function extensionsPage(b: TargetBrowser): string {
  switch (b) {
    case 'edge':
      return 'edge://extensions'
    case 'brave':
      return 'brave://extensions'
    case 'opera':
      return 'opera://extensions'
    case 'vivaldi':
      return 'vivaldi://extensions'
    case 'firefox':
      return 'about:debugging#/runtime/this-firefox'
    default:
      return 'chrome://extensions'
  }
}

/**
 * The one manual step while the extension is not in the stores, for one
 * browser, in three lines. Shown under its row while its Connect waits.
 */
export function Guide({ browser }: { browser: TargetBrowser }): JSX.Element {
  const { t } = useI18n()
  const firefox = browser === 'firefox'
  const address = extensionsPage(browser)
  const [copied, setCopied] = useState(false)
  return (
    <div className="bs-guide" role="note" aria-label={t('browser.guideTitle', { browser: browserName(browser) })}>
      <strong>{t('browser.guideTitle', { browser: browserName(browser) })}</strong>
      <ol>
        <li>
          {t('browser.guideStep1', { browser: browserName(browser) })}{' '}
          <code dir="ltr">{address}</code>{' '}
          <button
            type="button"
            className="btn btn-sm btn-ghost"
            onClick={() =>
              void navigator.clipboard
                ?.writeText(address)
                .then(() => setCopied(true))
                .catch(() => undefined)
            }
          >
            {copied ? t('browser.copied') : t('browser.copy')}
          </button>
        </li>
        <li>{firefox ? t('browser.guideStep2Firefox') : t('browser.guideStep2Chromium')}</li>
        <li>{firefox ? t('browser.guideStep3Firefox') : t('browser.guideStep3Chromium')}</li>
      </ol>
      <p className="muted small">{t('browser.guideAuto')}</p>
    </div>
  )
}
