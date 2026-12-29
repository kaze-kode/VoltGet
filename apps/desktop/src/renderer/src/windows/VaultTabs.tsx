// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What Properties shows from the Vault (A+B Stage B): the advice for a
 * download that is not simply going, its history (state changes, retries,
 * the rules that set anything, its journal), its sources, and its checksum.
 * Every value is the Core's; the buttons are Core commands or windows.
 */

import { useCallback, useEffect, useState, type ReactNode } from 'react'
import { Plus, RefreshCw, Trash2 } from 'lucide-react'
import type { MessageKey, T } from '../i18n'
import { dateTime } from '../i18n/format'
import { openTool } from '../app/windows'
import { STATUS, type StatusKey } from '../model/status'
import type { CoreDownloadState } from '../tauri/contract'
import { core } from '../tauri/native'
import { powerApi } from '../tauri/power'
import { platform, type Advice, type ChecksumRecord, type Compatibility, type JournalEvent, type VaultDetails } from '../tauri/platform'
import type { DownloadItem } from '../tauri/store'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { commandError } from '../app/errors'
import { codeText, eventLabel } from './InsightsWindow'
import { ICON } from '../ui/icons'

const Ltr = ({ children }: { children: ReactNode }): JSX.Element => <bdi dir="ltr">{children}</bdi>

/**
 * The advice for a download that needs something, above the tabs: what is
 * wrong, what VoltGet does by itself, and the one thing that would help,
 * as a button where the help is one click.
 */
export function AdviceBanner({ d, advice, t, locale, onTab, failed }: { d: DownloadItem; advice: Advice | null | undefined; t: T; locale: string; onTab: (tab: string) => void; failed: (e: unknown) => void }): JSX.Element | null {
  if (!advice || advice.situation === 'fine' || advice.situation === 'paused') return null
  const auto = advice.automatic !== 'nothing' ? t(`advice.automatic.${advice.automatic}` as MessageKey, { time: advice.at_unix_ms ? dateTime(advice.at_unix_ms, locale) : '' }) : null
  const act = (): void => {
    switch (advice.action) {
      case 'retry':
      case 'resume':
        return void core.resumeItem(d).catch(failed)
      case 'start_queue':
        return void powerApi.startQueue(d.queueId).catch(failed)
      case 'add_source':
      case 'use_mirror':
        return onTab('sources')
      case 'update_login':
        return onTab('general')
      case 'review_security':
        return void openTool('insights', t, { args: { focus: 'security' } })
      case 'connect_provider':
        return void openTool('options', t, { args: { focus: 'integrations' } })
      case 'install_helper':
        return void openTool('options', t, { args: { focus: 'media' } })
      case 'check_network_adapters':
        return void openTool('network', t)
      default:
        return undefined
    }
  }
  const clickable = advice.action !== null && !['restart', 'choose_folder', 'free_space', 'decide', 'update_proxy_login'].includes(advice.action)
  return (
    <div className={'advice' + (advice.situation === 'threat_found' || advice.situation === 'blocked_for_safety' ? ' bad' : '')} role="status">
      <div>
        <strong>{t(`advice.situation.${advice.situation}` as MessageKey)}</strong>
        {auto && <span className="muted"> {auto}</span>}
      </div>
      {advice.action && (
        clickable ? (
          <button className="btn btn-sm" onClick={act}>{t(`advice.action.${advice.action}` as MessageKey)}</button>
        ) : (
          <span className="muted small">{t(`advice.action.${advice.action}` as MessageKey)}</span>
        )
      )}
    </div>
  )
}

/** The checksum rows General shows, when the download has one. */
export function checksumRows(c: ChecksumRecord | null | undefined, t: T): [string, ReactNode][] {
  if (!c) return []
  const verdict = c.verified == null ? t('integrity.notYet') : c.verified ? t('integrity.matched') : t('integrity.mismatch')
  return [
    [t('integrity.expected', { algorithm: c.spec.algorithm.toUpperCase() }), <Ltr key="x">{c.spec.value}</Ltr>],
    [t('integrity.verdict'), <span key="v" className={c.verified === false ? 'error-text' : undefined}>{verdict}</span>],
    ...(c.verified === false && c.actual ? ([[t('integrity.actual'), <Ltr key="a">{c.actual}</Ltr>]] as [string, ReactNode][]) : []),
    [t('integrity.trust'), c.spec.trust === 'user' ? t('integrity.trustUser') : t('integrity.trustSameSource')]
  ]
}

/** Which rule set a field, for General's rows. */
export function ruleRows(v: VaultDetails | null | undefined, t: T): [string, ReactNode][] {
  return (v?.rules_applied ?? []).map((r) => [t(`rules.field.${r.field}` as MessageKey), t('rules.setBy', { name: r.name, version: r.version })] as [string, ReactNode])
}

const STATE_STATUS: Record<CoreDownloadState, StatusKey> = {
  queued: 'queued',
  probing: 'starting',
  downloading: 'downloading',
  paused: 'paused',
  verifying: 'verifying',
  completed: 'completed',
  failed: 'failed',
  cancelled: 'cancelled'
}

export function HistoryTab({ d, details, t, locale }: { d: DownloadItem; details: VaultDetails | null; t: T; locale: string }): JSX.Element {
  const [events, setEvents] = useState<JournalEvent[] | null>(null)
  useEffect(() => {
    void platform.journal({ download: d.id, limit: 200 }).then(setEvents).catch(() => setEvents([]))
  }, [d.id, d.state])
  const history = details?.history ?? []
  return (
    <>
      <section className="panel-section">
        <h3 className="section-title">{t('history.states')}</h3>
        <ol className="log-list">
          {[...history].reverse().map((h, i) => (
            <li key={i} className="log-line">
              <time className="muted num" dir="ltr">{dateTime(h.at_unix * 1000, locale)}</time>
              <span>{t(STATUS[STATE_STATUS[h.state]].label)}</span>
            </li>
          ))}
        </ol>
        {details?.started_at_unix && <p className="muted small">{t('history.firstStarted', { time: dateTime(details.started_at_unix * 1000, locale) })}</p>}
      </section>
      {(details?.retries?.length ?? 0) > 0 && (
        <section className="panel-section">
          <h3 className="section-title">{t('history.retries')}</h3>
          <ol className="log-list">
            {[...(details?.retries ?? [])].reverse().map((r, i) => (
              <li key={i} className="log-line">
                <time className="muted num" dir="ltr">{dateTime(r.at_unix * 1000, locale)}</time>
                <span>{t('history.retry', { attempt: r.attempt, reason: codeText(r.code, t) })}</span>
              </li>
            ))}
          </ol>
        </section>
      )}
      {(details?.rules_applied?.length ?? 0) > 0 && (
        <section className="panel-section">
          <h3 className="section-title">{t('history.rules')}</h3>
          <ul className="event-list">
            {details!.rules_applied!.map((r) => (
              <li key={`${r.field}-${r.rule}`}>
                <span>{t(`rules.field.${r.field}` as MessageKey)}</span>
                <span className="muted">{t('rules.setBy', { name: r.name, version: r.version })}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      <section className="panel-section">
        <h3 className="section-title">{t('history.journal')}</h3>
        {events === null ? (
          <p className="muted">{t('table.loading')}</p>
        ) : events.length === 0 ? (
          <p className="muted">{t('insights.nothingYet')}</p>
        ) : (
          <ol className="log-list">
            {events.map((e) => (
              <li key={e.seq} className="log-line" title={e.detail ?? undefined}>
                <time className="muted num" dir="ltr">{dateTime(e.at_ms, locale)}</time>
                <span>{eventLabel(e.kind, t)}</span>
                <span className="muted truncate">{e.code && e.kind !== 'scan_state_changed' ? codeText(e.code, t) : e.detail ?? ''}</span>
              </li>
            ))}
          </ol>
        )}
      </section>
    </>
  )
}

const COMPAT_KEY: Record<Compatibility, MessageKey> = {
  unknown: 'sources.compat.unknown',
  same_by_checksum: 'sources.compat.checksum',
  same_by_validator: 'sources.compat.validator',
  same_by_fingerprint: 'sources.compat.fingerprint',
  same_by_size_and_date_confirmed: 'sources.compat.confirmed',
  unproven: 'sources.compat.unproven',
  different: 'sources.compat.different'
}

export function SourcesTab({ d, details, t, locale, reload }: { d: DownloadItem; details: VaultDetails | null; t: T; locale: string; reload?: () => void }): JSX.Element {
  const ask = useConfirm()
  const toast = useToast()
  const failed = useCallback(
    (e: unknown): void => {
      const { text, detail } = commandError(e, t)
      toast(text, 'warn', undefined, detail)
    },
    [t, toast]
  )
  const [url, setUrl] = useState('')
  const [busy, setBusy] = useState(false)
  const s = details?.sources
  const act = useCallback(
    async (work: () => Promise<unknown>) => {
      setBusy(true)
      try {
        await work()
      } catch (e) {
        failed(e)
      } finally {
        setBusy(false)
        reload?.()
      }
    },
    [failed, reload]
  )
  const use = async (source: number, compat: Compatibility): Promise<void> => {
    const proven = compat === 'same_by_checksum' || compat === 'same_by_validator' || compat === 'same_by_fingerprint' || compat === 'same_by_size_and_date_confirmed' || source === 0
    if (proven) return act(() => platform.useSource(d.id, source, false))
    const i = await ask({ title: t('sources.restartTitle'), body: t('sources.restartBody'), tone: 'warn', buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('sources.startOver'), kind: 'primary' }], cancelIndex: 0 })
    if (i === 1) await act(() => platform.useSource(d.id, source, true))
  }
  return (
    <>
      <p className="opt-help">{t('sources.help')}</p>
      <div className="list-table grid-sources" role="table" aria-label={t('props.tab.sources')}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('sources.address')}</span>
          <span role="columnheader">{t('sources.same')}</span>
          <span role="columnheader">{t('sources.lastFailure')}</span>
          <span role="columnheader" />
        </div>
        {(s?.list ?? [{ id: 0, url: d.url, added_by: 'user', added_unix: 0, compatibility: 'same_by_validator' as Compatibility, bytes_delivered: 0 }]).map((m) => (
          <div key={m.id} className={'lt-row' + ((s?.active ?? 0) === m.id ? ' current' : '')} role="row">
            <span role="cell" className="truncate" title={m.url}>
              <Ltr>{m.url}</Ltr> {(s?.active ?? 0) === m.id && <span className="scope-chip on">{t('sources.inUse')}</span>}
            </span>
            <span role="cell" className="truncate">{m.id === 0 ? t('sources.original') : t(COMPAT_KEY[m.compatibility])}</span>
            <span role="cell" className="truncate muted">{m.last_failure_unix ? `${dateTime(m.last_failure_unix * 1000, locale)} · ${codeText(m.last_failure_code, t)}` : '—'}</span>
            <span role="cell" className="lt-actions">
              {(s?.active ?? 0) !== m.id && m.compatibility !== 'different' && (
                <button className="btn btn-sm" disabled={busy || d.state === 'downloading'} onClick={() => void use(m.id, m.compatibility)}>{t('sources.use')}</button>
              )}
              {m.id !== 0 && (s?.active ?? 0) !== m.id && (
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} disabled={busy} onClick={() => void act(() => platform.removeSource(d.id, m.id))}>
                  <Trash2 size={ICON.inline} />
                </button>
              )}
            </span>
          </div>
        ))}
      </div>
      <div className="input-row">
        <input className="input" dir="ltr" placeholder="https://" aria-label={t('sources.addMirror')} value={url} onChange={(e) => setUrl(e.target.value)} />
        <button className="btn" disabled={busy || !/^(https?|ftps?|ftpes):\/\//i.test(url.trim())} onClick={() => void act(async () => { await platform.addSource(d.id, url.trim()); setUrl('') })}>
          <Plus size={ICON.inline} aria-hidden="true" /> {t('sources.addMirror')}
        </button>
        <button className="btn btn-ghost" disabled={busy || (s?.list.length ?? 1) < 2} onClick={() => void act(() => platform.checkSources(d.id))}>
          <RefreshCw size={ICON.inline} aria-hidden="true" /> {t('sources.check')}
        </button>
      </div>
      {(s?.switches.length ?? 0) > 0 && (
        <section className="panel-section">
          <h3 className="section-title">{t('sources.switches')}</h3>
          <ol className="log-list">
            {[...(s?.switches ?? [])].reverse().map((w, i) => (
              <li key={i} className="log-line">
                <time className="muted num" dir="ltr">{dateTime(w.at_unix * 1000, locale)}</time>
                <span>{w.because ? t('sources.switchedBecause', { reason: codeText(w.because, t) }) : t('sources.switchedByYou')}</span>
                <span className="muted">{w.resumed ? t('sources.kept') : t('sources.startedOver')}</span>
              </li>
            ))}
          </ol>
        </section>
      )}
    </>
  )
}
