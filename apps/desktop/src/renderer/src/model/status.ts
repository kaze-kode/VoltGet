// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Status presentation: one table from a transfer's status to everything the
 * UI shows or allows for it.
 *
 * Components never switch on Core states. They ask `STATUS[statusOf(d)]` for
 * the label, icon, tone, how the progress bar behaves, which filter bucket it
 * falls in, and which state-dependent commands apply. A protocol's own states
 * are rows here, not new branches in the table, the status bar, the menus or
 * Properties: Fetching Metadata, Checking and Waiting for Peers are a
 * torrent's, and a torrent reaches them by reporting a phase, never by the
 * table asking what kind of transfer it is looking at.
 */

import {
  AlertTriangle,
  CalendarClock,
  Check,
  Circle,
  Gauge,
  KeyRound,
  CirclePause,
  Clock,
  FileArchive,
  FileLock2,
  FolderOpen,
  Hourglass,
  Loader,
  RefreshCw,
  WifiOff,
  ScanSearch,
  ShieldAlert,
  ShieldCheck,
  ShieldEllipsis,
  ShieldQuestion,
  ShieldX,
  Upload,
  PackageOpen,
  ServerCog,
  Users,
  X,
  XCircle,
  type LucideIcon
} from 'lucide-react'
import type { MessageKey } from '../i18n'
import type { ArchiveState, DebridPhase, ScanState, TorrentPhase } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'

export type StatusKey =
  | 'starting'
  | 'downloading'
  | 'retrying'
  | 'verifying'
  // A media download being finished (Video Intelligence).
  | 'merging'
  | 'converting'
  | 'checkingFile'
  | 'queued'
  | 'waiting'
  // Failed for a reason that may pass, and waiting to try again: at a time,
  // or when there is a network. Waiting, not failed.
  | 'retryWait'
  | 'offline'
  // Waiting for something with a name: the schedule, a data quota, a login.
  | 'scheduled'
  | 'quotaWait'
  | 'loginWait'
  | 'paused'
  // Paused, and Resume will start it over: the server cannot resume.
  | 'pausedRestart'
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'needsConfirmation'
  // A torrent's own phases.
  | 'fetchingMetadata'
  | 'checking'
  | 'waitingPeers'
  // A debrid account's: the provider is fetching it, not VoltGet.
  | 'preparingRemotely'
  // Extraction's. The download is finished in every one of them: what is
  // working is a second operation on files that are already here.
  | 'archiveReady'
  | 'archiveReading'
  | 'archivePassword'
  | 'extracting'
  | 'extractFailed'
  | 'extractInterrupted'
  // The malware scan's. The download is finished in all of them too; what
  // is working, or what is wrong, is the check that follows it.
  | 'scanning'
  | 'threat'
  /** The scan gave no verdict: it failed, was interrupted, or the file changed since. */
  | 'scanUnverified'
  // For a protocol that connects before it transfers: declared, nothing reports it yet.
  | 'connecting'
  /** A finished torrent uploading to its swarm (the Core's torrent phase `seeding`). */
  | 'seeding'
  /** Finished and due to seed, waiting for a seeding slot. */
  | 'seedWaiting'

/** Semantic tone for the indicator. Text always accompanies it. */
export type Tone = 'active' | 'ok' | 'warn' | 'error' | 'neutral'

/**
 * How the progress bar reads: `determinate` shows done/total, `indeterminate`
 * moves without a fraction (size unknown, or a phase with no progress),
 * `full` is complete, `static` shows whatever fraction there is, unanimated.
 */
export type ProgressMode = 'determinate' | 'indeterminate' | 'full' | 'static' | 'remote' | 'extract'

/** The quick-filter bucket a status counts in. */
export type StatusBucket = 'active' | 'queued' | 'paused' | 'completed' | 'failed' | 'seeding'

/** Commands whose eligibility depends on the status alone. */
export type StateCommand =
  | 'resume'
  /** Try again now rather than at the scheduled time. */
  | 'retryNow'
  | 'pause'
  | 'cancel'
  | 'open'
  | 'redownload'
  | 'showProgress'
  | 'setPriority'
  | 'setLimit'
  | 'queueOrder'
  /** Start extracting what this download holds, or try again. */
  | 'extract'
  /** Stop an extraction that is running. */
  | 'stopExtract'
  /** Scan a finished download for malware again. */
  | 'rescan'
  | 'cancelScan'
  /** Share a finished torrent with other peers, until stopped. */
  | 'seed'
  | 'stopSeeding'
  /** Verify a torrent's files from nothing. */
  | 'recheck'

export interface StatusDef {
  key: StatusKey
  label: MessageKey
  icon: LucideIcon
  tone: Tone
  progress: ProgressMode
  bucket: StatusBucket
  commands: ReadonlySet<StateCommand>
  /** Sort order in the Status column: what needs attention first. */
  order: number
  /** Declared ahead of a backend that produces it. */
  future?: true
}

const cmds = (...c: StateCommand[]): ReadonlySet<StateCommand> => new Set(c)

const RUNNING = cmds('pause', 'cancel', 'showProgress', 'setPriority', 'setLimit')

export const STATUS: Readonly<Record<StatusKey, StatusDef>> = {
  needsConfirmation: { key: 'needsConfirmation', label: 'status.needsConfirmation', icon: ShieldAlert, tone: 'warn', progress: 'static', bucket: 'queued', commands: cmds('pause', 'cancel', 'setPriority', 'setLimit', 'queueOrder'), order: 0 },
  starting: { key: 'starting', label: 'status.starting', icon: Loader, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 1 },
  connecting: { key: 'connecting', label: 'status.connecting', icon: Loader, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 1, future: true },
  fetchingMetadata: { key: 'fetchingMetadata', label: 'status.fetchingMetadata', icon: ScanSearch, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 1 },
  downloading: { key: 'downloading', label: 'status.downloading', icon: Circle, tone: 'active', progress: 'determinate', bucket: 'active', commands: RUNNING, order: 2 },
  waitingPeers: { key: 'waitingPeers', label: 'status.waitingPeers', icon: Users, tone: 'warn', progress: 'determinate', bucket: 'active', commands: RUNNING, order: 3 },
  // The bar shows the provider's progress, and the label says whose it is.
  // Nothing here is mixed with the download's own bytes.
  preparingRemotely: { key: 'preparingRemotely', label: 'status.preparingRemotely', icon: ServerCog, tone: 'active', progress: 'remote', bucket: 'active', commands: RUNNING, order: 2 },
  retrying: { key: 'retrying', label: 'status.retrying', icon: RefreshCw, tone: 'warn', progress: 'determinate', bucket: 'active', commands: RUNNING, order: 3 },
  verifying: { key: 'verifying', label: 'status.verifying', icon: ShieldCheck, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 4 },
  merging: { key: 'merging', label: 'media.phase.merging', icon: Loader, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 4 },
  converting: { key: 'converting', label: 'media.phase.converting', icon: Loader, tone: 'active', progress: 'determinate', bucket: 'active', commands: RUNNING, order: 4 },
  checkingFile: { key: 'checkingFile', label: 'media.phase.verifying', icon: ShieldCheck, tone: 'active', progress: 'indeterminate', bucket: 'active', commands: RUNNING, order: 4 },
  checking: { key: 'checking', label: 'status.checking', icon: ShieldCheck, tone: 'active', progress: 'determinate', bucket: 'active', commands: cmds('pause', 'cancel', 'showProgress'), order: 4 },
  waiting: { key: 'waiting', label: 'status.waiting', icon: Hourglass, tone: 'neutral', progress: 'static', bucket: 'queued', commands: cmds('pause', 'cancel', 'setPriority', 'setLimit', 'queueOrder'), order: 5 },
  retryWait: { key: 'retryWait', label: 'status.retryWait', icon: RefreshCw, tone: 'warn', progress: 'static', bucket: 'queued', commands: cmds('retryNow', 'pause', 'cancel', 'setPriority', 'setLimit'), order: 5 },
  offline: { key: 'offline', label: 'status.offline', icon: WifiOff, tone: 'warn', progress: 'static', bucket: 'queued', commands: cmds('retryNow', 'pause', 'cancel', 'setPriority', 'setLimit'), order: 5 },
  scheduled: { key: 'scheduled', label: 'status.scheduled', icon: CalendarClock, tone: 'neutral', progress: 'static', bucket: 'queued', commands: cmds('pause', 'cancel', 'setPriority', 'setLimit', 'queueOrder'), order: 5 },
  quotaWait: { key: 'quotaWait', label: 'status.quotaWait', icon: Gauge, tone: 'warn', progress: 'static', bucket: 'queued', commands: cmds('pause', 'cancel', 'setPriority', 'setLimit', 'queueOrder'), order: 5 },
  // Retry Now tries once more with the login it has (a site login saved since
  // wakes it by itself); Properties is where a new one is entered.
  loginWait: { key: 'loginWait', label: 'status.loginWait', icon: KeyRound, tone: 'warn', progress: 'static', bucket: 'queued', commands: cmds('retryNow', 'pause', 'cancel', 'setPriority', 'setLimit'), order: 5 },
  queued: { key: 'queued', label: 'status.queued', icon: Clock, tone: 'neutral', progress: 'static', bucket: 'queued', commands: cmds('resume', 'pause', 'cancel', 'setPriority', 'setLimit', 'queueOrder'), order: 6 },
  paused: { key: 'paused', label: 'status.paused', icon: CirclePause, tone: 'warn', progress: 'static', bucket: 'paused', commands: cmds('resume', 'cancel', 'showProgress', 'setPriority', 'setLimit', 'queueOrder', 'recheck'), order: 7 },
  pausedRestart: { key: 'pausedRestart', label: 'status.pausedRestart', icon: CirclePause, tone: 'warn', progress: 'static', bucket: 'paused', commands: cmds('resume', 'cancel', 'showProgress', 'setPriority', 'setLimit', 'queueOrder', 'recheck'), order: 7 },
  failed: { key: 'failed', label: 'status.failed', icon: X, tone: 'error', progress: 'static', bucket: 'failed', commands: cmds('resume', 'cancel', 'redownload', 'setPriority', 'setLimit', 'recheck'), order: 8 },
  cancelled: { key: 'cancelled', label: 'status.cancelled', icon: XCircle, tone: 'neutral', progress: 'static', bucket: 'failed', commands: cmds('redownload'), order: 9 },
  // Seeding is something done with a finished torrent: it is still Completed.
  // Its live view is the Progress window in its seeding state ("Seeding
  // Activity"), reached from the row menu; double-click shows Properties.
  seeding: { key: 'seeding', label: 'status.seeding', icon: Upload, tone: 'ok', progress: 'full', bucket: 'seeding', commands: cmds('stopSeeding', 'open', 'showProgress'), order: 10 },
  // Stop Seeding takes it out of the line: it will not seed.
  seedWaiting: { key: 'seedWaiting', label: 'status.seedWaiting', icon: Hourglass, tone: 'neutral', progress: 'full', bucket: 'seeding', commands: cmds('stopSeeding', 'open', 'showProgress'), order: 10 },
  completed: { key: 'completed', label: 'status.completed', icon: Check, tone: 'ok', progress: 'full', bucket: 'completed', commands: cmds('open', 'redownload', 'rescan', 'seed', 'recheck'), order: 11 },
  // The malware scan. Open is not offered while it runs (VoltGet's Open
  // would race it) and never for a threat; a scan with no verdict offers it,
  // and Open then asks the user.
  scanning: { key: 'scanning', label: 'status.scanning', icon: ShieldEllipsis, tone: 'active', progress: 'indeterminate', bucket: 'completed', commands: cmds('cancelScan'), order: 5 },
  threat: { key: 'threat', label: 'status.threat', icon: ShieldX, tone: 'error', progress: 'full', bucket: 'completed', commands: cmds('rescan'), order: 2 },
  scanUnverified: { key: 'scanUnverified', label: 'status.scanUnverified', icon: ShieldQuestion, tone: 'warn', progress: 'full', bucket: 'completed', commands: cmds('open', 'rescan', 'redownload'), order: 3 },
  // Extraction. Every one of these belongs to a download that has finished,
  // so they all count as completed for filtering: a row must not leave the
  // Completed list and come back because a second operation started on it.
  // `extracting` uses its own bar mode, drawn differently from a download's
  // on purpose — nothing in it is a download's progress.
  archiveReady: { key: 'archiveReady', label: 'status.archiveReady', icon: FileArchive, tone: 'ok', progress: 'full', bucket: 'completed', commands: cmds('open', 'extract', 'redownload'), order: 11 },
  archiveReading: { key: 'archiveReading', label: 'status.archiveReading', icon: ScanSearch, tone: 'active', progress: 'indeterminate', bucket: 'completed', commands: cmds('open', 'stopExtract'), order: 5 },
  extracting: { key: 'extracting', label: 'status.extracting', icon: PackageOpen, tone: 'active', progress: 'extract', bucket: 'completed', commands: cmds('open', 'stopExtract'), order: 5 },
  archivePassword: { key: 'archivePassword', label: 'status.archivePassword', icon: FileLock2, tone: 'warn', progress: 'full', bucket: 'completed', commands: cmds('open', 'extract'), order: 3 },
  extractFailed: { key: 'extractFailed', label: 'status.extractFailed', icon: AlertTriangle, tone: 'error', progress: 'full', bucket: 'completed', commands: cmds('open', 'extract', 'redownload'), order: 3 },
  extractInterrupted: { key: 'extractInterrupted', label: 'status.extractInterrupted', icon: FolderOpen, tone: 'warn', progress: 'full', bucket: 'completed', commands: cmds('open', 'extract'), order: 4 }
}

/** What a row needs for its status: the state, and a transfer's own phase. */
type StatusInput = Pick<DownloadItem, 'held' | 'state' | 'retrying' | 'waiting'> & {
  restartsOnResume?: boolean
  torrent?: { phase: TorrentPhase; seed_waiting?: boolean } | null
  debrid?: { phase: DebridPhase } | null
  archive?: { state: ArchiveState; permille?: number } | null
  scan?: { state: ScanState; extracted?: ScanState | null } | null
  mediaPhase?: { phase: 'merging' | 'converting' | 'verifying'; fraction: number | null } | null
}

/** The status a row shows. Derived from Core state; never invented. */
export function statusOf(d: StatusInput): StatusKey {
  if (d.held) return 'needsConfirmation'
  // A finished download being checked, or one the check objected to, says
  // so before anything else about it: that is what decides whether it may
  // be opened.
  if (d.state === 'completed' && d.scan) {
    const { state, extracted } = d.scan
    if (state === 'threat' || extracted === 'threat') return 'threat'
    if (state === 'queued' || state === 'scanning' || extracted === 'queued' || extracted === 'scanning') return 'scanning'
    if (state === 'failed' || state === 'interrupted' || state === 'changed') return 'scanUnverified'
  }
  // A finished torrent sharing with peers.
  if (d.state === 'completed' && d.torrent?.phase === 'seeding') return 'seeding'
  if (d.state === 'completed' && d.torrent?.seed_waiting) return 'seedWaiting'
  // Extraction only ever happens to a download that has finished, and it
  // says so rather than the row reading `Completed` while 7-Zip works. The
  // download's own state is untouched — it is still `completed`, and that is
  // what every other part of the row reports.
  if (d.state === 'completed' && d.archive) {
    switch (d.archive.state) {
      case 'pending':
        return 'archiveReady'
      case 'inspecting':
        return 'archiveReading'
      case 'extracting':
      case 'cancelling':
        return 'extracting'
      case 'waiting_for_password':
        return 'archivePassword'
      case 'failed':
        return 'extractFailed'
      case 'interrupted':
        return 'extractInterrupted'
      // Done, or stopped by the user: an ordinary finished download again.
      case 'complete':
      case 'cancelled':
        break
    }
  }
  // While the provider is doing the work there is nothing local to report,
  // and a bar sitting at zero would read as stuck rather than as waiting.
  if (d.debrid && (d.state === 'downloading' || d.state === 'probing')) {
    switch (d.debrid.phase) {
      case 'submitting':
      case 'fetching_metadata':
        return 'fetchingMetadata'
      case 'preparing_remotely':
        return 'preparingRemotely'
      default:
        break
    }
  }
  // A running torrent is doing one of several things, and which one is the
  // difference between "stuck" and "working". The Core calls the whole of it
  // Probing until the first bytes and Downloading after, which is the right
  // answer for a file and too coarse for a swarm.
  if (d.torrent && (d.state === 'downloading' || d.state === 'probing')) {
    switch (d.torrent.phase) {
      case 'fetching_metadata':
        return 'fetchingMetadata'
      case 'checking':
        return 'checking'
      case 'waiting_for_peers':
        return 'waitingPeers'
      default:
        return 'downloading'
    }
  }
  switch (d.state) {
    case 'probing':
      return 'starting'
    case 'downloading':
      return d.retrying ? 'retrying' : 'downloading'
    case 'verifying':
      if (d.mediaPhase) return d.mediaPhase.phase === 'merging' ? 'merging' : d.mediaPhase.phase === 'converting' ? 'converting' : 'checkingFile'
      return 'verifying'
    case 'queued':
      if (d.waiting === 'retrying') return 'retryWait'
      if (d.waiting === 'offline') return 'offline'
      if (d.waiting === 'scheduled') return 'scheduled'
      if (d.waiting === 'quota') return 'quotaWait'
      if (d.waiting === 'credentials') return 'loginWait'
      return d.waiting ? 'waiting' : 'queued'
    case 'paused':
      return d.restartsOnResume ? 'pausedRestart' : 'paused'
    case 'completed':
      return 'completed'
    case 'failed':
      return 'failed'
    case 'cancelled':
      return 'cancelled'
  }
}

export const presentation = (d: StatusInput): StatusDef => STATUS[statusOf(d)]

/**
 * The malware scan's answer is a second question about a finished download,
 * not its transfer status: a file can be Completed and Not verified. These
 * are the statuses that answer it.
 */
export type SecurityKey = 'scanning' | 'threat' | 'scanUnverified'

export const isSecurityStatus = (k: StatusKey): k is SecurityKey => k === 'scanning' || k === 'threat' || k === 'scanUnverified'

/** What the scan says, or `null` when it has nothing to add (clean, or no scan). */
export function securityOf(d: StatusInput): SecurityKey | null {
  const k = statusOf(d)
  return isSecurityStatus(k) ? k : null
}

/**
 * The transfer status alone: a finished download being scanned, or one the
 * scan could not vouch for, is still Completed (or Seeding, or extracting).
 * What may be done with it still follows `statusOf` — Open waits for the
 * scan — only the words and the order of what is shown change.
 */
export function transferStatusOf(d: StatusInput): StatusKey {
  const k = statusOf(d)
  return isSecurityStatus(k) ? statusOf({ ...d, scan: null }) : k
}

/** Whether `cmd` applies to `d` in its current status. */
/** Commands only a torrent has. */
const TORRENT_ONLY: ReadonlySet<StateCommand> = new Set(['seed', 'stopSeeding', 'recheck'])

export const allows = (d: StatusInput, cmd: StateCommand): boolean =>
  presentation(d).commands.has(cmd) && (!TORRENT_ONLY.has(cmd) || (!!d.torrent && d.torrent.phase !== 'fetching_metadata'))

/** A size-less transfer has nothing to fill: its bar moves instead. */
export function progressMode(d: StatusInput & Pick<DownloadItem, 'total'> & { remotePercent?: number | null }): ProgressMode {
  const m = presentation(d).progress
  // A remote bar with no number behind it is an indeterminate one.
  if (m === 'remote') return d.remotePercent === null || d.remotePercent === undefined ? 'indeterminate' : 'remote'
  return m === 'determinate' && !d.total ? 'indeterminate' : m
}

/**
 * How far extraction has got, 0..1, while it is running; `null` otherwise.
 *
 * Never the download's own fraction. The two are different operations,
 * measured on different things, and the bar draws whichever one applies
 * rather than a sum of both.
 */
export const extractPercent = (d: StatusInput): number | null =>
  d.archive && (d.archive.state === 'extracting' || d.archive.state === 'cancelling')
    ? Math.min(1, (d.archive.permille ?? 0) / 1000)
    : null
