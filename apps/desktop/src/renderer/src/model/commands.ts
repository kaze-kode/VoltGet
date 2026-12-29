// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The command registry: every user command, defined once.
 *
 * The toolbar, the menu bar, the context menu, the tray, keyboard shortcuts
 * and the Shortcuts dialog read their label, icon, shortcut and enabled state
 * from here, and run the command through `useCommands` — the one executor.
 * No surface declares its own text, shortcut or eligibility rule for a
 * command. A future command palette lists `ALL_COMMANDS`.
 *
 * Eligibility that depends on a transfer's status comes from the status
 * table (`model/status.ts`), so a new state says which commands it allows in
 * one place; what depends on the protocol comes from its capabilities
 * (`model/transfer.ts`).
 */

import { SlidersHorizontal, Plus, Activity, Ban, BookOpen, CalendarClock, Eye, CirclePause, ClipboardCopy, Copy, FileDown, FileUp, FolderOpen, Gauge, Hash, Link2, PackageOpen, Globe, Info, Keyboard, Layers, ListChecks, LogOut, Magnet, Network, Pause, Play, PlayCircle, RefreshCw, Search, ShieldCheck, Trash2, Wand2, type LucideIcon, Upload, CloudUpload, Rss, FilePlus2 } from 'lucide-react'
import { ACTION_ICON } from '../ui/icons'
import type { MessageKey } from '../i18n'
import type { DownloadItem } from '../tauri/store'
import { hasLimit, hasPriority, isRunning } from './downloads'
import { allows, STATUS, statusOf } from './status'
import { hasCapability } from './transfer'

export type SelectionCommand =
  | 'exportTo'
  | 'resume'
  | 'retryNow'
  | 'pause'
  | 'togglePause'
  | 'cancel'
  | 'redownload'
  | 'refreshAddress'
  | 'open'
  | 'openFolder'
  | 'copyUrl'
  | 'copyPath'
  | 'properties'
  | 'remove'
  | 'removeDelete'
  | 'useMetered'
  | 'moveTop'
  | 'moveBottom'
  | 'moveToQueue'
  | 'setCategory'
  | 'tags'
  | 'setPriority'
  | 'setSpeedLimit'
  | 'showProgress'
  | 'preview'
  | 'extract'
  | 'stopExtract'
  | 'rescan'
  | 'cancelScan'
  | 'seed'
  | 'stopSeeding'
  | 'recheck'

export type GlobalCommand =
  | 'add'
  | 'batch'
  | 'torrent'
  | 'importUrls'
  | 'exportUrls'
  | 'resumeAll'
  | 'pauseAll'
  | 'cancelAll'
  | 'removeCompleted'
  | 'setGlobalLimit'
  | 'scheduler'
  | 'queues'
  | 'cloud'
  | 'torrentSettings'
  | 'browser'
  | 'network'
  | 'watches'
  | 'rssFeeds'
  | 'createTorrent'
  | 'insights'
  | 'securityCenter'
  | 'rules'
  | 'options'
  | 'about'
  | 'help'
  | 'supportInfo'
  | 'exportDiagnostics'
  | 'checkUpdates'
  | 'shortcuts'
  | 'openDownloadFolder'
  | 'showMain'
  | 'exit'
  // View commands: the main window supplies how they run.
  | 'refresh'
  | 'find'
  | 'selectAll'

export type CommandId = SelectionCommand | GlobalCommand

/** A key chord. Menus and tooltips print it with `shortcutText`, always LTR. */
export interface Shortcut {
  key: string
  ctrl?: boolean
  shift?: boolean
  alt?: boolean
  /** `table`: only while the list has focus (Delete, Space); `global`: anywhere. */
  scope: 'global' | 'table'
  /** Also works while typing in a text field (Ctrl+F, Ctrl+N). */
  inFields?: boolean
}

/**
 * How a command treats the selection: `each` acts on every eligible item,
 * `one` needs exactly one, `none` ignores it.
 */
export type SelectionMode = 'each' | 'one' | 'none'

/**
 * When a command asks first: `always`; `partialData` when it would discard
 * downloaded bytes; `running` when transfers are running. The executor shows
 * the confirmation; this is the policy it follows.
 */
export type ConfirmPolicy = 'always' | 'partialData' | 'running'

export interface CommandDef {
  id: CommandId
  /** Menu, tray and palette label. */
  label: MessageKey
  /** Short toolbar caption, when the label is too long for a button. */
  short?: MessageKey
  /** Toolbar tooltip; the shortcut is appended to it. */
  tip?: MessageKey
  /**
   * The toolbar button's accessible name, when the short caption alone
   * would not say what it opens ("Torrent" → "Torrent Settings"). It
   * starts with the caption, so the name a user sees is the one they say.
   */
  name?: MessageKey
  icon?: LucideIcon
  shortcut?: Shortcut
  selection: SelectionMode
  confirm?: ConfirmPolicy
  /** Shown in red: it deletes or discards something. */
  danger?: boolean
  /** The id the tray menu sends for it. */
  tray?: string
  /**
   * For a command that acts on each selected download: which ones it applies
   * to. A mixed selection is valid — the command runs on these, leaves the
   * others alone, and is available while any selected download is one.
   */
  eligible?: (d: DownloadItem) => boolean
  /** Whether it can run now. Default: while `eligible` holds for one, else always. */
  enabled?: (sel: readonly DownloadItem[], all: readonly DownloadItem[]) => boolean
}

// ── eligibility, per item ──────────────────────────────────────────────────

/** Resume (or, for one never started, start) applies to this download. */
export const canResume = (d: DownloadItem): boolean => allows(d, 'resume')
export const canPause = (d: DownloadItem): boolean => allows(d, 'pause')
export const canCancel = (d: DownloadItem): boolean => allows(d, 'cancel')
/** A file download that stopped short of finishing: its address can be replaced by a new link to the same file. */
export const canRefreshAddress = (d: DownloadItem): boolean =>
  hasCapability(d, 'sourceUrl') && d.url.length > 0 && !d.torrent && !isRunning(d) && d.state !== 'completed' && d.state !== 'verifying'
/** A download whose Progress window means something: transferring or paused. */
export const hasProgress = (d: DownloadItem): boolean => allows(d, 'showProgress')
export const inQueueOrder = (d: DownloadItem): boolean => allows(d, 'queueOrder')
/** Has an address that can be copied or downloaded again. */
export const hasSourceUrl = (d: DownloadItem): boolean => hasCapability(d, 'sourceUrl') && d.url.length > 0

type Sel = readonly DownloadItem[]
const one = (f: (d: DownloadItem) => boolean = () => true) => (sel: Sel) => sel.length === 1 && f(sel[0])
const some = (sel: Sel): boolean => sel.length > 0

export const COMMANDS: Readonly<Record<CommandId, CommandDef>> = {
  // ── adding ──
  add: { id: 'add', label: 'menu.addUrl', short: 'toolbar.add', tip: 'toolbar.addTip', icon: Plus, shortcut: { key: 'n', ctrl: true, scope: 'global', inFields: true }, selection: 'none', tray: 'add' },
  batch: { id: 'batch', label: 'menu.addBatch', short: 'toolbar.batch', tip: 'toolbar.batchTip', icon: ListChecks, shortcut: { key: 'b', ctrl: true, scope: 'global', inFields: true }, selection: 'none' },
  // A torrent is added from its own window, which can show what is in it
  // before anything is fetched.
  torrent: { id: 'torrent', label: 'menu.addTorrent', icon: Magnet, shortcut: { key: 't', ctrl: true, scope: 'global', inFields: true }, selection: 'none', tray: 'torrent' },
  importUrls: { id: 'importUrls', label: 'menu.importUrls', icon: FileUp, selection: 'none' },
  exportUrls: { id: 'exportUrls', label: 'menu.exportUrls', icon: FileDown, selection: 'none', enabled: (_s, all) => all.length > 0 },
  // ── one download or a selection ──
  resume: { id: 'resume', label: 'menu.resume', short: 'toolbar.resume', tip: 'toolbar.resumeTip', icon: Play, selection: 'each', eligible: canResume },
  retryNow: { id: 'retryNow', label: 'menu.retryNow', icon: RefreshCw, selection: 'each', eligible: (d) => allows(d, 'retryNow') },
  pause: { id: 'pause', label: 'menu.pause', short: 'toolbar.pause', tip: 'toolbar.pauseTip', icon: Pause, selection: 'each', eligible: canPause },
  togglePause: { id: 'togglePause', label: 'shortcuts.toggle', shortcut: { key: ' ', scope: 'table' }, selection: 'each', enabled: (sel) => sel.some(canPause) || sel.some(canResume) },
  // Discards what has been downloaded (after asking): a destructive action,
  // at the end of every menu, never on the toolbar. Pause is the stop that keeps it.
  cancel: { id: 'cancel', label: 'menu.cancel', short: 'toolbar.cancel', tip: 'toolbar.cancelTip', icon: Ban, selection: 'each', confirm: 'always', danger: true, eligible: canCancel },
  redownload: { id: 'redownload', label: 'menu.redownload', selection: 'one', enabled: one((d) => allows(d, 'redownload') && hasCapability(d, 'sourceUrl')) },
  // A new link for the same file, keeping what is downloaded (GUI-120):
  // for a file download that is not finished and not moving now.
  refreshAddress: { id: 'refreshAddress', label: 'menu.refreshAddress', icon: Link2, selection: 'one', enabled: one(canRefreshAddress) },
  open: { id: 'open', label: 'menu.open', icon: Play, selection: 'one', enabled: one((d) => allows(d, 'open')) },
  openFolder: { id: 'openFolder', label: 'menu.openFolder', short: 'toolbar.openFolder', tip: 'toolbar.openFolderTip', icon: FolderOpen, selection: 'one', enabled: one() },
  showProgress: { id: 'showProgress', label: 'menu.showProgress', icon: Gauge, selection: 'one', enabled: one(hasProgress) },
  // What has arrived of a media file, in the default player, while it downloads.
  preview: { id: 'preview', label: 'menu.preview', icon: PlayCircle, selection: 'one', enabled: one((d) => d.previewable && d.done > 0) },
  // Extraction is a second operation on a finished download, so it is one
  // command over a selection, not a mode the window is in. Which downloads
  // it applies to is the status registry's answer, as always.
  extract: { id: 'extract', label: 'menu.extract', icon: PackageOpen, selection: 'each', eligible: (d) => allows(d, 'extract') },
  stopExtract: { id: 'stopExtract', label: 'menu.stopExtract', icon: Ban, selection: 'each', eligible: (d) => allows(d, 'stopExtract') },
  // A completed file, sent to a cloud destination (Options › Cloud). The
  // destination is the argument; a manual export never removes the local copy.
  exportTo: { id: 'exportTo', label: 'menu.exportTo', icon: Upload, selection: 'each', eligible: (d) => d.state === 'completed' },
  rescan: { id: 'rescan', label: 'menu.rescan', icon: ShieldCheck, selection: 'each', eligible: (d) => allows(d, 'rescan') },
  seed: { id: 'seed', label: 'menu.seed', icon: Upload, selection: 'each', eligible: (d) => allows(d, 'seed') },
  stopSeeding: { id: 'stopSeeding', label: 'menu.stopSeeding', icon: ACTION_ICON.stop, selection: 'each', eligible: (d) => allows(d, 'stopSeeding') },
  recheck: { id: 'recheck', label: 'menu.recheck', icon: ShieldCheck, selection: 'each', eligible: (d) => allows(d, 'recheck') },
  // Stops a scan in progress. The download stays unverified: Open still asks,
  // and an archive in it is not extracted by itself.
  cancelScan: { id: 'cancelScan', label: 'menu.cancelScan', icon: Ban, selection: 'each', eligible: (d) => allows(d, 'cancelScan') },
  // Copies the addresses of the selected downloads that have one.
  copyUrl: { id: 'copyUrl', label: 'menu.copyUrl', icon: Copy, selection: 'each', eligible: hasSourceUrl },
  copyPath: { id: 'copyPath', label: 'menu.copyPath', icon: Copy, selection: 'each', enabled: some },
  properties: { id: 'properties', label: 'menu.properties', icon: Info, shortcut: { key: 'Enter', alt: true, scope: 'table' }, selection: 'one', enabled: one() },
  remove: { id: 'remove', label: 'menu.remove', short: 'toolbar.remove', tip: 'toolbar.removeTip', icon: Trash2, shortcut: { key: 'Delete', scope: 'table' }, selection: 'each', confirm: 'partialData', enabled: some },
  removeDelete: { id: 'removeDelete', label: 'menu.removeDelete', icon: Trash2, shortcut: { key: 'Delete', shift: true, scope: 'table' }, selection: 'each', confirm: 'always', danger: true, enabled: some },
  useMetered: { id: 'useMetered', label: 'menu.useMetered', selection: 'each', eligible: (d) => d.meteredAvailable },
  moveTop: { id: 'moveTop', label: 'menu.moveTop', selection: 'each', eligible: inQueueOrder },
  moveBottom: { id: 'moveBottom', label: 'menu.moveBottom', selection: 'each', eligible: inQueueOrder },
  moveToQueue: { id: 'moveToQueue', label: 'menu.moveToQueue', icon: Layers, selection: 'each', enabled: some },
  setCategory: { id: 'setCategory', label: 'menu.category', selection: 'each', enabled: some },
  tags: { id: 'tags', label: 'menu.tags', icon: Hash, selection: 'each', enabled: some },
  setPriority: { id: 'setPriority', label: 'priority.label', selection: 'each', eligible: hasPriority },
  setSpeedLimit: { id: 'setSpeedLimit', label: 'menu.speedLimit', selection: 'each', eligible: hasLimit },
  // ── everything ──
  resumeAll: { id: 'resumeAll', label: 'menu.resumeAll', short: 'toolbar.resumeAll', tip: 'toolbar.resumeAllTip', icon: PlayCircle, selection: 'none', tray: 'resume_all', enabled: (_s, all) => all.some((d) => d.state === 'paused' && !d.held) },
  pauseAll: { id: 'pauseAll', label: 'menu.pauseAll', short: 'toolbar.pauseAll', tip: 'toolbar.pauseAllTip', icon: CirclePause, selection: 'none', tray: 'pause_all', enabled: (_s, all) => all.some((d) => isRunning(d) || (d.state === 'queued' && d.waiting !== null)) },
  // Greys the item only; what is cancelled is the Core's decision.
  cancelAll: { id: 'cancelAll', label: 'menu.cancelAll', icon: Ban, selection: 'none', confirm: 'always', danger: true, enabled: (_s, all) => all.some(isRunning) },
  // One Core command; the finished files stay. Asks first, with the count.
  removeCompleted: { id: 'removeCompleted', label: 'menu.removeCompleted', short: 'toolbar.clearCompleted', tip: 'toolbar.clearCompletedTip', icon: ListChecks, selection: 'none', confirm: 'always', enabled: (_s, all) => all.some((d) => d.state === 'completed') },
  // The overall speed cap, from the status bar and from the tray. The
  // presets are built where they are shown; the executor runs them, so a
  // refusal from the Core is reported and never lost.
  setGlobalLimit: { id: 'setGlobalLimit', label: 'menu.speedLimit', icon: Gauge, selection: 'none' },
  // ── windows and tools ──
  scheduler: { id: 'scheduler', label: 'menu.scheduler', short: 'toolbar.scheduler', tip: 'toolbar.schedulerTip', icon: CalendarClock, selection: 'none' },
  queues: { id: 'queues', label: 'menu.queueManager', short: 'toolbar.queues', tip: 'toolbar.queuesTip', icon: Layers, selection: 'none' },
  // Cloud Export: Options › Cloud, the plain-language page for the services
  // finished downloads can be sent to.
  cloud: { id: 'cloud', label: 'cloud.menu', short: 'cloud.toolbar', tip: 'cloud.toolbarTip', icon: CloudUpload, selection: 'none' },
  // The settings every torrent shares: Options › Torrents. Adding a torrent
  // is `torrent` (Ctrl+T); one torrent's own settings are its Properties.
  torrentSettings: { id: 'torrentSettings', label: 'menu.torrentSettings', short: 'toolbar.torrent', tip: 'toolbar.torrentTip', name: 'toolbar.torrentTip', icon: ACTION_ICON.torrentSettings, selection: 'none' },
  browser: { id: 'browser', label: 'menu.browserIntegration', short: 'toolbar.browser', tip: 'toolbar.browserTip', icon: Globe, selection: 'none' },
  network: { id: 'network', label: 'menu.networkInspector', short: 'toolbar.network', tip: 'toolbar.networkTip', icon: Network, selection: 'none' },
  watches: { id: 'watches', label: 'menu.watches', icon: Eye, selection: 'none' },
  rssFeeds: { id: 'rssFeeds', label: 'menu.rssFeeds', icon: Rss, selection: 'none' },
  createTorrent: { id: 'createTorrent', label: 'menu.createTorrent', icon: FilePlus2, selection: 'none' },
  insights: { id: 'insights', label: 'menu.insights', short: 'toolbar.insights', tip: 'toolbar.insightsTip', icon: Activity, selection: 'none' },
  securityCenter: { id: 'securityCenter', label: 'menu.securityCenter', icon: ShieldCheck, selection: 'none' },
  rules: { id: 'rules', label: 'menu.rules', icon: Wand2, selection: 'none' },
  options: { id: 'options', label: 'menu.options', short: 'toolbar.options', tip: 'toolbar.optionsTip', icon: SlidersHorizontal, shortcut: { key: ',', ctrl: true, scope: 'global', inFields: true }, selection: 'none' },
  about: { id: 'about', label: 'menu.about', selection: 'none' },
  // The VoltGet Guide; an article id as the argument opens that article.
  // F1 opens Help, as everywhere in Windows; the shortcuts list is Ctrl+/ (GUI-047).
  help: { id: 'help', label: 'menu.helpCenter', icon: BookOpen, shortcut: { key: 'F1', scope: 'global', inFields: true }, selection: 'none' },
  supportInfo: { id: 'supportInfo', label: 'menu.supportInfo', icon: ClipboardCopy, selection: 'none' },
  // A redacted bundle (logs, recent downloads, settings without secrets) to a
  // file the user chooses; VoltGet sends it nowhere (ENG-093).
  exportDiagnostics: { id: 'exportDiagnostics', label: 'menu.exportDiagnostics', icon: FileDown, selection: 'none' },
  checkUpdates: { id: 'checkUpdates', label: 'menu.checkUpdates', selection: 'none' },
  shortcuts: { id: 'shortcuts', label: 'menu.shortcuts', icon: Keyboard, shortcut: { key: '/', ctrl: true, scope: 'global', inFields: true }, selection: 'none' },
  openDownloadFolder: { id: 'openDownloadFolder', label: 'menu.openDownloadFolder', icon: FolderOpen, selection: 'none' },
  showMain: { id: 'showMain', label: 'tray.open', selection: 'none', tray: 'open' },
  exit: { id: 'exit', label: 'menu.exit', icon: LogOut, selection: 'none', confirm: 'running', tray: 'exit' },
  refresh: { id: 'refresh', label: 'menu.refresh', icon: RefreshCw, shortcut: { key: 'F5', scope: 'global', inFields: true }, selection: 'none' },
  find: { id: 'find', label: 'shortcuts.search', icon: Search, shortcut: { key: 'f', ctrl: true, scope: 'global', inFields: true }, selection: 'none' },
  selectAll: { id: 'selectAll', label: 'shortcuts.selectAll', shortcut: { key: 'a', ctrl: true, scope: 'global' }, selection: 'none' }
}

export const ALL_COMMANDS: readonly CommandDef[] = Object.values(COMMANDS)

export function enabled(cmd: CommandId, sel: Sel, all: Sel): boolean {
  const { enabled: f, eligible: g } = COMMANDS[cmd]
  return f ? f(sel, all) : g ? sel.some(g) : true
}

/** The selected downloads a command acts on: those it applies to. */
export function targets(cmd: CommandId, sel: Sel): DownloadItem[] {
  const g = COMMANDS[cmd].eligible
  return g ? sel.filter(g) : [...sel]
}

/**
 * How much of a selection of several a command would act on, for a label
 * that says so ("Resume (2 of 5)"). `null` when there is nothing to say: one
 * download, or a command that ignores the selection.
 */
export function reach(cmd: CommandId, sel: Sel): { count: number; total: number } | null {
  if (COMMANDS[cmd].selection !== 'each' || sel.length < 2) return null
  return { count: targets(cmd, sel).length, total: sel.length }
}

// ── shortcuts ──────────────────────────────────────────────────────────────

/** Keys whose names Windows localises (Strg, Entf, Suppr…); letters and F-keys are not. */
const KEY_NAME: Record<string, MessageKey> = { ' ': 'key.space', Delete: 'key.delete', Enter: 'key.enter' }

/** "Umschalt+Entf": what a menu, tooltip or the Shortcuts dialog prints, in the user's key names. */
export function shortcutText(s: Shortcut, t: (k: MessageKey) => string): string {
  const named = KEY_NAME[s.key]
  const k = named ? t(named) : s.key.length === 1 ? s.key.toUpperCase() : s.key
  return [s.ctrl && t('key.ctrl'), s.alt && t('key.alt'), s.shift && t('key.shift'), k].filter(Boolean).join('+')
}

export const shortcutOf = (cmd: CommandId, t: (k: MessageKey) => string): string | undefined => {
  const s = COMMANDS[cmd].shortcut
  return s ? shortcutText(s, t) : undefined
}

export interface KeyLike {
  key: string
  ctrlKey: boolean
  shiftKey: boolean
  altKey: boolean
  metaKey?: boolean
}

/**
 * The command a key press means in `scope`, if any. `typing`: focus is in a
 * text field, where only shortcuts marked `inFields` apply.
 */
export function commandForKey(e: KeyLike, scope: 'global' | 'table', typing = false): CommandId | null {
  for (const c of ALL_COMMANDS) {
    const s = c.shortcut
    if (!s || s.scope !== scope || (typing && !s.inFields)) continue
    const key = s.key.length === 1 ? e.key.toLowerCase() === s.key : e.key === s.key
    if (key && !!s.ctrl === (e.ctrlKey || !!e.metaKey) && !!s.shift === e.shiftKey && !!s.alt === e.altKey) return c.id
  }
  return null
}

/** The command a tray menu id stands for. */
export const commandForTray = (id: string): CommandId | null => ALL_COMMANDS.find((c) => c.tray === id)?.id ?? null

/** Removing an unfinished download discards its partial data: that needs a yes. */
/**
 * Remove asks first only when it would discard something: the downloaded part
 * of an unfinished download. A finished file stays, and so does a torrent's
 * content, finished or not — the Core only forgets them.
 */
export const removeNeedsConfirmation = (sel: Sel): boolean => sel.some((d) => d.state !== 'completed' && !d.torrent && d.done > 0)

/**
 * Actively transferring: every status the list counts as Active — starting,
 * fetching a torrent's metadata, downloading, waiting for peers, retrying,
 * verifying. Paused, waiting, finished, failed and seeding are not.
 */
export const isTransferring = (d: DownloadItem): boolean => STATUS[statusOf(d)].bucket === 'active'

/**
 * What double-click and Enter do (owner's matrix): the live Progress window
 * of a download that is actively transferring, its Properties for anything
 * else. It only ever opens a window; it never starts, pauses or retries.
 * Alt+Enter is always Properties.
 */
export const primaryAction = (d: DownloadItem): 'progress' | 'properties' => (isTransferring(d) ? 'progress' : 'properties')
