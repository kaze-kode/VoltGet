// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Queues, the schedule, categories, batch add and the settings the Core owns.
 *
 * ```text
 *   React ──► powerApi ──► invoke() ──► voltget-app-api ──► VoltGet Core
 * ```
 *
 * Every type here mirrors a Rust DTO in `voltget-app-api`, field for field, so
 * a change on that side shows up as a type error rather than as a value that
 * quietly reads `undefined`. Tagged Rust enums are modelled as discriminated
 * unions for the same reason.
 *
 * None of these decide anything: the Core owns what a queue is, when a
 * download may start, what a category folder may contain and what a proxy
 * address may look like, and refuses what it does not like. This file is the
 * one place the renderer names those commands.
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import type { Acceleration, CoreTorrentPortStatus, MeteredPolicy, ServerLimit } from './contract'

// ── the Core's own limits, so the UI does not invent its own ───────────────

/** `queues::MAX_ACTIVE_LIMIT` — simultaneous *downloads* in one queue. */
export const MAX_ACTIVE_LIMIT = 16
/** `queues::DEFAULT_MAX_ACTIVE` — what a new queue starts with, as the Core's own default. */
export const DEFAULT_QUEUE_MAX_ACTIVE = 4
/** `queues::MAX_NAME_CHARS`. */
export const MAX_QUEUE_NAME_CHARS = 40
/** `queues::QueueId::MAIN` — the queue that always exists and cannot be deleted. */
export const MAIN_QUEUE = 1
/** Connections one download may open: `set_connection_ceiling` accepts 1..=64. */
export const MAX_CONNECTIONS_PER_DOWNLOAD = 64
/** `dto::MAX_ACTIVE_DOWNLOADS` — downloads at once across every queue. */
export const MAX_ACTIVE_DOWNLOADS = 64
/** `dto::DEFAULT_MAX_ACTIVE_DOWNLOADS`. */
export const DEFAULT_MAX_ACTIVE_DOWNLOADS = 8
/** `batch::MAX_ITEMS`. */
export const MAX_BATCH_ITEMS = 1000

// ── queues ─────────────────────────────────────────────────────────────────

export interface CoreQueue {
  id: number
  name: string
  max_active: number
  /** Shared by this queue's downloads; `null` is unlimited. */
  limit_bps: number | null
  running: boolean
  /** Download ids in the order they start. */
  order: number[]
}

/** Why a download that the user wants is not transferring. */
export type WaitReason =
  | 'queue_full'
  | 'queue_stopped'
  | 'retrying'
  | 'offline'
  | 'global_limit'
  /** Its queue is stopped and the schedule starts it (`waiting_until_unix_ms`). */
  | 'scheduled'
  /** A data quota that covers it is used up, until it resets. */
  | 'quota'
  /** The site or proxy refused the login; it waits for a new one. */
  | 'credentials'
  /** Held for the user's decision. */
  | 'user'
  /** A torrent Windows would route over an adapter the user excluded. */
  | 'excluded_route'

// ── categories ─────────────────────────────────────────────────────────────

/** What "All in subfolders" changed (GUI-079). */
export interface SubfoldersApplied {
  changed: { id: string; before: string | null; after: string | null }[]
  category_folders_were_on: boolean
}

export interface CoreCategory {
  id: string
  name: string
  extensions: string[]
  mime_prefixes: string[]
  /** Relative folder under the download folder; `null` means the folder itself. */
  folder: string | null
  builtin: boolean
  /** What "its own subfolder (automatic)" means for it, decided by the Core; absent for none. Never localized. */
  default_folder?: string | null
  /** Its own torrent rules, over the global ones; absent for none. */
  torrent?: import('./torrentTools').TorrentCategoryPolicy | null
}

export interface CategoryInput {
  name: string
  extensions: string[]
  folder: string | null
}

// ── schedule ───────────────────────────────────────────────────────────────

export type ScheduleAction = 'start_queue' | 'stop_queue' | 'pause_queue' | 'resume_queue'

export interface ScheduleRuleInput {
  queue: number
  action: ScheduleAction
  /** Monday first. Not used when `date` is set. */
  days: [boolean, boolean, boolean, boolean, boolean, boolean, boolean]
  /** Minutes after local midnight, 0..=1439. */
  minute: number
  enabled: boolean
  /** A one-time rule's local date, `YYYY-MM-DD`; it switches itself off after it runs. */
  date?: string | null
}

// ── seeding ────────────────────────────────────────────────────────────────

/** `dto::SeedMode`: what a torrent does when it finishes. */
export type SeedMode = 'stop' | 'ratio' | 'time' | 'forever'

export interface SeedPolicy {
  mode: SeedMode
  ratio: number
  minutes: number
  /** At most this many seed by the rule at once; absent or null: no limit. */
  max_active?: number | null
}

export const DEFAULT_SEED_POLICY: SeedPolicy = { mode: 'stop', ratio: 1, minutes: 60 }

// ── media helpers ──────────────────────────────────────────────────────────

/** `dto::HelperStatus`. */
export type HelperStatus = 'ready' | 'missing' | 'not_approved' | 'unusable'

export interface HelperState {
  status: HelperStatus
  version: string | null
  detail: string | null
}

/** `dto::MediaHelpers`: FFmpeg and yt-dlp (installed with VoltGet, or the user's own). */
export interface MediaHelpers {
  folder: string | null
  ffmpeg: HelperState
  yt_dlp: HelperState
  /** The builds VoltGet accepts, as `name version`. */
  accepted: string[]
}

/** `media_components::SiteReaderStatus`: the yt-dlp build in use and the one to go back to. */
export interface SiteReaderStatus {
  installed: string | null
  /** A signed update in use, when one is. */
  active: string | null
  previous: string | null
  can_update: boolean
}

/** `media_components::SiteReaderUpdate`. */
export type SiteReaderUpdate = { result: 'current'; version: string } | { result: 'installed'; version: string }

// ── when everything has finished ───────────────────────────────────────────

/** `dto::CompletionAction`. Armed for one run; never kept across a restart. */
export type CompletionAction =
  | { kind: 'none' }
  | { kind: 'exit' }
  | { kind: 'sleep' }
  | { kind: 'hibernate' }
  | { kind: 'shutdown' }
  /** An `.exe` by its full path; arguments stay a list, never one command line. */
  | { kind: 'launch_program'; path: string; args: string[] }

/** What a scoped completion action is armed for (`CompletionScope`, ENG-069). */
export type CompletionScope = { kind: 'queue'; queue: number } | { kind: 'download'; id: number }

/** The actions a menu offers for one queue or one download (a program needs the Scheduler's form). */
export const SCOPED_COMPLETION_KINDS = ['none', 'exit', 'sleep', 'hibernate', 'shutdown'] as const

/** `automation::Countdown`: every window counts down to the same moment. */
export interface CompletionCountdown {
  action: CompletionAction
  at_unix_ms: number
  generation: number
}

export type CompletionOutcome = { outcome: 'cancelled' } | { outcome: 'done' } | { outcome: 'failed'; message: string }

export const onCompletionCountdown = (cb: (c: CompletionCountdown) => void): Promise<UnlistenFn> =>
  listen<CompletionCountdown>('voltget://completion_countdown', (e) => cb(e.payload))
export const onCompletionOutcome = (cb: (o: CompletionOutcome) => void): Promise<UnlistenFn> =>
  listen<CompletionOutcome>('voltget://completion_outcome', (e) => cb(e.payload))

/** A rule as the Core reports it: the rule itself plus when it next runs. */
export interface CoreScheduleRule extends ScheduleRuleInput {
  id: number
  /** Unix seconds; `null` when the rule is disabled. */
  next_run_unix: number | null
}

// ── proxy ──────────────────────────────────────────────────────────────────

/**
 * `system`: whatever Windows is set to (a proxy, a PAC script, auto-detect).
 * `https`: an HTTP proxy reached over TLS (ENG-053).
 */
export type ProxyKind = 'http' | 'https' | 'socks5' | 'socks4' | 'system'

/**
 * What the Core will tell the UI about the proxy. There is deliberately no
 * password here: the Core never returns one, and `has_password` is the only
 * thing the UI needs in order to say "Password saved".
 */
export interface CoreProxy {
  kind: ProxyKind
  host: string
  port: number
  username: string | null
  has_password: boolean
  /** Hosts reached directly. Absent when empty. */
  bypass?: string[]
  /** The user's Windows sign-in may answer this proxy (ENG-052). Absent from an older Core. */
  windows_sign_in?: boolean
  /** Plain-HTTP requests may go to this proxy as they are when it refuses to tunnel (ENG-053). */
  plain_http_via_get?: boolean
}

/** What Windows' own proxy settings say; reading them changes nothing. */
export interface WindowsProxyImport {
  auto_detect: boolean
  auto_config_url: string | null
  kind: ProxyKind | null
  host: string | null
  port: number | null
  bypass: string[]
}

/** A connection made the way a download would make it. */
export interface ProxyTest {
  ok: boolean
  /** `host:port` of the proxy used; `null` when the connection was direct. */
  via: string | null
  millis: number
  message: string | null
}

/** What the UI submits. `password: null` keeps the stored one. */
export interface ProxyInput {
  kind: ProxyKind
  host: string
  port: number
  username: string | null
  password: string | null
  /** HTTP and HTTPS proxies only; the Core ignores it for any other kind. */
  windows_sign_in?: boolean
  plain_http_via_get?: boolean
}

// ── batch ──────────────────────────────────────────────────────────────────

export type InvalidReason =
  | 'not_a_url'
  | 'unsupported_scheme'
  | 'contains_credentials'
  | 'too_long'
  | 'too_many'

/**
 * One line's verdict. The Rust enum is internally tagged on `outcome` and
 * flattened into the item, so the fields sit beside `line` and `url`.
 */
export type BatchItem = { line: number; url: string } & (
  | { outcome: 'added'; id: number }
  // The Rust variant carries the earlier line in a field also called `line`,
  // which serde flattens over the item's own, so only the outcome is used.
  | { outcome: 'duplicate_line' }
  | { outcome: 'already_added'; id: number }
  | { outcome: 'invalid'; reason: InvalidReason }
  | { outcome: 'failed'; message: string }
)

export interface BatchRequest {
  text: string
  destination_dir: string
  queue: number | null
  category: string | null
  start: boolean
  /** Line numbers the caller recognised as HLS/DASH manifests; those become stream downloads. */
  stream_lines: number[]
  /** Expand `[1-20]`, `[01-99]`, `[a-z]`, `[0-100:5]` in each line (ENG-072). */
  patterns?: boolean
  /** What the browser sent with each of its links, by address ("Download all links", ENG-085). */
  browser?: BatchBrowserLink[]
}

/** A link from the browser, with what the browser sent with it. */
export interface BatchBrowserLink {
  url: string
  referrer: string | null
  cookie: string | null
  user_agent: string | null
}

/** What a batch would add, judged by the Core as `create_batch` judges it (ENG-072). */
export interface BatchPreview {
  new: number
  duplicates: number
  invalid: number
  items: BatchItem[]
  truncated: boolean
}

export interface BatchResult {
  items: BatchItem[]
}

// ── the commands ───────────────────────────────────────────────────────────

/** What the shell did with a cancel (GUI-050). */
export type CancelResult = 'cancelled' | 'too_late' | 'nothing_pending'

export const powerApi = {
  // queues
  createQueue: (name: string, maxActive: number) => invoke<number>('create_queue', { name, maxActive }),
  renameQueue: (id: number, name: string) => invoke<void>('rename_queue', { id, name }),
  setQueueMaxActive: (id: number, maxActive: number) => invoke<void>('set_queue_max_active', { id, maxActive }),
  /** `null` is unlimited. */
  setQueueLimit: (id: number, bytesPerSec: number | null) => invoke<void>('set_queue_limit', { id, bytesPerSec }),
  deleteQueue: (id: number) => invoke<void>('delete_queue', { id }),
  startQueue: (id: number) => invoke<void>('start_queue', { id }),
  stopQueue: (id: number) => invoke<void>('stop_queue', { id }),
  setDownloadQueue: (id: number, queue: number) => invoke<void>('set_download_queue', { id, queue }),
  moveDownload: (id: number, index: number) => invoke<void>('move_download', { id, index }),

  // schedule
  addScheduleRule: (rule: ScheduleRuleInput) => invoke<number>('add_schedule_rule', { rule }),
  updateScheduleRule: (id: number, rule: ScheduleRuleInput) => invoke<void>('update_schedule_rule', { id, rule }),
  removeScheduleRule: (id: number) => invoke<void>('remove_schedule_rule', { id }),

  // categories
  addCategory: (category: CategoryInput) => invoke<string>('add_category', { category }),
  updateCategory: (id: string, category: CategoryInput) => invoke<void>('update_category', { id, category }),
  removeCategory: (id: string) => invoke<void>('remove_category', { id }),
  setDownloadCategory: (id: number, category: string) => invoke<void>('set_download_category', { id, category }),
  setCategoryFolders: (on: boolean) => invoke<void>('set_category_folders', { on }),
  /** "All in subfolders": one change the Core saves once, all of it or none (GUI-079). */
  putCategoriesInSubfolders: () => invoke<SubfoldersApplied>('put_categories_in_subfolders'),
  setHttp3: (on: boolean) => invoke<void>('set_http3', { on }),

  // batch
  createBatch: (request: BatchRequest) => invoke<BatchResult>('create_batch', { request }),
  previewBatch: (text: string, patterns: boolean) => invoke<BatchPreview>('preview_batch', { text, patterns }),

  // settings the Core owns
  setDownloadDir: (dir: string | null) => invoke<void>('set_download_dir', { dir }),
  /** A ceiling for automatic acceleration, never a target. `null`: the engine's own. */
  setConnectionCeiling: (ceiling: number | null) => invoke<void>('set_connection_ceiling', { ceiling }),
  /** Sites with a connection cap of their own; `[]` removes them all. */
  setServerLimits: (limits: ServerLimit[]) => invoke<void>('set_server_limits', { limits }),
  setAcceleration: (mode: Acceleration) => invoke<void>('set_acceleration', { mode }),
  setMeteredNetworks: (policy: MeteredPolicy) => invoke<void>('set_metered_networks', { policy }),
  /** Downloads at once across every queue; `null`: only each queue's own limit. */
  setMaxActiveDownloads: (max: number | null) => invoke<void>('set_max_active_downloads', { max }),
  setCompletionAction: (action: CompletionAction) => invoke<void>('set_completion_action', { action }),
  /** Arm an action for when one queue has drained (ENG-069); `none` disarms it. */
  setQueueCompletionAction: (queue: number, action: CompletionAction) => invoke<void>('set_queue_completion_action', { queue, action }),
  /** Arm an action for when one download has finished (ENG-069); `none` disarms it. */
  setDownloadCompletionAction: (id: number, action: CompletionAction) => invoke<void>('set_download_completion_action', { id, action }),
  /** What is armed per queue and per download. */
  scopedCompletionActions: () => invoke<[CompletionScope, CompletionAction][]>('scoped_completion_actions').then((l) => l ?? []),
  completionPending: () => invoke<CompletionCountdown | null>('completion_pending'),
  /** Cancel the countdown the window shows; only `cancelled` means it will not happen (GUI-050). */
  completionCancel: (generation: number) => invoke<CancelResult>('completion_cancel', { generation }),
  completionNow: () => invoke<void>('completion_now'),
  mediaHelpers: () => invoke<MediaHelpers>('media_helpers'),
  setSeedingPolicy: (policy: SeedPolicy) => invoke<void>('set_seeding_policy', { policy }),
  setTorrentPortForwarding: (on: boolean) => invoke<void>('set_torrent_port_forwarding', { on }),
  /** `null`: a new port each time the engine starts. */
  setTorrentListenPort: (port: number | null) => invoke<void>('set_torrent_listen_port', { port }),
  /** `null` while no torrent engine runs. */
  torrentPortStatus: () => invoke<CoreTorrentPortStatus | null>('torrent_port_status'),
  refreshMediaHelpers: () => invoke<MediaHelpers>('refresh_media_helpers'),
  /** `null` stops looking in a folder. */
  setHelpersDir: (folder: string | null) => invoke<MediaHelpers>('set_helpers_dir', { folder }),
  siteReader: () => invoke<SiteReaderStatus>('site_reader_status'),
  /** Fetches VoltGet's signed site reader manifest and installs a newer build after it passes its check. */
  updateSiteReader: () => invoke<SiteReaderUpdate>('site_reader_update'),
  rollBackSiteReader: () => invoke<SiteReaderStatus>('site_reader_roll_back'),
  /** `null` turns the proxy off. The password is sent, never read back. */
  setProxy: (proxy: ProxyInput | null) => invoke<void>('set_proxy', { proxy }),
  setProxyBypass: (entries: string[]) => invoke<void>('set_proxy_bypass', { entries }),
  windowsProxy: () => invoke<WindowsProxyImport>('windows_proxy'),
  /** `null`: a well-known HTTPS site. */
  testProxy: (target: string | null) => invoke<ProxyTest>('test_proxy', { target }),
  /** Test the proxy as the Options window holds it, before it is saved (GUI-091): `null` is no proxy. Saves nothing. */
  testProxyDraft: (draft: ProxyInput | null, bypass: string[] | null, target: string | null) =>
    invoke<ProxyTest>('test_proxy_draft', { draft, bypass, target }),
  /** How many learned Volt Boost starting points exist; never which sites. */
  voltBoostMemory: () => invoke<{ remembered: number }>('volt_boost_memory'),
  forgetVoltBoostMemory: () => invoke<void>('forget_volt_boost_memory')
}
