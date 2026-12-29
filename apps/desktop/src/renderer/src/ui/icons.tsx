// SPDX-License-Identifier: AGPL-3.0-only
/**
 * VoltGet's icon language: one family (lucide, drawn at one stroke weight),
 * four sizes, and one glyph per action or meaning in every window.
 *
 *   16  inline: table cells, status, sidebar, status bar, menus
 *   18  controls: toolbar and every button
 *   20  emphasis: the four figures of a Progress window and the completion
 *       window's scan panel
 *   32  file: the one prominent object in a window (the completion window's
 *       file); a network's icon in the Progress hero is sized there, near it
 *
 * Outline is the rule. Play, Pause and Stop are drawn filled wherever they
 * appear, because a filled triangle or pair of bars is recognised at a
 * glance; the button around them, not the glyph, is what makes one primary.
 * Colour comes from the control (neutral, or Volt yellow for a primary
 * action, an active state or Volt Boost) or from a meaning (green for
 * completed, verified and clean only), never from the glyph itself.
 *
 * None of these is directional except the chevrons, which mirror in RTL
 * (`flip-rtl`); a Play triangle keeps pointing the way media players do.
 *
 * One glyph is VoltGet's own, drawn on lucide's grid and stroke so it sits
 * among them as one of the family: Torrent Settings (`TorrentExchange`).
 */

import type { LucideIcon, LucideProps } from 'lucide-react'
import { createLucideIcon } from 'lucide-react'
import { Activity, ArrowDown, ArrowUp, Ban, CheckCircle2, Clock, Cloud, EthernetPort, FileText, Folder, FolderOpen, Gauge, Globe, History, Info, Layers, Link2, Network, Pause, Play, RadioTower, Repeat, ShieldCheck, Signal, SlidersHorizontal, Square, Trash2, Upload, Users, UserCheck, Wifi } from 'lucide-react'

export const ICON = { inline: 16, control: 18, emphasis: 20, file: 32 } as const

/**
 * Torrent Settings — the owner-approved A3 "piece exchange": three pieces of
 * data, two of them passing to the third. The owner's 24-unit drawing, kept
 * as composed, with optical corrections so it holds at 16 and 18 px beside
 * lucide's glyphs: drawn 1.2× about the grid's centre, to the family's live
 * area (≈3–21) at the family's stroke, so it weighs what its neighbours do;
 * chevron arrowheads rather than bars; and a gap between each arrow and the
 * piece it points at (the drawing's heads touched it). Not a magnet, not a
 * gear: it opens the settings every torrent shares, not a torrent.
 */
export const TorrentExchange: LucideIcon = createLucideIcon('torrent-exchange', [
  ['rect', { x: '12.96', y: '3.12', width: '7.2', height: '4.56', rx: '0.9', key: 'a3-piece-1' }],
  ['rect', { x: '3.12', y: '10.08', width: '7.56', height: '5.04', rx: '0.9', key: 'a3-piece-2' }],
  ['rect', { x: '14.16', y: '16.08', width: '6.96', height: '4.8', rx: '0.9', key: 'a3-piece-3' }],
  ['path', { d: 'M10.32 5.4c-1.56.18-2.88.96-3.72 2.1', key: 'a3-arc-1' }],
  ['path', { d: 'M8.4 7.2 6.6 7.5 6.36 5.76', key: 'a3-head-1' }],
  ['path', { d: 'M11.52 19.56c-1.44-.12-2.7-.72-3.54-1.74', key: 'a3-arc-2' }],
  ['path', { d: 'M7.8 19.62 7.98 17.82 9.78 18', key: 'a3-head-2' }]
])

/** The stroke every icon is drawn with (see `.lucide` in desktop.css). */
export const STROKE = 1.75

/** The one glyph for each action, wherever it appears. */
export const ACTION_ICON = {
  resume: Play,
  pause: Pause,
  stop: Square,
  cancel: Ban,
  openFolder: FolderOpen,
  remove: Trash2,
  properties: Info,
  details: FileText,
  showProgress: Gauge,
  /** A download's specialist controls (its Properties, as Advanced Settings). */
  advanced: SlidersHorizontal,
  /** Check Files Again: the same glyph as the menu command. */
  recheck: ShieldCheck,
  /** The settings every torrent shares (Options › Torrents) — never one torrent's. */
  torrentSettings: TorrentExchange
} as const satisfies Record<string, LucideIcon>

/**
 * The one glyph for each transfer figure, wherever a window states it: the
 * direction of a rate, a connection count, a ratio, a swarm. Bare outline
 * glyphs; where a figure needs weight, its square tile gives it, never a
 * circle around the glyph.
 */
export const FIGURE_ICON = {
  download: ArrowDown,
  upload: ArrowUp,
  connections: Layers,
  ratio: Repeat,
  uploaded: Upload,
  peers: Users,
  seeds: UserCheck,
  seedingTime: Clock
} as const satisfies Record<string, LucideIcon>

/**
 * The one glyph for each section of a download's Advanced Settings, in its
 * sidebar: the same outline family, at the inline size, beside the section's
 * name (never instead of it).
 */
export const SECTION_ICON = {
  general: Info,
  transfer: Gauge,
  connections: Layers,
  network: Network,
  files: Folder,
  peers: Users,
  trackers: RadioTower,
  seeding: Upload,
  health: Activity,
  debrid: Cloud,
  sources: Link2,
  source: Globe,
  content: ShieldCheck,
  history: History
} as const satisfies Record<string, LucideIcon>

/**
 * The one glyph for each meaning a window states, wherever it states it: a
 * finished download, a source the Core verified, a scan that found nothing.
 */
export const STATUS_ICON = {
  complete: CheckCircle2,
  verified: ShieldCheck,
  clean: ShieldCheck
} as const satisfies Record<string, LucideIcon>

/**
 * A network by its kind, as the system draws it: a cable's port, the Wi-Fi
 * arcs, a phone's bars. One set, so a wired and a wireless link side by side
 * read as two of the same thing.
 */
export const NETWORK_ICON = {
  wired: EthernetPort,
  wifi: Wifi,
  mobile: Signal
} as const satisfies Record<string, LucideIcon>

/** Glyphs drawn filled: the transport controls. */
const FILLED: ReadonlySet<LucideIcon> = new Set<LucideIcon>([Play, Pause, Square])

export const isFilled = (icon: LucideIcon): boolean => FILLED.has(icon)

/** An icon at one of the sizes, filled if it is a transport control. Decorative: its control carries the name. */
export function Glyph({ icon: Icon, size = ICON.control, className, ...rest }: { icon: LucideIcon; size?: number; className?: string } & Omit<LucideProps, 'ref'>): JSX.Element {
  const filled = isFilled(Icon)
  return <Icon size={size} strokeWidth={STROKE} className={(filled ? 'glyph-filled' : '') + (className ? ' ' + className : '')} aria-hidden="true" {...rest} />
}
