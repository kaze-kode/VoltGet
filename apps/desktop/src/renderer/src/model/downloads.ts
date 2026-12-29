// SPDX-License-Identifier: AGPL-3.0-only
/**
 * How downloads are presented and filtered. Pure functions over the Core's
 * view, shared by the table, the sidebar, the status bar and the tests.
 */

import type { MessageKey } from '../i18n'
import type { Priority } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'
import { MAIN_QUEUE, type CoreCategory, type CoreQueue } from '../tauri/power'
import { allows, presentation, STATUS, type StatusBucket } from './status'
import { PROTOCOLS, type ProtocolGroup, type TransferProtocol } from './transfer'
import type { SearchQuery, TransferKind } from '../tauri/platform'

/** Highest first, as menus list them. */
export const PRIORITIES: readonly Priority[] = ['high', 'normal', 'low']

export const PRIORITY_LABEL: Record<Priority, MessageKey> = {
  high: 'priority.high',
  normal: 'priority.normal',
  low: 'priority.low'
}

/** Priority means something only while a download can still run. */
export const hasPriority = (d: DownloadItem): boolean => allows(d, 'setPriority')

/** So does a download's own speed limit. */
export const hasLimit = (d: DownloadItem): boolean => allows(d, 'setLimit')

/**
 * Binary units, as every size and speed in VoltGet is shown (1 MB = 1024 KB,
 * like Windows Explorer). A limit built from these reads back exactly as it
 * was chosen: 5 MB/s, never 4.77 MB/s.
 */
export const KB = 1024
export const MB = 1024 * KB

/**
 * What a torrent has given back: bytes sent over bytes received.
 *
 * Zero for anything that is not a torrent, and for a torrent that has
 * received nothing — a ratio against no download is not a large number, it is
 * no number at all.
 */
export const shareRatio = (d: DownloadItem): number => {
  const received = d.done || 0
  const sent = d.torrent?.uploaded_bytes ?? 0
  return received > 0 ? sent / received : 0
}
/** The speed limits every menu offers, in bytes per second. */
export const SPEED_PRESETS: readonly number[] = [512 * KB, 1 * MB, 2 * MB, 5 * MB, 10 * MB, 20 * MB, 50 * MB]

export const isRunning = (d: DownloadItem): boolean => d.state === 'downloading' || d.state === 'probing' || d.state === 'verifying'

/**
 * A finished torrent still in the seeding line: uploading, or waiting for a
 * seeding slot. It is Completed; it is not an active download.
 */
export const isSeeding = (d: DownloadItem): boolean => d.state === 'completed' && !!d.torrent && (d.torrent.phase === 'seeding' || !!d.torrent.seed_waiting)

// ── filtering ──────────────────────────────────────────────────────────────

/** A status filter is a bucket of the status table, or everything. */
export type StatusFilter = 'all' | StatusBucket

const BUCKETS: readonly StatusFilter[] = ['all', 'active', 'queued', 'paused', 'completed', 'seeding', 'failed']

/**
 * The status filters this build offers.
 *
 * Seeding appears when a transfer can actually be in it: a finished torrent
 * seeds by the rule set in Options or by hand, so the filter is offered.
 * A status still marked `future` (nothing reports it) is never offered.
 */
export const STATUS_FILTERS: readonly StatusFilter[] = BUCKETS.filter((b) => b !== 'seeding' || !STATUS.seeding.future)

/** `all`, or one protocol group (web, media, and torrent once it exists). */
export type ProtocolFilter = 'all' | ProtocolGroup

export const matchesProtocol = (d: DownloadItem, f: ProtocolFilter): boolean => f === 'all' || PROTOCOLS[d.protocol].group === f

/**
 * A torrent that is seeding has finished downloading: it is Completed, and
 * Seeding narrows Completed to the torrents still uploading.
 */
export function matchesStatus(d: DownloadItem, f: StatusFilter): boolean {
  if (f === 'all') return true
  const bucket = presentation(d).bucket
  return bucket === f || (f === 'completed' && bucket === 'seeding')
}

/**
 * The status views the sidebar offers, in order. Seeding is not one: it is a
 * torrent's refinement of Completed, offered above the table when the type
 * filter is Torrents (`refinements`).
 */
export const NAV_STATUSES: readonly StatusFilter[] = ['all', 'active', 'queued', 'paused', 'completed', 'failed']

/**
 * The status chips above the table, if any. The sidebar owns status
 * navigation, so in its Downloads views the only chip is the one a type
 * adds (Seeding for torrents); in a category, queue, tag or saved filter —
 * where the sidebar has no status — the chips narrow that scope.
 */
export function refinements(scope: Scope, protocol: ProtocolFilter): readonly StatusFilter[] {
  const seeding = protocol === 'torrent' && STATUS_FILTERS.includes('seeding')
  if (scope.kind === 'all') return seeding ? ['seeding'] : []
  return seeding ? [...NAV_STATUSES, 'seeding'] : NAV_STATUSES
}

/**
 * Where the sidebar points: everything (its Downloads views), one category,
 * one queue, one tag, or one saved filter. A kind of transfer is not a place:
 * torrents are downloads, narrowed by the type filter like any other kind.
 */
export type Scope =
  | { kind: 'all' }
  | { kind: 'category'; id: string }
  | { kind: 'queue'; id: number }
  | { kind: 'tag'; tag: string }
  | { kind: 'filter'; id: number; query: SearchQuery }

export function inScope(d: DownloadItem, s: Scope): boolean {
  switch (s.kind) {
    case 'all':
      return true
    case 'category':
      return d.categoryId === s.id
    case 'queue':
      return d.queueId === s.id
    case 'tag':
      return hasTag(d, s.tag)
    case 'filter':
      return matchesQuery(d, s.query)
  }
}

const tagKey = (t: string): string => t.trim().toLocaleLowerCase()

export function hasTag(d: DownloadItem, tag: string): boolean {
  const k = tagKey(tag)
  return d.tags.some((t) => tagKey(t) === k)
}

/** Every tag in use, each once, in the case first seen, sorted. */
export function tagsInUse(list: readonly DownloadItem[]): string[] {
  const seen = new Map<string, string>()
  for (const d of list) for (const t of d.tags) if (!seen.has(tagKey(t))) seen.set(tagKey(t), t)
  return [...seen.values()].sort((a, b) => a.localeCompare(b))
}

const KIND_OF: Record<TransferProtocol, TransferKind> = { http: 'http', https: 'http', ftp: 'ftp', media: 'media', bittorrent: 'torrent' }

/**
 * A saved filter, as the Core's search reads it (`organize::matches`): every
 * part that is set must hold, and a size nobody knows matches no size bound.
 */
export function matchesQuery(d: DownloadItem, q: SearchQuery): boolean {
  if (q.text) {
    const hay = [d.name, host(d.url), d.categoryId, ...d.tags].join('\n').toLocaleLowerCase()
    if (!q.text.toLocaleLowerCase().split(/\s+/).filter(Boolean).every((w) => hay.includes(w))) return false
  }
  if (q.domain) {
    const h = host(d.url).toLocaleLowerCase()
    const want = q.domain.toLocaleLowerCase()
    if (h !== want && !h.endsWith('.' + want)) return false
  }
  if (q.states?.length && !q.states.includes(d.state)) return false
  if (q.kinds?.length) {
    const kind: TransferKind = d.debrid ? 'debrid' : KIND_OF[d.protocol]
    if (!q.kinds.includes(kind)) return false
  }
  if (q.category && q.category.toLocaleLowerCase() !== d.categoryId.toLocaleLowerCase()) return false
  if (q.tags?.length && !q.tags.every((t) => hasTag(d, t))) return false
  const created = Math.floor(d.addedAt / 1000)
  if (q.created_from != null && created < q.created_from) return false
  if (q.created_to != null && created >= q.created_to) return false
  if (q.min_bytes != null || q.max_bytes != null) {
    if (d.total == null) return false
    if (q.min_bytes != null && d.total < q.min_bytes) return false
    if (q.max_bytes != null && d.total > q.max_bytes) return false
  }
  return true
}

/** Parsing a URL is the costly part of searching a large library; a URL's host never changes. */
const hosts = new Map<string, string>()

export function host(url: string): string {
  const hit = hosts.get(url)
  if (hit !== undefined) return hit
  let h = ''
  try {
    h = new URL(url).hostname
  } catch {
    h = ''
  }
  if (hosts.size > 50_000) hosts.clear()
  hosts.set(url, h)
  return h
}

export interface SearchContext {
  categoryName: (id: string) => string
  queueName: (id: number) => string
}

/**
 * Plain case-insensitive substring search over what the user can see:
 * name, host, category, queue, folder. Every term must match somewhere, so
 * "ubuntu iso" narrows rather than widens.
 */
export function matchesSearch(d: DownloadItem, query: string, ctx: SearchContext): boolean {
  return matchesTerms(d, searchTerms(query), ctx)
}

const searchTerms = (query: string): string[] => query.toLocaleLowerCase().split(/\s+/).filter(Boolean)

function matchesTerms(d: DownloadItem, terms: readonly string[], ctx: SearchContext): boolean {
  if (!terms.length) return true
  const hay = [d.name, host(d.url), ctx.categoryName(d.categoryId), ctx.queueName(d.queueId), d.destination, ...d.tags]
    .join('\n')
    .toLocaleLowerCase()
  return terms.every((t) => hay.includes(t))
}

/**
 * What the list shows: the sidebar's scope, then each facet, then the search.
 * Facets compose — Video + Active + Web + "ubuntu" — and a new facet is one
 * more field and one more predicate here, not a new filter system.
 */
export interface ViewFilter {
  scope: Scope
  status: StatusFilter
  protocol?: ProtocolFilter
  query: string
}

export function applyFilter(list: readonly DownloadItem[], f: ViewFilter, ctx: SearchContext): DownloadItem[] {
  const terms = searchTerms(f.query)
  const protocol = f.protocol ?? 'all'
  return list.filter((d) => inScope(d, f.scope) && matchesStatus(d, f.status) && matchesProtocol(d, protocol) && matchesTerms(d, terms, ctx))
}

export interface Counts {
  status: Record<StatusFilter, number>
  category: Map<string, number>
  queue: Map<number, number>
}

const noStatus = (): Record<StatusFilter, number> => ({ all: 0, active: 0, queued: 0, paused: 0, completed: 0, seeding: 0, failed: 0 })

export function counts(list: readonly DownloadItem[]): Counts {
  const status = noStatus()
  const category = new Map<string, number>()
  const queue = new Map<number, number>()
  for (const d of list) {
    const bucket = presentation(d).bucket
    status.all++
    status[bucket]++
    // Seeding is finished downloading: Completed counts it too.
    if (bucket === 'seeding') status.completed++
    category.set(d.categoryId, (category.get(d.categoryId) ?? 0) + 1)
    queue.set(d.queueId, (queue.get(d.queueId) ?? 0) + 1)
  }
  return { status, category, queue }
}

// ── names the Core gave defaults for ───────────────────────────────────────

const BUILTIN_CATEGORY: Record<string, [string, MessageKey]> = {
  documents: ['Documents', 'category.documents'],
  video: ['Video', 'category.video'],
  audio: ['Audio', 'category.audio'],
  archives: ['Archives', 'category.archives'],
  applications: ['Applications', 'category.applications'],
  other: ['Other', 'category.other']
}

/**
 * A category's display name. Built-in categories still carrying their
 * default English name are shown in the user's language; a name the user
 * chose is shown as typed.
 */
export function categoryLabel(c: Pick<CoreCategory, 'id' | 'name' | 'builtin'>, t: (k: MessageKey) => string): string {
  const b = BUILTIN_CATEGORY[c.id]
  return c.builtin && b && c.name === b[0] ? t(b[1]) : c.name
}

/** The main queue keeps its localised name until the user renames it. */
export function queueLabel(q: Pick<CoreQueue, 'id' | 'name'>, t: (k: MessageKey) => string): string {
  return q.id === MAIN_QUEUE && q.name === 'Main' ? t('queue.main') : q.name
}

/** The file type shown in the table: the extension, upper-cased. */
export function fileType(name: string): string {
  const m = /\.([A-Za-z0-9]{1,8})$/.exec(name)
  return m ? m[1].toUpperCase() : ''
}
