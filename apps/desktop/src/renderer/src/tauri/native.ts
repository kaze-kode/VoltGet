// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Shell services: windows, the tray, native dialogs, opening files, the
 * user's languages, and presentation preferences. Everything here is a Tauri
 * command in `src-tauri/src/{windows,tray,native,prefs}.rs`.
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { mark } from '../app/trace'
import type { LanguagePref } from '../i18n/locales'
import type { CoreDetails, CoreInterface, CoreInterfacePolicy, CreateDownloadRequest, Priority, RetryPolicy, SiteLogin, StoreRecovery, StreamProbe, WindowsSignIn } from './contract'

// ── windows ────────────────────────────────────────────────────────────────

export type ToolWindow = 'add' | 'batch' | 'options' | 'scheduler' | 'queues' | 'browser' | 'network' | 'watch' | 'insights' | 'properties' | 'about' | 'progress' | 'torrent' | 'help' | 'rss' | 'creator' | 'cloud_explorer'
/**
 * `notice` is not a tool window and cannot be opened with `openTool`: the
 * shell creates it by itself, undecorated and unfocused, when it has
 * something to say while the main window is away.
 */
export type WindowKind = 'main' | ToolWindow | 'notice'

export interface WindowDescriptor {
  kind: WindowKind
  download: number | null
  args: unknown
  /**
   * A Progress window made ahead of time and kept hidden until the shell
   * gives it a download (`voltget://progress_target`). See `windows.rs::Pool`.
   */
  spare?: boolean
}

declare global {
  interface Window {
    __VOLTGET_WINDOW__?: WindowDescriptor
  }
}

/** What this window is. The main window has no descriptor. */
export function currentWindow(): WindowDescriptor {
  const d = typeof window !== 'undefined' ? window.__VOLTGET_WINDOW__ : undefined
  return d ?? { kind: 'main', download: null, args: null }
}

const EV_PROGRESS_TARGET = 'voltget://progress_target'
const targetListeners = new Set<() => void>()
let targetUnlisten: Promise<UnlistenFn> | null = null

/**
 * The download this window shows, which a spare Progress window is given
 * after it has started: subscribe, and read `currentWindow().download`.
 */
export function subscribeWindowDownload(onChange: () => void): () => void {
  targetListeners.add(onChange)
  void listenForTarget()
  return () => {
    targetListeners.delete(onChange)
  }
}

/** A spare listens for its download from the start (resolves once it does). */
export function listenForTarget(): Promise<unknown> {
  if (!currentWindow().spare) return Promise.resolve()
  // Sent to this window only; a spare must never hear another's download.
  targetUnlisten ??= onThisWindow<{ download: number }>(EV_PROGRESS_TARGET, (p) => showDownload(p?.download))
  return targetUnlisten
}

function showDownload(id: unknown): void {
  const d = window.__VOLTGET_WINDOW__
  if (!d || typeof id !== 'number') return
  window.__VOLTGET_WINDOW__ = { ...d, download: id }
  for (const f of targetListeners) f()
}

const kindListeners = new Set<() => void>()

/** What this window is, which changes once: Add Download becoming a Progress window (GUI-018). */
export function subscribeWindowKind(onChange: () => void): () => void {
  kindListeners.add(onChange)
  return () => {
    kindListeners.delete(onChange)
  }
}

/**
 * Download Now in Add Download: this window becomes download `id`'s Progress
 * window (the Unified Smart Download Window, GUI-018) — the same native
 * window, which the shell takes from the main window, gives the Progress
 * window's size where it is, and hands what the probe kept to the download.
 * The page then shows the download in place of the form. False when the
 * shell keeps it Add Download (another window shows the download already):
 * nothing has changed, and Add closes as before.
 */
export async function becomeProgress(id: number): Promise<boolean> {
  const ok = await invoke<boolean>('add_becomes_progress', { id }).catch(() => false)
  if (ok !== true) return false
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: id, args: null }
  document.documentElement.dataset.window = 'progress'
  for (const f of kindListeners) f()
  for (const f of targetListeners) f()
  return true
}

/**
 * A spare Progress window's page is up and can be given a download. A
 * former spare whose page started again is told the download it already
 * shows, and shows it.
 */
export const spareReady = async (): Promise<void> => showDownload(await invoke<number | null>('progress_spare_ready'))

export const openWindow = (kind: ToolWindow, title: string, opts: { download?: number; args?: unknown } = {}): Promise<void> => {
  mark('dispatch')
  return invoke<void>('open_window', { request: { kind, title, download: opts.download ?? null, args: opts.args ?? null } }).then(() => mark('invoked'))
}

/**
 * Whether the user is looking at this window: shown, not minimized, and the
 * window in front. The answer decides whether a notice goes in the window or
 * on the desktop, so a window that is open but behind another application
 * counts as "no". That is the usual case for a copied link — copied in the
 * browser, with VoltGet behind it — and a toast there reaches nobody.
 */
export const thisWindowShowing = async (): Promise<boolean> => {
  try {
    const w = getCurrentWindow()
    const [visible, minimized, focused] = await Promise.all([w.isVisible(), w.isMinimized(), w.isFocused()])
    return visible && !minimized && focused
  } catch {
    // Outside the shell there is no window to hide: show it in the page.
    return true
  }
}

/** Lets go of the page's hold on this window's close (`holdThisWindowClose`). */
let held: (() => Promise<void>) | null = null
/** A hold being let go: the shell keeps the window open until it is gone. */
let letting: Promise<void> | null = null
const letGo = (): void => {
  const release = held
  held = null
  if (!release) return
  const p: Promise<void> = release().finally(() => {
    if (letting === p) letting = null
  })
  letting = p
}
export const closeThisWindow = async (): Promise<void> => {
  // The shell keeps a window open while its page listens for the close, so
  // the page lets go first and its own close is not asked about again. With
  // no hold (a window with nothing to lose) it closes in the same moment.
  letGo()
  if (letting) await letting
  await getCurrentWindow().close()
}
/**
 * Alt+F4 or the system menu's Close on this window: while held, the shell
 * leaves the window open and `cb` decides (GUI-012). One hold at a time;
 * returns its release.
 */
export const holdThisWindowClose = (cb: () => void): (() => void) => {
  const h = getCurrentWindow().onCloseRequested((e) => {
    e.preventDefault()
    cb()
  })
  let done = false
  // Tauri's unlisten is async at run time (typed `() => void`): the shell
  // has dropped the listener once it resolves.
  const release = async (): Promise<void> => {
    if (done) return
    done = true
    await h.then(async (off) => off()).catch(() => undefined)
  }
  held = release
  return () => {
    if (held === release) letGo()
    else void release()
  }
}
/** What a window drawing its own title bar needs of it (the Progress window's). */
export const minimizeThisWindow = async (): Promise<void> => getCurrentWindow().minimize()
export const toggleMaximizeThisWindow = async (): Promise<void> => getCurrentWindow().toggleMaximize()
export const isThisWindowMaximized = async (): Promise<boolean> => getCurrentWindow().isMaximized()
export const onThisWindowResized = async (cb: () => void): Promise<UnlistenFn> => getCurrentWindow().onResized(() => cb())
/** This window became the active one, or stopped being it. */
export const onThisWindowFocus = async (cb: (active: boolean) => void): Promise<UnlistenFn> => getCurrentWindow().onFocusChanged((e) => cb(e.payload))

/** The maximize button as the shell's Snap Layouts hit window sees it (`caption.rs`). */
export interface CaptionState {
  hover: boolean
  pressed: boolean
}
/** Puts the hit window over the maximize button (CSS pixels), or takes it away. */
export const placeCaptionMax = (rect: { x: number; y: number; width: number; height: number } | null): Promise<void> => invoke('caption_max_rect', { rect })
export const onCaptionMax = (cb: (state: CaptionState) => void): Promise<UnlistenFn> => onThisWindow<CaptionState>('voltget://caption_max', cb)
/** The window's system menu: at the pointer (a right-click on the title bar) or under the title bar's start (Alt+Space). */
export const showSystemMenu = (atPointer: boolean): Promise<void> => invoke('caption_system_menu', { atPointer })
export const setThisWindowTitle = (title: string): Promise<void> => getCurrentWindow().setTitle(title)
/**
 * Size this form window so `content` CSS pixels fit where `viewport` do now.
 * `keepTop`: grow and shrink downwards, the window's top staying put (a
 * Progress window's More Details), rather than about its centre; `top`: put
 * the top back where it was (physical pixels), where the monitor allows.
 */
export const fitThisWindow = (content: number, viewport: number, compact = false, keepTop = false, top: number | null = null): Promise<void> =>
  invoke('fit_window', { content, viewport, compact, keepTop, top })

/** Where this window's top edge is now, in physical pixels. */
export const thisWindowTop = async (): Promise<number> => (await getCurrentWindow().outerPosition()).y

/**
 * An event the shell sends to this window alone (`emit_to(label, …)`).
 * `listen` from the event module hears an event sent to *any* window, so a
 * per-window event must be listened for on the window itself: otherwise every
 * open window acts on every other window's arguments, and every former spare
 * Progress window took every later download handed to a spare.
 */
const onThisWindow = <T>(event: string, cb: (payload: T) => void): Promise<UnlistenFn> =>
  getCurrentWindow().listen<T>(event, (e) => cb(e.payload))

/** What a browser sent with a link, for the Add window's probe (GUI-006). */
export interface ProbeContext {
  referrer: string | null
  cookie: string | null
  user_agent: string | null
}

export const onWindowArgs = (cb: (args: unknown) => void): Promise<UnlistenFn> => onThisWindow('voltget://window_args', cb)

/**
 * The user started this one download: its Progress window opens once it
 * transfers, if that is on (`src-tauri/src/lifecycle.rs`). Not for bulk
 * starts, which run in the main window without a window each.
 */
export const watchProgress = (id: number): Promise<void> => invoke('lifecycle_watch', { id })

/**
 * The Add window gives its place to download `id`'s Progress window: it
 * opens with its top-left where Add's is (GUI-018). Only Add's own call is
 * taken.
 */
export const progressHandover = (id: number): Promise<void> => invoke('progress_handover', { id })

/** A download finished while too many completion windows were open already. */
export const onCompletionOverflow = (cb: (id: number) => void): Promise<UnlistenFn> =>
  listen<number>('voltget://completion_overflow', (e) => cb(e.payload))

// ── tray and lifecycle ─────────────────────────────────────────────────────

export type TrayActivity = 'idle' | 'active' | 'paused' | 'attention'

export interface TrayMenuSpec {
  labels: Record<'open' | 'add' | 'torrent' | 'clipboard' | 'resume_all' | 'pause_all' | 'exit', string>
  /** The stored setting, shown as a check mark. The tray keeps no copy. */
  clipboard_on: boolean
  /** Whether those commands would do anything, by the same rule the toolbar uses. */
  can_pause: boolean
  can_resume: boolean
}

export const setTrayMenu = (spec: TrayMenuSpec): Promise<void> => invoke('set_tray_menu', { spec })
export const setTrayStatus = (tooltip: string, activity: TrayActivity): Promise<void> => invoke('set_tray_status', { tooltip, activity })
export const showMainWindow = (): Promise<void> => invoke('show_main_window')
/** The main page heard a tray command: without this answer the tray's Exit works from the shell (GUI-049). */
export const trayAck = (): Promise<void> => invoke('tray_ack')
/** The main window opened (or closed) a question: the shell shows it in front of the tool windows it owns (GUI-064). */
export const mainPrompt = (open: boolean): Promise<void> => invoke('main_prompt', { open })
/** The one exit path. Ask the user first if downloads are running. */
export const appExit = (): Promise<void> => invoke('app_exit')
export const onTrayCommand = (cb: (id: string) => void): Promise<UnlistenFn> =>
  listen<string>('voltget://tray_command', (e) => cb(e.payload))

// ── native services ────────────────────────────────────────────────────────

export const chooseFolder = (initial?: string): Promise<string | null> => invoke('choose_folder', { initial: initial || null })
export const importUrlFile = (): Promise<string | null> => invoke('import_url_file')
export const exportUrlFile = (urls: string[]): Promise<boolean> => invoke('export_url_file', { urls })
/**
 * VoltGet's own Open, which the shell gates on the malware scan: refused
 * while a scan runs (`scan_pending`) and for a threat (`threat_detected`),
 * and without a verdict only once the user has said so (`confirmed`; else
 * `scan_decision`). Use `useOpenDownload`, which asks.
 */
export const openDownload = (id: number, confirmed = false): Promise<void> => invoke('open_download', { id, confirmed })
export const revealDownload = (id: number): Promise<void> => invoke('reveal_download', { id })
export const openDownloadFolder = (): Promise<void> => invoke('open_download_folder')
/** A preview of what has arrived of a media download, in the default player. */
export const previewDownload = (id: number): Promise<void> => invoke('preview_download', { id })
/** The category's folder as the Core resolves it; created if missing. */
export const openCategoryFolder = (id: string): Promise<void> => invoke('open_category_folder', { id })
export const systemLanguages = (): Promise<string[]> => invoke<string[]>('system_languages').catch(() => [])
export const installerLanguage = (): Promise<string | null> => invoke<string | null>('installer_language').catch(() => null)

// ── downloads (the Core's commands) ────────────────────────────────────────

export interface ProbeInfo {
  final_url: string
  file_name: string
  size: number | null
  content_type: string | null
  range_capable: boolean
  category: string
}

export interface DestinationPreview {
  folder: string
  file_name: string
  /** The requested name was taken, so this one is numbered. */
  renamed: boolean
  category: string
}

export const core = {
  /** What loading the job store had to recover from this start; null on a normal start. */
  storeRecovery: () => invoke<StoreRecovery | null>('store_recovery'),
  /** Try a download waiting to retry now, or a failed one again. */
  retryNow: (id: number) => invoke<void>('retry_now', { id }),
  setRetryPolicy: (policy: RetryPolicy) => invoke<void>('set_retry_policy', { policy }),
  siteLogins: () => invoke<SiteLogin[]>('site_logins'),
  setSiteLogin: (url: string, username: string, password: string) => invoke<SiteLogin>('set_site_login', { url, username, password }),
  removeSiteLogin: (origin: string) => invoke<void>('remove_site_login', { origin }),
  setWindowsSignIn: (policy: WindowsSignIn) => invoke<WindowsSignIn>('set_windows_sign_in', { policy }),
  /** A login of the download's own, or `null` to use the site's saved one. A download waiting for a login goes again. */
  setDownloadLogin: (id: number, login: { username: string; password: string } | null) => invoke<void>('set_download_login', { id, login }),
  create: (request: CreateDownloadRequest) => invoke<number>('create_download', { request }),
  pause: (id: number) => invoke<void>('pause_download', { id }),
  /** Resume as the Core defines it for this state: a download added for later is started, a paused or failed one resumed. */
  resumeItem: (d: { id: number; state: string }) => (d.state === 'queued' ? invoke<void>('start_download', { id: d.id }) : invoke<void>('resume_download', { id: d.id })),
  cancel: (id: number) => invoke<void>('cancel_download', { id }),
  /** A live capture: stop following the stream and keep what it captured as the file. */
  stopCapture: (id: number) => invoke<void>('stop_capture', { id }),
  remove: (id: number, deleteFile: boolean) => invoke<void>('remove_download', { id, deleteFile }),
  /** Remove from the list, so that Undo can bring it back for a while (GUI-048). The file is never deleted. */
  removeUndoable: (id: number) => invoke<void>('remove_download_undoable', { id }),
  /** Undo a `removeUndoable`: the download comes back as it was. Refused once its time has passed. */
  restoreRemoved: (id: number) => invoke<void>('restore_removed_download', { id }),
  details: (id: number) => invoke<CoreDetails | null>('get_download', { id }),
  /** Ask the origin about `url` as the download would: with what the browser sent for the link, when it came from one (GUI-006). */
  probe: (url: string, context?: ProbeContext) => invoke<ProbeInfo>('probe_url', { url, context: context ?? null }),
  /** What a stream is (live, DRM, qualities, audio). `null` for a signed or expiring address, which is not fetched just to describe it. */
  probeStream: (url: string) => invoke<StreamProbe | null>('probe_stream', { url }),
  /** The window no longer wants its probe of `url`: stopped if still running, and the connection it kept for a download let go. */
  releaseProbe: (url: string) => invoke<void>('release_probe', { url }),
  /** Where creating this request would save it. Creates nothing. */
  preview: (request: CreateDownloadRequest) => invoke<DestinationPreview>('preview_destination', { request }),
  pauseAll: () => invoke<number>('pause_all'),
  resumeAll: () => invoke<number>('resume_all'),
  /** What Cancel All would cancel now, decided by the Core; for its confirmation. */
  cancelAllCandidates: () => invoke<number[]>('cancel_all_candidates'),
  /** Cancel those of the confirmed downloads that are still active. Returns how many. */
  cancelAll: (ids: number[]) => invoke<number>('cancel_all', { ids }),
  /** Forget every completed download in one Core command; files stay. Returns how many. */
  removeCompleted: () => invoke<number>('remove_completed'),
  /** The same request again as a new download (name, folder, category, priority, limit, route, media). */
  downloadAgain: (id: number) => invoke<number>('download_again', { id }),
  /** The download this URL already is, by the Core's duplicate rule (the one Batch uses). */
  findExisting: (url: string) => invoke<number | null>('find_existing', { url }),
  setGlobalLimit: (bytesPerSec: number | null) => invoke<void>('set_global_limit', { bytesPerSec }),
  /** The upload direction's budget: what torrents may upload while seeding. `null` is unlimited. */
  setGlobalUploadLimit: (bytesPerSec: number | null) => invoke<void>('set_global_upload_limit', { bytesPerSec }),
  setDownloadLimit: (id: number, bytesPerSec: number | null) => invoke<void>('set_download_limit', { id, bytesPerSec }),
  /** Takes effect without restarting a running download. */
  setPriority: (id: number, priority: Priority) => invoke<void>('set_download_priority', { id, priority }),
  setDownloadAcceleration: (id: number, mode: 'automatic' | 'single_connection') => invoke<void>('set_download_acceleration', { id, mode }),
  setDownloadMetered: (id: number, allow: boolean) => invoke<void>('set_download_metered', { id, allow }),
  /** Include, exclude or pin adapters for one download; a running one follows. */
  setDownloadInterfaces: (id: number, policy: CoreInterfacePolicy) => invoke<void>('set_download_interfaces', { id, policy }),
  /** The default adapter policy. Cannot pin. */
  setInterfacePolicy: (policy: CoreInterfacePolicy) => invoke<void>('set_interface_policy', { policy }),
  /** The adapters as the Core sees them now (the snapshot's copy is from the last resync). */
  listInterfaces: () => invoke<CoreInterface[]>('list_interfaces')
}

// ── presentation preferences ───────────────────────────────────────────────

export type Theme = 'system' | 'light' | 'dark'
export type Density = 'normal' | 'compact'

export interface UiPrefs {
  theme: Theme
  /** Absent until a first launch resolves it. */
  language?: LanguagePref
  sidebarCollapsed: boolean
  showToolbar: boolean
  showStatusBar: boolean
  showInspector: boolean
  density: Density
  closeAction: 'tray' | 'exit'
  minimizeToTray: boolean
  /** Copied links are offered as downloads. On unless turned off. */
  clipboardMonitor: boolean
  /** Copies never offered: domains (`=host` for one exact host), extensions, link patterns with `*`. */
  clipboardExcludeHosts: string[]
  clipboardExcludeExtensions: string[]
  clipboardExcludePatterns: string[]
  /** https hosts whose browser downloads start without asking (GUI-019); opt-in per site. */
  quickDownloadSites: string[]
  /** Whether the "VoltGet is still running" notice has been shown already. */
  closeToTrayNoticeShown: boolean
  /** A sign-in launch starts in the notification area. On unless turned off. */
  startMinimized: boolean
  /** Desktop notifications at all: the master switch. On unless turned off. */
  notifications: boolean
  /** One switch per kind of notification, each on unless turned off. */
  notifyOnDone: boolean
  notifyOnFail: boolean
  notifyOnClipboard: boolean
  notifyOnExtract: boolean
  notifyOnExtractFail: boolean
  /** A malware scan reported a threat in a download. */
  notifyOnThreat: boolean
  /** A download could not be scanned. */
  notifyOnScanFail: boolean
  /** An update was found, is ready to install, or failed. */
  notifyOnUpdate: boolean
  /** No desktop notification between `quietFrom` and `quietTo`. */
  quietHours: boolean
  /** Minutes after midnight, local time. `quietTo` before `quietFrom` spans midnight. */
  quietFrom: number
  quietTo: number
  soundOnDone: boolean
  /** A download the user starts by itself opens its Progress window. */
  showProgressWindow: boolean
  /** A finished download shows its completion window; otherwise a notice. */
  showCompletionWindow: boolean
  completionClose: 'stay' | 'auto'
  /** Within `COMPLETION_CLOSE_SECONDS`. */
  completionCloseSeconds: number
  /** Keep the PC from sleeping while downloads run. */
  keepAwake: boolean
  /** Wake the PC for a scheduled Start or Resume (a Windows wake timer). */
  wakeForSchedule: boolean
  /** How much the UI shows (Stage B); the same product underneath. */
  detailLevel: 'simple' | 'advanced' | 'expert'
  /** The first-launch browser card is hidden until then (Unix seconds). */
  browserCardSnoozedUntil: number
}

/** Bounds the shell also enforces (`prefs.rs`). */
export const COMPLETION_CLOSE_SECONDS = { min: 3, max: 60, fallback: 5 } as const
/** `prefs.rs`: each exclusion list holds at most this many entries of this many bytes. */
export const CLIPBOARD_EXCLUSION_LIMIT = { items: 64, length: 128 } as const

export const DEFAULT_PREFS: UiPrefs = {
  theme: 'system',
  sidebarCollapsed: false,
  showToolbar: true,
  showStatusBar: true,
  showInspector: true,
  density: 'normal',
  closeAction: 'tray',
  minimizeToTray: false,
  clipboardMonitor: true,
  clipboardExcludeHosts: [],
  clipboardExcludeExtensions: [],
  clipboardExcludePatterns: [],
  quickDownloadSites: [],
  closeToTrayNoticeShown: false,
  startMinimized: true,
  notifications: true,
  notifyOnDone: true,
  notifyOnFail: true,
  notifyOnClipboard: true,
  notifyOnExtract: true,
  notifyOnExtractFail: true,
  notifyOnThreat: true,
  notifyOnScanFail: true,
  notifyOnUpdate: true,
  quietHours: false,
  quietFrom: 22 * 60,
  quietTo: 7 * 60,
  soundOnDone: true,
  showProgressWindow: true,
  showCompletionWindow: true,
  completionClose: 'stay',
  completionCloseSeconds: COMPLETION_CLOSE_SECONDS.fallback,
  keepAwake: true,
  wakeForSchedule: false,
  detailLevel: 'advanced',
  browserCardSnoozedUntil: 0
}

/** Stored values from any earlier build, repaired rather than trusted. */
export function readPrefs(raw: Record<string, unknown>): UiPrefs {
  const p: UiPrefs = { ...DEFAULT_PREFS }
  // The retired "green" theme was a dark theme; it stays dark.
  if (raw.theme === 'light' || raw.theme === 'dark' || raw.theme === 'system') p.theme = raw.theme
  else if (raw.theme === 'green') p.theme = 'dark'
  if (typeof raw.language === 'string') p.language = raw.language as LanguagePref
  for (const k of ['sidebarCollapsed', 'showToolbar', 'showStatusBar', 'showInspector', 'minimizeToTray', 'soundOnDone', 'showProgressWindow', 'showCompletionWindow', 'clipboardMonitor', 'closeToTrayNoticeShown', 'startMinimized', 'notifications', 'notifyOnDone', 'notifyOnFail', 'notifyOnClipboard', 'notifyOnExtract', 'notifyOnExtractFail', 'notifyOnThreat', 'notifyOnScanFail', 'notifyOnUpdate', 'quietHours', 'keepAwake', 'wakeForSchedule'] as const) {
    if (typeof raw[k] === 'boolean') p[k] = raw[k] as boolean
  }
  for (const k of ['quietFrom', 'quietTo'] as const) {
    const v = raw[k]
    if (typeof v === 'number' && Number.isInteger(v) && v >= 0 && v < 24 * 60) p[k] = v
  }
  for (const k of ['clipboardExcludeHosts', 'clipboardExcludeExtensions', 'clipboardExcludePatterns'] as const) {
    const v = raw[k]
    if (Array.isArray(v)) p[k] = v.filter((x): x is string => typeof x === 'string').slice(0, CLIPBOARD_EXCLUSION_LIMIT.items)
  }
  if (raw.completionClose === 'stay' || raw.completionClose === 'auto') p.completionClose = raw.completionClose
  const secs = raw.completionCloseSeconds
  if (typeof secs === 'number' && Number.isInteger(secs) && secs >= COMPLETION_CLOSE_SECONDS.min && secs <= COMPLETION_CLOSE_SECONDS.max) p.completionCloseSeconds = secs
  if (raw.density === 'compact' || raw.density === 'normal') p.density = raw.density
  if (raw.closeAction === 'exit' || raw.closeAction === 'tray') p.closeAction = raw.closeAction
  if (raw.detailLevel === 'simple' || raw.detailLevel === 'advanced' || raw.detailLevel === 'expert') p.detailLevel = raw.detailLevel
  const snooze = raw.browserCardSnoozedUntil
  if (typeof snooze === 'number' && Number.isInteger(snooze) && snooze >= 0) p.browserCardSnoozedUntil = snooze
  return p
}

export const getPrefs = (): Promise<Record<string, unknown>> => invoke('ui_prefs_get')
export const setPrefs = (patch: Partial<UiPrefs>): Promise<Record<string, unknown>> => invoke('ui_prefs_set', { patch })

/**
 * Ask the shell to apply the title-bar rule again (src-tauri/src/theme.rs).
 * The shell sets every window's native theme when it is built and when the
 * theme preference changes; High Contrast turning on or off is seen here,
 * as `forced-colors`, and a forced dark title bar must give way to it.
 */
export const refreshNativeTheme = (): Promise<void> => invoke('refresh_native_theme')
export const onPrefsChanged = (cb: (raw: Record<string, unknown>) => void): Promise<UnlistenFn> =>
  listen<Record<string, unknown>>('voltget://ui_prefs_changed', (e) => cb(e.payload))
