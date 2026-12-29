// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Insights (A+B Stage B): the dashboard, the analytics, the Security Center
 * and the journal, in one window with four tabs.
 *
 * Every figure answers a question someone asks — what failed most, which
 * sites are slow, how much came down this month, what is waiting longest,
 * which network carried it — and comes from the Core's own records: the
 * downloads still listed, the daily roll-up, the journal and the scanner.
 * Nothing is sent anywhere. An entry that names a download opens it.
 */

import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react'
import { usePoll } from '../ui/usePoll'
import { AlertTriangle, BarChart3, History, RefreshCw, ShieldCheck, Gauge } from 'lucide-react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { bytes, dateTime, duration, integer, percent, rate } from '../i18n/format'
import { nextIndex } from '../ui/roving'
import { useCore } from '../app/context'
import { downloadError } from '../app/errors'
import { openTool } from '../app/windows'
import { isRunning } from '../model/downloads'
import { allows } from '../model/status'
import { closeThisWindow, core, currentWindow, onWindowArgs } from '../tauri/native'
import { platform, type AnalyticsSummary, type EventKind, type JournalEvent, type SecurityItem, type SecurityOverview } from '../tauri/platform'
import { quotaApi, type QuotaStatus } from '../tauri/quota'
import { Frame } from './Frame'
import { ICON } from '../ui/icons'

type Tab = 'dashboard' | 'analytics' | 'security' | 'journal'
const TABS: { id: Tab; label: MessageKey; icon: ReactNode }[] = [
  { id: 'dashboard', label: 'insights.tab.dashboard', icon: <Gauge size={ICON.inline} aria-hidden="true" /> },
  { id: 'analytics', label: 'insights.tab.analytics', icon: <BarChart3 size={ICON.inline} aria-hidden="true" /> },
  { id: 'security', label: 'insights.tab.security', icon: <ShieldCheck size={ICON.inline} aria-hidden="true" /> },
  { id: 'journal', label: 'insights.tab.journal', icon: <History size={ICON.inline} aria-hidden="true" /> }
]

const RANGES = [7, 30, 90, 365] as const

export const EVENT_KINDS: EventKind[] = [
  'created',
  'started',
  'paused',
  'resumed',
  'retry_scheduled',
  'source_changed',
  'verification_started',
  'verification_failed',
  'completed',
  'failed',
  'cancelled',
  'removed',
  'scan_state_changed',
  'extraction_started',
  'extraction_completed',
  'extraction_failed',
  'rule_applied',
  'provider_used',
  'dropped'
]

/** An event kind, said in the user's language. */
export const eventLabel = (k: EventKind, t: T): string => t(`journal.kind.${k}` as MessageKey)

/** An error code from the journal or the roll-up, as a sentence. */
export function codeText(code: string | null | undefined, t: T): string {
  if (!code) return ''
  return downloadError({ kind: 'internal', code, message: '', retryable: false } as never, t).text
}

const tabFrom = (args: unknown): Tab | null => {
  const f = (args as { focus?: unknown } | null)?.focus
  return TABS.some((x) => x.id === f) ? (f as Tab) : null
}

export function InsightsWindow(): JSX.Element {
  const { t } = useI18n()
  const [tab, setTab] = useState<Tab>(() => tabFrom(currentWindow().args) ?? 'dashboard')
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const f = tabFrom(a)
      if (f) setTab(f)
    }).then((u) => (off = u))
    return () => off?.()
  }, [])
  return (
    <Frame
      kind="insights"
      className="insights"
      buttons={
        <>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      {/* One tab stop; the arrows, Home and End move between tabs (GUI-061). */}
      <div
        className="tabs"
        role="tablist"
        aria-label={t('window.insights')}
        onKeyDown={(e) => {
          const i = TABS.findIndex((x) => x.id === tab)
          const j = nextIndex(e.key, i, TABS.length, 'horizontal')
          if (j === null) return
          e.preventDefault()
          setTab(TABS[j].id)
          window.setTimeout(() => document.getElementById(`in-tab-${TABS[j].id}`)?.focus(), 0)
        }}
      >
        {TABS.map((x) => (
          <button key={x.id} role="tab" id={`in-tab-${x.id}`} aria-selected={tab === x.id} aria-controls="in-panel" tabIndex={tab === x.id ? 0 : -1} className={'tab' + (tab === x.id ? ' active' : '')} onClick={() => setTab(x.id)}>
            {x.icon} {t(x.label)}
          </button>
        ))}
      </div>
      <div className="tab-panel" id="in-panel" role="tabpanel" aria-labelledby={`in-tab-${tab}`} key={tab}>
        {tab === 'dashboard' && <Dashboard onTab={setTab} />}
        {tab === 'analytics' && <Analytics />}
        {tab === 'security' && <Security />}
        {tab === 'journal' && <Journal />}
      </div>
    </Frame>
  )
}

/** What Insights could not read, said with a Retry rather than Loading… forever (GUI-061). */
function LoadFailed({ onRetry }: { onRetry: () => void }): JSX.Element {
  const { t } = useI18n()
  return (
    <div className="table-load-failed" role="alert">
      <span>{t('insights.loadFailed')}</span>
      <button className="btn btn-sm" onClick={onRetry}>
        {t('insights.retry')}
      </button>
    </div>
  )
}

/** A download named in a list: a button that opens its Properties. */
function Named({ id, name }: { id: number; name: string }): JSX.Element {
  const { t } = useI18n()
  return (
    <button className="link-button truncate" title={name} onClick={() => void openTool('properties', t, { download: id, name })}>
      {name || `#${id}`}
    </button>
  )
}

function Card({ label, value, tone, children }: { label: string; value: string; tone?: 'warn' | 'bad' | 'ok'; children?: ReactNode }): JSX.Element {
  return (
    <div className={'card' + (tone ? ' ' + tone : '')} role="group" aria-label={label}>
      <div className="card-label muted small">{label}</div>
      <div className="card-value num">{value}</div>
      {children}
    </div>
  )
}

function Dashboard({ onTab }: { onTab: (t: Tab) => void }): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  // Today is the user's day, not UTC's: counted from the journal since
  // local midnight (found by the B21 docs review).
  const [today, setToday] = useState<number | null>(null)
  const [quotas, setQuotas] = useState<QuotaStatus[]>([])
  const [failures, setFailures] = useState<JournalEvent[]>([])
  const [security, setSecurity] = useState<SecurityOverview | null>(null)
  // The last seven days in one line; the charts are Analytics'.
  const [week, setWeek] = useState<AnalyticsSummary | null>(null)
  useEffect(() => {
    void platform.analytics(7).then(setWeek).catch(() => setWeek(null))
  }, [])
  const load = useCallback(() => {
    const midnight = new Date()
    midnight.setHours(0, 0, 0, 0)
    void platform
      .journal({ kinds: ['completed'], since_ms: midnight.getTime(), limit: 5000 })
      .then((e) => setToday(e.length))
      .catch(() => undefined)
    void quotaApi.list().then(setQuotas).catch(() => undefined)
    void platform.journal({ kinds: ['failed'], limit: 5 }).then(setFailures).catch(() => undefined)
    void platform.securityOverview().then(setSecurity).catch(() => undefined)
  }, [])
  usePoll(load, 5000)
  const active = view.downloads.filter(isRunning).length
  // Every download in line to start, as the sidebar and the status bar count them.
  const waiting = view.downloads.filter((d) => d.state === 'queued').length
  const failed = view.downloads.filter((d) => d.state === 'failed').length
  const throughput = view.downloads.reduce((s, d) => s + (isRunning(d) ? d.speed : 0), 0)
  const exhausted = quotas.filter((q) => q.exhausted).length
  const alerts = security ? security.threats.length + security.checksum_failures.length + security.disguised.length : 0
  return (
    <div className="dashboard">
      <div className="cards">
        <Card label={t('insights.card.active')} value={integer(active, locale)} />
        <Card label={t('insights.card.waiting')} value={integer(waiting, locale)} />
        <Card label={t('insights.card.failed')} value={integer(failed, locale)} tone={failed ? 'warn' : undefined} />
        <Card label={t('insights.card.completedToday')} value={today !== null ? integer(today, locale) : '—'} tone="ok" />
        <Card label={t('insights.card.throughput')} value={rate(throughput, locale)} />
        <Card label={t('insights.card.quota')} value={quotas.length === 0 ? t('insights.quota.none') : exhausted ? t('insights.quota.exhausted', { count: exhausted }) : t('insights.quota.ok')} tone={exhausted ? 'warn' : undefined}>
          {quotas.length === 0 && (
            <button className="link-button small" onClick={() => void openTool('options', t, { args: { focus: 'quotas' } })}>{t('insights.quota.set')}</button>
          )}
        </Card>
        <Card label={t('insights.card.security')} value={integer(alerts, locale)} tone={alerts ? 'bad' : 'ok'}>
          <button className="link-button small" onClick={() => onTab('security')}>{t('insights.open')}</button>
        </Card>
      </div>
      <section className="panel-section">
        <h3 className="section-title">{t('insights.lastWeek')}</h3>
        {week === null ? (
          <p className="muted">{t('table.loading')}</p>
        ) : week.completed + week.failed === 0 ? (
          <p className="muted">{t('insights.weekEmpty')}</p>
        ) : (
          <p className="week-line">
            <span>{t('insights.completedN', { count: week.completed })}</span>
            <span>{bytes(week.bytes, locale)}</span>
            {week.success_rate != null && <span>{t('insights.successShort', { rate: percent(week.success_rate, locale) })}</span>}
            {week.average_bps != null && <span>{t('insights.averageShort', { speed: rate(week.average_bps, locale) })}</span>}
            <button className="btn btn-sm btn-ghost" onClick={() => onTab('analytics')}>{t('insights.openAnalytics')}</button>
          </p>
        )}
      </section>
      <section className="panel-section">
        <h3 className="section-title">{t('insights.recentFailures')}</h3>
        {failures.length === 0 ? (
          <p className="muted">{t('insights.noFailures')}</p>
        ) : (
          <ul className="event-list">
            {failures.map((e) => {
              const d = e.download != null ? view.byId.get(e.download) : undefined
              return (
                <li key={e.seq}>
                  <span className="muted small">{dateTime(e.at_ms, locale)}</span>
                  {e.download != null ? <Named id={e.download} name={d?.name ?? ''} /> : null}
                  <span className="truncate">{codeText(e.code, t)}</span>
                  {/* The way back, where there is one: the download is still
                      listed and can go again. */}
                  {d && allows(d, 'resume') && (
                    <button className="btn btn-sm btn-ghost" onClick={() => void core.resumeItem(d).catch(() => undefined)}>{t('insights.retry')}</button>
                  )}
                </li>
              )
            })}
          </ul>
        )}
      </section>
    </div>
  )
}

function Bars({ days }: { days: AnalyticsSummary['per_day'] }): JSX.Element {
  const { t, locale } = useI18n()
  const max = Math.max(1, ...days.map((d) => d.bytes))
  if (days.length === 0) return <p className="muted">{t('insights.nothingYet')}</p>
  return (
    <div className="bars" role="img" aria-label={t('insights.perDay')}>
      {days.map((d) => (
        <div key={d.day} className="bar" title={`${d.day}: ${bytes(d.bytes, locale)} · ${t('insights.completedN', { count: d.completed })}`}>
          <span style={{ height: `${Math.max(2, (d.bytes / max) * 100)}%` }} />
        </div>
      ))}
    </div>
  )
}

function Table<R>({ title, rows, cells, empty }: { title: string; rows: R[]; cells: (r: R) => ReactNode[]; empty?: string }): JSX.Element {
  const { t } = useI18n()
  return (
    <section className="panel-section">
      <h3 className="section-title">{title}</h3>
      {rows.length === 0 ? (
        <p className="muted">{empty ?? t('insights.nothingYet')}</p>
      ) : (
        <table className="kv-table wide">
          <tbody>
            {rows.map((r, i) => (
              <tr key={i}>
                {cells(r).map((c, j) => (j === 0 ? <th key={j} scope="row">{c}</th> : <td key={j} className="num">{c}</td>))}
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  )
}

function Analytics(): JSX.Element {
  const { t, locale } = useI18n()
  const [days, setDays] = useState<number>(30)
  const [s, setS] = useState<AnalyticsSummary | null>(null)
  const [failed, setFailed] = useState(false)
  const [attempt, setAttempt] = useState(0)
  useEffect(() => {
    setFailed(false)
    void platform
      .analytics(days)
      .then(setS)
      .catch(() => {
        setS(null)
        setFailed(true)
      })
  }, [days, attempt])
  // In the user's language and numbers, not English units (GUI-061).
  const secs = (v: number | null | undefined): string => (v == null ? '—' : duration(v, t, locale) || '—')
  const byMap = (m: Record<string, number>): [string, number][] => Object.entries(m).sort((a, b) => b[1] - a[1])
  return (
    <div className="analytics">
      <div className="input-row">
        <label htmlFor="in-range">{t('insights.range')}</label>
        <select id="in-range" className="input" value={days} onChange={(e) => setDays(Number(e.target.value))}>
          {RANGES.map((r) => (
            <option key={r} value={r}>{t('insights.lastDays', { count: r })}</option>
          ))}
        </select>
      </div>
      {!s ? (
        failed ? <LoadFailed onRetry={() => setAttempt((a) => a + 1)} /> : <p className="muted">{t('table.loading')}</p>
      ) : (
        <>
          <div className="cards">
            <Card label={t('insights.completed')} value={integer(s.completed, locale)} tone="ok" />
            <Card label={t('insights.failed')} value={integer(s.failed, locale)} tone={s.failed ? 'warn' : undefined} />
            <Card label={t('insights.downloaded')} value={bytes(s.bytes, locale)} />
            <Card label={t('insights.successRate')} value={s.success_rate == null ? '—' : percent(s.success_rate, locale)} />
            <Card label={t('insights.averageSpeed')} value={s.average_bps == null ? '—' : rate(s.average_bps, locale)} />
            <Card label={t('insights.averageTime')} value={secs(s.average_completion_secs)} />
            <Card label={t('insights.averageWait')} value={secs(s.average_queue_wait_secs)} />
            <Card label={t('insights.retries')} value={integer(s.retries, locale)} />
            <Card label={t('insights.multiLink')} value={integer(s.multi_link_downloads, locale)} />
          </div>
          <section className="panel-section">
            <h3 className="section-title">{t('insights.perDay')}</h3>
            <Bars days={s.per_day} />
          </section>
          <div className="columns-2">
            <Table title={t('insights.topFailures')} rows={s.top_failures} cells={([code, n]) => [codeText(code, t), integer(n, locale)]} empty={t('insights.noFailures')} />
            <Table title={t('insights.topDomains')} rows={s.top_domains} cells={(d) => [d.domain, bytes(d.bytes, locale)]} />
            <Table title={t('insights.slowDomains')} rows={s.slowest_domains} cells={(d) => [d.domain, d.average_bps == null ? '—' : rate(d.average_bps, locale)]} empty={t('insights.slowNeedsThree')} />
            <Table title={t('insights.byAdapter')} rows={byMap(s.bytes_by_adapter)} cells={([name, b]) => [name, bytes(b, locale)]} />
            <Table title={t('insights.byKind')} rows={byMap(s.bytes_by_kind)} cells={([k, b]) => [t(`insights.kind.${k}` as MessageKey), bytes(b, locale)]} />
            <Table title={t('insights.largest')} rows={s.largest} cells={(v) => [<Named key={v.id} id={v.id} name={v.name} />, bytes(v.value, locale)]} />
            <Table title={t('insights.mostRetried')} rows={s.most_retried} cells={(v) => [<Named key={v.id} id={v.id} name={v.name} />, integer(v.value, locale)]} />
            <Table title={t('insights.longestWaiting')} rows={s.longest_waiting} cells={(v) => [<Named key={v.id} id={v.id} name={v.name} />, secs(v.value)]} />
          </div>
          <p className="opt-help">{t('insights.localOnly')}</p>
        </>
      )}
    </div>
  )
}

const SECURITY_SECTIONS: { key: keyof Omit<SecurityOverview, 'recent' | 'marks_checked'>; label: MessageKey; help: MessageKey }[] = [
  { key: 'threats', label: 'security.threats', help: 'security.threatsHelp' },
  { key: 'checksum_failures', label: 'security.checksumFailures', help: 'security.checksumFailuresHelp' },
  { key: 'disguised', label: 'security.disguised', help: 'security.disguisedHelp' },
  { key: 'refused', label: 'security.refused', help: 'security.refusedHelp' },
  { key: 'archive_findings', label: 'security.archiveFindings', help: 'security.archiveFindingsHelp' },
  { key: 'scan_failures', label: 'security.scanFailures', help: 'security.scanFailuresHelp' },
  { key: 'awaiting_scan', label: 'security.awaitingScan', help: 'security.awaitingScanHelp' },
  { key: 'unmarked', label: 'security.unmarked', help: 'security.unmarkedHelp' }
]

function Security(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const [o, setO] = useState<SecurityOverview | null>(null)
  const [failed, setFailed] = useState(false)
  const load = useCallback(() => {
    setFailed(false)
    void platform
      .securityOverview()
      .then(setO)
      .catch(() => setFailed(true))
  }, [])
  useEffect(() => load(), [load])
  if (!o) return failed ? <LoadFailed onRetry={load} /> : <p className="muted">{t('table.loading')}</p>
  const any = SECURITY_SECTIONS.some((s) => o[s.key].length > 0)
  const detail = (i: SecurityItem): string => {
    if (i.code === 'threat') return i.detail ?? t('security.threatUnnamed')
    if (i.code === 'executable_content') return t('security.programContent')
    if (i.code === 'no_mark') return t('security.noMark')
    return codeText(i.code, t) || i.code
  }
  return (
    <div className="security-center">
      <div className="input-row">
        <p className="opt-help">{t('security.intro')}</p>
        <span className="spacer" />
        <button className="btn btn-sm" onClick={load}>
          <RefreshCw size={ICON.inline} aria-hidden="true" /> {t('menu.refresh')}
        </button>
      </div>
      {!any && (
        <p className="all-clear">
          <ShieldCheck size={16} aria-hidden="true" /> {t('security.allClear')}
        </p>
      )}
      {SECURITY_SECTIONS.filter((s) => o[s.key].length > 0).map((s) => (
        <section key={s.key} className="panel-section">
          <h3 className="section-title">
            <AlertTriangle size={ICON.inline} aria-hidden="true" /> {t(s.label)} <span className="muted">({integer(o[s.key].length, locale)})</span>
          </h3>
          <p className="opt-help">{t(s.help)}</p>
          <ul className="event-list">
            {o[s.key].slice(0, 50).map((i) => (
              <li key={`${s.key}-${i.id}`}>
                <Named id={i.id} name={i.name} />
                <span className="truncate muted">{detail(i)}</span>
              </li>
            ))}
          </ul>
        </section>
      ))}
      <p className="muted small">{t('security.marksChecked', { count: o.marks_checked })}</p>
      <section className="panel-section">
        <h3 className="section-title">{t('security.recent')}</h3>
        {o.recent.length === 0 ? (
          <p className="muted">{t('insights.nothingYet')}</p>
        ) : (
          <ul className="event-list">
            {o.recent.map((e) => (
              <li key={e.seq}>
                <span className="muted small">{dateTime(e.at_ms, locale)}</span>
                <span>{eventLabel(e.kind, t)}</span>
                {e.download != null ? <Named id={e.download} name={view.byId.get(e.download)?.name ?? ''} /> : null}
                <span className="truncate muted">{e.kind === 'scan_state_changed' ? (e.detail ?? '') : codeText(e.code, t)}</span>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  )
}

function Journal(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const [kind, setKind] = useState<EventKind | 'all'>('all')
  const [events, setEvents] = useState<JournalEvent[] | null>(null)
  const [stats, setStats] = useState<{ bytes: number; oldest: string | null } | null>(null)
  const load = useCallback(() => {
    void platform.journal({ kinds: kind === 'all' ? [] : [kind], limit: 300 }).then(setEvents).catch(() => setEvents([]))
    void platform.journalStats().then((s) => setStats({ bytes: s.bytes, oldest: s.oldest_day })).catch(() => undefined)
  }, [kind])
  useEffect(() => load(), [load])
  const kinds = useMemo(() => EVENT_KINDS, [])
  return (
    <div className="journal">
      <div className="input-row">
        <label htmlFor="jr-kind">{t('journal.show')}</label>
        <select id="jr-kind" className="input" value={kind} onChange={(e) => setKind(e.target.value as EventKind | 'all')}>
          <option value="all">{t('journal.everything')}</option>
          {kinds.map((k) => (
            <option key={k} value={k}>{eventLabel(k, t)}</option>
          ))}
        </select>
        <span className="spacer" />
        {stats && <span className="muted small">{t('journal.kept', { size: bytes(stats.bytes, locale) })}</span>}
        <button className="btn btn-sm" onClick={load}>
          <RefreshCw size={ICON.inline} aria-hidden="true" /> {t('menu.refresh')}
        </button>
      </div>
      <div className="list-table grid-journal" role="table" aria-label={t('insights.tab.journal')} aria-busy={events === null}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('journal.when')}</span>
          <span role="columnheader">{t('journal.what')}</span>
          <span role="columnheader">{t('journal.download')}</span>
          <span role="columnheader">{t('journal.detail')}</span>
        </div>
        {events !== null && events.length === 0 && <div className="lt-empty muted">{t('insights.nothingYet')}</div>}
        {(events ?? []).map((e) => (
          <div key={e.seq} className="lt-row" role="row">
            <span role="cell" className="muted small">{dateTime(e.at_ms, locale)}</span>
            <span role="cell">{eventLabel(e.kind, t)}</span>
            <span role="cell" className="truncate">{e.download != null ? <Named id={e.download} name={view.byId.get(e.download)?.name ?? ''} /> : '—'}</span>
            <span role="cell" className="truncate muted" title={e.detail ?? undefined}>{e.code && e.kind !== 'scan_state_changed' ? codeText(e.code, t) : e.detail ?? ''}</span>
          </div>
        ))}
      </div>
    </div>
  )
}
