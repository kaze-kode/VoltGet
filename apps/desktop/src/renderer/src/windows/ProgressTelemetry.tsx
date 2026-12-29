// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The live part of a download's Progress window: its two figures (DOWNLOAD
 * and, by what the transfer has, UPLOAD, CONNECTIONS or SHARE RATIO), Volt
 * Boost's rail of the networks carrying it, the energy lines gathering into
 * the Volt V, its throughput over the last minute, and — behind Details — the
 * wire, efficiency and control figures an expert asks about.
 *
 * Every number is the Core's. The speeds are the ones every surface shows
 * (useful bytes over the last three seconds, per network and in total; a
 * torrent's payload rates). The graph starts from the history the Core kept
 * while the transfer ran (`DownloadDetails.throughput`, one point a second,
 * HTTP only today) and carries on from this window's own samples of the same
 * speeds, once a second. A paused or waiting download adds nothing, so a
 * pause is a gap rather than invented zeros. A figure's activity bars are its
 * own seconds from those same samples. The energy lines are presentation:
 * lit and moving only while bytes move and the window is shown, and nothing
 * is said by them alone.
 */

import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { Zap, type LucideIcon } from 'lucide-react'
import type { MessageKey, T } from '../i18n'
import { integer, percent, rate } from '../i18n/format'
import type { DownloadItem, SourceLink } from '../tauri/store'
import type { CoreDetails, CoreInterface, CoreThroughputPoint, LinkFailure } from '../tauri/contract'
import { isRunning, isSeeding } from '../model/downloads'
import { core } from '../tauri/native'
import { mark } from '../app/trace'
import { Glyph, ICON, NETWORK_ICON } from '../ui/icons'
import { VoltMark } from './ProgressChrome'

/** Seconds of history the graph shows. */
export const HISTORY_SECONDS = 60

/** Network lines the graph draws before it keeps only the strongest. */
export const MAX_NETWORKS_SHOWN = 4

/** A point further than this from the one before starts a new line: the transfer paused. */
const GAP_SECONDS = 2.5

export interface Sample {
  /** Unix seconds. */
  at: number
  speed: number
  /** A torrent's upload at this moment; absent for a transfer that does not upload. */
  up?: number
  /** Each network's useful speed at this moment, by interface id. */
  nets: Record<number, number>
}

export const fromHistory = (p: CoreThroughputPoint): Sample => ({
  at: p.at_unix_ms / 1000,
  speed: p.speed_bps,
  nets: Object.fromEntries((p.links ?? []).map((l) => [l.interface_id, l.speed_bps]))
})

/**
 * The graph's samples for download `id`: the Core's recent history first,
 * then one sample a second of the same speeds while it transfers or seeds.
 * A torrent's upload is sampled from its own figure, since the Core keeps no
 * history of it (telemetry contract E-2). Reads the latest item through a
 * ref, so a progress frame never restarts the timer.
 */
export function useSamples(id: number, d: DownloadItem | undefined, now: () => number = () => Date.now() / 1000): Sample[] {
  const latest = useRef(d)
  latest.current = d
  const [samples, setSamples] = useState<Sample[]>([])
  useEffect(() => {
    let live = true
    void core
      .details(id)
      .then((x) => {
        if (!live || !x?.throughput?.length) return
        const past = x.throughput.map(fromHistory)
        mark('history')
        // History up to where this window's own samples begin.
        setSamples((mine) => {
          const first = mine.length ? mine[0].at : Infinity
          return [...past.filter((p) => p.at < first - 0.5), ...mine]
        })
      })
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [id])
  useEffect(() => {
    const h = window.setInterval(() => {
      const x = latest.current
      if (!x || !(isRunning(x) || isSeeding(x))) return
      const at = now()
      const nets: Record<number, number> = {}
      for (const s of x.sources) nets[s.interfaceId] = s.speed
      const sample: Sample = x.torrent ? { at, speed: x.speed, up: x.torrent.upload_bps, nets } : { at, speed: x.speed, nets }
      setSamples((prev) => [...prev, sample].filter((s) => at - s.at <= HISTORY_SECONDS + 2))
    }, 1000)
    return () => window.clearInterval(h)
  }, []) // eslint-disable-line react-hooks/exhaustive-deps
  return samples
}

/**
 * The graph's ceiling: the recent peak with a little room, rounded to a step
 * of the same size, and never lowered by more than a third at once, so the
 * lines do not jump every time one second's value changes — and a steady
 * transfer is not stretched into a mountain range.
 */
export function ceiling(samples: Sample[], previous: number): number {
  // Rounded in the units the axis shows (MB/s of 1024 KB), so its labels
  // read 20 MB/s and 10 MB/s rather than 19.1 and 9.54.
  const unit = 1024 * 1024
  // Nothing moving yet (a seeding torrent nobody asks of): a scale of a
  // megabyte a second, not one of bytes.
  const top = Math.max(0, ...samples.map((s) => s.speed))
  if (top <= 0) return Math.max(unit, previous)
  const peak = top / unit
  const want = peak * 1.15
  const step = 10 ** Math.floor(Math.log10(want))
  const rounded = Math.ceil(want / step) * step * unit
  if (rounded >= previous) return rounded
  return Math.max(rounded, previous * (2 / 3))
}

/** An axis value as the design writes it: whole megabytes per second, or kilobytes below one. */
function axisLabel(bps: number, locale: string): string {
  const mb = bps / (1024 * 1024)
  if (mb >= 1) return `${new Intl.NumberFormat(locale, { maximumFractionDigits: mb < 10 ? 1 : 0 }).format(mb)} MB/s`
  return rate(bps, locale)
}

const LINK_FAILURE: Record<LinkFailure, MessageKey> = {
  refused: 'progress.link.refused',
  connection_failed: 'progress.link.connectionFailed',
  no_ranges: 'progress.link.noRanges',
  unavailable: 'progress.link.unavailable',
  source_mismatch: 'progress.link.sourceMismatch',
  source_unavailable: 'progress.link.sourceUnavailable'
}

/**
 * Why an adapter the download was given carries nothing, or null when it is
 * carrying bytes or simply standing by. Getting a link of its own (a file
 * host that issues links per network) says so while it happens; benched
 * (the engine's `offline`) says what the server or the network did; on
 * probation, that it is reconnecting.
 */
export function linkProblem(s: SourceLink, t: T): string | null {
  if (s.source === 'refreshing') return t('progress.link.refreshing')
  if (s.source === 'verifying') return t('progress.link.verifying')
  if (s.state === 'recovering') return t('progress.link.reconnecting')
  if (s.state === 'excluded') return t('progress.link.excluded')
  if (s.state === 'offline') return t(s.failure ? LINK_FAILURE[s.failure] : 'progress.link.unavailable')
  return null
}

/**
 * The networks taking part in the transfer — moving bytes, holding
 * connections for it, or out with a reason — never an adapter that is merely
 * present. A network a server refuses stays listed with why, instead of
 * vanishing as if Multi-WAN had never used it.
 */
export function participating(d: DownloadItem, t: T): SourceLink[] {
  return isRunning(d) ? d.sources.filter((s) => s.speed > 0 || s.connections > 0 || s.bytes > 0 || linkProblem(s, t) !== null) : []
}

export type NetTone = 'active' | 'idle' | 'busy' | 'out'

/**
 * What a network is doing: its second line (its speed, or what is happening
 * to it instead) and a word or two with a tone for its third.
 */
export function netState(s: SourceLink, t: T, locale: string): { line: string; word: string; tone: NetTone; speed: boolean } {
  const problem = linkProblem(s, t)
  if (s.source === 'refreshing') return { line: problem!, word: t('progress.net.refreshing'), tone: 'busy', speed: false }
  if (s.source === 'verifying') return { line: problem!, word: t('progress.net.verifying'), tone: 'busy', speed: false }
  if (s.state === 'recovering') return { line: problem!, word: t('progress.net.reconnecting'), tone: 'busy', speed: false }
  if (s.state === 'excluded') return { line: problem!, word: t('progress.net.excluded'), tone: 'out', speed: false }
  if (problem) return { line: problem, word: t('progress.net.unavailable'), tone: 'out', speed: false }
  if (s.state === 'warming' && s.speed === 0) return { line: rate(0, locale), word: t('progress.net.joining'), tone: 'busy', speed: true }
  if (s.speed > 0) return { line: rate(s.speed, locale), word: t('progress.net.active'), tone: 'active', speed: true }
  return { line: rate(0, locale), word: t('progress.net.idle'), tone: 'idle', speed: true }
}

/**
 * A sentence in the reader's language with each number in it isolated left
 * to right: "متبقٍ 3 د 42 ث", "2 networks combined". The words keep the
 * page's direction; a number (with its decimal or time separators) is never
 * reordered by the text around it.
 */
export function Isolated({ text }: { text: string }): JSX.Element {
  const parts = text.split(/(\d(?:[\d.,:  ]*\d)?)/)
  return (
    <>
      {parts.map((p, i) =>
        i % 2 ? (
          <bdi key={i} dir="ltr">
            {p}
          </bdi>
        ) : (
          p
        )
      )}
    </>
  )
}

/** How many seconds of speed a figure's activity bars show. */
export const BAR_COUNT = 24

/**
 * A figure's last [`BAR_COUNT`] seconds, one bar a second, from the same
 * samples the graph draws (the Core's history, then this window's): the
 * newest on the end side. The strongest seconds are Volt yellow. A second
 * the window has no sample for is a faint tick, not an invented bar.
 */
export function ActivityBars({ values }: { values: (number | null)[] }): JSX.Element {
  const w = 3.6
  const h = 16
  const max = Math.max(0, ...values.map((v) => v ?? 0))
  let normal = ''
  let hot = ''
  let empty = ''
  values.forEach((v, i) => {
    const x = (i * w + 1.1).toFixed(1)
    if (v === null || v <= 0 || max <= 0) {
      empty += `M${x},${h}v-1.5`
      return
    }
    const bar = Math.max(2, (v / max) * (h - 1))
    const seg = `M${x},${h}v-${bar.toFixed(1)}`
    if (v >= max * 0.78) hot += seg
    else normal += seg
  })
  return (
    <svg className="pw-bars" width={values.length * w} height={h} viewBox={`0 0 ${values.length * w} ${h}`} aria-hidden="true">
      <path d={empty} className="pw-bar-empty" />
      <path d={normal} className="pw-bar" />
      <path d={hot} className="pw-bar-hot" />
    </svg>
  )
}

/** Which of a sample's numbers a series reads: the total down, the upload, or one network's. */
export type SeriesPick = (s: Sample) => number | undefined

export const DOWN: SeriesPick = (s) => s.speed
export const UP: SeriesPick = (s) => s.up
export const NET = (id: number): SeriesPick => (s) => (id in s.nets ? s.nets[id] : undefined)

/** A series' bars from the graph's samples, oldest first; a second with no sample is empty. */
export function barValues(samples: Sample[], pick: SeriesPick, now?: number): (number | null)[] {
  const out: (number | null)[] = []
  const last = now ?? (samples.length ? samples[samples.length - 1].at : 0)
  const bySecond = new Map<number, number>()
  for (const s of samples) {
    const v = pick(s)
    if (v !== undefined) bySecond.set(Math.round(last - s.at), v)
  }
  for (let k = BAR_COUNT - 1; k >= 0; k--) out.push(bySecond.has(k) ? bySecond.get(k)! : null)
  return out
}

/**
 * A network's kind, as the Core reports its adapter. A torrent's networks
 * arrive without one (`per_interface`), so the snapshot's adapter list is
 * asked by id; nothing is guessed from a name.
 */
export function kindOf(s: SourceLink, interfaces: readonly CoreInterface[]): string | undefined {
  return s.kind ?? interfaces.find((i) => i.id === s.interfaceId)?.kind
}

/** A network by its kind, in the one set the product draws networks with. */
export function NetIcon({ kind, size }: { kind?: string; size: number }): JSX.Element {
  const k = (kind ?? '').toLowerCase()
  const icon = k.includes('wifi') || k.includes('wireless') || k.includes('wlan') ? NETWORK_ICON.wifi : k.includes('mobile') || k.includes('cell') || k.includes('wwan') ? NETWORK_ICON.mobile : NETWORK_ICON.wired
  return <Glyph icon={icon} size={size} />
}

/** Networks the rail names; the other carrying ones are counted, and every one is listed in More Details. */
export const RAIL_NETWORKS = 2

/** How much faster a network the rail does not name must be than the slower named one… */
export const RAIL_SWAP_MARGIN = 1.25
/** …and for how long, before it takes that one's place. */
export const RAIL_SWAP_HOLD_MS = 3000

/** The carrying networks the rail names, and a faster one waiting to replace one of them. */
export interface RailPick {
  ids: number[]
  challenger: number | null
  since: number
}

export const NO_RAIL_PICK: RailPick = { ids: [], challenger: null, since: 0 }

/**
 * Which carrying networks the rail names: the strongest [`RAIL_NETWORKS`] by
 * useful speed, kept while they still carry. One not named takes the slower
 * named one's place only after it has been clearly faster
 * ([`RAIL_SWAP_MARGIN`]) for [`RAIL_SWAP_HOLD_MS`], so a short burst does not
 * reorder the line. Speeds only; nothing estimated.
 */
export function pickRail(carrying: SourceLink[], prev: RailPick, now: number): RailPick {
  const speed = new Map(carrying.map((s) => [s.interfaceId, s.speed]))
  let ids = prev.ids.filter((id) => speed.has(id))
  const byRate = [...carrying].sort((a, b) => b.speed - a.speed)
  for (const s of byRate) if (ids.length < RAIL_NETWORKS && !ids.includes(s.interfaceId)) ids.push(s.interfaceId)
  const best = byRate.find((s) => !ids.includes(s.interfaceId))
  if (!best || ids.length < RAIL_NETWORKS) return { ids, challenger: null, since: now }
  const weakest = ids.reduce((w, id) => (speed.get(id)! < speed.get(w)! ? id : w))
  if (best.speed <= speed.get(weakest)! * RAIL_SWAP_MARGIN) return { ids, challenger: null, since: now }
  const since = prev.challenger === best.interfaceId ? prev.since : now
  if (now - since < RAIL_SWAP_HOLD_MS) return { ids, challenger: best.interfaceId, since }
  ids = ids.map((id) => (id === weakest ? best.interfaceId : id))
  return { ids, challenger: null, since: now }
}

/**
 * Volt Boost's rail, above the V: "Volt Boost · N networks active" (`title`,
 * from Volt Boost's telemetry; while two or more carry bytes without it, the
 * same count), up to two networks with their useful speeds, "+N" for the other
 * networks carrying bytes, and while two or more carry, a thin bar of their
 * shares of what they carry together at this moment — never a completion bar,
 * and never presented as the total (that is DOWNLOAD's figure). Only a network
 * carrying bytes now is counted as active: one connected at 0 B/s is not. A
 * network taking part without carrying bytes — benched with its reason,
 * getting a link of its own, rejoining, idle — fills a free place with what is
 * happening to it instead of a speed; past the two places, it is in More
 * Details. One network with nothing else to say (a torrent's) is a single
 * quiet line. "+N" opens More Details at its Networks.
 */
export function VoltRail({ nets, interfaces, title, onMore, t, locale }: { nets: SourceLink[]; interfaces: readonly CoreInterface[]; /** What Volt Boost is doing and how many networks are active; null to say nothing. */ title: string | null; /** Shows every network (More Details → Networks). */ onMore?: () => void; t: T; locale: string }): JSX.Element | null {
  const pick = useRef<RailPick>(NO_RAIL_PICK)
  const carrying = nets.filter((s) => s.speed > 0)
  pick.current = pickRail(carrying, pick.current, Date.now())
  const sum = carrying.reduce((a, s) => a + s.speed, 0)
  const combined = carrying.length >= 2
  // The named carrying networks in the Core's order, so the two do not swap
  // places with every sample; then those with something to say, then the idle.
  const lead = carrying.filter((s) => pick.current.ids.includes(s.interfaceId))
  const more = carrying.filter((s) => !pick.current.ids.includes(s.interfaceId))
  const troubled = nets.filter((s) => s.speed <= 0 && linkProblem(s, t) !== null)
  const idle = nets.filter((s) => s.speed <= 0 && linkProblem(s, t) === null)
  const named = [...lead, ...troubled, ...idle].slice(0, RAIL_NETWORKS)
  const head = title ?? (combined ? `${t('progress.voltBoost')} · ${t('progress.networksActive', { count: carrying.length })}` : null)
  if (!named.length && !head) return null

  const item = (s: SourceLink): JSX.Element => {
    const st = netState(s, t, locale)
    const live = st.tone === 'active'
    return (
      <li key={s.interfaceId} className={`is-${st.tone}`} title={[s.name, s.localIp, live ? null : st.line].filter(Boolean).join(' · ')}>
        <span className="pw-rail-icon">
          <NetIcon kind={kindOf(s, interfaces)} size={ICON.inline} />
        </span>
        <bdi className="pw-rail-name">{s.name}</bdi>
        {live ? (
          <span className="pw-rail-speed num" dir="ltr">
            {rate(s.speed, locale)}
          </span>
        ) : (
          <>
            <span className="pw-rail-word">{st.word}</span>
            {/* Why, in full: the tooltip, what a screen reader reads, and More Details' table. */}
            {!st.speed && <span className="sr-only">{st.line}</span>}
          </>
        )}
      </li>
    )
  }

  // One network carrying, nothing else to say: a single quiet line.
  if (!head && named.length === 1 && carrying.length === 1) {
    return (
      <div className="pw-rail is-single">
        <ul className="pw-rail-nets" aria-label={t('progress.networks')}>
          {item(named[0])}
        </ul>
      </div>
    )
  }
  return (
    <div className={'pw-rail' + (combined ? ' is-boost' : ' is-state')}>
      {head && (
        <p className="pw-rail-title">
          {combined && <Zap size={ICON.control} className="pw-zap" aria-hidden="true" />}
          <span>
            <Isolated text={head} />
          </span>
        </p>
      )}
      {named.length > 0 && (
        <ul className="pw-rail-nets" aria-label={t('progress.networks')}>
          {named.map(item)}
          {more.length > 0 && (
            <li className="pw-rail-more">
              <button
                type="button"
                className="pw-rail-more-btn"
                aria-controls="pw-details"
                aria-label={`${t('progress.moreNetworks', { count: more.length })} · ${t('progress.moreDetails')}`}
                title={`${more.map((s) => `${s.name} ${rate(s.speed, locale)}`).join(', ')} · ${t('progress.moreDetails')} › ${t('progress.networks')}`}
                disabled={!onMore}
                onClick={onMore}
              >
                <bdi dir="ltr">+{integer(more.length, locale)}</bdi>
              </button>
            </li>
          )}
        </ul>
      )}
      {combined && (
        <div className="pw-share" role="img" aria-label={[...lead, ...more].map((s) => `${s.name} ${percent(s.speed / sum, locale)}`).join(', ')}>
          {[...lead, ...more].map((s, i) => (
            <i key={s.interfaceId} className={i === 0 ? 'is-lead' : undefined} style={{ flexGrow: s.speed / sum }} />
          ))}
        </div>
      )}
    </div>
  )
}

/** Energy lines per wing. */
export const WING_LINES = 9

/** Per line: yellow or silver, how bright, how thick, and how far its start sits back from the figure. */
const WING_STYLE: { yellow: boolean; o: number; w: number; back: number }[] = [
  { yellow: false, o: 0.32, w: 0.75, back: 30 },
  { yellow: true, o: 0.95, w: 1.3, back: 6 },
  { yellow: false, o: 0.7, w: 1.05, back: 18 },
  { yellow: true, o: 0.6, w: 0.95, back: 0 },
  { yellow: false, o: 0.88, w: 1.2, back: 10 },
  { yellow: true, o: 0.78, w: 1.1, back: 24 },
  { yellow: false, o: 0.5, w: 0.9, back: 4 },
  { yellow: true, o: 0.42, w: 0.85, back: 14 },
  { yellow: false, o: 0.28, w: 0.7, back: 34 }
]

const WOBBLE = [-6, 4, -2, 6, -4, 3, -1, 5, 0]

type Box = { left: number; right: number; top: number; bottom: number }
type Pt = [number, number]

interface Stream {
  key: string
  /** Which way it runs on screen: in from the left, or in from the right. */
  from: 'l' | 'r'
  d: string
  /** The curve `d` draws: start, two controls, end. */
  p: [Pt, Pt, Pt, Pt]
  yellow: boolean
  o: number
  w: number
  /** Where the fixed data points sit on it. */
  dots: Pt[]
}

function bezier(p0: Pt, c1: Pt, c2: Pt, p1: Pt, t: number): Pt {
  const u = 1 - t
  const a = u * u * u
  const b = 3 * u * u * t
  const c = 3 * u * t * t
  const e = t * t * t
  return [a * p0[0] + b * c1[0] + c * c2[0] + e * p1[0], a * p0[1] + b * c1[1] + c * c2[1] + e * p1[1]]
}

const f1 = (n: number): string => n.toFixed(1)

/**
 * One wing of energy lines: a fan from beside a figure, gathering into the
 * V's arm on that side. Pure geometry from where things are on screen (the
 * figure's box, the V's box, the rail's foot that the lines pass under);
 * nothing here is data — how lit the lines are and whether they move comes
 * from what the transfer is doing, when drawn.
 */
export function wingStreams(side: 'start' | 'end', from: Box, mark: Box, rail: Box | null, ltr = true): Stream[] {
  const leftOfMark = (side === 'start') === ltr
  const mw = mark.right - mark.left
  const mh = mark.bottom - mark.top
  // A line never starts inside the rail's span above the V: where the rail
  // reaches over the wing's start, the wing starts under it.
  const under = rail ? rail.bottom + 4 : -Infinity
  const startX = leftOfMark ? from.right + 10 : from.left - 10
  const overlaps = !!rail && (leftOfMark ? rail.left < startX + 40 : rail.right > startX - 40)
  const top = Math.max(from.top + 2, overlaps ? under : -Infinity)
  const bottom = Math.max(top + 36, from.bottom + 8, mark.top + mh * 0.8)
  const out: Stream[] = []
  for (let j = 0; j < WING_LINES; j++) {
    const st = WING_STYLE[j]
    const f = j / (WING_LINES - 1)
    const x0 = leftOfMark ? startX + st.back : startX - st.back
    const y0 = top + f * (bottom - top)
    // Into the V's outer arm: higher lines higher on it, all within its upper half.
    const u = 0.06 + f * 0.36
    const x1 = leftOfMark ? mark.left + u * 0.5 * mw - 1 : mark.right - u * 0.5 * mw + 1
    const y1 = mark.top + u * mh
    const dx = x1 - x0
    // The first bend stays under the rail (if there is one), so no line crosses its words.
    const c1: Pt = [x0 + dx * 0.5, Math.max(under, y0 + WOBBLE[j])]
    const c2: Pt = [x1 - dx * 0.22, y1 - (y1 - y0) * 0.04]
    const p0: Pt = [x0, y0]
    const p1: Pt = [x1, y1]
    const dots = [0.18 + 0.08 * (j % 3), 0.46 + 0.06 * (j % 2), 0.74 - 0.04 * (j % 3)].map((t) => bezier(p0, c1, c2, p1, t))
    out.push({
      key: `${side}-${j}`,
      from: leftOfMark ? 'l' : 'r',
      d: `M${f1(x0)},${f1(y0)} C${f1(c1[0])},${f1(c1[1])} ${f1(c2[0])},${f1(c2[1])} ${f1(x1)},${f1(y1)}`,
      p: [p0, c1, c2, p1],
      yellow: st.yellow,
      o: st.o,
      w: st.w,
      dots
    })
  }
  return out
}

/** What the lines say: bytes coming in, going out, nothing moving, or a transfer that has stopped short. */
export type Flow = 'in' | 'out' | 'idle' | 'out-of-service'

/**
 * The hero: the two figures on the outer sides, Volt Boost's rail above the
 * V, and the energy lines from both sides gathering into the V, which fills
 * with the download's progress. Always the same height, whatever the
 * networks, so nothing below it moves when one joins or leaves.
 *
 * The lines are presentation: lit and moving towards the V while bytes
 * arrive, away from it while a finished torrent uploads, still and slate when
 * nothing moves, faint when the transfer failed. Motion only while the
 * window is shown and the system allows motion.
 */
export function ProgressHero({ fraction, start, end, rail, flow, animate }: { fraction: number | null; start: ReactNode; end: ReactNode; rail: ReactNode; flow: Flow; animate: boolean }): JSX.Element {
  const box = useRef<HTMLElement>(null)
  const startRef = useRef<HTMLDivElement>(null)
  const endRef = useRef<HTMLDivElement>(null)
  const railRef = useRef<HTMLDivElement>(null)
  const anchor = useRef<HTMLDivElement>(null)
  const [streams, setStreams] = useState<Stream[]>([])
  const [size, setSize] = useState({ w: 0, h: 0 })

  useLayoutEffect(() => {
    const el = box.current
    if (!el) return
    const measure = (): void => {
      const b = el.getBoundingClientRect()
      const a = anchor.current?.getBoundingClientRect()
      if (!a || b.width === 0) return
      const rel = (r: DOMRect): Box => ({ left: r.left - b.left, right: r.right - b.left, top: r.top - b.top, bottom: r.bottom - b.top })
      const ltr = getComputedStyle(el).direction !== 'rtl'
      const mark = rel(a)
      // The rail's own box, not its slot: an empty rail is no obstacle.
      const railEl = railRef.current?.firstElementChild
      const railBox = railEl ? rel(railEl.getBoundingClientRect()) : null
      const sides: Stream[] = []
      const s = startRef.current?.getBoundingClientRect()
      const e = endRef.current?.getBoundingClientRect()
      if (s && s.width > 0) sides.push(...wingStreams('start', rel(s), mark, railBox, ltr))
      if (e && e.width > 0) sides.push(...wingStreams('end', rel(e), mark, railBox, ltr))
      setSize({ w: b.width, h: b.height })
      setStreams(sides)
    }
    measure()
    if (typeof ResizeObserver === 'undefined') return
    // The hero, and what the lines are drawn between: a figure or the rail
    // changing size (a network joining, a longer speed) redraws them.
    const ro = new ResizeObserver(measure)
    for (const x of [el, startRef.current, endRef.current, railRef.current]) if (x) ro.observe(x)
    return () => ro.disconnect()
  }, [])

  const lit = flow === 'in' || flow === 'out'
  return (
    <section className={`pw-hero is-${flow}`} ref={box}>
      <svg className="pw-streams" width={size.w} height={size.h} aria-hidden="true">
        <defs>
          {(['y', 'w', 'i'] as const).map((c) =>
            (['l', 'r'] as const).map((dir) => (
              <linearGradient key={c + dir} id={`pwf-${c}-${dir}`} x1={dir === 'l' ? 0 : 1} x2={dir === 'l' ? 1 : 0} y1="0" y2="0">
                <stop offset="0" stopColor={`var(--pw-stream-${c})`} stopOpacity="0" />
                <stop offset="0.34" stopColor={`var(--pw-stream-${c})`} stopOpacity="1" />
              </linearGradient>
            ))
          )}
        </defs>
        {streams.map((s) => {
          const cls = (lit ? (s.yellow ? 'pw-stream is-y' : 'pw-stream is-w') : flow === 'out-of-service' ? 'pw-stream is-out' : 'pw-stream is-idle') + ` from-${s.from}`
          return (
            <g key={s.key} className={cls} style={{ '--o': s.o } as React.CSSProperties}>
              <path d={s.d} strokeWidth={s.w} />
              {s.dots.map(([x, y], i) => (
                <circle key={i} cx={f1(x)} cy={f1(y)} r={i === 1 ? 1.6 : 1.15} />
              ))}
            </g>
          )
        })}
      </svg>
      {animate && lit && streams.map((s, n) => s.yellow && <Spark key={s.key} stream={s} n={n} back={flow === 'out'} />)}
      <div ref={startRef} className="pw-fig-slot is-start">
        {start}
      </div>
      <div ref={railRef} className="pw-rail-slot">
        {rail}
      </div>
      <div ref={endRef} className="pw-fig-slot is-end">
        {end}
      </div>
      <div ref={anchor} className={'pw-anchor' + (lit ? ' live' : '')} aria-hidden="true">
        <VoltMark className="pw-volt" id="pw-volt" fill={fraction} />
      </div>
    </section>
  )
}

/** Points a spark's path is cut into: at the hero's size, a few pixels each. */
const SPARK_STEPS = 24

/**
 * A spark running along a lit yellow line into the V (out of it while a
 * finished torrent uploads), at an even speed as SVG's `animateMotion` paced
 * it. It is a `transform` animation of its own small element, which the
 * compositor runs: the page does no work per frame. `animateMotion` re-laid
 * out and repainted the window every frame for the whole transfer (measured
 * on c5: about 56 layouts a second and 1–1.8 CPU-s per download across the
 * renderer and the GPU process).
 */
function Spark({ stream, n, back }: { stream: Stream; n: number; back: boolean }): JSX.Element {
  const ref = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    const el = ref.current
    if (!el || typeof el.animate !== 'function') return
    // Even steps along the curve's length, not its parameter.
    const fine: Pt[] = Array.from({ length: SPARK_STEPS * 4 + 1 }, (_, i) => bezier(...stream.p, i / (SPARK_STEPS * 4)))
    const run = [0]
    for (let i = 1; i < fine.length; i++) run.push(run[i - 1] + Math.hypot(fine[i][0] - fine[i - 1][0], fine[i][1] - fine[i - 1][1]))
    const total = run[run.length - 1] || 1
    const frames: Keyframe[] = []
    for (let k = 0, i = 0; k <= SPARK_STEPS; k++) {
      const want = (k / SPARK_STEPS) * total
      while (i < fine.length - 1 && run[i + 1] < want) i++
      const j = Math.min(i + 1, fine.length - 1)
      const f = run[j] > run[i] ? (want - run[i]) / (run[j] - run[i]) : 0
      const x = fine[i][0] + (fine[j][0] - fine[i][0]) * f
      const y = fine[i][1] + (fine[j][1] - fine[i][1]) * f
      frames.push({ transform: `translate(${f1(x)}px, ${f1(y)}px)` })
    }
    const a = el.animate(frames, {
      duration: (2.1 + (n % 4) * 0.35) * 1000,
      delay: ((n * 0.37) % 1.4) * 1000,
      iterations: Infinity,
      direction: back ? 'reverse' : 'normal',
      easing: 'linear',
      fill: 'backwards'
    })
    return () => a.cancel()
  }, [stream.d, n, back]) // eslint-disable-line react-hooks/exhaustive-deps
  return <i ref={ref} className="pw-spark" style={{ opacity: stream.o }} aria-hidden="true" />
}

/**
 * One of the hero's two figures: a quiet label, a plain value, its last
 * seconds as bars, in a square icon tile — DOWNLOAD on the start side, and
 * UPLOAD, CONNECTIONS or SHARE RATIO on the end side, by what the transfer
 * has. The label is the accessible name of the value.
 */
export function HeroFigure({ icon, label, children, bars, action, className }: { icon: LucideIcon; label: string; children: ReactNode; bars?: (number | null)[]; action?: ReactNode; className?: string }): JSX.Element {
  return (
    <div className={'pw-fig' + (className ? ' ' + className : '')}>
      <span className="pw-fig-icon" aria-hidden="true">
        <Glyph icon={icon} size={ICON.emphasis} />
      </span>
      <dl className="pw-fig-text">
        <dt>{label}</dt>
        <dd>
          {children}
          {action}
        </dd>
      </dl>
      {bars && <ActivityBars values={bars} />}
    </div>
  )
}

/** Whether the user asked the system for less motion. */
export function useReducedMotion(): boolean {
  const [reduced, setReduced] = useState(() => typeof window !== 'undefined' && typeof window.matchMedia === 'function' && window.matchMedia('(prefers-reduced-motion: reduce)').matches)
  useEffect(() => {
    if (typeof window.matchMedia !== 'function') return
    const q = window.matchMedia('(prefers-reduced-motion: reduce)')
    const on = (): void => setReduced(q.matches)
    q.addEventListener?.('change', on)
    return () => q.removeEventListener?.('change', on)
  }, [])
  return reduced
}

/** Whether this window is hidden or minimized now: animation stops while it is. */
export function useHidden(): boolean {
  const [hidden, setHidden] = useState(() => typeof document !== 'undefined' && document.visibilityState === 'hidden')
  useEffect(() => {
    const on = (): void => setHidden(document.visibilityState === 'hidden')
    document.addEventListener('visibilitychange', on)
    return () => document.removeEventListener('visibilitychange', on)
  }, [])
  return hidden
}

/** The first network's line solid, the second dashed, then dotted and dash-dot. */
const DASH = ['', '5 4', '1.5 3.5', '8 3 2 3']

/** A smooth path through points, for drawing only: it passes through every sample unchanged. */
function smooth(points: [number, number][], top: number, bottom: number): string {
  if (points.length < 2) return ''
  let d = `M${points[0][0].toFixed(1)},${points[0][1].toFixed(1)}`
  for (let i = 0; i < points.length - 1; i++) {
    const [x0, y0] = points[Math.max(0, i - 1)]
    const [x1, y1] = points[i]
    const [x2, y2] = points[i + 1]
    const [x3, y3] = points[Math.min(points.length - 1, i + 2)]
    const clamp = (y: number): number => Math.max(top, Math.min(bottom, y))
    const c1x = x1 + (x2 - x0) / 6
    const c1y = clamp(y1 + (y2 - y0) / 6)
    const c2x = x2 - (x3 - x1) / 6
    const c2y = clamp(y2 - (y3 - y1) / 6)
    d += ` C${c1x.toFixed(1)},${c1y.toFixed(1)} ${c2x.toFixed(1)},${c2y.toFixed(1)} ${x2.toFixed(1)},${y2.toFixed(1)}`
  }
  return d
}

/** Runs of samples with no pause in them: a pause is a gap in the line. */
function runs<S extends { at: number }>(list: S[]): S[][] {
  const out: S[][] = []
  for (const s of list) {
    const cur = out[out.length - 1]
    if (cur && s.at - cur[cur.length - 1].at <= GAP_SECONDS) cur.push(s)
    else out.push([s])
  }
  return out
}

/**
 * The networks the graph draws a line for: all of them up to four; past
 * that the strongest three now. The total is always drawn, and it is the
 * whole of it — nothing is merged or estimated.
 */
export function graphedNetworks(nets: SourceLink[]): SourceLink[] {
  if (nets.length <= MAX_NETWORKS_SHOWN) return nets
  return [...nets].sort((a, b) => b.speed - a.speed).slice(0, 3)
}

/** Room on the end side of the plot for the scale. */
const AXIS_ROOM = 54

/**
 * Throughput over the last minute: the primary series in Volt yellow —
 * the total download, or a seeding torrent's upload — marked at every other
 * second, and each network beneath it in slate, the first solid, the next
 * dashed. Networks are drawn only beside the download total: the Core gives
 * no per-network upload. The scale is on the end side and is the primary
 * series' own; the legend is its own element under the graph ([`GraphLegend`]).
 */
export function ThroughputGraph({ samples: all, nets, live, primary = DOWN, t, locale }: { samples: Sample[]; nets: SourceLink[]; /** The Core's rate now for the primary series, for the summary. */ live: number; primary?: SeriesPick; t: T; locale: string }): JSX.Element {
  // Only the seconds that have the primary series: an upload graph never
  // borrows a download sample's zero.
  const samples = useMemo(() => (primary === DOWN ? all : all.flatMap((s) => (primary(s) === undefined ? [] : [{ ...s, speed: primary(s)!, nets: {} as Record<number, number> }]))), [all, primary])
  const box = useRef<HTMLDivElement>(null)
  const [size, setSize] = useState({ w: 600, h: 110 })
  useLayoutEffect(() => {
    const el = box.current
    if (!el || typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(([e]) => setSize({ w: Math.max(200, e.contentRect.width), h: Math.max(48, e.contentRect.height) }))
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  const { w, h } = size
  const top = useRef(1)
  const visible = samples.length ? samples.filter((s) => samples[samples.length - 1].at - s.at <= HISTORY_SECONDS) : samples
  const max = ceiling(visible, top.current)
  top.current = max
  const last = visible.length ? visible[visible.length - 1].at : 0
  const plotW = w - AXIS_ROOM
  const pad = 6
  const x = (at: number): number => plotW - ((last - at) / HISTORY_SECONDS) * plotW
  const y = (v: number): number => h - pad - (v / max) * (h - pad * 2)
  const lines = primary === DOWN ? graphedNetworks(nets) : []
  const speeds = visible.map((s) => s.speed)
  const peak = speeds.length ? Math.max(...speeds) : 0
  const average = speeds.length ? speeds.reduce((a, b) => a + b, 0) / speeds.length : 0
  const summary = t('progress.chartSummary', { current: rate(live, locale), peak: rate(peak, locale), average: rate(average, locale) })
  const segments = useMemo(() => runs(visible), [visible])
  // The total's marks: every other whole second, so they stay put as the
  // line moves on instead of shimmering from sample to sample.
  const marks = visible
    .filter((s) => Math.round(s.at) % 2 === 0)
    .map((s) => `M${x(s.at).toFixed(1)},${y(s.speed).toFixed(1)}h0`)
    .join('')
  return (
    <section className="pw-graph" aria-label={t('progress.graph')}>
      <div ref={box} className="pw-graph-box">
        <svg width={w} height={h} viewBox={`0 0 ${w} ${h}`} role="img" aria-label={summary}>
          {[0, 0.25, 0.5, 0.75, 1].map((f) => (
            <line key={`h${f}`} x1={0} x2={plotW} y1={y(max * f)} y2={y(max * f)} className={'pw-gridline' + (f === 0 ? ' is-base' : '')} />
          ))}
          {Array.from({ length: 13 }, (_, i) => (plotW / 12) * i).map((gx, i) => (
            <line key={`v${i}`} x1={gx} x2={gx} y1={pad} y2={h - pad} className="pw-gridline" />
          ))}
          {lines.map((n, k) =>
            segments.map((run, r) => {
              const pts: [number, number][] = run.filter((s) => n.interfaceId in s.nets).map((s) => [x(s.at), y(s.nets[n.interfaceId])])
              return <path key={`${n.interfaceId}-${r}`} d={smooth(pts, pad, h - pad)} className={`pw-line-net n${k % 4}`} strokeDasharray={DASH[k % 4] || undefined} />
            })
          )}
          {segments.map((run, r) => {
            const d = smooth(
              run.map((s) => [x(s.at), y(s.speed)]),
              pad,
              h - pad
            )
            return (
              <g key={`t${r}`}>
                <path d={d} className="pw-line-glow" />
                <path d={d} className="pw-line-total" />
              </g>
            )
          })}
          <path d={marks} className="pw-line-marks" />
          {[1, 0.5, 0].map((f) => (
            <text key={f} x={plotW + 10} y={y(max * f) + 4} className="pw-axis-label" direction="ltr">
              {f === 0 ? '0' : axisLabel(max * f, locale)}
            </text>
          ))}
        </svg>
      </div>
    </section>
  )
}

/**
 * What the graph's lines are, with each one's speed now:
 * "Total (13.8 MB/s)   Ethernet (6.4 MB/s)   Wi-Fi (7.4 MB/s)".
 */
export function GraphLegend({ nets, live, upload = false, t, locale }: { nets: SourceLink[]; live: number; /** The primary line is a seeding torrent's upload. */ upload?: boolean; t: T; locale: string }): JSX.Element {
  const lines = upload ? [] : graphedNetworks(nets)
  const entry = (name: ReactNode, speed: number): ReactNode => {
    const parts = t('progress.legend.item', { name: '\u0001', speed: '\u0002' }).split(/([\u0001\u0002])/)
    return parts.map((p, i) =>
      p === '\u0001' ? (
        <bdi key={i}>{name}</bdi>
      ) : p === '\u0002' ? (
        <span key={i} className="num" dir="ltr">
          {rate(speed, locale)}
        </span>
      ) : (
        p
      )
    )
  }
  return (
    <ul className={'pw-legend' + (lines.length > 2 ? ' is-many' : '')}>
      <li className="total">
        <i aria-hidden="true" />
        <span>{entry(t(upload ? 'progress.upload' : 'progress.legend.total'), live)}</span>
      </li>
      {lines.map((n, k) => (
        <li key={n.interfaceId} className={`net n${k % 4}`}>
          <i aria-hidden="true" />
          <span>{entry(n.name, n.speed)}</span>
        </li>
      ))}
    </ul>
  )
}

/** The host a download comes from, never the path, query or a login. */
export function sourceHost(url: string): string {
  try {
    return new URL(url).host
  } catch {
    return ''
  }
}

const REASON: Record<string, MessageKey> = {
  probe: 'progress.reason.probe',
  no_gain: 'progress.reason.noGain',
  loss: 'progress.reason.loss',
  throttled: 'progress.reason.throttled',
  errors: 'progress.reason.errors',
  disk_pressure: 'progress.reason.disk',
  little_remaining: 'progress.reason.remaining',
  budget: 'progress.reason.budget'
}

function ago(ms: number, t: T): string {
  const s = Math.round(ms / 1000)
  return s < 60 ? t('progress.secondsAgo', { count: s }) : t('progress.minutesAgo', { count: Math.round(s / 60) })
}

/**
 * Connections in use against Volt Boost's target, both as the Core reports
 * them now (`active_connections`: requests in flight; `target_connections`:
 * the level the controller has set). When the target is lowered, a
 * connection finishes the piece it is reading before it closes, so for a
 * moment more are in use than the target: said as "N closing", not left to
 * look like a contradiction. The figures themselves are the Core's, as sent.
 */
export function connectionLevel(active: number, target: number | undefined, t: T): string {
  const level = target ?? active
  const base = `${active} / ${level}`
  return active > level ? `${base} · ${t('progress.connectionsClosing', { count: active - level })}` : base
}

/**
 * What an expert asks: wire against useful, efficiency, control, resume. Each
 * figure says, on hover (and to a screen reader), what it counts and over
 * what time: the two speeds are the last three seconds, efficiency and
 * redundant traffic the whole attempt, so efficiency is not useful ÷ wire.
 */
export function DetailsPanel({ d, details, t, locale, extra = [] }: { d: DownloadItem; details: CoreDetails | null; t: T; locale: string; extra?: [string, string][] }): JSX.Element {
  const b = d.boost
  const w = b?.wire
  const efficiency = w && w.received_bytes > 0 ? w.useful_bytes / w.received_bytes : null
  const redundant = w && w.received_bytes > 0 ? w.redundant_bytes / w.received_bytes : null
  const running = isRunning(d)
  // Known only once the server has been asked (a probe records its final
  // address); before that, range support reads false and says nothing.
  const asked = !!details?.final_url
  const resume = d.restartsOnResume
    ? t('progress.resumeRestarts')
    : details && asked
      ? details.range_capable
        ? t('progress.resumeYes')
        : t('progress.resumeNo')
      : '—'
  const change = b?.last_change
  const rows: [string, string, string?][] = [
    [t('progress.usefulSpeed'), running ? rate(d.speed, locale) : '—', t('progress.usefulSpeedTip')],
    [t('progress.wireSpeed'), running && b?.wire_bps !== undefined ? rate(b.wire_bps, locale) : '—', t('progress.wireSpeedTip')],
    [t('progress.efficiency'), efficiency === null ? '—' : percent(efficiency, locale), t('progress.efficiencyTip')],
    [t('progress.redundant'), redundant === null ? '—' : percent(redundant, locale), t('progress.redundantTip')],
    [t('progress.connectionsLevel'), b && running ? connectionLevel(b.active_connections, b.target_connections, t) : '—', t('progress.connectionsLevelTip')],
    [
      t('progress.lastChange'),
      change ? t('progress.lastChangeValue', { from: change.from, to: change.to, reason: REASON[change.reason] ? t(REASON[change.reason]) : change.reason, ago: ago(change.ago_ms, t) }) : '—'
    ],
    [t('progress.resume'), resume],
    [t('progress.retries'), d.retry ? String(Math.max(0, d.retry.attempt - 1)) : '0'],
    ...extra
  ]
  return (
    <dl className="pw-grid pw-details" aria-label={t('progress.detailsTitle')}>
      {rows.map(([k, v, tip]) => (
        <div key={k} className="pw-row">
          <dt title={tip}>
            {k}
            {tip && <span className="sr-only">. {tip}</span>}
          </dt>
          <dd dir="auto">{v}</dd>
        </div>
      ))}
    </dl>
  )
}

/**
 * Every network taking part, in full: the whole adapter name, its address,
 * speed, share of the useful speed they carry together, and what it is doing.
 * Where a network the rail leaves out (past two) is read, and where a long
 * adapter name is written out. A network not carrying bytes now has no share
 * ("—"), and says what it is doing instead of "Active".
 */
export function NetworkTable({ nets, t, locale }: { nets: SourceLink[]; t: T; locale: string }): JSX.Element | null {
  if (!nets.length) return null
  const total = nets.reduce((a, s) => a + s.speed, 0)
  return (
    <table id="pw-md-networks" className="pw-nettable" tabIndex={-1}>
      <caption>{t('progress.networks')}</caption>
      <tbody>
        {nets.map((s) => {
          const st = netState(s, t, locale)
          return (
            <tr key={s.interfaceId}>
              <th scope="row">
                <bdi>{s.name}</bdi>
                {s.localIp && <span className="muted num" dir="ltr"> {s.localIp}</span>}
              </th>
              <td className="num" dir="ltr">{rate(s.speed, locale)}</td>
              <td className="num">{total > 0 && s.speed > 0 ? percent(s.speed / total, locale) : '—'}</td>
              <td>{st.speed ? st.word : st.line}</td>
            </tr>
          )
        })}
      </tbody>
    </table>
  )
}
