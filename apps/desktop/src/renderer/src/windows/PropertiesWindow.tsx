// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Download Properties: one window per download.
 *
 * Tabs come from a registry: each tab names the capability it needs, and a
 * download shows the tabs its protocol supports. Files, Peers and Trackers
 * need `files`, `peers` and `trackers`, so they appear for torrents and for
 * nothing else — this window needed no knowledge of torrents to gain them.
 * Every value is the Core's; where the Core does not know something, the row
 * says so rather than inventing it. Speeds sampled here are this window's own
 * observation and are labelled that way.
 */

import { cloudApi, exportActive } from '../tauri/cloud'
import { openTool } from '../app/windows'
import { exportErrorKey } from '../model/cloud'
import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { AlertTriangle, Check, Copy } from 'lucide-react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { bytes, clock, dateTime, duration, limitSpeed, percent, rate, ratio, speed } from '../i18n/format'
import { useCore, useStore } from '../app/context'
import { commandError, coreNote, downloadError } from '../app/errors'
import { categoryLabel, hasLimit, hasPriority, host, isRunning, PRIORITIES, PRIORITY_LABEL, queueLabel, shareRatio } from '../model/downloads'
import { SpeedLimitSelect } from '../ui/SpeedLimitSelect'
import { STATUS, statusOf, transferStatusOf } from '../model/status'
import { committedFraction } from '../model/progress'
import { hasCapability, PROTOCOLS, type Capability } from '../model/transfer'
import type { ArchiveFaultCode, ArchiveState, CaptureEnd, CoreArchiveFault, CoreCaptureSummary, CoreDetails, CoreInterfacePolicy, CoreTorrentPeer, CoreTorrentTracker, DebridNote, FilePriority, PeerSource, PieceMode, DebridPhase, LinkState, MediaOutput, Priority } from '../tauri/contract'
import { closeThisWindow, core, currentWindow, onWindowArgs, revealDownload } from '../tauri/native'
import { useOpenDownload } from '../app/useOpenDownload'
import { scanApi } from '../tauri/scan'
import { scanView } from '../model/scanView'
import { adapterKindKey, isSelectableAdapter, isVpnAdapter, selectableAdapters } from '../model/adapters'
import { allows } from '../model/status'
import { ScanLine } from './ScanLine'
import { archiveApi } from '../tauri/archive'
import { torrentApi } from '../tauri/torrent'
import type { CoreView, DownloadItem, LifecycleEvent } from '../tauri/store'
import { useToast } from '../ui/Toasts'
import { pollWhileShown } from '../ui/usePoll'
import { copyText } from '../tauri/clipboard'
import { Field, Frame } from './Frame'
import { nextIndex } from '../ui/roving'
import { usePrefs } from '../app/context'
import { shows, type DetailLevel } from '../tauri/platform'
import { AdviceBanner, checksumRows, HistoryTab, ruleRows, SourcesTab } from './VaultTabs'
import { HealthTab, MoveData, PeerLimits, RenameFile, SeedingTab, ShareActions, Verification } from './TorrentProps'
import { ACTION_ICON, Glyph, ICON, SECTION_ICON } from '../ui/icons'
import { totalBytes } from '../model/progress'

export interface TabProps {
  d: DownloadItem
  details: CoreDetails | null
  view: CoreView
  samples: number[]
  events: LifecycleEvent[]
  t: T
  locale: string
  /** Read the details again, after a change made from a tab. */
  reload?: () => void
}

export interface TabDef {
  id: string
  label: MessageKey
  /** Shown only for downloads whose protocol has this capability. */
  needs?: Capability
  /**
   * Shown only when this is true of the download. For a tab about something
   * a download *has* rather than something its protocol *can do*: an
   * archive is not a property of BitTorrent or of HTTP, it is a property of
   * what happened to land on disk.
   */
  when?: (d: DownloadItem) => boolean
  /** The least detail level the tab shows at (B14); every level when absent. */
  level?: DetailLevel
  render: (p: TabProps) => ReactNode
}

/**
 * The tab registry, in display order. A protocol's own tabs are rows here
 * with `needs` set to one of its capabilities.
 */
export const PROPERTY_TABS: readonly TabDef[] = [
  { id: 'general', label: 'props.tab.general', render: (p) => <General {...p} /> },
  { id: 'transfer', label: 'props.tab.transfer', render: (p) => <Transfer {...p} /> },
  { id: 'connections', label: 'props.tab.connections', needs: 'connections', render: (p) => <Connections {...p} /> },
  { id: 'network', label: 'props.tab.network', needs: 'multiLink', render: (p) => <NetworkTab {...p} /> },
  { id: 'files', label: 'props.tab.files', needs: 'files', render: (p) => <Files {...p} /> },
  { id: 'peers', label: 'props.tab.peers', needs: 'peers', render: (p) => <Peers {...p} /> },
  { id: 'trackers', label: 'props.tab.trackers', needs: 'trackers', render: (p) => <Trackers {...p} /> },
  // What it gives back and the rule it follows when it finishes: a native torrent's.
  { id: 'seeding', label: 'props.tab.seeding', needs: 'peers', when: (d) => !!d.torrent, render: (p) => <SeedingTab d={p.d} view={p.view} t={p.t} locale={p.locale} /> },
  // What it can count on to finish, and its pieces: a native torrent's (a
  // debrid one never joins a swarm).
  { id: 'health', label: 'props.tab.health', needs: 'peers', render: (p) => <HealthTab d={p.d} t={p.t} locale={p.locale} /> },
  { id: 'debrid', label: 'props.tab.debrid', needs: 'remote', render: (p) => <Debrid {...p} /> },
  // Where it comes from. A plain file download can have other addresses for
  // the same file, so its origin and its mirrors are one tab; a stream, a
  // torrent or a debrid link has an identity of its own and only an origin.
  // Never both: one concept, one tab.
  {
    id: 'sources',
    label: 'props.tab.sourcesMirrors',
    when: (d) => hasMirrors(d),
    render: (p) => (
      <>
        <Source {...p} />
        <SourcesTab d={p.d} details={p.details} t={p.t} locale={p.locale} reload={p.reload} />
      </>
    )
  },
  { id: 'source', label: 'props.tab.origin', needs: 'sourceUrl', when: (d) => !hasMirrors(d), render: (p) => <Source {...p} /> },
  // What landed on disk: the scan, the checksum, an archive in it.
  { id: 'content', label: 'props.tab.content', when: (d) => d.state === 'completed' || d.scan !== null || d.archive !== null, render: (p) => <Content {...p} /> },
  // What happened to it, in words: one tab, the persisted history first.
  { id: 'history', label: 'props.tab.history', render: (p) => <History {...p} /> }
]

/** A plain file download, fetched directly, can have mirrors. */
export const hasMirrors = (d: DownloadItem): boolean => (d.protocol === 'http' || d.protocol === 'https' || d.protocol === 'ftp') && (d.route ?? 'native') === 'native'

/** A tab asked for by name (the advice's button) shows whatever the level. */
export const tabsFor = (d: DownloadItem, level?: DetailLevel, asked?: string | null): TabDef[] =>
  PROPERTY_TABS.filter((x) => (!x.needs || hasCapability(d, x.needs)) && (!x.when || x.when(d)) && (!x.level || shows(level, x.level) || x.id === asked))

function Rows({ rows }: { rows: [string, ReactNode][] }): JSX.Element {
  return (
    <table className="kv-table">
      <tbody>
        {rows.map(([k, v]) => (
          <tr key={k}>
            <th scope="row">{k}</th>
            <td>{v}</td>
          </tr>
        ))}
      </tbody>
    </table>
  )
}

const Ltr = ({ children }: { children: ReactNode }): JSX.Element => <span dir="ltr" className="ltr-value">{children}</span>

/** A path's last part (the file, or the folder) and what leads to it, separator kept with the lead. */
export function splitPath(path: string): [lead: string, last: string] {
  const at = Math.max(path.lastIndexOf('\\'), path.lastIndexOf('/'))
  return at < 0 || at === path.length - 1 ? ['', path] : [path.slice(0, at + 1), path.slice(at + 1)]
}

/**
 * Where a download was saved, on one line: the folders shortened in the
 * middle, the file's own name always whole, the full path on hover and to a
 * screen reader (the text is all there; only its display is cut), and Copy
 * Path beside it. The path itself is never changed.
 */
function PathValue({ path, t }: { path: string; t: T }): JSX.Element {
  const [copied, setCopied] = useState(false)
  const [lead, last] = splitPath(path)
  useEffect(() => {
    if (!copied) return
    const id = setTimeout(() => setCopied(false), 2000)
    return () => clearTimeout(id)
  }, [copied])
  return (
    <span className="path-value">
      <span className="path-mid" dir="ltr" title={path}>
        {lead && <span className="path-lead">{lead}</span>}
        <span className="path-last">{last}</span>
      </span>
      <button
        type="button"
        className="btn btn-sm btn-ghost icon-only path-copy"
        aria-label={copied ? t('props.pathCopied') : t('props.copyPath')}
        title={copied ? t('props.pathCopied') : t('props.copyPath')}
        onClick={() => void copyText(path).then(() => setCopied(true), () => undefined)}
      >
        <Glyph icon={copied ? Check : Copy} size={ICON.inline} />
      </button>
    </span>
  )
}

/** Editable while the download can still run; the Core applies it without a restart. */
function PriorityField({ d, t }: { d: DownloadItem; t: T }): JSX.Element {
  const toast = useToast()
  if (!hasPriority(d)) return <>{t(PRIORITY_LABEL[d.priority])}</>
  return (
    <select
      className="input narrow"
      aria-label={t('priority.label')}
      value={d.priority}
      onChange={(e) =>
        void core.setPriority(d.id, e.target.value as Priority).catch((err) => {
          const x = commandError(err, t)
          toast(x.text, 'warn', undefined, x.detail)
        })
      }
    >
      {PRIORITIES.map((p) => (
        <option key={p} value={p}>
          {t(PRIORITY_LABEL[p])}
        </option>
      ))}
    </select>
  )
}

/** Editable while the download can still run; the Core applies it at once. */
function SpeedLimitField({ d, t, locale }: { d: DownloadItem; t: T; locale: string }): JSX.Element {
  const toast = useToast()
  if (!hasLimit(d)) return <>{d.limitBps ? <Ltr>{limitSpeed(d.limitBps, locale)}</Ltr> : t('speed.unlimited')}</>
  return (
    <SpeedLimitSelect
      value={d.limitBps}
      onChange={(bps) =>
        void core.setDownloadLimit(d.id, bps).catch((err) => {
          const x = commandError(err, t)
          toast(x.text, 'warn', undefined, x.detail)
        })
      }
    />
  )
}

function General({ d, details, view, t, locale }: TabProps): JSX.Element {
  const q = view.queues.find((x) => x.id === d.queueId)
  const c = view.categories.find((x) => x.id === d.categoryId)
  // A download waiting to try again, or for a login, still has the failure
  // it waits after.
  const waitingToRetry = d.state === 'queued' && (d.waiting === 'retrying' || d.waiting === 'offline' || d.waiting === 'credentials')
  const err = d.error && (d.state === 'failed' || d.state === 'cancelled' || waitingToRetry) ? downloadError(d.error, t) : null
  const until = d.waitingUntil ? dateTime(d.waitingUntil, locale) : null
  const nextRetry =
    d.state !== 'queued'
      ? null
      : d.waiting === 'credentials'
        ? null
        : d.waiting === 'scheduled' && until
          ? t('status.waitingReason.scheduledAt', { time: until })
          : d.waiting === 'quota'
            ? until
              ? t('status.waitingReason.quotaUntil', { time: until })
              : t('status.waitingReason.quota')
            : d.waiting === 'excluded_route'
              ? t('status.waitingReason.excludedRoute')
            : waitingToRetry
              ? d.retry?.next_at_unix_ms != null
                ? t('status.waitingReason.retryAt', { attempt: d.retry.attempt, time: dateTime(d.retry.next_at_unix_ms, locale) })
                : t('status.waitingReason.offline')
              : null
  return (
    <>
    {d.state === 'queued' && d.waiting === 'credentials' && <LoginBox d={d} t={t} />}
    <Rows
      rows={[
        [t('props.fileName'), <bdi key="n">{d.name}</bdi>],
        [t('props.status'), t(STATUS[statusOf(d)].label)],
        // Why it failed, or what it waits for, next to the status: the first
        // thing anyone opening Properties on a failed download is looking for.
        ...(err ? ([[t('props.error'), <span key="e" className="error-text" title={err.detail}>{err.text}</span>]] as [string, ReactNode][]) : []),
        ...(nextRetry ? ([[d.waiting === 'retrying' || d.waiting === 'offline' ? t('props.nextRetry') : t('props.whyWaiting'), nextRetry]] as [string, ReactNode][]) : []),
        [t('props.size'), d.total ? <Ltr>{totalBytes(d, locale)}</Ltr> : t('props.unknown')],
        [t('props.downloaded'), <Ltr key="dl">{bytes(d.done, locale)}{d.total ? ` (${percent(committedFraction(d) ?? 0, locale)})` : ''}</Ltr>],
        [t('props.saveTo'), <PathValue key="dst" path={d.destination} t={t} />],
        // A server only where there is one: a torrent or magnet link has none.
        ...(host(d.url) ? ([[t('props.host'), <Ltr key="h">{host(d.url)}</Ltr>]] as [string, ReactNode][]) : []),
        [t('props.category'), c ? categoryLabel(c, t) : d.categoryId],
        [t('props.queue'), q ? queueLabel(q, t) : '—'],
        [t('priority.label'), <PriorityField key="p" d={d} t={t} />],
        [t('props.speedLimit'), <SpeedLimitField key="l" d={d} t={t} locale={locale} />],
        [t('props.added'), dateTime(d.addedAt, locale)],
        [t('props.protocol'), t(PROTOCOLS[d.protocol].label)],
        // Range support is an HTTP server's answer; a torrent resumes by its pieces and has no such row.
        ...(PROTOCOLS[d.protocol].group === 'torrent'
          ? []
          : ([[t('props.resume'), details ? (!details.range_capable ? t('props.resumeNo') : d.restartsOnResume ? t('props.resumeRestarts') : t('props.resumeYes')) : t('props.unknown')]] as [string, ReactNode][])),
        ...(d.tags.length ? ([[t('props.tags'), d.tags.join(', ')]] as [string, ReactNode][]) : []),
        ...ruleRows(details, t)
      ]}
    />
    {d.exports.length > 0 && <Exports d={d} t={t} locale={locale} />}
    </>
  )
}

/**
 * Its exports to cloud destinations: each one's own state and how much the
 * provider has accepted, never mixed with the download's own numbers. Cancel
 * stops one; Retry goes on from where it got to.
 */
function Exports({ d, t, locale }: { d: DownloadItem; t: T; locale: string }): JSX.Element {
  const toast = useToast()
  const act = async (f: () => Promise<void>): Promise<void> => {
    try {
      await f()
    } catch (err) {
      const x = commandError(err, t)
      toast(x.text, 'warn', undefined, x.detail)
    }
  }
  return (
    <section className="subform" aria-label={t('props.exports')}>
      <h3 className="subform-title">{t('props.exports')}</h3>
      {d.exports.map((e) => (
        <div key={e.seq} className="export-row">
          <bdi>{e.label}</bdi>
          <span className={e.state === 'completed' ? 'ok-text' : e.state === 'failed' || e.state === 'auth_required' || e.state === 'quota_exceeded' ? 'warn-text' : 'muted'}>
            {t(`export.state.${e.state}` as MessageKey)}
            {exportActive(e) && e.total > 0 ? <Ltr>{` ${percent(e.committed / e.total, locale)}`}</Ltr> : null}
          </span>
          {e.state === 'completed' && e.checked_by && <span className="muted">{t('export.verified')}</span>}
          {e.local_removed && <span className="muted">{t('export.localRemoved')}</span>}
          {e.local_kept && <span className="muted">{t(`export.kept.${e.local_kept}` as MessageKey)}</span>}
          {/* In the user's language; the provider's own words stay one hover away. */}
          {e.error && e.state !== 'completed' && (
            <span className="muted" title={e.error.message}>
              {t(exportErrorKey(e.error.code))}
            </span>
          )}
          {/* Each button names its destination (GUI-109). An export waiting
              for a sign-in can be signed in again or cancelled (GUI-102); once
              the account is connected again it goes on by itself. */}
          <span className="section-actions">
            {e.state === 'auth_required' && (
              <button className="btn btn-sm" aria-label={`${t('cloud.reconnect')}: ${e.label}`} onClick={() => void openTool('options', t, { args: { focus: 'cloud', destination: e.destination } })}>
                {t('cloud.reconnect')}
              </button>
            )}
            {(exportActive(e) || e.state === 'auth_required') && (
              <button className="btn btn-sm" aria-label={`${t('common.cancel')}: ${e.label}`} onClick={() => void act(() => cloudApi.cancelExport(d.id, e.seq))}>
                {t('common.cancel')}
              </button>
            )}
            {/* A removed service cannot be sent to again: no Retry (GUI-104). */}
            {(e.state === 'failed' || e.state === 'retrying' || e.state === 'quota_exceeded' || e.state === 'cancelled') && e.error?.code !== 'destination_removed' && (
              <button className="btn btn-sm" aria-label={`${t('export.retry')}: ${e.label}`} onClick={() => void act(() => cloudApi.retryExport(d.id, e.seq))}>
                {t('export.retry')}
              </button>
            )}
          </span>
        </div>
      ))}
    </section>
  )
}

/**
 * The site refused the login this download had, and it waits for another.
 * Given here, it is the download's own; "for the whole site" saves it as the
 * site's login instead, which also wakes every other download from the site
 * waiting for one. Either way it goes again at once, and the password is
 * sent to the Core and never shown or read back.
 */
function LoginBox({ d, t }: { d: DownloadItem; t: T }): JSX.Element {
  const toast = useToast()
  const [user, setUser] = useState('')
  const [pass, setPass] = useState('')
  const [site, setSite] = useState(false)
  const [busy, setBusy] = useState(false)
  const submit = async (): Promise<void> => {
    setBusy(true)
    try {
      if (site) await core.setSiteLogin(d.url, user.trim(), pass)
      else await core.setDownloadLogin(d.id, { username: user.trim(), password: pass })
      setPass('')
    } catch (err) {
      const x = commandError(err, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="subform login-box" role="group" aria-label={t('props.login.title')}>
      <p className="opt-help">{t('props.login.help')}</p>
      <div className="field-pair">
        <Field label={t('props.login.user')} htmlFor="lg-user">
          <input id="lg-user" className="input" autoComplete="off" spellCheck={false} value={user} onChange={(e) => setUser(e.target.value)} />
        </Field>
        <Field label={t('props.login.password')} htmlFor="lg-pass">
          <input id="lg-pass" className="input" type="password" autoComplete="off" value={pass} onChange={(e) => setPass(e.target.value)} />
        </Field>
      </div>
      <label className="check-row">
        <input type="checkbox" checked={site} onChange={(e) => setSite(e.target.checked)} />
        <span>{t('props.login.forSite', { site: host(d.url) })}</span>
      </label>
      <div className="section-actions">
        <button className="btn btn-primary" disabled={busy || !user.trim()} onClick={() => void submit()}>{t('props.login.submit')}</button>
      </div>
    </div>
  )
}

function Graph({ samples }: { samples: number[] }): JSX.Element {
  const w = 480
  const h = 64
  const max = Math.max(1, ...samples)
  const pts = samples.map((v, i) => `${(i / Math.max(1, samples.length - 1)) * w},${h - (v / max) * (h - 4) - 2}`).join(' ')
  return (
    <svg className="graph" viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none" role="img" aria-hidden="true">
      {samples.length > 1 && <polyline points={pts} fill="none" stroke="currentColor" strokeWidth="1.5" vectorEffect="non-scaling-stroke" />}
    </svg>
  )
}

function Transfer({ d, samples, t, locale }: TabProps): JSX.Element {
  const running = isRunning(d)
  const seen = samples.filter((s) => s > 0)
  const avg = seen.length ? seen.reduce((a, b) => a + b, 0) / seen.length : 0
  const peak = seen.length ? Math.max(...seen) : 0
  return (
    <>
      <Rows
        rows={[
          [t('props.speedNow'), running ? <Ltr>{rate(d.speed, locale)}</Ltr> : '—'],
          [t('props.speedAverage'), seen.length ? <Ltr>{speed(avg, locale)}</Ltr> : '—'],
          [t('props.speedPeak'), seen.length ? <Ltr>{speed(peak, locale)}</Ltr> : '—'],
          [t('props.eta'), running && d.eta !== null ? <Ltr>{clock(d.eta)}</Ltr> : '—'],
          [t('props.downloaded'), <Ltr key="d">{bytes(d.done, locale)}</Ltr>],
          [t('props.remaining'), d.total ? <Ltr>{bytes(Math.max(0, d.total - d.done), locale)}</Ltr> : t('props.unknown')],
          [t('props.progress'), d.total ? percent(committedFraction(d) ?? 0, locale) : '—']
        ]}
      />
      <div className="graph-box">
        <Graph samples={samples} />
        <small className="muted">{t('props.graphNote')}</small>
      </div>
    </>
  )
}

function Connections({ d, view, t }: TabProps): JSX.Element {
  const [busy, setBusy] = useState(false)
  const toast = useToast()
  const b = d.boost
  const ceiling = view.settings.max_connections_per_download
  const mode = b?.mode ?? view.settings.acceleration
  const set = async (m: 'automatic' | 'single_connection'): Promise<void> => {
    setBusy(true)
    try {
      await core.setDownloadAcceleration(d.id, m)
      toast(t('props.appliesNextStart'), 'info')
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  return (
    <>
      <Rows
        rows={[
          [t('props.acceleration'), mode === 'single_connection' ? t('options.connections.single') : t('options.connections.automatic')],
          [t('props.activeConnections'), isRunning(d) && b ? String(b.active_connections) : '—'],
          [t('props.maximumAllowed'), mode === 'single_connection' ? '1' : ceiling ? String(ceiling) : t('props.engineCeiling')],
          [t('props.segments'), isRunning(d) && b ? String(b.active_segments) : '—'],
          [t('props.boostState'), b ? t(`props.boost.${b.state}` as MessageKey) : '—']
        ]}
      />
      <p className="opt-help">{t('props.connectionsNote')}</p>
      <fieldset className="radio-group">
        <legend>{t('props.thisDownload')}</legend>
        <label className="check-row">
          <input type="radio" name="accel" disabled={busy} checked={mode !== 'single_connection'} onChange={() => void set('automatic')} />
          <span>{t('options.connections.automatic')}</span>
        </label>
        <label className="check-row">
          <input type="radio" name="accel" disabled={busy} checked={mode === 'single_connection'} onChange={() => void set('single_connection')} />
          <span>{t('options.connections.single')}</span>
        </label>
      </fieldset>
    </>
  )
}

const LINK_STATE: Record<LinkState, MessageKey> = {
  warming: 'props.link.warming',
  healthy: 'props.link.healthy',
  degraded: 'props.link.degraded',
  offline: 'props.link.offline',
  recovering: 'props.link.recovering',
  excluded: 'props.link.excluded'
}

/**
 * Which adapters this download may use. Automatic uses every allowed adapter
 * and lets new ones join; a pin keeps it on one. "Never use" wins over both.
 * A running download follows within one adapter check.
 */
function AdapterPolicy({ d, details, view, t }: TabProps): JSX.Element {
  const toast = useToast()
  const saved: CoreInterfacePolicy = details?.interface_policy ?? { allowed: [], exclude_metered: false }
  const savedPin = saved.pinned ?? null
  const savedExcluded = (saved.excluded ?? []).join(',')
  const [pinned, setPinned] = useState<number | null>(savedPin)
  const [excluded, setExcluded] = useState<number[]>(saved.excluded ?? [])
  const [busy, setBusy] = useState(false)
  useEffect(() => {
    setPinned(savedPin)
    setExcluded(savedExcluded ? savedExcluded.split(',').map(Number) : [])
  }, [savedPin, savedExcluded])
  // Connected Wi-Fi, Ethernet and cellular adapters, and a connected VPN (named
  // as one: chosen here, by hand, never bonded by default); any other only
  // while this download's saved pin or exclusion names it.
  const adapters = selectableAdapters(view.interfaces, (i) => i.id === pinned || excluded.includes(i.id) || isVpnAdapter(i))
  const changed = pinned !== savedPin || excluded.join(',') !== savedExcluded
  const apply = async (): Promise<void> => {
    setBusy(true)
    try {
      await core.setDownloadInterfaces(d.id, {
        allowed: pinned === null ? saved.allowed : [],
        exclude_metered: saved.exclude_metered,
        excluded,
        pinned
      })
      toast(t('props.adapters.saved'), 'ok')
    } catch (e) {
      const { text, detail } = commandError(e, t)
      toast(text, 'warn', undefined, detail)
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="adapter-policy">
      <label htmlFor="pa-mode"><strong>{t('props.adapters.title')}</strong></label>
      <p className="opt-help">{t('props.adapters.help')}</p>
      <select
        id="pa-mode"
        className="input"
        value={pinned === null ? 'auto' : String(pinned)}
        disabled={busy}
        onChange={(e) => setPinned(e.target.value === 'auto' ? null : Number(e.target.value))}
      >
        <option value="auto">{t('props.adapters.auto')}</option>
        {adapters
          .filter((i) => !excluded.includes(i.id))
          .map((i) => (
            <option key={i.id} value={String(i.id)}>
              {t('props.adapters.pinTo', { name: i.name })}
            </option>
          ))}
      </select>
      <fieldset className="radio-group">
        <legend>{t('props.adapters.never')}</legend>
        {adapters.map((i) => (
          <label key={i.id} className="check-row">
            <input
              type="checkbox"
              checked={excluded.includes(i.id)}
              disabled={busy || i.id === pinned}
              onChange={(e) => setExcluded(e.target.checked ? [...excluded, i.id] : excluded.filter((x) => x !== i.id))}
            />
            <bdi>{i.name}</bdi>
            {!isSelectableAdapter(i) && <span className="muted"> · {t(adapterKindKey(i))}</span>}
            {i.metered === 'likely_metered' && <span className="muted"> · {t('netx.metered.likely')}</span>}
          </label>
        ))}
      </fieldset>
      <div className="section-actions">
        <button className="btn" disabled={busy || !changed} onClick={() => void apply()}>{t('common.apply')}</button>
      </div>
    </div>
  )
}

function NetworkTab(p: TabProps): JSX.Element {
  const { d, details, t, locale } = p
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  const live = isRunning(d) && d.sources.length > 0
  const rows = live
    ? d.sources.map((s) => ({ id: s.interfaceId, name: s.name, speed: s.speed, bytes: s.bytes, conns: s.connections, ip: s.localIp, state: s.state, target: s.target, errors: s.errors, failovers: s.failovers, rejoins: s.rejoins }))
    : (details?.per_interface ?? []).map((c) => ({
        id: c.interface_id,
        name: c.interface_name,
        speed: 0,
        bytes: c.bytes,
        conns: 0,
        ip: null as string | null,
        state: undefined as LinkState | undefined,
        target: undefined as number | undefined,
        errors: undefined as number | undefined,
        failovers: undefined as number | undefined,
        rejoins: undefined as number | undefined
      }))
  return (
    <>
      {d.meteredAvailable && (
        <div className="notice">
          <AlertTriangle size={ICON.inline} aria-hidden="true" />
          <span>{t('props.meteredPrompt')}</span>
          <button
            className="btn btn-sm"
            disabled={busy}
            onClick={() => {
              setBusy(true)
              void core
                .setDownloadMetered(d.id, true)
                .catch((e) => {
                  const { text, detail } = commandError(e, t)
                  toast(text, 'warn', undefined, detail)
                })
                .finally(() => setBusy(false))
            }}
          >
            {t('props.meteredUse')}
          </button>
        </div>
      )}
      {rows.length === 0 ? (
        <p className="muted">{isRunning(d) ? t('props.networkWaiting') : t('props.networkNone')}</p>
      ) : (
        <div className="list-table net" role="table" aria-label={t('props.tab.network')}>
          <div className="lt-row lt-head" role="row">
            <span role="columnheader">{t('props.network')}</span>
            <span role="columnheader">{t('netx.col.state')}</span>
            <span role="columnheader">{t('props.throughput')}</span>
            <span role="columnheader">{t('props.transferred')}</span>
            <span role="columnheader">{t('props.connectionsShort')}</span>
            <span role="columnheader">{t('props.link.errors')}</span>
            <span role="columnheader">{t('props.link.failovers')}</span>
          </div>
          {rows.map((r) => (
            <div key={r.id} className="lt-row" role="row" title={r.ip ?? undefined}>
              <span role="cell" className="lt-name">
                <bdi>{r.name}</bdi>
                {r.ip && <span className="muted" dir="ltr"> {r.ip}</span>}
              </span>
              <span role="cell">{live && r.state ? t(LINK_STATE[r.state]) : '—'}</span>
              <span role="cell" className="num" dir="ltr">{live ? speed(r.speed, locale) || '—' : '—'}</span>
              <span role="cell" className="num" dir="ltr">{bytes(r.bytes, locale)}</span>
              <span role="cell" className="num" dir="ltr">{live ? (r.target !== undefined ? `${r.conns} / ${r.target}` : r.conns) : '—'}</span>
              <span role="cell" className="num">{live && r.errors !== undefined ? r.errors : '—'}</span>
              <span role="cell" className="num" dir="ltr">{live && r.failovers !== undefined ? `${r.failovers} / ${r.rejoins ?? 0}` : '—'}</span>
            </div>
          ))}
        </div>
      )}
      {details?.multi_link_reason && !details.multi_link_active && <Note text={details.multi_link_reason} t={t} />}
      <AdapterPolicy {...p} />
    </>
  )
}

/** How a media download's file was made, in words: "MP4, copied from TS without re-encoding". */
function mediaOutputText(o: MediaOutput, t: TabProps['t']): string {
  const up = (s: string): string => s.toUpperCase()
  const key = ({ kept: 'props.mediaKept', remuxed: 'props.mediaRemuxed', muxed: 'props.mediaMuxed', encoded: 'props.mediaEncoded' } as const)[o.operation]
  return t(key, { container: up(o.container), source: o.source.split('+').map(up).join(' + ') })
}

const CAPTURE_END: Record<CaptureEnd, MessageKey> = {
  ended: 'props.captureEnd.ended',
  stopped: 'props.captureEnd.stopped',
  stalled: 'props.captureEnd.stalled',
  limit_reached: 'props.captureEnd.limitReached',
  failed: 'props.captureEnd.failed'
}

/** What a live capture kept, what it missed and why it ended, in words: never a claim of more. */
function captureText(c: CoreCaptureSummary, t: TabProps['t'], locale: string): string {
  const parts = [t('props.captureKept', { time: duration(c.captured_secs, t, locale) })]
  if (c.missed_segments) parts.push(t('props.captureMissed', { count: c.missed_segments }))
  if (c.missed_secs) parts.push(t('props.captureMissedTime', { time: duration(c.missed_secs, t, locale) }))
  if (c.failed_segments) parts.push(t('props.captureFailed', { count: c.failed_segments }))
  if (c.resumes) parts.push(t('props.captureResumed', { count: c.resumes }))
  parts.push(c.end ? t(CAPTURE_END[c.end]) : t('props.captureOngoing'))
  return parts.join(' · ')
}

/** What VoltGet checked in a finished media file, in words: "H.264 · AAC · 1080p · 3:32 · en". */
function mediaCheckedText(v: NonNullable<MediaOutput['verified']>, locale: string): string {
  const secs = Math.round(v.duration_ms / 1000)
  const time = `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, '0')}`
  return [v.video_codec, v.audio_codec, v.height ? `${v.height}p` : null, time, v.audio_language, v.mp3_frames ? `${v.mp3_frames.toLocaleString(locale)} MP3 frames` : null]
    .filter(Boolean)
    .join(' · ')
}

function Source({ d, details, t, locale }: TabProps): JSX.Element {
  // A live stream's capture: what it kept, whatever the protocol's other facts.
  const capture = d.capture ? ([[t('props.capture'), captureText(d.capture, t, locale)]] as [string, ReactNode][]) : []
  // How a media download's file was made and what was checked in it: for
  // media downloads above all, whatever their protocol.
  const out = details?.media_output
  const media: [string, ReactNode][] = out
    ? [
        [
          t('props.mediaOutput'),
          <span key="m">
            {mediaOutputText(out, t)}
            {out.verified && (
              <>
                <br />
                {t('props.mediaVerified', { details: mediaCheckedText(out.verified, locale) })}
              </>
            )}
          </span>
        ],
        ...(out.subtitles && out.subtitles.length ? ([[t('props.mediaSubtitles'), <Ltr key="s">{out.subtitles.join(', ')}</Ltr>]] as [string, ReactNode][]) : [])
      ]
    : []
  // Final URL, content type and validator are HTTP facts.
  if (!hasCapability(d, 'httpDetails')) return <Rows rows={[[t('props.url'), <Ltr key="u">{d.url}</Ltr>], ...media, ...capture]} />
  return (
    <Rows
      rows={[
        [t('props.url'), <Ltr key="u">{d.url}</Ltr>],
        [t('props.finalUrl'), details?.final_url ? <Ltr>{details.final_url}</Ltr> : t('props.unknown')],
        [t('props.contentType'), details?.content_type ? <Ltr>{details.content_type}</Ltr> : t('props.unknown')],
        [t('props.validator'), details?.validator ? <Ltr>{details.validator}</Ltr> : t('props.unknown')],
        [t('props.sha256'), details?.sha256 ? <Ltr><span className="mono">{details.sha256}</span></Ltr> : '—'],
        [t('props.resumedBytes'), details?.resumed_bytes ? <Ltr>{String(details.resumed_bytes)}</Ltr> : '—'],
        ...media,
        ...capture,
        ...(details?.segmentation_note ? ([[t('props.segmentation'), coreNote(details.segmentation_note, t).text]] as [string, ReactNode][]) : [])
      ]}
    />
  )
}

/**
 * Which files of a torrent to download, changed here as well as when it was
 * added. Unticking one stops it arriving; what is already on disk stays,
 * because removing a tick is not asking for data to be deleted.
 */
const PIECE_MODES: readonly PieceMode[] = ['rarest', 'sequential', 'first_last']
const PIECE_MODE_LABEL: Readonly<Record<PieceMode, MessageKey>> = {
  rarest: 'torrent.order.rarest',
  sequential: 'torrent.order.sequential',
  first_last: 'torrent.order.firstLast'
}
/** The priorities a chosen file can have (an unticked file is `skip`). */
const FILE_PRIORITIES: readonly FilePriority[] = ['low', 'normal', 'high', 'max']
const FILE_PRIORITY_LABEL: Readonly<Record<FilePriority, MessageKey>> = {
  skip: 'torrent.priority.normal',
  low: 'torrent.priority.low',
  normal: 'torrent.priority.normal',
  high: 'torrent.priority.high',
  max: 'torrent.priority.max'
}

function Files({ d, details, t, locale, reload }: TabProps): JSX.Element {
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  // A native torrent's file list is the engine's and can be changed at any
  // time. A debrid torrent's was chosen once and sent to the provider, which
  // has already fetched exactly that; the list is shown, not edited.
  //
  // A debrid torrent has *both* records — it is still a torrent, so it has a
  // torrent job — and the torrent one is empty, because no swarm was ever
  // asked. Whichever list has entries is the list: `??` would take the empty
  // one and leave a finished download saying its files have not arrived.
  const fromTorrent = details?.torrent?.files ?? []
  const files = fromTorrent.length ? fromTorrent : details?.debrid?.files ?? []
  const editable = !details?.debrid?.used
  if (!files.length) return <p className="opt-help">{t('torrent.noFilesYet')}</p>

  const act = async (call: () => Promise<void>): Promise<void> => {
    setBusy(true)
    try {
      await call()
      reload?.()
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  const set = async (index: number, on: boolean): Promise<void> => {
    const next = files.filter((f) => (f.index === index ? on : f.selected)).map((f) => f.index)
    if (!next.length) {
      toast(t('torrent.keepOne'), 'warn')
      return
    }
    await act(() => torrentApi.setFiles(d.id, next))
  }
  // One priority per file shown, in this order; an unticked file is skipped.
  const prioritise = (index: number, p: FilePriority): Promise<void> =>
    act(() => torrentApi.setFilePriorities(d.id, files.map((f) => (f.index === index ? p : f.selected ? f.priority ?? 'normal' : 'skip'))))
  // Only a native torrent's order and priorities can change (not a debrid one's).
  const native = fromTorrent.length > 0 && editable
  const mode = details?.torrent?.piece_mode ?? 'rarest'

  return (
    <>
      {native && (
        <div className="section-actions start">
          <MoveData d={d} t={t} reload={reload} />
        </div>
      )}
      {native && (
        <Field label={t('torrent.order')} htmlFor="tor-order" help={t('torrent.orderHelp')}>
          <select
            id="tor-order"
            className="input"
            value={mode}
            disabled={busy}
            onChange={(e) => void act(() => torrentApi.setPieceMode(d.id, e.target.value as PieceMode))}
          >
            {PIECE_MODES.map((m) => (
              <option key={m} value={m}>
                {t(PIECE_MODE_LABEL[m])}
              </option>
            ))}
          </select>
        </Field>
      )}
      {native && <Verification d={d} t={t} />}
    <div className="list-table files" role="table" aria-label={t('torrent.files')}>
      {files.map((f) => (
        <div key={f.index} className="lt-row" role="row">
          <label className="tor-file" role="cell">
            <input
              type="checkbox"
              checked={f.selected}
              disabled={busy || !editable}
              onChange={(e) => void set(f.index, e.target.checked)}
              aria-label={f.path}
            />
            {native ? <RenameFile d={d} file={f} t={t} onDone={() => reload?.()} /> : <span className="truncate" dir="ltr" title={f.path}>{f.path}</span>}
          </label>
          {native && (
            <span role="cell">
              {f.selected && (
                <select
                  className="input narrow"
                  value={f.priority && f.priority !== 'skip' ? f.priority : 'normal'}
                  disabled={busy}
                  aria-label={t('torrent.priorityOf', { file: f.path })}
                  onChange={(e) => void prioritise(f.index, e.target.value as FilePriority)}
                >
                  {FILE_PRIORITIES.map((p) => (
                    <option key={p} value={p}>
                      {t(FILE_PRIORITY_LABEL[p])}
                    </option>
                  ))}
                </select>
              )}
            </span>
          )}
          <span className="num muted" role="cell">{percent(f.length ? f.downloaded_bytes / f.length : 0, locale)}</span>
          <span className="num muted" role="cell">{bytes(f.length, locale)}</span>
        </div>
      ))}
    </div>
    </>
  )
}

/** Who this torrent is talking to, and what it has given back. */
function Peers({ d, details, t, locale }: TabProps): JSX.Element {
  const live = d.torrent
  // The live figure first: progress events carry it every tick, while the
  // details are a snapshot and used to freeze the count until the state changed.
  const uploaded = live?.uploaded_bytes ?? details?.torrent?.uploaded_bytes ?? 0
  return (
    <>
      <Rows
        rows={[
          [t('props.tab.peers'), live ? t('torrent.peerCount', { connected: live.peers_connected, known: live.peers_known }) : '—'],
          [t('torrent.uploaded'), bytes(uploaded, locale)],
          [t('torrent.ratio'), <Ltr key="r">{ratio(shareRatio(d), locale)}</Ltr>],
          [t('column.speed'), live && live.upload_bps > 0 ? <Ltr>{rate(live.upload_bps, locale)}</Ltr> : '—'],
          [t('torrent.seeded'), live?.seeded_secs ? <Ltr key="s">{clock(live.seeded_secs)}</Ltr> : '—'],
          [
            t('torrent.uploadLimit'),
            <span key="u" className="field-inline">
              <SpeedLimitSelect
                value={d.uploadLimitBps ?? null}
                noneLabel={t('torrent.uploadFollowsGlobal')}
                onChange={(v) => void torrentApi.setUploadLimit(d.id, v).catch(() => undefined)}
              />
            </span>
          ]
        ]}
      />
      {details?.torrent && !details.debrid?.used && <PeerLimits d={d} details={details} t={t} />}
      <PeerList d={d} t={t} locale={locale} />
    </>
  )
}

/** A peer, with the rates this window worked out between two readings. */
interface PeerRow extends CoreTorrentPeer {
  down_bps: number | null
  up_bps: number | null
}

/** How a peer is reached, said plainly. */
const PEER_CONNECTION: Readonly<Record<string, MessageKey>> = {
  tcp: 'props.peers.tcp',
  utp: 'props.peers.utp',
  // A web seed (BEP 19): the torrent's data over HTTP(S).
  web: 'props.peers.web',
  socks: 'props.peers.socks'
}

/** How a peer was found, in words; the protocols (DHT, PEX, LSD) keep their names. */
const PEER_SOURCE_WORDS: Readonly<Partial<Record<PeerSource, MessageKey>>> = {
  tracker: 'props.peers.source.tracker',
  resume: 'props.peers.source.resume'
}

/**
 * Everything the engine says about a peer beyond its numbers, in one line:
 * whether it has it all, encryption, who connected to whom, whether it has
 * gone quiet, how it was found, and — when the torrent uses more than one —
 * the adapter.
 */
export function peerDetail(p: CoreTorrentPeer, t: T, locale: string, showAdapter: boolean): string {
  const parts: string[] = []
  if (p.seed) parts.push(t('props.peers.detail.seed'))
  if (p.encrypted) parts.push(t('props.peers.detail.encrypted'))
  if (p.incoming !== undefined) parts.push(t(p.incoming ? 'props.peers.detail.incoming' : 'props.peers.detail.outgoing'))
  if (p.snubbed) parts.push(t('props.peers.detail.snubbed'))
  const via = (p.found_via ?? []).map((s) => {
    const words = PEER_SOURCE_WORDS[s]
    return words ? t(words) : s.toUpperCase()
  })
  if (via.length) parts.push(t('props.peers.detail.foundVia', { sources: new Intl.ListFormat(locale, { type: 'conjunction' }).format(via) }))
  if (showAdapter && p.adapter) parts.push(t('props.peers.detail.adapter', { adapter: p.adapter }))
  return parts.join(' · ')
}

/**
 * The peers a running torrent is connected to, read every two seconds while
 * this tab is open. The engine counts what each peer sent and received; the
 * rates are this window's own observation, the difference between two
 * readings, and the note under the list says so.
 */
export function PeerList({ d, t, locale }: Pick<TabProps, 'd' | 't' | 'locale'>): JSX.Element {
  const active = isRunning(d) || statusOf(d) === 'seeding'
  const [peers, setPeers] = useState<PeerRow[] | null>(null)
  const last = useRef(new Map<string, { down: number; up: number; at: number }>())
  useEffect(() => {
    last.current = new Map()
    if (!active) {
      setPeers(null)
      return
    }
    let open = true
    const read = (): void => {
      void torrentApi
        .peers(d.id)
        .then((list) => {
          if (!open) return
          const now = Date.now()
          const seen = new Map<string, { down: number; up: number; at: number }>()
          const rows = list.map((p): PeerRow => {
            const before = last.current.get(p.address)
            const secs = before ? (now - before.at) / 1000 : 0
            seen.set(p.address, { down: p.downloaded_bytes, up: p.uploaded_bytes, at: now })
            return {
              ...p,
              down_bps: before && secs > 0 ? Math.max(0, (p.downloaded_bytes - before.down) / secs) : null,
              up_bps: before && secs > 0 ? Math.max(0, (p.uploaded_bytes - before.up) / secs) : null
            }
          })
          last.current = seen
          rows.sort((a, b) => (b.down_bps ?? 0) - (a.down_bps ?? 0) || b.downloaded_bytes - a.downloaded_bytes || a.address.localeCompare(b.address))
          setPeers(rows)
        })
        .catch(() => open && setPeers([]))
    }
    const stop = pollWhileShown(read, 2000)
    return () => {
      open = false
      stop()
    }
  }, [d.id, active])

  if (!active) return <p className="opt-help">{t('props.peers.notRunning')}</p>
  if (peers === null) return <p className="muted">{t('table.loading')}</p>
  if (peers.length === 0) return <p className="opt-help">{t('props.peers.none')}</p>
  const rateOf = (v: number | null): string => (v === null ? '—' : speed(v, locale) || '—')
  // The adapter is worth naming only when the peers are spread over more than one.
  const showAdapter = new Set(peers.map((p) => p.adapter).filter(Boolean)).size > 1
  return (
    <>
      <div className="list-table peers" role="table" aria-label={t('props.tab.peers')}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('props.peers.address')}</span>
          <span role="columnheader">{t('props.peers.client')}</span>
          <span role="columnheader">{t('props.peers.connection')}</span>
          <span role="columnheader">{t('props.peers.has')}</span>
          <span role="columnheader">{t('props.peers.down')}</span>
          <span role="columnheader">{t('props.peers.up')}</span>
          <span role="columnheader">{t('props.peers.received')}</span>
          <span role="columnheader">{t('props.peers.sent')}</span>
        </div>
        {peers.map((p) => {
          const detail = peerDetail(p, t, locale, showAdapter)
          return (
          <div key={p.address} className="lt-row" role="row">
            <span role="cell" className="lt-name mono truncate" dir="ltr" title={detail ? `${p.address}\n${detail}` : p.address}>
              {p.address}
              {detail && <span className="sr-only"> — {detail}</span>}
            </span>
            <span role="cell" className="truncate" title={p.client ?? undefined}><bdi>{p.client ?? '—'}</bdi></span>
            <span role="cell">{p.connection && PEER_CONNECTION[p.connection] ? t(PEER_CONNECTION[p.connection]) : '—'}</span>
            <span role="cell" className="num" dir="ltr">{p.progress_ppm === undefined ? '—' : percent(p.progress_ppm / 1_000_000, locale)}</span>
            <span role="cell" className="num" dir="ltr">{rateOf(p.down_bps)}</span>
            <span role="cell" className="num" dir="ltr">{rateOf(p.up_bps)}</span>
            <span role="cell" className="num" dir="ltr">{bytes(p.downloaded_bytes, locale)}</span>
            <span role="cell" className="num" dir="ltr">{bytes(p.uploaded_bytes, locale)}</span>
          </div>
          )
        })}
      </div>
      <p className="opt-help">{t('props.peers.observed')}</p>
    </>
  )
}

/**
 * What the account did, and where it got to.
 *
 * Restrained on purpose: a provider's dashboard belongs on its own website.
 * What belongs here is what explains this download — which service, which
 * site, whether it had to be fetched, and the id to quote if something needs
 * chasing up. Never a generated link: those are signed, they expire, and the
 * Core does not keep one to show.
 */
function Debrid({ details, t }: TabProps): JSX.Element {
  const db = details?.debrid
  if (!db) return <p className="opt-help">{t('props.unknown')}</p>
  const rows: [string, ReactNode][] = [
    [t('options.debrid.service'), t('options.debrid.realDebrid')],
    [t('props.debrid.state'), t(DEBRID_PHASE[db.phase])]
  ]
  if (db.host) rows.push([t('props.host'), <Ltr key="h">{db.host}</Ltr>])
  if (db.remote_id) rows.push([t('props.debrid.task'), <Ltr key="r"><span className="mono">{db.remote_id}</span></Ltr>])
  if (db.files?.length) rows.push([t('props.debrid.availability'), t(db.cached ? 'props.debrid.cachedYes' : 'props.debrid.cachedNo')])
  if (db.note) rows.push([t('props.debrid.note'), t(DEBRID_NOTE[db.note])])
  return <Rows rows={rows} />
}

/** The Core's phases, said plainly. Never the provider's own status string. */
const DEBRID_PHASE: Readonly<Record<DebridPhase, MessageKey>> = {
  submitting: 'debrid.phase.submitting',
  fetching_metadata: 'debrid.phase.fetchingMetadata',
  preparing_remotely: 'debrid.phase.preparing',
  resolving: 'debrid.phase.resolving',
  downloading: 'debrid.phase.downloading',
  complete: 'debrid.phase.complete'
}

const DEBRID_NOTE: Readonly<Record<DebridNote, MessageKey>> = {
  host_not_supported: 'debrid.note.hostNotSupported',
  resolution_failed: 'debrid.note.resolutionFailed',
  link_renewed: 'debrid.note.linkRenewed',
  account_needs_attention: 'debrid.note.accountNeedsAttention'
}

/**
 * What this download holds and what became of extracting it.
 *
 * The one place a password is asked for, and it is asked for here rather
 * than in a dialog over the list because it belongs to one download. What is
 * typed goes straight to the Core for one attempt; this window keeps it in a
 * field it clears, and nothing anywhere stores it.
 */
function Archive({ d, details, t, locale }: TabProps): JSX.Element {
  const toast = useToast()
  const a = details?.archive ?? null
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  if (!a) return <p className="opt-help">{t('props.unknown')}</p>

  const state = STATUS[statusOf(d)]
  const running = a.state === 'extracting' || a.state === 'inspecting' || a.state === 'cancelling'
  const needsPassword = a.state === 'waiting_for_password'

  const act = (work: () => Promise<void>) => {
    setBusy(true)
    void work()
      .then(() => setPassword(''))
      .catch((err) => {
        const x = commandError(err, t)
        toast(x.text, 'warn', undefined, x.detail)
      })
      .finally(() => setBusy(false))
  }

  const rows: [string, ReactNode][] = [
    [t('props.status'), t(state.label)],
    [t('archive.found'), a.tasks.length > 1 ? t('archive.foundMany', { count: a.tasks.length }) : a.tasks[0]?.format ?? '—']
  ]
  if (a.tasks.length === 1 && a.tasks[0]) {
    const one = a.tasks[0]
    rows.push([t('archive.name'), <Ltr key="n">{one.name}</Ltr>])
    if (one.volumes > 1) rows.push([t('archive.volumes'), <Ltr key="v">{one.volumes.toLocaleString(locale)}</Ltr>])
    if (one.total_bytes) rows.push([t('archive.expands'), bytes(one.total_bytes, locale)])
    if (one.encrypted) rows.push([t('archive.protected'), t('props.resumeYes')])
  }
  if (running) rows.push([t('archive.progress'), percent((a.permille ?? 0) / 1000, locale)])
  if (a.output_dir) rows.push([t('archive.output'), <Ltr key="o"><span className="path">{a.output_dir}</span></Ltr>])
  if (a.fault) rows.push([t('inspector.details'), <span key="f" className="warn-text">{archiveFault(a.fault, t, locale)}</span>])

  return (
    <>
      <Rows rows={rows} />
      {a.tasks.length > 1 && (
        <ul className="tracker-list">
          {a.tasks.map((task, i) => (
            <li key={task.name} dir="ltr" className="truncate" title={task.name}>
              {task.done ? '\u2713 ' : i === a.current ? '\u2022 ' : '\u00a0\u00a0'}
              {task.name}
            </li>
          ))}
        </ul>
      )}
      {needsPassword && (
        <div className="field">
          <label className="field-label" htmlFor="archive-password">{t('archive.password')}</label>
          <div className="field-control">
            <input
              id="archive-password"
              className="input"
              type="password"
              dir="ltr"
              autoComplete="off"
              value={password}
              disabled={busy}
              onChange={(e) => setPassword(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && password) act(() => archiveApi.extract(d.id, password))
              }}
            />
            <div className="field-help">{t('archive.passwordHelp')}</div>
          </div>
        </div>
      )}
      <div className="section-actions">
        {running ? (
          <button className="btn" disabled={busy} onClick={() => act(() => archiveApi.cancel(d.id))}>
            {t('menu.stopExtract')}
          </button>
        ) : (
          <button
            className="btn btn-primary"
            disabled={busy || a.state === 'complete' || (needsPassword && !password)}
            onClick={() => act(() => archiveApi.extract(d.id, needsPassword ? password : undefined))}
          >
            {t(a.state === 'pending' ? 'menu.extract' : 'archive.tryAgain')}
          </button>
        )}
        {a.output_dir && (
          <button className="btn" onClick={() => void revealDownload(d.id)}>
            <Glyph icon={ACTION_ICON.openFolder} size={ICON.inline} /> {t('menu.openFolder')}
          </button>
        )}
      </div>
    </>
  )
}

/** What a fault says, in the reader's language and with its own numbers. */
export function archiveFault(f: CoreArchiveFault, t: T, locale: string): string {
  const key = ARCHIVE_FAULT[f.code] ?? ARCHIVE_FAULT.unknown
  switch (f.code) {
    case 'missing_volume':
      return t(key, { name: f.detail ?? '' })
    case 'unsafe_entry':
      return t(key)
    case 'too_large':
      return t(key, { size: bytes(f.value ?? 0, locale), limit: bytes(f.limit ?? 0, locale) })
    case 'not_enough_space':
      return t(key, { size: bytes(f.value ?? 0, locale), free: bytes(f.limit ?? 0, locale) })
    case 'too_many_entries':
      return t(key, { count: (f.value ?? 0).toLocaleString(locale), limit: (f.limit ?? 0).toLocaleString(locale) })
    case 'suspicious':
      return t(key, { ratio: (f.value ?? 0).toLocaleString(locale) })
    default:
      return t(key)
  }
}

/**
 * Every fault has a sentence of its own. A code rather than the engine's
 * words, so what the user reads is in their language and says what to do
 * about it rather than what 7-Zip printed.
 */
const ARCHIVE_FAULT: Readonly<Record<ArchiveFaultCode, MessageKey>> = {
  unavailable: 'archive.fault.unavailable',
  not_an_archive: 'archive.fault.notAnArchive',
  corrupt: 'archive.fault.corrupt',
  password_required: 'archive.fault.passwordRequired',
  wrong_password: 'archive.fault.wrongPassword',
  missing_volume: 'archive.fault.missingVolume',
  unsafe_entry: 'archive.fault.unsafeEntry',
  too_large: 'archive.fault.tooLarge',
  too_many_entries: 'archive.fault.tooManyEntries',
  suspicious: 'archive.fault.suspicious',
  not_enough_space: 'archive.fault.notEnoughSpace',
  access_denied: 'archive.fault.accessDenied',
  output_conflict: 'archive.fault.outputConflict',
  interrupted: 'archive.fault.interrupted',
  unknown: 'archive.fault.unknown'
}

/** Declared so a state added to the Core cannot be forgotten here. */
export const ARCHIVE_STATES: readonly ArchiveState[] = [
  'pending',
  'inspecting',
  'waiting_for_password',
  'extracting',
  'cancelling',
  'complete',
  'failed',
  'cancelled',
  'interrupted'
]

/**
 * A tracker's address with any secret it carries — a passkey: a long run of
 * letters and digits in its path or query — shown as •••, so a screenshot of
 * this tab gives nothing away. Host names are left alone.
 */
export function maskTracker(url: string): string {
  return url.replace(/([/=])([A-Za-z0-9]{16,})(?=[/?&#]|$)/g, '$1•••')
}

/** How one tracker last answered, in the reader's language; its own words as given. */
function TrackerAnswer({ s, t }: { s: CoreTorrentTracker; t: T }): JSX.Element {
  switch (s.state) {
    case 'working':
      return (
        <small>
          {' '}
          {t('torrent.tracker.working')}
          {s.seeds != null && s.peers != null ? ` · ${t('torrent.tracker.counts', { seeds: s.seeds, peers: s.peers })}` : ''}
        </small>
      )
    case 'contacting':
      return <small> {t('torrent.tracker.contacting')}</small>
    case 'failing':
      return (
        <small>
          {' '}
          {t('torrent.tracker.failing')}
          {s.message ? <span dir="auto">{` · ${s.message}`}</span> : null}
        </small>
      )
    default:
      return <small className="muted"> {t('torrent.tracker.notContacted')}</small>
  }
}

/** Where this torrent looks for peers, and what identifies it. */
function Trackers({ d, details, t, locale, reload }: TabProps): JSX.Element {
  const toast = useToast()
  const tor = details?.torrent
  const trackers = tor?.trackers ?? []
  const proxied = tor?.proxied === true
  // Only a native torrent's trackers can change (a debrid one never asks any).
  const native = !!tor && !details?.debrid?.used
  // The list being edited, one address per line; `null`: not editing. The
  // Core sends every address masked (a passkey never reaches this window);
  // a hidden line saved unchanged keeps the address it stands for.
  const [draft, setDraft] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const act = async (call: () => Promise<void>, done?: MessageKey): Promise<boolean> => {
    setBusy(true)
    try {
      await call()
      reload?.()
      if (done) toast(t(done), 'info')
      return true
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
      return false
    } finally {
      setBusy(false)
    }
  }
  const save = async (): Promise<void> => {
    const list = (draft ?? '').split(/\r?\n/).map((l) => l.trim()).filter(Boolean)
    if (await act(() => torrentApi.setTrackers(d.id, list))) setDraft(null)
  }
  // Through a SOCKS5 proxy only what the engine sends through it is used:
  // the Core says which (TD-18), never re-derived here; with no answer for a
  // tracker it is shown as not used (fail safe).
  const unused = (_u: string, i: number): boolean => proxied && tor?.trackers_proxyable?.[i] !== true
  // How each answered, read every few seconds while the torrent runs.
  const active = isRunning(d) || statusOf(d) === 'seeding'
  const [live, setLive] = useState<Map<string, CoreTorrentTracker> | null>(null)
  useEffect(() => {
    if (!active || !trackers.length) {
      setLive(null)
      return
    }
    let open = true
    const read = (): void => {
      void torrentApi
        .trackers(d.id)
        .then((list) => open && setLive(new Map(list.map((x) => [x.url, x]))))
        .catch(() => open && setLive(null))
    }
    const stop = pollWhileShown(read, 3000)
    return () => {
      open = false
      stop()
    }
  }, [active, d.id, trackers.length])
  return (
    <>
      <Rows
        rows={[
          [t('torrent.infoHash'), <Ltr key="h"><span className="mono">{tor?.info_hash ?? '—'}</span></Ltr>],
          [t('props.size'), tor ? bytes(tor.total_bytes, locale) : '—'],
          [t('torrent.pieceSize'), tor?.piece_length ? <Ltr>{bytes(tor.piece_length, locale)}</Ltr> : '—']
        ]}
      />
      {native && <ShareActions d={d} t={t} />}
      {trackers.length ? (
        <>
          <p className="opt-help">{t('torrent.trackersNamed')}</p>
          <ul className="tracker-list">
            {trackers.map((u, i) => {
              const answer = live?.get(u)
              return (
                <li key={u} className={unused(u, i) ? 'truncate muted' : 'truncate'} title={maskTracker(u)}>
                  <span dir="ltr">{maskTracker(u)}</span>
                  {unused(u, i) ? <small> {t('torrent.trackerNotProxied')}</small> : answer ? <TrackerAnswer s={answer} t={t} /> : null}
                </li>
              )
            })}
          </ul>
          {!active && <p className="opt-help">{t('torrent.tracker.live')}</p>}
        </>
      ) : (
        <p className="opt-help">{t(proxied ? 'torrent.noTrackersProxied' : 'torrent.noTrackers')}</p>
      )}
      {native && tor?.custom_trackers && draft === null && <p className="opt-help">{t('torrent.trackers.custom')}</p>}
      {native && draft !== null && (
        <Field label={t('torrent.trackers.editLabel')} htmlFor="tor-trackers" help={t('torrent.trackers.editHelp')}>
          <textarea
            id="tor-trackers"
            className="input mono"
            dir="ltr"
            rows={5}
            spellCheck={false}
            value={draft}
            disabled={busy}
            onChange={(e) => setDraft(e.target.value)}
          />
        </Field>
      )}
      {native && (
        <div className="section-actions">
          {draft === null ? (
            <>
              <button className="btn btn-sm" disabled={busy} onClick={() => setDraft(trackers.join('\n'))}>
                {t('torrent.trackers.edit')}
              </button>
              {tor?.custom_trackers && (
                <button className="btn btn-sm" disabled={busy} onClick={() => void act(() => torrentApi.setTrackers(d.id, null))}>
                  {t('torrent.trackers.useOwn')}
                </button>
              )}
              {active && trackers.length > 0 && (
                <button className="btn btn-sm" disabled={busy} onClick={() => void act(() => torrentApi.reannounce(d.id), 'torrent.trackers.announced')}>
                  {t('torrent.trackers.announce')}
                </button>
              )}
            </>
          ) : (
            <>
              <button className="btn btn-sm btn-primary" disabled={busy} onClick={() => void save()}>
                {t('common.save')}
              </button>
              <button className="btn btn-sm" disabled={busy} onClick={() => setDraft(null)}>
                {t('common.cancel')}
              </button>
            </>
          )}
        </div>
      )}
    </>
  )
}

/** A fixed Core note, in the reader's language. */
function Note({ text, t }: { text: string; t: T }): JSX.Element {
  const n = coreNote(text, t)
  return <p className="opt-help" title={n.detail || undefined}>{n.text}</p>
}

interface LogLine {
  /** For ordering. */
  at: number
  /** The Core records no time for it (resumed bytes): no time is shown. */
  untimed?: boolean
  text: string
  detail?: string
}

/**
 * The download's history: what the Core records (added, resumed, completed,
 * the current failure) and the lifecycle events this window has seen since
 * it opened, newest first.
 */
/**
 * Security & Content: what the scan found, whether the file matches the
 * checksum it was given, and an archive in it. The transfer status stays
 * Completed; this is the second, separate question.
 */
function Content(p: TabProps): JSX.Element {
  const { d, details, t } = p
  const checksum = checksumRows(details?.checksum, t)
  const scan = scanView(d.scan)
  return (
    <>
      <section className="panel-section">
        <h3 className="section-title">{t('props.content.security')}</h3>
        {scan ? <ScanLine scan={d.scan} /> : <p className="muted">{t('props.content.notScanned')}</p>}
      </section>
      <section className="panel-section">
        <h3 className="section-title">{t('props.content.integrity')}</h3>
        {checksum.length ? <Rows rows={checksum} /> : <p className="muted">{t('props.content.noChecksum')}</p>}
      </section>
      {d.archive !== null && (
        <section className="panel-section">
          <h3 className="section-title">{t('props.tab.archive')}</h3>
          <Archive {...p} />
        </section>
      )}
    </>
  )
}

/** History: this download's story so far, then what the Vault kept. */
function History(p: TabProps): JSX.Element {
  return (
    <>
      <Log {...p} />
      <HistoryTab d={p.d} details={p.details} t={p.t} locale={p.locale} />
    </>
  )
}

function Log({ d, details, events, t, locale }: TabProps): JSX.Element {
  const lines: LogLine[] = [{ at: d.addedAt, text: t('props.log.added') }]
  if (details?.resumed_bytes) lines.push({ at: d.addedAt, untimed: true, text: t('props.log.resumed', { size: bytes(details.resumed_bytes, locale) }) })
  if (details?.completed_at_unix && !events.some((e) => e.kind === 'completed')) {
    const took = details.transfer_millis ? clock(Math.max(1, Math.round(details.transfer_millis / 1000))) : null
    lines.push({ at: details.completed_at_unix * 1000, text: took ? t('props.log.completedIn', { time: took }) : t('props.log.completed') })
  }
  for (const e of events) {
    if (e.kind === 'state' && e.state) {
      lines.push({ at: e.at, text: t(STATUS[statusOf({ held: false, state: e.state, retrying: false, waiting: null })].label) })
    } else if (e.kind === 'failed' && e.error) {
      const x = downloadError(e.error, t)
      lines.push({ at: e.at, text: x.text, detail: x.detail })
    } else if (e.kind === 'completed') lines.push({ at: e.at, text: t('props.log.completed') })
  }
  if (d.error && d.state === 'failed' && !events.some((e) => e.kind === 'failed')) {
    const x = downloadError(d.error, t)
    lines.push({ at: Date.now(), text: x.text, detail: x.detail })
  }
  // Newest first; at the same moment, what was recorded later comes first.
  const ordered = lines.map((l, i) => ({ l, i })).sort((a, b) => b.l.at - a.l.at || b.i - a.i).map((x) => x.l)
  return (
    <section className="panel-section">
      <h3 className="section-title">{t('props.history.summary')}</h3>
      <ol className="log-list" aria-label={t('props.history.summary')}>
        {ordered.map((l, i) => (
          <li key={i} className="log-line" title={l.detail || undefined}>
            {l.untimed ? <span className="muted num">—</span> : <time className="muted num" dir="ltr" dateTime={new Date(l.at).toISOString()}>{dateTime(l.at, locale)}</time>}
            <span>{l.text}</span>
          </li>
        ))}
      </ol>
      <p className="opt-help">{t('props.log.note')}</p>
    </section>
  )
}

export function PropertiesWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const toast = useToast()
  // What a button here was refused is said, never dropped.
  const failed = (e: unknown): void => {
    const { text, detail } = commandError(e, t)
    toast(text, 'warn', undefined, detail)
  }
  const id = currentWindow().download ?? -1
  const d = view.byId.get(id)
  const store = useStore()
  // A tab asked for by whoever opened the window (Torrent Tools › Trackers):
  // at opening, and again when the open window is asked once more.
  const tabOf = (args: unknown): string | null => {
    const v = (args as { tab?: unknown } | null)?.tab
    return typeof v === 'string' && PROPERTY_TABS.some((x) => x.id === v) ? v : null
  }
  const [tab, setTab] = useState(() => tabOf(currentWindow().args) ?? 'general')
  const [asked, setAsked] = useState<string | null>(() => tabOf(currentWindow().args))
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onWindowArgs((a) => {
      const want = tabOf(a)
      if (!want) return
      setAsked(want)
      setTab(want)
    })
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [])
  const { prefs } = usePrefs()
  const [events, setEvents] = useState<LifecycleEvent[]>([])
  useEffect(() => store?.onLifecycle((e) => void (e.id === id && setEvents((l) => [...l.slice(-199), e]))), [store, id])
  const [details, setDetails] = useState<CoreDetails | null>(null)
  const [samples, setSamples] = useState<number[]>([])
  const latest = useRef(d)
  latest.current = d

  // Re-read the details when the lifecycle changes: final URL, validator and
  // hash are learned by the Core as the download runs.
  const [reads, setReads] = useState(0)
  const reload = useMemo(() => () => setReads((n) => n + 1), [])
  useEffect(() => {
    if (id < 0) return
    void core.details(id).then(setDetails).catch(() => setDetails(null))
  }, [id, d?.state, reads])
  // And every few seconds while it transfers or seeds: files' progress,
  // uploaded totals and the like move without the state changing.
  const moving = !!d && (isRunning(d) || statusOf(d) === 'seeding')
  useEffect(() => {
    if (id < 0 || !moving) return
    // Hidden (with the main window, or minimised): nothing asked (GUI-070).
    return pollWhileShown(() => void core.details(id).then(setDetails).catch(() => undefined), 3000)
  }, [id, moving])

  // One sample a second, two minutes of history: bounded, cheap.
  useEffect(() => {
    const h = window.setInterval(() => {
      const cur = latest.current
      if (cur && isRunning(cur)) setSamples((s) => [...s.slice(-119), cur.speed])
    }, 1000)
    return () => window.clearInterval(h)
  }, [])

  const openGated = useOpenDownload()
  const tabs = useMemo(() => (d ? tabsFor(d, prefs.detailLevel, asked) : []), [d, prefs.detailLevel, asked])
  const current = tabs.find((x) => x.id === tab) ?? tabs[0]
  const body = useMemo(() => (d && current ? current.render({ d, details, view, samples, events, t, locale, reload }) : null), [d, current, details, view, samples, events, t, locale, reload])

  if (!d) {
    return (
      <Frame kind="properties" name="" buttons={<button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>}>
        <p className="muted">{view.ready ? t('props.gone') : t('table.loading')}</p>
      </Frame>
    )
  }
  return (
    <Frame
      kind="properties"
      name={d.name}
      className="properties"
      buttons={
        <>
          <button className="btn" disabled={d.state !== 'completed' || scanView(d.scan)?.canOpen === false} onClick={() => void openGated(d.id, d.name).catch(failed)}>
            <Glyph icon={ACTION_ICON.resume} size={ICON.inline} /> {t('menu.open')}
          </button>
          <button className="btn" onClick={() => void revealDownload(d.id).catch(failed)}>
            <Glyph icon={ACTION_ICON.openFolder} size={ICON.inline} /> {t('menu.openFolder')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      {/* Advanced Settings: the download's specialist controls, under its name. */}
      <div className="props-head">
        <span className="props-head-tile" aria-hidden="true">
          <Glyph icon={ACTION_ICON.advanced} size={ICON.emphasis} />
        </span>
        <div className="props-head-text">
          <h1 className="props-title">{t('progress.advancedSettings')}</h1>
          <bdi className="props-name" title={d.name}>
            {d.name}
          </bdi>
        </div>
        <span className="props-state">{t(STATUS[transferStatusOf(d)].label)}</span>
      </div>
      {d.state === 'completed' && d.scan && scanView(d.scan)?.tone !== 'ok' && (
        <div className="props-security">
          <ScanLine scan={d.scan} />
          <span className="props-security-actions">
            {scanView(d.scan)?.tone === 'error' && (
              <button className="btn btn-sm" onClick={() => void scanApi.openWindowsSecurity().catch(failed)}>{t('scan.openSecurity')}</button>
            )}
            {allows(d, 'rescan') && (
              <button className="btn btn-sm" onClick={() => void scanApi.rescan(d.id).catch(failed)}>{t('scan.scanAgain')}</button>
            )}
          </span>
        </div>
      )}
      <AdviceBanner d={d} advice={details?.advice} t={t} locale={locale} onTab={(id) => {
          setAsked(id)
          setTab(id)
        }} failed={failed} />
      {/* A compact sidebar of the sections, each named with its glyph; the
          section's own heading over its controls. Every tab the download has
          is here, as before: nothing behind a menu. */}
      <div className="props-layout">
        <div
          className="props-nav"
          role="tablist"
          aria-orientation="vertical"
          aria-label={t('props.tabs')}
          onKeyDown={(e) => {
            const i = tabs.findIndex((x) => x.id === current?.id)
            const j = nextIndex(e.key, i, tabs.length, 'vertical')
            if (j === null) return
            e.preventDefault()
            setTab(tabs[j].id)
            e.currentTarget.querySelectorAll<HTMLElement>('[role="tab"]')[j]?.focus()
          }}
        >
          {tabs.map((x) => {
            const icon = SECTION_ICON[x.id as keyof typeof SECTION_ICON]
            return (
              <button
                key={x.id}
                id={`ptab-${x.id}`}
                role="tab"
                aria-selected={x.id === current?.id}
                aria-controls="props-panel"
                tabIndex={x.id === current?.id ? 0 : -1}
                className={'props-nav-item' + (x.id === current?.id ? ' active' : '')}
                onClick={() => setTab(x.id)}
              >
                {icon && <Glyph icon={icon} size={ICON.inline} />}
                <span title={t(x.label)}>{t(x.label)}</span>
              </button>
            )
          })}
        </div>
        <div className="tab-panel props-panel" role="tabpanel" id="props-panel" aria-labelledby={current ? `ptab-${current.id}` : undefined} tabIndex={0}>
          {current && <h2 className="props-panel-title">{t(current.label)}</h2>}
          {body}
        </div>
      </div>
    </Frame>
  )
}
