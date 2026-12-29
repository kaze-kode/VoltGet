// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Network Inspector: what VoltGet knows about the networks it downloads
 * over, and what each of them is doing right now.
 *
 * Everything shown is the Core's:
 *
 * * **Engine** — acceleration (Volt Boost, the normal engine), the connection
 *   ceiling, the metered-network policy, the proxy.
 * * **Adapters** — `list_interfaces`: type, whether the engine can use it and
 *   why not, metered classification, link speed, address, and the live
 *   throughput and connections the running downloads report on it.
 * * **Live links** — each running download's Volt Boost telemetry: state,
 *   connections, segments, and its bytes per adapter.
 *
 * Nothing is estimated or invented. Adapter health over time is not exposed
 * by the Core, so it is not shown; the per-download numbers are sums of the
 * Core's own samples.
 */

import { useCallback, useEffect, useMemo, useState } from 'react'
import { RefreshCw } from 'lucide-react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { rate } from '../i18n/format'
import { useCore } from '../app/context'
import { commandError, coreNote } from '../app/errors'
import { useToast } from '../ui/Toasts'
import { isRunning } from '../model/downloads'
import { hasCapability } from '../model/transfer'
import type { CoreInterface } from '../tauri/contract'
import { closeThisWindow, core } from '../tauri/native'
import type { DownloadItem } from '../tauri/store'
import { Frame } from './Frame'
import { ICON } from '../ui/icons'
import { ADAPTER_KIND as KIND } from '../model/adapters'

const METERED: Record<string, MessageKey> = {
  unmetered: 'netx.metered.no',
  likely_metered: 'netx.metered.likely'
}

const POLICY: Record<string, MessageKey> = {
  ask: 'options.connections.meteredAsk',
  never: 'options.connections.meteredNever',
  always: 'options.connections.meteredAlways'
}

const BOOST_STATE: Record<string, MessageKey> = {
  active: 'props.boost.active',
  standby: 'props.boost.standby',
  unavailable: 'props.boost.unavailable',
  single_connection: 'props.boost.single_connection'
}

export interface AdapterLoad {
  speed: number
  connections: number
  transfers: number
}

/** What the running downloads report on each adapter, summed. */
export function loadByAdapter(downloads: readonly DownloadItem[]): Map<number, AdapterLoad> {
  const m = new Map<number, AdapterLoad>()
  for (const d of downloads) {
    if (!isRunning(d)) continue
    for (const s of d.sources) {
      if (s.speed <= 0 && s.connections <= 0) continue
      const x = m.get(s.interfaceId) ?? { speed: 0, connections: 0, transfers: 0 }
      m.set(s.interfaceId, { speed: x.speed + s.speed, connections: x.connections + s.connections, transfers: x.transfers + 1 })
    }
  }
  return m
}

/** A link speed as Windows reports it, in the reader's own unit words. */
export const linkSpeed = (bps: number, locale: string): string =>
  bps >= 1e9 && bps % 1e9 === 0
    ? new Intl.NumberFormat(locale, { style: 'unit', unit: 'gigabit-per-second', maximumFractionDigits: 1 }).format(bps / 1e9)
    : new Intl.NumberFormat(locale, { style: 'unit', unit: 'megabit-per-second', maximumFractionDigits: 0 }).format(bps / 1e6)

const Ltr = ({ children }: { children: React.ReactNode }): JSX.Element => <span dir="ltr" className="ltr-value">{children}</span>

function Adapters({ list, load, t, locale }: { list: CoreInterface[]; load: Map<number, AdapterLoad>; t: T; locale: string }): JSX.Element {
  if (!list.length) return <p className="muted">{t('options.connections.noNetworks')}</p>
  return (
    <div className="list-table ni-table" role="table" aria-label={t('netx.adapters')}>
      <div className="lt-row lt-head ni-row" role="row">
        {(['netx.col.adapter', 'netx.col.type', 'netx.col.state', 'netx.col.metered', 'netx.col.link', 'netx.col.address', 'netx.col.now', 'props.connectionsShort'] as MessageKey[]).map((k) => (
          <span key={k} role="columnheader" className={k === 'netx.col.now' || k === 'props.connectionsShort' || k === 'netx.col.link' ? 'num' : undefined}>
            {t(k)}
          </span>
        ))}
      </div>
      {list.map((i) => {
        const l = load.get(i.id)
        const reason = i.unusable_reason ? coreNote(i.unusable_reason, t) : null
        return (
          <div key={i.id} className={'lt-row ni-row' + (i.usable ? '' : ' muted')} role="row">
            <span role="cell" className="ni-name" title={i.description}>
              <bdi className="truncate">{i.name}</bdi>
              {!i.eligible_by_default && i.usable && <small className="muted">{t('netx.notDefault')}</small>}
            </span>
            <span role="cell">{t(KIND[i.kind] ?? 'netx.kind.other')}</span>
            <span role="cell" className={'ni-state ' + (i.usable ? 'ok-text' : 'warn-text')} title={reason ? [reason.text, reason.detail].filter(Boolean).join('\n') : undefined}>
              {i.usable ? t('netx.state.ready') : reason?.text ?? t('netx.state.unusable')}
            </span>
            <span role="cell">{t(METERED[i.metered] ?? 'netx.metered.unknown')}</span>
            <span role="cell" className="num" dir="ltr">{i.link_speed_bps ? linkSpeed(i.link_speed_bps, locale) : '—'}</span>
            <span role="cell" dir="ltr" className="ni-addr" title={[...i.ipv4, ...i.ipv6].join('\n') || undefined}>{i.ipv4[0] ?? i.ipv6[0] ?? '—'}</span>
            <span role="cell" className="num" dir="ltr">{l ? rate(l.speed, locale) : '—'}</span>
            <span role="cell" className="num">{l ? l.connections : '—'}</span>
          </div>
        )
      })}
    </div>
  )
}

function Links({ downloads, t, locale }: { downloads: DownloadItem[]; t: T; locale: string }): JSX.Element {
  if (!downloads.length) return <p className="muted">{t('netx.linksNone')}</p>
  return (
    <div className="ni-links">
      {downloads.map((d) => {
        const b = d.boost
        const total = d.sources.reduce((a, s) => a + s.speed, 0)
        const note = b?.reason ? coreNote(b.reason, t) : null
        return (
          <section key={d.id} className="ni-link" aria-label={d.name}>
            <header className="ni-link-head">
              <bdi className="truncate ni-link-name" title={d.name}>{d.name}</bdi>
              <span className="num" dir="ltr">{rate(d.speed, locale)}</span>
            </header>
            <div className="ni-link-meta muted">
              {b && <span>{t(BOOST_STATE[b.state] ?? 'props.boost.standby')}</span>}
              {b && <span>{t('inspector.connections', { count: b.active_connections })}</span>}
              {note && <span title={note.detail || undefined}>{note.text}</span>}
            </div>
            {d.sources.filter((s) => s.speed > 0 || s.connections > 0).map((s) => (
              <div key={s.interfaceId} className="ni-share" title={s.localIp ?? undefined}>
                <bdi className="ni-share-name">{s.name}</bdi>
                <span className="bar tone-active" aria-hidden="true">
                  <i style={{ inlineSize: `${total > 0 ? (s.speed / total) * 100 : 0}%` }} />
                </span>
                <span className="num" dir="ltr">{rate(s.speed, locale)}</span>
                <span className="num ni-share-conns">{s.connections}</span>
              </div>
            ))}
          </section>
        )
      })}
    </div>
  )
}

export function NetworkWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const [list, setList] = useState<CoreInterface[] | null>(null)
  const toast = useToast()
  // Refresh that could not read the adapters says so (GUI-039).
  const refresh = useCallback(() => {
    void core
      .listInterfaces()
      .then(setList)
      .catch((e) => {
        setList(null)
        toast(commandError(e, t).text, 'warn', undefined, commandError(e, t).detail)
      })
  }, [toast, t])
  useEffect(refresh, [refresh])

  const adapters = list ?? view.interfaces
  const load = useMemo(() => loadByAdapter(view.downloads), [view.downloads])
  const live = useMemo(() => view.downloads.filter((d) => isRunning(d) && hasCapability(d, 'multiLink')), [view.downloads])
  const s = view.settings
  const proxy = s.proxy

  return (
    <Frame
      kind="network"
      className="network"
      buttons={
        <>
          <button className="btn" onClick={refresh}>
            <RefreshCw size={ICON.inline} aria-hidden="true" /> {t('menu.refresh')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      <section className="opt-section">
        <h2 className="opt-title">{t('netx.engine')}</h2>
        <table className="kv-table">
          <tbody>
            <tr>
              <th scope="row">{t('options.connections.acceleration')}</th>
              <td>{s.acceleration === 'single_connection' ? t('statusbar.boostSingle') : t('statusbar.boostAutomatic')}</td>
            </tr>
            <tr>
              <th scope="row">{t('options.connections.maxConnections')}</th>
              <td>{s.acceleration === 'single_connection' ? '1' : s.max_connections_per_download ?? t('options.connections.automatic')}</td>
            </tr>
            <tr>
              <th scope="row">{t('options.connections.meteredPolicy')}</th>
              <td>{t(POLICY[s.metered_networks] ?? 'options.connections.meteredAsk')}</td>
            </tr>
            <tr>
              <th scope="row">{t('statusbar.proxy')}</th>
              <td>{proxy ? <Ltr>{`${proxy.kind.toUpperCase()} ${proxy.host}:${proxy.port}`}</Ltr> : t('netx.proxyOff')}</td>
            </tr>
          </tbody>
        </table>
      </section>
      <section className="opt-section">
        <h2 className="opt-title">{t('netx.adapters')}</h2>
        <Adapters list={adapters} load={load} t={t} locale={locale} />
      </section>
      <section className="opt-section">
        <h2 className="opt-title">{t('netx.links')}</h2>
        <Links downloads={live} t={t} locale={locale} />
        <p className="opt-help">{t('netx.note')}</p>
      </section>
    </Frame>
  )
}
