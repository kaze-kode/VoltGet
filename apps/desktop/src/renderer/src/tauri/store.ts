// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The renderer's view of the Core, for every window.
 *
 * ```text
 *   React ──► commands (invoke) ──► voltget-app-api ──► Core
 *         ◄── CoreStore ◄── voltget:// events + get_snapshot
 * ```
 *
 * * **The Core is authoritative.** Lifecycle events and
 *   `configuration_changed` re-read the snapshot (coalesced); only progress
 *   numbers are patched in place, into the one row they are about.
 * * **Rows keep their identity.** A progress event replaces one row object
 *   and leaves the others untouched, so a memoised table row re-renders only
 *   when its own download changed.
 * * **One publish per frame.** However many progress events arrive, React
 *   sees at most one new snapshot per animation frame, and the patches are
 *   applied together then: an event costs a map insert, not a copy of the
 *   library.
 * * **Structure vs. numbers.** `structure` changes when anything that decides
 *   which rows show and in what order changes (a resync, a state change, a
 *   retry flag). A progress frame that only moves numbers leaves it alone, so
 *   the main window re-filters and re-sorts only when it must.
 *
 * Each window has its own store; they are views of the same Core, never
 * copies that could drift apart.
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import {
  EXPECTED_CONTRACT_VERSION,
  type CoreDownloadState,
  type CoreError,
  type CoreRetry,
  type CoreInterface,
  type CoreProgress,
  type CoreSettings,
  type CoreSnapshot,
  type CoreSummary,
  type CoreArchiveSummary,
  type CoreScanSummary,
  type CoreSourcePresentation,
  type CoreDebridSummary,
  type CoreTorrentSummary,
  type CoreVoltBoost,
  type Priority
} from './contract'
import type { CompletionAction, CoreCategory, CoreQueue, CoreScheduleRule, WaitReason } from './power'
import type { QuotaWarning } from './quota'
import { protocolFor, type TransferProtocol, type TransferRoute } from '../model/transfer'

export interface SourceLink {
  interfaceId: number
  name: string
  /** `ethernet`, `wifi`, `mobile`, … as the Core reports the adapter. */
  kind?: string
  localIp: string | null
  speed: number
  bytes: number
  connections: number
  /** From the engine, when it reports them. */
  state?: import('./contract').LinkState
  target?: number
  errors?: number
  failovers?: number
  rejoins?: number
  /** Why the link is out, while it is benched. */
  failure?: import('./contract').LinkFailure | null
  /** Its own link, when the download's is not valid on this network. */
  source?: import('./contract').LinkSource | null
}

/**
 * One transfer as the UI shows it. Protocol-neutral: what a row offers comes
 * from `protocol`'s capabilities (`model/transfer.ts`), not from its URL.
 */
/** What finishing a media download is doing (`CoreEvent::MediaPhase`). */
export interface MediaPhaseState {
  phase: 'merging' | 'converting' | 'verifying'
  /** 0..1 when it can be measured (an MP3 encode). */
  fraction: number | null
}

export interface DownloadItem {
  /** While a media download is being finished: merging, converting or checking. */
  mediaPhase?: MediaPhaseState | null
  /** The total is an estimate (a stream's segments so far), not a size the server stated. */
  totalIsEstimate?: boolean
  id: number
  protocol: TransferProtocol
  /** How it reaches its source. A route, not a protocol: see `model/transfer`. */
  route: TransferRoute
  /** The source the user added: a URL today, a magnet or .torrent later. */
  url: string
  name: string
  destination: string
  state: CoreDownloadState
  total: number | null
  done: number
  speed: number
  eta: number | null
  /** Epoch milliseconds. */
  addedAt: number
  error: CoreError | null
  /** Waiting for the user's decision on a plain-HTTP browser download. */
  held: boolean
  retrying: boolean
  /** Resuming this download starts it over (see the Core's `restarts_on_resume`). */
  restartsOnResume: boolean
  queueId: number
  waiting: WaitReason | null
  /** Until when it waits (schedule, quota, retry), epoch ms; null when not known. */
  waitingUntil: number | null
  /** What has arrived can be previewed (media, one file, not finished). */
  previewable: boolean
  /** Its tags (Stage B `organize`). */
  tags: string[]
  /** Waiting to try again: which retry, and when (null: when there is a network). */
  retry: CoreRetry | null
  categoryId: string
  priority: Priority
  /** Its own speed cap in bytes per second, or null for unlimited. */
  limitBps: number | null
  /** A torrent's own upload cap; `null` follows the global one. */
  uploadLimitBps?: number | null
  meteredAvailable: boolean
  boost: CoreVoltBoost | null
  sources: SourceLink[]
  /** Set for a torrent: its phase, its peers and what it has uploaded. */
  torrent: CoreTorrentSummary | null
  /** Set when a debrid account is doing part of the work. */
  debrid: CoreDebridSummary | null
  /**
   * Set once the download has finished and was found to hold an archive.
   * A second operation with a second state: it never moves `state`, `done`
   * or `total`, and its progress is never added to theirs.
   */
  archive: CoreArchiveSummary | null
  /**
   * The malware scan, once the download has finished: a third operation with
   * its own state, never mixed into the download's numbers.
   */
  scan: CoreScanSummary | null
  /** Its exports to cloud destinations, each with its own state; never the download's progress. */
  exports: import('./cloud').CoreExportSummary[]
  /** The Cloud account file it downloads, when the File Explorer made it. */
  cloudFile?: { destination: number; path: string[] } | null
  /** A live stream's capture: what it kept, and why it ended once it has. Absent for everything else. */
  capture?: import('./contract').CoreCaptureSummary | null
  /**
   * How far the provider has got with its own work, 0..1, while it is doing
   * any. Never the download's own progress, and never mixed with it.
   */
  remotePercent: number | null
  /**
   * Who serves it and how that source is doing, as the Core presents it.
   * The label is a site's or provider's name, never a URL: nothing in the
   * UI derives it from the address.
   */
  sourceView: CoreSourcePresentation
  /**
   * Where the file is on disk and being written, in equal slices (0–100 on
   * disk, plus `RANGE_ACTIVE` where a connection writes now), from the
   * Core's ledger. Null when it has none to give (never run, a stream, a
   * restart since it last ran): the bar is then drawn from `done` alone.
   */
  rangeMap: number[] | null
}

/** What a download's source reads as before the Core has said anything. */
export const UNKNOWN_SOURCE: CoreSourcePresentation = { label: null, origin: 'site', health: 'pending' }

export interface CoreView {
  ready: boolean
  /** Set while the last resync failed: the UI says so rather than show stale data. */
  error: string | null
  downloads: DownloadItem[]
  byId: Map<number, DownloadItem>
  queues: CoreQueue[]
  categories: CoreCategory[]
  schedule: CoreScheduleRule[]
  settings: CoreSettings
  interfaces: CoreInterface[]
  defaultDir: string
  /** What is armed for when every download has finished. */
  completionAction: CompletionAction
  /** Bumped when rows appear, go, or change state; not by progress numbers. */
  structure: number
}

const EMPTY_SETTINGS: CoreSettings = {
  global_limit_bps: null,
  global_upload_limit_bps: null,
  acceleration: 'automatic',
  metered_networks: 'ask',
  download_dir: null,
  category_folders: false,
  max_connections_per_download: null,
  proxy: null,
  archive: null
}

export const EMPTY_VIEW: CoreView = {
  ready: false,
  error: null,
  downloads: [],
  byId: new Map(),
  queues: [],
  categories: [],
  schedule: [],
  settings: EMPTY_SETTINGS,
  interfaces: [],
  defaultDir: '',
  completionAction: { kind: 'none' },
  structure: 0
}

function toItem(s: CoreSummary, prev?: DownloadItem): DownloadItem {
  const running = s.state === 'downloading' || s.state === 'probing' || s.state === 'verifying'
  return {
    id: s.id,
    protocol: protocolFor(s.url, s.media, s.torrent),
    // A download the account actually resolved is a debrid one. A record
    // that only says why it was not used is not: it is an ordinary download
    // that happened to be considered.
    route: s.debrid ? 'debrid' : 'native',
    url: s.url,
    name: s.file_name || s.url,
    destination: s.destination,
    state: s.state,
    total: s.total_bytes,
    done: s.downloaded_bytes,
    speed: s.speed_bps,
    eta: s.eta_seconds,
    addedAt: s.created_at_unix * 1000,
    error: s.error,
    held: s.hold === 'insecure_connection',
    retrying: s.retrying === true,
    restartsOnResume: s.restarts_on_resume === true,
    queueId: s.queue_id,
    waiting: s.waiting,
    waitingUntil: s.waiting_until_unix_ms ?? null,
    previewable: s.previewable === true,
    tags: s.tags ?? [],
    retry: s.retry ?? null,
    categoryId: s.category,
    priority: s.priority ?? 'normal',
    limitBps: s.limit_bps ?? null,
    uploadLimitBps: s.upload_limit_bps ?? null,
    meteredAvailable: s.metered_available === true,
    // Live telemetry survives a resync only while the transfer runs; a
    // stopped download showing live numbers would be a claim about the past.
    boost: running ? prev?.boost ?? null : null,
    sources: running ? prev?.sources ?? [] : [],
    torrent: s.torrent ?? null,
    debrid: s.debrid ?? null,
    archive: s.archive ?? null,
    scan: s.scan ?? null,
    exports: s.exports ?? [],
    cloudFile: s.cloud_file ?? null,
    remotePercent: running ? remotePercent(s.debrid) : null,
    sourceView: s.source ?? prev?.sourceView ?? UNKNOWN_SOURCE,
    rangeMap: s.range_map ?? (running ? prev?.rangeMap ?? null : null),
    capture: s.capture ?? null
  }
}

/** The provider's own progress, as a fraction, or null when it is not doing any. */
const remotePercent = (d: CoreDebridSummary | null | undefined): number | null =>
  d && d.remote_progress_permille !== null && d.remote_progress_permille !== undefined
    ? Math.min(1, d.remote_progress_permille / 1000)
    : null

function withProgress(prev: DownloadItem, p: CoreProgress): DownloadItem {
  const boost = p.volt_boost ?? null
  const sources: SourceLink[] = boost
    ? boost.interfaces.map((i) => ({
        interfaceId: i.interface_id,
        name: i.name,
        kind: i.kind,
        localIp: i.local_ip,
        speed: i.useful_bps,
        bytes: p.per_interface.find((c) => c.interface_id === i.interface_id)?.bytes ?? i.bytes ?? 0,
        connections: i.connections,
        state: i.state,
        target: i.target_connections,
        errors: i.errors,
        failovers: i.failovers,
        rejoins: i.rejoins,
        failure: i.failure ?? null,
        source: i.source ?? null
      }))
    : p.per_interface.map((c) => ({ interfaceId: c.interface_id, name: c.interface_name, localIp: null, speed: c.speed_bps, bytes: c.bytes, connections: 0 }))
  return {
    ...prev,
    state: p.state,
    done: p.downloaded_bytes,
    // A live capture has no total to reach, whatever was shown before.
    total: p.capture ? null : p.total_bytes ?? prev.total,
    // A stream's total is reckoned from its segments: an estimate, said so.
    totalIsEstimate: p.capture ? false : p.segments ? true : prev.totalIsEstimate,
    mediaPhase: p.state === 'verifying' ? prev.mediaPhase ?? null : null,
    speed: p.speed_bps,
    eta: p.eta_seconds,
    retrying: p.retrying === true,
    boost,
    sources,
    // A torrent reports its own facts with every reading; keep the last ones
    // when an event carries none, so a row never blinks empty.
    torrent: p.torrent ?? prev.torrent,
    debrid: p.debrid ?? prev.debrid,
    // Extraction reports through the same frames, because it belongs to the
    // same row. It is the only thing in one that moves after a download has
    // finished, and it moves nothing else.
    archive: p.archive ?? prev.archive,
    scan: p.scan ?? prev.scan,
    exports: p.exports ?? prev.exports,
    remotePercent: remotePercent(p.debrid ?? prev.debrid),
    sourceView: p.source ?? prev.sourceView,
    rangeMap: p.range_map ?? prev.rangeMap,
    capture: p.capture ?? prev.capture
  }
}

type Listener = () => void

/** A lifecycle event as a window observed it, for a download's Log. */
export interface LifecycleEvent {
  id: number
  kind: 'created' | 'state' | 'failed' | 'completed' | 'removed'
  state?: CoreDownloadState
  error?: CoreError
  /** Epoch milliseconds when this window received it. */
  at: number
}

export interface StoreOptions {
  /** Windows that show no transfer numbers skip progress events entirely. */
  progress: boolean
}

/** How often a hidden window publishes what changed (it gets no frames). */
export const HIDDEN_PUBLISH_MS = 250

export class CoreStore {
  private view: CoreView = EMPTY_VIEW
  private listeners = new Set<Listener>()
  private unlisten: UnlistenFn[] = []
  private frame: number | null = null
  private resyncTimer: ReturnType<typeof setTimeout> | undefined
  private resyncing = false
  /** Until the first snapshot arrives: the wait before asking again (GUI-029). */
  private firstRetryMs = 0
  private firstRetryTimer: ReturnType<typeof setTimeout> | undefined
  private resyncAgain = false
  private completedListeners = new Set<(id: number) => void>()
  private quotaListeners = new Set<(w: QuotaWarning) => void>()
  private lifecycleListeners = new Set<(e: LifecycleEvent) => void>()
  /** Progress received since the last publish, newest per download. */
  private pending = new Map<number, CoreProgress>()
  private phases = new Map<number, MediaPhaseState>()

  subscribe = (l: Listener): (() => void) => {
    this.listeners.add(l)
    return () => this.listeners.delete(l)
  }

  getSnapshot = (): CoreView => this.view

  onCompleted(cb: (id: number) => void): () => void {
    this.completedListeners.add(cb)
    return () => this.completedListeners.delete(cb)
  }

  /** A data quota passed its warning share, or its limit when it only warns. */
  onQuotaWarning(cb: (w: QuotaWarning) => void): () => void {
    this.quotaListeners.add(cb)
    return () => this.quotaListeners.delete(cb)
  }

  /** Every lifecycle event this window receives from now on. */
  onLifecycle(cb: (e: LifecycleEvent) => void): () => void {
    this.lifecycleListeners.add(cb)
    return () => this.lifecycleListeners.delete(cb)
  }

  private lifecycle(e: Omit<LifecycleEvent, 'at'>): void {
    const ev = { ...e, at: Date.now() }
    for (const cb of this.lifecycleListeners) cb(ev)
  }

  async start(opts: StoreOptions): Promise<void> {
    const version = await invoke<number>('contract_version')
    if (version !== EXPECTED_CONTRACT_VERSION) {
      throw new Error(`Core contract version ${version}, this UI understands ${EXPECTED_CONTRACT_VERSION}`)
    }
    // Every listener is asked for at once and awaited together: one IPC
    // round trip each, in parallel rather than one after another, so a tool
    // window reaches its first paint sooner (GUI-094).
    const pending: Promise<void>[] = []
    const on = async <T>(event: string, cb: (payload: T) => void): Promise<void> => {
      const p = listen<T>(event, (e) => cb(e.payload)).then((u) => void this.unlisten.push(u))
      pending.push(p)
      return p
    }
    if (opts.progress) pending.push(this.enableProgress())
    for (const ev of ['voltget://configuration_changed', 'voltget://desync']) {
      await on(ev, () => this.scheduleResync())
    }
    // Lifecycle events re-read the snapshot and are told to whoever keeps a log.
    await on<{ id: number }>('voltget://download_created', (p) => {
      this.scheduleResync()
      this.lifecycle({ id: p.id, kind: 'created' })
    })
    await on<{ id: number; state: CoreDownloadState }>('voltget://download_state_changed', (p) => {
      this.scheduleResync()
      this.lifecycle({ id: p.id, kind: 'state', state: p.state })
    })
    await on<{ id: number; error: CoreError }>('voltget://download_failed', (p) => {
      this.scheduleResync()
      this.lifecycle({ id: p.id, kind: 'failed', error: p.error })
    })
    await on<{ id: number }>('voltget://download_removed', (p) => {
      this.scheduleResync()
      this.lifecycle({ id: p.id, kind: 'removed' })
    })
    await on<QuotaWarning>('voltget://quota_warning', (w) => {
      this.scheduleResync()
      for (const cb of this.quotaListeners) cb(w)
    })
    // Finishing a media download: which step, and how far when measurable.
    await on<{ id: number; phase: MediaPhaseState['phase']; fraction: number | null }>('voltget://media_phase', (p) => {
      const prev = this.view.byId.get(p.id)
      const phase: MediaPhaseState = { phase: p.phase, fraction: typeof p.fraction === 'number' ? p.fraction : null }
      this.phases.set(p.id, phase)
      if (!prev) return
      const next = { ...prev, mediaPhase: phase }
      const byId = new Map(this.view.byId)
      byId.set(p.id, next)
      this.view = { ...this.view, byId, downloads: this.view.downloads.map((d) => (d.id === p.id ? next : d)) }
      this.schedulePublish()
    })
    await on<{ id: number }>('voltget://download_completed', (p) => {
      this.scheduleResync()
      this.lifecycle({ id: p.id, kind: 'completed' })
      for (const cb of this.completedListeners) cb(p.id)
    })
    await Promise.all(pending)
    await this.resync()
  }

  private progressOn: Promise<void> | null = null

  /**
   * Hear progress events from now on, if this window did not already: a
   * window that starts showing transfer numbers later (Add Download becoming
   * a Progress window, GUI-018) asks for them then.
   */
  enableProgress(): Promise<void> {
    this.progressOn ??= listen<CoreProgress>('voltget://download_progress', (e) => {
      const p = e.payload
      if (!this.view.byId.has(p.id)) return
      this.pending.set(p.id, p)
      this.schedulePublish()
    }).then((u) => void this.unlisten.push(u))
    return this.progressOn
  }

  dispose(): void {
    this.unlisten.forEach((u) => u())
    this.unlisten = []
    if (this.frame !== null) {
      cancelAnimationFrame(this.frame)
      clearTimeout(this.frame)
    }
    if (this.resyncTimer) clearTimeout(this.resyncTimer)
    if (this.firstRetryTimer) clearTimeout(this.firstRetryTimer)
  }

  /** Re-read everything from the Core. */
  async resync(): Promise<void> {
    try {
      const snap = await invoke<CoreSnapshot>('get_snapshot')
      this.firstRetryMs = 0
      this.set(this.fromSnapshot(snap))
    } catch (e) {
      this.set({ ...this.view, error: e instanceof Error ? e.message : String(e) })
      // No list yet: ask again by itself, 1 s, 2 s, 4 s … at most 15 s apart,
      // so a window that started while the Core was busy fills in without F5
      // (GUI-029). Once a list is shown, a failed resync keeps it, marked stale.
      if (!this.view.ready) {
        this.firstRetryMs = Math.min(15_000, this.firstRetryMs ? this.firstRetryMs * 2 : 1_000)
        if (this.firstRetryTimer) clearTimeout(this.firstRetryTimer)
        this.firstRetryTimer = setTimeout(() => void this.resync(), this.firstRetryMs)
      }
    }
  }

  /** Apply the progress received this frame, in one pass. */
  private applyPending(): void {
    if (!this.pending.size) return
    const patches = this.pending
    this.pending = new Map()
    const byId = new Map(this.view.byId)
    let structural = false
    for (const [id, p] of patches) {
      const prev = byId.get(id)
      if (!prev) continue
      const next = withProgress(prev, p)
      if (next.state !== prev.state || next.retrying !== prev.retrying) structural = true
      byId.set(id, next)
    }
    this.view = {
      ...this.view,
      byId,
      downloads: this.view.downloads.map((d) => byId.get(d.id) ?? d),
      structure: structural ? this.view.structure + 1 : this.view.structure
    }
  }

  private fromSnapshot(snap: CoreSnapshot): CoreView {
    const byId = new Map<number, DownloadItem>()
    const downloads = snap.downloads.map((s) => {
      const base = toItem(s, this.view.byId.get(s.id))
      // A phase belongs to a download that is still being finished.
      if (base.state !== 'verifying') this.phases.delete(base.id)
      const item = base.state === 'verifying' ? { ...base, mediaPhase: this.phases.get(base.id) ?? null } : base
      byId.set(item.id, item)
      return item
    })
    return {
      ready: true,
      error: null,
      downloads,
      byId,
      queues: snap.queues,
      categories: snap.categories,
      schedule: snap.schedule,
      settings: snap.settings,
      interfaces: snap.interfaces,
      defaultDir: snap.default_download_dir,
      completionAction: snap.completion_action ?? { kind: 'none' },
      structure: this.view.structure + 1
    }
  }

  /** Coalesce a burst of lifecycle events into one read. */
  scheduleResync(): void {
    if (this.resyncTimer) return
    this.resyncTimer = setTimeout(() => {
      this.resyncTimer = undefined
      void this.resyncNow()
    }, 80)
  }

  private async resyncNow(): Promise<void> {
    if (this.resyncing) {
      this.resyncAgain = true
      return
    }
    this.resyncing = true
    try {
      do {
        this.resyncAgain = false
        await this.resync()
      } while (this.resyncAgain)
    } finally {
      this.resyncing = false
    }
  }

  private set(view: CoreView): void {
    // A snapshot supersedes progress that arrived before it.
    this.pending.clear()
    this.view = view
    this.schedulePublish()
  }

  private schedulePublish(): void {
    if (this.frame !== null) return
    // A hidden window gets no animation frames: it publishes on a timer
    // instead, so what listens to the view — notifications, the tray — keeps
    // up while the main window is in the tray (GUI-028).
    const hidden = typeof document !== 'undefined' && document.hidden
    const raf = typeof requestAnimationFrame === 'function' && !hidden ? requestAnimationFrame : (f: FrameRequestCallback) => setTimeout(() => f(0), hidden ? HIDDEN_PUBLISH_MS : 16) as unknown as number
    this.frame = raf(() => {
      this.frame = null
      this.applyPending()
      for (const l of this.listeners) l()
    })
  }
}
