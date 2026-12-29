// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A download's Progress window, which turns into its completion window.
 *
 * One window per download (`progress-<id>`, or a spare given it — see
 * `windows.rs::Pool`), and a view only: everything it
 * shows is the Core's state for that download, read through this window's
 * own CoreStore, so the main window and this one can never disagree. Its
 * buttons are the same Core commands the main window uses. Closing it closes
 * the view; the download carries on.
 *
 * What it shows is split by capability rather than written for HTTP:
 *
 * * **Common to every transfer** — name, status, progress, transferred and
 *   total, speed, time left, and Pause / Resume / Stop. Stop pauses and
 *   closes the window, keeping what has been downloaded; Cancel, which
 *   deletes it, is the main window's, which asks first (GUI-069).
 * * **Per capability** (`TRANSFER_FACETS`) — a transfer with connections
 *   shows its count, one that can spread over networks shows them. A torrent
 *   phase adds peers, seeds, upload and ratio as facets needing its own
 *   capabilities, without touching this window.
 *
 * Phases, all derived from the Core:
 *
 * * transferring, starting, waiting or paused → progress
 * * completed → "Download complete", in the same window; closed at once if
 *   completion windows are off (the main window's notice covers it then)
 * * cancelled → says so, then closes by itself after `CANCELLED_CLOSE_MS`
 * * failed → the reason, with Retry
 * * removed → closes
 */

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode, type RefObject } from 'react'
import { AlertTriangle, ChevronDown, CircleGauge, Cloud, XCircle } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { bytes, clock, duration, integer, limitSpeed, percent, rate, ratio, speed } from '../i18n/format'
import { useCore, usePrefs, useStore } from '../app/context'
import { commandError, downloadError } from '../app/errors'
import { openTool } from '../app/windows'
import { canPause, canResume } from '../model/commands'
import { hasLimit, isRunning, isSeeding, shareRatio, SPEED_PRESETS } from '../model/downloads'
import { Menu } from '../ui/Menu'
import { SpeedLimitDialog } from '../ui/SpeedLimitDialog'
import { healthShort, healthText, sourceName } from '../model/source'
import { torrentApi } from '../tauri/torrent'
import { torrentTools } from '../tauri/torrentTools'
import { STATUS, statusOf } from '../model/status'
import { committedFraction } from '../model/progress'
import { hasCapability, type Capability } from '../model/transfer'
import type { CoreDetails, CoreSourcePresentation } from '../tauri/contract'
import { closeThisWindow, core, currentWindow, fitThisWindow, revealDownload, subscribeWindowDownload, thisWindowTop } from '../tauri/native'
import { scanApi } from '../tauri/scan'
import { useOpenDownload } from '../app/useOpenDownload'
import { scanView } from '../model/scanView'
import { ScanLine } from './ScanLine'
import type { DownloadItem } from '../tauri/store'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { SegmentedProgress } from '../ui/SegmentedProgress'
import { SourceLabel } from '../ui/SourceLabel'
import { Frame } from './Frame'
import { markPainted } from '../app/trace'
import { ACTION_ICON, FIGURE_ICON, Glyph, ICON, STATUS_ICON } from '../ui/icons'
import { FileKindIcon } from '../ui/FileKindIcon'
import { barValues, DOWN, GraphLegend, HeroFigure, Isolated, participating, ProgressHero, ThroughputGraph, UP, useHidden, useReducedMotion, useSamples, VoltRail, type Flow } from './ProgressTelemetry'
import { CompactHeader, ProgressHeader, useMaximized } from './ProgressChrome'
import { MoreDetails } from './ProgressDetails'
import { totalBytes } from '../model/progress'

/** Segments in the Progress window's range bar: one per slice of the file. */
export const RANGE_SEGMENTS = 120

/** At most this much more window for More Details; past it, the panel scrolls in place. */
export const DETAILS_MAX_PX = 360

/** How often More Details reads a moving transfer's details (its files' progress) again. */
export const DETAILS_REFRESH_MS = 3000

/** How long a cancelled download's window says so before closing. */
export const CANCELLED_CLOSE_MS = 2500

export type Phase = 'progress' | 'seeding' | 'completed' | 'failed' | 'cancelled' | 'gone'

export function phaseOf(d: DownloadItem | undefined): Phase {
  if (!d) return 'gone'
  switch (d.state) {
    case 'completed':
      // A finished torrent still uploading is the same window, seeding — not
      // a completion view with nothing live in it.
      return isSeeding(d) ? 'seeding' : 'completed'
    case 'failed':
      return 'failed'
    case 'cancelled':
      return 'cancelled'
    default:
      return 'progress'
  }
}

// ── protocol facets ────────────────────────────────────────────────────────

export interface FacetProps {
  d: DownloadItem
  t: T
  locale: string
}

export interface TransferFacet {
  id: string
  /** Shown for transfers whose protocol has this capability. */
  needs: Capability
  /** Rows for the Details panel; none when the Core has nothing to say. */
  rows: (p: FacetProps) => [string, string][]
}

/**
 * What a transfer adds by capability. The four figures under the bar are the
 * approved design's and the same for every transfer; what one protocol adds
 * beyond them (a torrent's peers and ratio) goes to the Details panel as
 * rows here, without touching the window.
 */
export const TRANSFER_FACETS: readonly TransferFacet[] = [
  {
    id: 'connections',
    needs: 'connections',
    rows: ({ d, t }) => (isRunning(d) && d.boost ? [[t('progress.connections'), String(d.boost.active_connections)]] : [])
  },
  {
    id: 'networks',
    needs: 'multiLink',
    rows: ({ d, t, locale }) =>
      participating(d, t)
        .filter((s) => s.speed > 0)
        .map((s): [string, string] => [s.name, rate(s.speed, locale)])
  }
]

export const facetsFor = (d: DownloadItem): TransferFacet[] => TRANSFER_FACETS.filter((f) => hasCapability(d, f.needs))

// ── the window ─────────────────────────────────────────────────────────────

/** A size, speed or path: isolated and left to right, whatever the page's direction. */
const Ltr = ({ children }: { children: ReactNode }): JSX.Element => (
  <bdi dir="ltr" className="ltr-value">
    {children}
  </bdi>
)

/**
 * "1.0 GB of 4.0 GB" in the reader's language: the sentence follows the
 * page's direction and only the sizes are kept left to right, so an Arabic
 * "من" between them stays where the translation put it.
 */
function OfTotal({ done, total, t }: { done: string; total: string; t: T }): JSX.Element {
  const parts = t('progress.ofTotal', { done: '\u0001', total: '\u0002' }).split(/([\u0001\u0002])/)
  return (
    <span>
      {parts.map((p, i) => (p === '\u0001' ? <Ltr key={i}>{done}</Ltr> : p === '\u0002' ? <Ltr key={i}>{total}</Ltr> : p))}
    </span>
  )
}

/**
 * The folder a file landed in, on one line, whatever its length.
 *
 * A Windows path is left-to-right even when the window is not, so it is
 * isolated rather than merely tagged: in an Arabic window an unisolated
 * `C:\Users\...` puts its drive letter on the wrong end.
 *
 * What gets dropped is the middle, because the two ends — the drive and
 * the folder the file is actually in — are the parts that say where it
 * went. CSS only ever ellipses the *end* of a line, so the line is split
 * in two rather than measured: the last segment keeps its full width and
 * everything before it takes what is left. The whole path is in the
 * tooltip, and clicking opens the folder.
 */
function FolderLine({ path, label, onOpen }: { path: string; label: string; onOpen: () => void }): JSX.Element {
  const folder = path.replace(/[\\/][^\\/]*$/, '') || path
  const cut = Math.max(folder.lastIndexOf('\\'), folder.lastIndexOf('/'))
  const head = cut > 0 ? folder.slice(0, cut) : folder
  const tail = cut > 0 ? folder.slice(cut) : ''
  return (
    <button type="button" className="pw-path" title={folder} onClick={onOpen} aria-label={`${label}: ${folder}`}>
      <bdi dir="ltr" className="pw-path-text">
        <span className="pw-path-head">{head}</span>
        {tail ? <span className="pw-path-tail">{tail}</span> : null}
      </bdi>
      <Glyph icon={ACTION_ICON.openFolder} size={ICON.inline} />
    </button>
  )
}

/**
 * One of the four figures under the bar: an icon, a quiet label, a plain value.
 *
 * A language whose label does not fit the compact window's slot (German's
 * "Gesamtgeschwindigkeit") has a compact label of its own, a real word
 * rather than a cut one: shown only while the full label would not fit,
 * measured, so a roomier window gets the full one back. The full label is
 * always the tooltip and what a screen reader reads.
 */
function useCompactFit(ref: RefObject<HTMLElement | null>, compact: boolean, overflows: (el: HTMLElement) => boolean, deps: readonly unknown[]): void {
  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    // A language with no shorter wording (German, then Arabic) leaves none behind.
    if (!compact) {
      el.classList.remove('use-short')
      return
    }
    const fit = (): void => {
      // Measured with the full wording in place; the class goes back before
      // the frame is painted.
      el.classList.remove('use-short')
      if (overflows(el)) el.classList.add('use-short')
    }
    fit()
    if (typeof ResizeObserver === 'undefined') return
    // The figure's column follows the window; the text's own box follows
    // whichever wording it holds, so it is not what to watch.
    const ro = new ResizeObserver(fit)
    ro.observe(el.closest('.pw-metric') ?? el)
    return () => ro.disconnect()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [compact, ...deps])
}

// The source line wraps rather than overflows: its state has gone under its name.
const sourceWraps = (el: HTMLElement): boolean => {
  const name = el.querySelector<HTMLElement>('.src-name')
  const state = el.querySelector<HTMLElement>('.src-health')
  return !!name && !!state && state.offsetTop > name.offsetTop + 1
}

/**
 * The Source figure: the same one line as everywhere, and the same compact
 * idea as the labels: a language whose state word would push it onto a
 * second line (German's "Verifiziert") says it with a shorter real word
 * ("Geprüft") while it would not fit. The full word is the tooltip and what
 * a screen reader reads.
 */
/**
 * The download's own speed limit, as a micro-control in the TOTAL SPEED
 * figure: neutral while unlimited, Volt yellow while a limit holds. It opens
 * the main window's Speed Limit choices anchored to it (Unlimited, the
 * presets, Custom… with the same dialog), and adds no height to the window.
 */
/**
 * The download's own limit: always the Core's (`limitBps`), always set
 * through it. The TOTAL SPEED micro-control and the Details row both use
 * this, each with the same Custom… dialog.
 */
function useSpeedLimit(d: DownloadItem, run: (f: () => Promise<unknown>) => void) {
  const { t, locale } = useI18n()
  const [custom, setCustom] = useState(false)
  const limit = d.limitBps
  const set = (bps: number | null): void => run(() => core.setDownloadLimit(d.id, bps !== null && bps > 0 ? bps : null))
  const dialog = custom ? <SpeedLimitDialog title={t('speed.customTitleSelected')} value={limit} onApply={(bps) => set(bps)} onClose={() => setCustom(false)} /> : null
  return { limit, set, value: limit ? limitSpeed(limit, locale) : t('speed.unlimited'), editable: hasLimit(d), openCustom: () => setCustom(true), dialog }
}

function SpeedLimiter({ d, run }: { d: DownloadItem; run: (f: () => Promise<unknown>) => void }): JSX.Element {
  const { t, locale } = useI18n()
  const [menu, setMenu] = useState<DOMRect | null>(null)
  const { limit, set, editable, openCustom, dialog } = useSpeedLimit(d, run)
  // A limit no preset names: Custom… is checked and says what it is.
  const other = limit !== null && !SPEED_PRESETS.includes(limit) ? limit : null
  const label = limit ? t('statusbar.limitValue', { limit: limitSpeed(limit, locale) }) : t('statusbar.limitUnlimited')
  return (
    <>
      <button
        type="button"
        className={'pw-limit' + (limit ? ' is-on' : '')}
        aria-haspopup="menu"
        aria-expanded={menu !== null}
        aria-label={label}
        title={label}
        disabled={!editable}
        onClick={(e) => setMenu(e.currentTarget.getBoundingClientRect())}
      >
        <Glyph icon={CircleGauge} size={16} />
      </button>
      {menu && (
        <Menu
          label={t('menu.speedLimit')}
          at={{ rect: menu, side: 'below' }}
          onClose={() => setMenu(null)}
          items={[
            { id: 'l-none', label: t('speed.unlimited'), checked: limit === null, onSelect: () => set(null) },
            { kind: 'separator' },
            ...SPEED_PRESETS.map((bps) => ({ id: `l-${bps}`, label: limitSpeed(bps, locale), checked: limit === bps, onSelect: () => set(bps) })),
            { kind: 'separator' },
            { id: 'l-custom', label: other ? t('speed.customCurrent', { limit: limitSpeed(other, locale) }) : t('speed.custom'), checked: other !== null, onSelect: openCustom }
          ]}
        />
      )}
      {dialog}
    </>
  )
}

/** Details: the same limit as a row, "Speed Limit · 20 MB/s · Change…". */
function SpeedLimitRow({ d, run }: { d: DownloadItem; run: (f: () => Promise<unknown>) => void }): JSX.Element {
  const { t } = useI18n()
  const { limit, value, editable, openCustom, dialog } = useSpeedLimit(d, run)
  return (
    <div className="pw-row pw-limit-row">
      <dt>{t('menu.speedLimit')}</dt>
      <dd>
        <span className={'pw-limit-value' + (limit ? ' is-on' : '')}>
          <Isolated text={value} />
        </span>
        <button type="button" className="btn btn-sm" disabled={!editable} onClick={openCustom}>
          {t('progress.limitChange')}
        </button>
        {dialog}
      </dd>
    </div>
  )
}

function SourceFigure({ source }: { source: CoreSourcePresentation }): JSX.Element {
  const { t } = useI18n()
  const box = useRef<HTMLSpanElement>(null)
  const full = healthText(source, t)
  const short = healthShort(source, t)
  const compact = !!full && !!short && short !== full
  useCompactFit(box, compact, sourceWraps, [full, short])
  return <SourceLabel ref={box} source={source} short={compact ? short! : undefined} />
}

/**
 * "Volt Boost · 2 networks active", from the Core's telemetry: the networks
 * carrying bytes now, never those merely connected. Volt Boost's state is
 * said when it is not Active, or when no network carries anything.
 */
function boostLine(d: DownloadItem, carrying: number, t: T): string | null {
  const b = d.boost
  if (!b || !isRunning(d)) return null
  const state = b.state === 'active' ? t('progress.boost.active') : b.state === 'standby' ? t('progress.boost.standby') : b.state === 'single_connection' ? t('progress.boost.single') : t('progress.boost.unavailable')
  const parts = [t('progress.voltBoost')]
  if (b.state !== 'active' || carrying === 0) parts.push(state)
  if (carrying > 0) parts.push(t('progress.networksActive', { count: carrying }))
  return parts.join(' · ')
}

/**
 * Which download this window shows. A window made for a download knows from
 * the start; a spare (see `windows.rs::Pool`) is given one when the user
 * opens a download's window, and renders it from the state it already
 * holds. Keyed by the download, so nothing of one carries over to another.
 */
export function ProgressWindow(): JSX.Element {
  const id = useSyncExternalStore(subscribeWindowDownload, () => currentWindow().download, () => currentWindow().download)
  if (id === null) return <SpareShell />
  return <DownloadWindow key={id} id={id} />
}

/**
 * A spare, before it has a download: the window's frame, empty, in the
 * theme. What shows for the moment between the window appearing and the
 * download arriving is the same layout with nothing in it — never a number.
 */
function SpareShell(): JSX.Element {
  return (
    <div className="tool progress-window pw2 pw-spare">
      <ProgressHeader name="" origin={null} status={null} />
      <div className="tool-body" aria-hidden="true" />
      <div className="tool-buttons" aria-hidden="true" />
    </div>
  )
}

/** A command the window sent and the Core has not yet confirmed. */
type Pending = 'pause' | 'resume' | 'stop' | 'keep' | null

/** How long a sent command may go unconfirmed before its button stops waiting. */
const PENDING_MS = 8000

function DownloadWindow({ id }: { id: number }): JSX.Element | null {
  const { t, locale } = useI18n()
  const view = useCore()
  const store = useStore()
  const { prefs } = usePrefs()
  const d = view.byId.get(id)
  // "Gone" is the Core's answer, never a gap in this page's copy of it. A
  // spare is given a download its page may not have read yet: one made
  // while the spare waited hidden, its timers throttled, before the re-read
  // that download's creation asked for. So a download missing here is read
  // for once more before the window believes it gone and closes.
  const [readSinceMissing, setReadSinceMissing] = useState(false)
  const known = d !== undefined || readSinceMissing
  useEffect(() => {
    if (known || !view.ready) return
    let live = true
    void (store?.resync() ?? Promise.resolve()).finally(() => live && setReadSinceMissing(true))
    return () => {
      live = false
    }
  }, [known, view.ready, store])
  const phase = view.ready && known ? phaseOf(d) : null
  const [pending, setPending] = useState<Pending>(null)
  const [details, setDetails] = useState<CoreDetails | null>(null)
  const [open, setOpen] = useState(false)
  const samples = useSamples(id, d)
  const hidden = useHidden()
  const maximized = useMaximized()
  const reduced = useReducedMotion()
  const ask = useConfirm()
  const toast = useToast()
  const openGated = useOpenDownload()

  useEffect(() => {
    if (!phase || !d) return
    markPainted('shell')
    markPainted('state')
  }, [phase, d])
  useEffect(() => {
    if (samples.length) markPainted('live')
  }, [samples.length])

  // More Details asks the Core for what the progress events do not carry
  // (a torrent's files and their progress, whether the server resumes), and
  // again every few seconds while the transfer moves, so a file's progress
  // keeps up; a change it makes (a file ticked) is read back at once.
  const [detailsAsk, setDetailsAsk] = useState(0)
  const reloadDetails = useCallback(() => setDetailsAsk((n) => n + 1), [])
  const moving = phase === 'progress' || phase === 'seeding'
  useEffect(() => {
    if (!open || phase === 'completed') return
    let live = true
    const read = (): void =>
      void core
        .details(id)
        .then((x) => live && setDetails(x))
        .catch(() => undefined)
    read()
    const h = moving && !hidden ? window.setInterval(read, DETAILS_REFRESH_MS) : 0
    return () => {
      live = false
      window.clearInterval(h)
    }
  }, [open, id, phase, moving, hidden, detailsAsk])
  useMoreDetailsGrowth(open)

  // "+N" above the V: More Details opens and its Networks come into view —
  // again as the window grows to make room for them — and take the focus.
  const [toNetworks, setToNetworks] = useState(0)
  useEffect(() => {
    if (!toNetworks || !open) return
    const show = (): void => {
      const table = document.getElementById('pw-md-networks')
      table?.focus({ preventScroll: true })
      table?.scrollIntoView?.({ block: 'nearest' })
    }
    const frame = requestAnimationFrame(show)
    window.addEventListener('resize', show)
    const stop = window.setTimeout(() => window.removeEventListener('resize', show), 1500)
    return () => {
      cancelAnimationFrame(frame)
      window.removeEventListener('resize', show)
      window.clearTimeout(stop)
    }
  }, [toNetworks, open])

  // Completed with completion windows off: the main window's notice says it.
  useEffect(() => {
    if (phase === 'gone' || (phase === 'completed' && !prefs.showCompletionWindow)) void closeThisWindow().catch(() => undefined)
  }, [phase, prefs.showCompletionWindow])

  useEffect(() => {
    if (phase !== 'cancelled') return
    const h = window.setTimeout(() => void closeThisWindow().catch(() => undefined), CANCELLED_CLOSE_MS)
    return () => window.clearTimeout(h)
  }, [phase])

  // The completion window's figures: the Core's timing of the transfer.
  useEffect(() => {
    if (phase !== 'completed') return
    let live = true
    void core
      .details(id)
      .then((x) => live && setDetails(x))
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [phase, id])

  // A command is acknowledged at once (its button says it is on its way)
  // and settled by the Core: the state changing ends the wait, and so does
  // giving up after a while, leaving whatever the Core says.
  const state = d?.state
  useEffect(() => {
    if (pending) setPending(null)
  }, [state]) // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (!pending) return
    const h = window.setTimeout(() => setPending(null), PENDING_MS)
    return () => window.clearTimeout(h)
  }, [pending])

  const send = useCallback(
    async (what: Exclude<Pending, null>, f: () => Promise<unknown>) => {
      setPending(what)
      try {
        await f()
      } catch (e) {
        setPending(null)
        const x = commandError(e, t)
        toast(x.text, 'warn', undefined, x.detail)
      }
    },
    [t, toast]
  )
  const run = useCallback(
    (f: () => Promise<unknown>) =>
      void f().catch((e) => {
        const x = commandError(e, t)
        toast(x.text, 'warn', undefined, x.detail)
      }),
    [t, toast]
  )

  const nets = useMemo(() => (d ? participating(d, t) : []), [d, t])
  const torrentLive = !!d?.torrent && (isRunning(d) || isSeeding(d))
  const seeds = useConnectedSeeds(id, torrentLive, hidden)

  // Until the download is known, the same empty frame a spare shows.
  if (!phase || !d) return <SpareShell />
  // The one overall progress (`model/progress.ts`): the percentage, the
  // title, the V and the range bar all read it.
  const pct = committedFraction(d)
  const title = phase === 'progress' && pct !== null ? `${percent(pct, locale)} ${d.name}` : d.name

  if (phase === 'completed') return <Completed d={d} details={details} title={title} />

  const seeding = phase === 'seeding'
  const status = statusOf(d)
  const tone = STATUS[status].tone
  // Stop is not Cancel: the transfer stops, the partial file and its ranges
  // stay, the download stays in the list, Paused, and this window closes.
  // Deleting the data is the main window's Cancel, which says so. Asked
  // first only where starting again will start over (the server cannot
  // resume), because then stopping costs what has been downloaded.
  const stop = async (): Promise<void> => {
    if (d.restartsOnResume) {
      const i = await ask({
        title: t('confirm.stop.title'),
        body: t('confirm.stop.bodyRestart'),
        detail: d.name,
        tone: 'warn',
        buttons: [{ label: t('confirm.stop.keep'), kind: 'secondary' }, { label: t('confirm.stop.confirm'), kind: 'primary' }],
        cancelIndex: 0
      })
      if (i !== 1) return
    }
    await send('stop', async () => {
      await core.pause(d.id)
      await closeThisWindow().catch(() => undefined)
    })
  }
  const running = isRunning(d)
  const torrent = d.torrent
  // The same rules as every other surface.
  const pausable = canPause(d)
  const resumable = canResume(d)
  const err = d.error && phase === 'failed' ? downloadError(d.error, t) : null
  const facets = facetsFor(d)
  const withConnections = facets.some((f) => f.id === 'connections')
  // A torrent's networks come from the Core's verified-byte attribution
  // (`per_interface`), an HTTP download's from Volt Boost; nothing else has any.
  const withNetworks = facets.some((f) => f.id === 'networks') || (!!torrent && !seeding)
  const shown = withNetworks ? nets : []
  const carrying = shown.filter((s) => s.speed > 0)
  // A live stream being captured has no end to count down to: what it has
  // kept so far, never a time left or a percentage.
  const capturing = d.capture && !d.capture.end ? d.capture : null
  const eta = running
    ? capturing
      ? t('progress.liveCaptured', { time: duration(capturing.captured_secs, t, locale) })
      : d.eta !== null
        ? t('progress.timeLeftValue', { time: duration(d.eta, t, locale) })
        : t('progress.calculating')
    : t(STATUS[status].label)
  const busy = pending !== null
  const upload = torrent ? torrent.upload_bps : 0
  const flow: Flow = seeding ? (upload > 0 ? 'out' : 'idle') : running && d.speed > 0 ? 'in' : phase === 'failed' || phase === 'cancelled' ? 'out-of-service' : 'idle'
  const now = samples.length ? samples[samples.length - 1].at : undefined

  // The two figures: DOWNLOAD on the start side (a seeding torrent's UPLOAD
  // instead); on the end side what this transfer has — a torrent's UPLOAD, an
  // HTTP download's CONNECTIONS, a seeding torrent's SHARE RATIO. Never an
  // upload a transfer does not have, and never the two directions added.
  const startFigure = seeding ? (
    <HeroFigure icon={FIGURE_ICON.upload} label={t('progress.upload')} bars={barValues(samples, UP, now)} className="is-upload">
      <bdi className="num" dir="ltr">
        {rate(upload, locale)}
      </bdi>
    </HeroFigure>
  ) : (
    <HeroFigure icon={FIGURE_ICON.download} label={t('progress.download')} bars={barValues(samples, DOWN, now)} className="is-download" action={<SpeedLimiter d={d} run={run} />}>
      <bdi className="num" dir="ltr">
        {running ? rate(d.speed, locale) : '—'}
      </bdi>
    </HeroFigure>
  )
  const endFigure = seeding ? (
    <HeroFigure icon={FIGURE_ICON.ratio} label={t('torrent.ratio')} className="is-ratio">
      <bdi className="num" dir="ltr">
        {ratio(shareRatio(d), locale)}
      </bdi>
    </HeroFigure>
  ) : torrent ? (
    <HeroFigure icon={FIGURE_ICON.upload} label={t('progress.upload')} bars={barValues(samples, UP, now)} className="is-upload">
      <bdi className="num" dir="ltr">
        {running ? rate(upload, locale) : '—'}
      </bdi>
    </HeroFigure>
  ) : withConnections ? (
    <HeroFigure icon={FIGURE_ICON.connections} label={t('progress.connections')} className="is-connections">
      <bdi className="num" dir="ltr">
        {running && d.boost ? integer(d.boost.active_connections, locale) : '—'}
      </bdi>
    </HeroFigure>
  ) : null

  // Above the V: Volt Boost's line with the networks active, up to two of
  // them, "+N" for the rest (which opens More Details at its Networks); a
  // torrent's single network, one quiet line.
  const railTitle = boostLine(d, carrying.length, t)
  const showNetworks = (): void => {
    setOpen(true)
    setToNetworks((n) => n + 1)
  }
  const rail = <VoltRail nets={shown} interfaces={view.interfaces} title={railTitle} onMore={showNetworks} t={t} locale={locale} />

  // Under the bar, the context that is this transfer's own: its swarm, or
  // where it comes from and how that source is doing.
  const peers = torrent ? torrent.peers_connected : 0
  const contextLine = torrent ? (
    <p className="pw-context">
      {seeding && (
        <span className="pw-ctx-item">
          <Glyph icon={FIGURE_ICON.uploaded} size={ICON.inline} />
          <span className="pw-ctx-label">{t('torrent.uploaded')}</span>
          <bdi className="num" dir="ltr">
            {bytes(torrent.uploaded_bytes, locale)}
          </bdi>
        </span>
      )}
      <span className="pw-ctx-item">
        <Glyph icon={FIGURE_ICON.peers} size={ICON.inline} />
        <span className="pw-ctx-label">{t('progress.connectedPeers')}</span>
        <bdi className="num" dir="ltr">
          {running || seeding ? integer(peers, locale) : '—'}
        </bdi>
      </span>
      <span className="pw-ctx-item">
        <Glyph icon={FIGURE_ICON.seeds} size={ICON.inline} />
        <span className="pw-ctx-label">{t('progress.connectedSeeds')}</span>
        <bdi className="num" dir="ltr">
          {seeds === null ? '—' : integer(seeds, locale)}
        </bdi>
      </span>
      {seeding && torrent.seeded_secs ? (
        <span className="pw-ctx-item">
          <Glyph icon={FIGURE_ICON.seedingTime} size={ICON.inline} />
          <span className="pw-ctx-label">{t('torrent.seeded')}</span>
          <Isolated text={duration(torrent.seeded_secs, t, locale)} />
        </span>
      ) : null}
    </p>
  ) : (
    <div className="pw-context is-source">
      <SourceFigure source={d.sourceView} />
    </div>
  )

  const detailsToggle = (
    <button className="btn pw-details-toggle" aria-expanded={open} aria-controls="pw-details" onClick={() => setOpen((o) => !o)}>
      <Glyph icon={ACTION_ICON.details} />
      {t(open ? 'progress.lessDetails' : 'progress.moreDetails')}
      <Glyph icon={ChevronDown} size={ICON.inline} className="pw-chevron" />
    </button>
  )
  const advanced = (
    <button className="btn" onClick={() => void openTool('properties', t, { download: d.id, name: d.name })}>
      <Glyph icon={ACTION_ICON.advanced} />
      {t('progress.advancedSettings')}
    </button>
  )
  const openFolder = (
    <button className="btn" onClick={() => run(() => revealDownload(d.id))}>
      <Glyph icon={ACTION_ICON.openFolder} />
      {t('menu.openFolder')}
    </button>
  )

  const buttons =
    phase === 'cancelled' ? (
      <button className="btn btn-primary" onClick={() => void closeThisWindow()}>
        {t('common.close')}
      </button>
    ) : seeding ? (
      <>
        {detailsToggle}
        {advanced}
        {openFolder}
        <span className="spacer" />
        {/* Stop Seeding takes it out of the seeding line; there is no pause
            of seeding to offer (telemetry contract E-4). The data stays. */}
        <button className={'btn' + (pending === 'stop' ? ' is-pending' : '')} aria-busy={pending === 'stop'} disabled={busy} onClick={() => void send('stop', () => torrentApi.stopSeeding(d.id))}>
          <Glyph icon={ACTION_ICON.stop} />
          {t('menu.stopSeeding')}
        </button>
        <button className="btn btn-primary pw-primary" disabled={busy} onClick={() => run(async () => void (await openGated(d.id, d.name)))}>
          {t('menu.open')}
        </button>
      </>
    ) : (
      <>
        {detailsToggle}
        {advanced}
        {openFolder}
        <span className="spacer" />
        {phase !== 'failed' && (
          <button className={'btn' + (pending === 'stop' ? ' is-pending' : '')} aria-busy={pending === 'stop'} disabled={busy || d.state === 'paused'} title={t('progress.stopTip')} onClick={() => void stop()}>
            <Glyph icon={ACTION_ICON.stop} />
            {t('progress.stop')}
          </button>
        )}
        {capturing && running && (
          <button className={'btn' + (pending === 'keep' ? ' is-pending' : '')} aria-busy={pending === 'keep'} disabled={busy} title={t('progress.stopKeepTip')} onClick={() => void send('keep', () => core.stopCapture(d.id))}>
            <Glyph icon={ACTION_ICON.stop} />
            {t('progress.stopKeep')}
          </button>
        )}
        {pausable ? (
          <button className={'btn btn-primary pw-primary' + (pending === 'pause' ? ' is-pending' : '')} aria-busy={pending === 'pause'} disabled={busy} onClick={() => void send('pause', () => core.pause(d.id))}>
            <Glyph icon={ACTION_ICON.pause} />
            {t('menu.pause')}
          </button>
        ) : (
          <button className={'btn btn-primary pw-primary' + (pending === 'resume' ? ' is-pending' : '')} aria-busy={pending === 'resume'} disabled={busy || !resumable} onClick={() => void send('resume', () => core.resumeItem(d))}>
            <Glyph icon={ACTION_ICON.resume} />
            {phase === 'failed' ? t('progress.retry') : t('menu.resume')}
          </button>
        )}
      </>
    )

  const liveRate = seeding ? upload : running ? d.speed : 0
  return (
    <Frame
      kind="progress"
      name={title}
      className={'progress-window pw2' + (hidden ? ' is-hidden' : '') + (open ? ' with-details' : '') + (maximized ? ' is-max' : '') + (seeding ? ' is-seeding' : '')}
      buttons={buttons}
      header={
        <ProgressHeader
          name={d.name}
          origin={
            <>
              <Glyph icon={Cloud} size={ICON.inline} className="pw-origin-icon" />
              <bdi>{sourceName(d.sourceView, t)}</bdi>
            </>
          }
          status={
            <span className={`pw-status tone-${tone}`} role="status">
              {phase === 'cancelled' ? <Glyph icon={XCircle} size={ICON.inline} /> : phase === 'failed' ? <Glyph icon={AlertTriangle} size={ICON.inline} /> : <i className="pw-dot" aria-hidden="true" />}
              {t(STATUS[status].label)}
            </span>
          }
        />
      }
    >

      {/* The compact part is the same whether More Details is open or not. */}
      <ProgressHero fraction={pct} start={startFigure} end={endFigure} rail={rail} flow={flow} animate={!hidden && !reduced} />
      {samples.length > 0 || running || seeding ? (
        <ThroughputGraph samples={samples} nets={shown} live={liveRate} primary={seeding ? UP : DOWN} t={t} locale={locale} />
      ) : (
        <div className="pw-graph pw-graph-empty" />
      )}

      {/* The legend on the start side, the progress centred under the graph. */}
      <div className="pw-sum">
        <GraphLegend nets={shown} live={liveRate} upload={seeding} t={t} locale={locale} />
        <div className="pw-progress">
          <div className="pw-pct num">
            <bdi dir="ltr">{pct === null ? '—' : percent(pct, locale)}</bdi>
          </div>
          <div className="pw-of num">{d.total ? <OfTotal done={bytes(d.done, locale)} total={totalBytes(d, locale)} t={t} /> : <Ltr>{bytes(d.done, locale)}</Ltr>}</div>
          {err ? (
            <div className="pw-eta error-text" title={err.detail}>{err.text}</div>
          ) : (
            <div className="pw-eta num">
              <Isolated text={eta} />
            </div>
          )}
        </div>
      </div>

      <div className="pw-range">
        <SegmentedProgress className="seg-window" fraction={pct} map={d.rangeMap} segments={RANGE_SEGMENTS} mode={pct === null && running ? 'indeterminate' : 'normal'} live={running} label={t('progress.progress')} valueText={pct === null ? undefined : percent(pct, locale)} />
        {/* Where the file is up to: the edge of what is done, lit while it moves. */}
        {pct !== null && pct > 0 && pct < 1 && <i className={'pw-range-head' + (running ? ' live' : '')} style={{ insetInlineStart: `calc(${(pct * 100).toFixed(2)}% - 1px)` }} aria-hidden="true" />}
      </div>

      {contextLine}

      {/* More Details: below the compact part, which stays as it was; the
          window grows down to make room and gives it back on Less Details. */}
      {open && (
        <MoreDetails
          d={d}
          details={details}
          nets={shown}
          seeds={seeds}
          limitRow={<SpeedLimitRow d={d} run={run} />}
          folder={<FolderLine path={d.destination} label={t('column.destination')} onOpen={() => run(() => revealDownload(d.id))} />}
          reload={reloadDetails}
        />
      )}
    </Frame>
  )
}

/**
 * More Details grows the window downwards by what it needs, the compact
 * part above staying exactly as it was (its graph held at the height it had),
 * and Less Details gives the window back the height it had before. The
 * shell keeps the window's top where it is and the whole window on its
 * monitor; past the monitor's room, the details scroll.
 */
function useMoreDetailsGrowth(open: boolean): void {
  const before = useRef<number | null>(null)
  const top = useRef<number | null>(null)
  useLayoutEffect(() => {
    const root = document.documentElement
    if (open) {
      const graph = document.querySelector('.pw2 .pw-graph') as HTMLElement | null
      const hero = document.querySelector('.pw2 .pw-hero') as HTMLElement | null
      before.current = window.innerHeight
      top.current = null
      void thisWindowTop().then((y) => (top.current = y), () => undefined)
      if (graph) root.style.setProperty('--pw-graph-open', `${Math.round(graph.getBoundingClientRect().height)}px`)
      if (hero) root.style.setProperty('--pw-hero-open', `${Math.round(hero.getBoundingClientRect().height)}px`)
      const details = document.getElementById('pw-details')
      if (!details) return
      // The panel takes the room under the compact part and scrolls past it.
      // The window grows by what its content needs, up to DETAILS_MAX_PX, and
      // again as it fills in (a torrent's files arrive after it opens) —
      // only ever towards that, never shrinking while open.
      // One request at a time: the shell sizes by the ratio of what is
      // wanted to what this page sees, so a second request sent before the
      // first resize reaches the page would compound. The panel shows at most
      // DETAILS_MAX_PX of its content, so the window never grows by more than
      // that and what the panel's frame owes at opening.
      const base = window.innerHeight
      const body = details.parentElement
      // What the compact part and the panel's own edges overflow by: the
      // panel's frame cannot shrink, so that much is owed before any of its
      // content shows. The panel itself never shows more than DETAILS_MAX_PX;
      // a backstop of twice that over the opening height ends any runaway.
      const overflow = (): number => (body ? Math.max(0, body.scrollHeight - body.clientHeight) : 0)
      const ceiling = base + 2 * DETAILS_MAX_PX
      let frame = 0
      let busy = false
      let again = false
      const grow = (): void => {
        if (busy) {
          again = true
          return
        }
        cancelAnimationFrame(frame)
        frame = requestAnimationFrame(() => {
          const viewport = window.innerHeight
          const owed = overflow()
          const want = Math.min(viewport + owed + Math.min(details.scrollHeight, DETAILS_MAX_PX) - details.clientHeight, ceiling)
          if (want <= viewport + 1) return
          busy = true
          const settled = (): void => {
            busy = false
            if (again) {
              again = false
              grow()
            }
          }
          void fitThisWindow(want, viewport, false, true)
            .catch(() => undefined)
            .finally(() => {
              // Measure again only once the new size has reached the page.
              const until = Date.now() + 1500
              const wait = (): void => {
                if (window.innerHeight !== viewport || Date.now() > until) settled()
                else frame = requestAnimationFrame(wait)
              }
              frame = requestAnimationFrame(wait)
            })
        })
      }
      grow()
      // The panel's own box is the grid's; its sections are what grow.
      const ro = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(grow)
      const watch = (): void => {
        for (const c of Array.from(details.children)) ro?.observe(c)
      }
      watch()
      const mo = typeof MutationObserver === 'undefined' ? null : new MutationObserver(() => {
        watch()
        grow()
      })
      mo?.observe(details, { childList: true, subtree: true })
      return () => {
        cancelAnimationFrame(frame)
        ro?.disconnect()
        mo?.disconnect()
      }
    }
    root.style.removeProperty('--pw-graph-open')
    root.style.removeProperty('--pw-hero-open')
    if (before.current !== null && Math.abs(window.innerHeight - before.current) > 1) void fitThisWindow(before.current, window.innerHeight, false, true, top.current).catch(() => undefined)
    before.current = null
    top.current = null
  }, [open])
}

/**
 * A torrent's connected seeds, which its progress events do not carry
 * (telemetry contract E-1): read from the Core's torrent health every two
 * seconds while the torrent runs or seeds and this window is shown. Null
 * until the first answer, and whenever there is none to give — shown as a
 * dash, never as 0.
 */
function useConnectedSeeds(id: number, active: boolean, hidden: boolean): number | null {
  const [seeds, setSeeds] = useState<number | null>(null)
  useEffect(() => {
    if (!active || hidden) return
    let live = true
    const read = (): void =>
      void torrentTools
        .health(id)
        .then((h) => live && setSeeds(h ? h.seeds_connected : null))
        .catch(() => undefined)
    read()
    const h = window.setInterval(read, SEEDS_POLL_MS)
    return () => {
      live = false
      window.clearInterval(h)
    }
  }, [id, active, hidden])
  return active ? seeds : null
}

/** How often a shown torrent's connected seeds are read. */
export const SEEDS_POLL_MS = 2000

/**
 * Where the file is, on one line: the whole path, the file's own name kept
 * and the middle of the folders given up first. A Windows path is left to
 * right in every window, so it is isolated (in an Arabic window an
 * unisolated `C:\Users\...` puts its drive letter on the wrong end). The
 * whole path is the tooltip.
 */
function SavedPath({ path }: { path: string }): JSX.Element {
  const cut = Math.max(path.lastIndexOf('\\'), path.lastIndexOf('/'))
  const head = cut > 0 ? path.slice(0, cut) : ''
  const tail = cut > 0 ? path.slice(cut) : path
  return (
    <bdi dir="ltr" className="pw-path-text cw-path" title={path}>
      {head ? <span className="pw-path-head">{head}</span> : null}
      <span className="pw-path-tail">{tail}</span>
    </bdi>
  )
}

/**
 * The completion window: what the Progress window becomes once the Core
 * says the download is complete. The file, who served it and how it ended;
 * what the malware scan found; where it was saved; and four actions of four
 * weights — Open File, Open Folder, Close, Details. Nothing of the transfer's
 * live figures: it is over.
 *
 * Everything here is the Core's: the name and path it published, the source
 * it named and verified, its timing, its scan. Nothing is decided here.
 */
function Completed({ d, details, title }: { d: DownloadItem; details: CoreDetails | null; title: string }): JSX.Element {
  const { t, locale } = useI18n()
  const { prefs } = usePrefs()
  const view = useCore()
  const toast = useToast()
  const openGated = useOpenDownload()
  const [more, setMore] = useState(false)
  // The malware scan decides what this window offers: nothing to open while
  // it runs, and for a threat only Windows Security — no Open at all.
  const scan = scanView(d.scan)
  const threat = scan?.tone === 'error'
  const canOpen = !scan || scan.canOpen
  // Open File names what the button opens; a torrent of several files is a
  // folder, and says Open.
  const folder = (details?.torrent?.files.length ?? 0) > 1
  // No scan record with scanning off: the file was not scanned, and the
  // window says so rather than nothing.
  const scanningOff = view.settings.scan?.enabled === false
  // A threat is not something to close on its own before it is read.
  const auto = prefs.completionClose === 'auto' && !threat
  const [left, setLeft] = useState(prefs.completionCloseSeconds)
  useEffect(() => {
    if (!auto) return
    const started = Date.now()
    const h = window.setInterval(() => {
      const remaining = prefs.completionCloseSeconds - Math.floor((Date.now() - started) / 1000)
      setLeft(Math.max(0, remaining))
      if (remaining <= 0) {
        window.clearInterval(h)
        void closeThisWindow().catch(() => undefined)
      }
    }, 250)
    return () => window.clearInterval(h)
  }, [auto, prefs.completionCloseSeconds])

  // The four buttons keep one row in the compact window: a language whose
  // captions do not fit (Russian, Greek) gives up the buttons' spare padding
  // first — measured, every caption whole.
  useLayoutEffect(() => {
    const foot = document.querySelector<HTMLElement>('.progress-window.completed .tool-buttons')
    if (!foot) return
    const fit = (): void => {
      foot.classList.remove('is-snug')
      if (foot.scrollWidth > foot.clientWidth + 1) foot.classList.add('is-snug')
    }
    fit()
    if (typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(fit)
    ro.observe(foot)
    return () => ro.disconnect()
  }, [locale, threat, canOpen])

  const size = d.total ?? d.done
  const ms = details?.transfer_millis ?? null
  // How long it took, from the Core's own timing; nothing when it has none.
  const took = ms !== null ? clock(Math.max(1, Math.round(ms / 1000))) : null
  // An average only from the Core's timing, over a span long enough to mean
  // something; it is a detail now, not a headline.
  const average = ms !== null && ms >= 1000 && size > 0 ? size / (ms / 1000) : null
  const run = (f: () => Promise<void>): void =>
    void f().catch((e) => {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    })
  const reveal = (): void => run(() => revealDownload(d.id))
  const open = (): void =>
    run(async () => {
      if (await openGated(d.id, d.name)) await closeThisWindow()
    })
  const close = (): void => void closeThisWindow().catch(() => undefined)

  // Details: what the Core already told this window, and Properties for the rest.
  const rows: [string, ReactNode][] = []
  if (details?.content_type) rows.push([t('props.contentType'), <Ltr key="ct">{details.content_type}</Ltr>])
  if (details?.sha256) rows.push([t('props.sha256'), <Ltr key="sha"><span className="mono cw-hash">{details.sha256}</span></Ltr>])
  if (average !== null) rows.push([t('props.speedAverage'), <Ltr key="avg">{speed(average, locale)}</Ltr>])

  return (
    <Frame
      kind="progress"
      name={title}
      className={'progress-window completed' + (more ? ' with-details' : '') + (threat ? ' is-threat' : '')}
      fit
      compact
      header={
        <CompactHeader>
          <span className="cw-brand">VoltGet</span>
          <span className="cw-rule" aria-hidden="true" />
          <span className="pw-done-title">
            <Glyph icon={STATUS_ICON.complete} size={ICON.control} className="cw-done-icon" />
            <span role="status">{t('progress.complete')}</span>
          </span>
        </CompactHeader>
      }
      onEnter={canOpen && !threat ? open : undefined}
      buttons={
        // Details on its own at the start; the file's actions at the end in
        // the Windows order, the primary one last. Logical order, so RTL
        // mirrors it.
        <>
          <button className="btn pw-details-toggle cw-details-toggle" aria-expanded={more} aria-controls="cw-details" onClick={() => setMore((o) => !o)}>
            <Glyph icon={ACTION_ICON.details} />
            {t('progress.detailsToggle')}
            <Glyph icon={ChevronDown} size={ICON.inline} className="pw-chevron" />
          </button>
          <span className="cw-foot-rule" aria-hidden="true" />
          <span className="spacer" />
          <button className="btn cw-close" onClick={close}>
            {t('common.close')}
          </button>
          {threat ? (
            <button className="btn btn-primary" onClick={() => run(async () => void (await scanApi.openWindowsSecurity()))}>
              {t('scan.openSecurity')}
            </button>
          ) : (
            <>
              <button className="btn" onClick={reveal}>
                <Glyph icon={ACTION_ICON.openFolder} />
                {t('menu.openFolder')}
              </button>
              <button className="btn btn-primary cw-open" disabled={!canOpen} onClick={open}>
                {t(folder ? 'menu.open' : 'progress.openFile')}
              </button>
            </>
          )}
        </>
      }
    >
      <section className="cw-file">
        <span className="cw-tile" aria-hidden="true">
          <FileKindIcon name={d.name} category={d.categoryId} size={ICON.file} />
        </span>
        <div className="cw-file-text">
          <p className="pw-name cw-name">
            <bdi title={d.name}>{d.name}</bdi>
          </p>
          <p className="cw-source">
            <Glyph icon={Cloud} size={ICON.inline} className="pw-origin-icon" />
            <SourceLabel source={d.sourceView} />
          </p>
          <p className="pw-facts cw-facts">
            <Ltr>{bytes(size, locale)}</Ltr>
            {took && (
              <>
                <span className="pw-sep" aria-hidden="true">·</span>
                <span>
                  <Isolated text={t('props.log.completedIn', { time: took })} />
                </span>
              </>
            )}
          </p>
        </div>
      </section>
      <ScanLine scan={d.scan} className="cw-scan" size={ICON.emphasis} unscanned={scanningOff} />
      <div className="cw-saved">
        <span className="cw-label">{t('progress.savedTo')}</span>
        <div className="cw-field">
          <SavedPath path={d.destination} />
          <button type="button" className="cw-path-action" aria-label={t('progress.openContaining')} title={t('progress.openContaining')} onClick={reveal}>
            <Glyph icon={ACTION_ICON.openFolder} />
          </button>
        </div>
      </div>
      {more && (
        <div id="cw-details" className="cw-details">
          {rows.length > 0 && (
            <dl className="pw-where">
              {rows.map(([k, v]) => (
                <div key={k} className="pw-row">
                  <dt>{k}</dt>
                  <dd>{v}</dd>
                </div>
              ))}
            </dl>
          )}
          <button className="btn btn-sm pw-more" onClick={() => void openTool('properties', t, { download: d.id, name: d.name })}>
            <Glyph icon={ACTION_ICON.properties} size={ICON.inline} />
            {t('progress.properties')}
          </button>
        </div>
      )}
      {auto && <p className="muted pw-autoclose">{t('progress.closesIn', { count: left })}</p>}
    </Frame>
  )
}
