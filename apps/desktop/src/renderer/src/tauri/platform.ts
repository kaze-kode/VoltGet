// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The download intelligence platform (A+B Stage B): rules, tags and saved
 * filters, the journal, analytics, advice, sources, providers, the Security
 * Center, the local API, and moving state in and out. Mirrors the Core's
 * `rules`, `organize`, `journal`, `analytics`, `advice`, `sources`,
 * `providers`, `security` and `portable` modules; the shell's `platform`.
 */

import { invoke } from '@tauri-apps/api/core'
import type { CoreDownloadState } from './contract'

// ── rules ────────────────────────────────────────────────────────────────

export type RouteKind = 'http' | 'https' | 'ftp' | 'media' | 'torrent'
export type NetworkKind = 'ethernet' | 'wifi' | 'cellular' | 'other'

export type Condition =
  | { kind: 'domain'; value: string }
  | { kind: 'route'; value: RouteKind }
  | { kind: 'extension'; values: string[] }
  | { kind: 'mime'; value: string }
  | { kind: 'size_at_least'; bytes: number }
  | { kind: 'size_at_most'; bytes: number }
  | { kind: 'file_name'; pattern: string }
  | { kind: 'category'; value: string }
  | { kind: 'tag'; value: string }
  | { kind: 'browser'; value: string }
  | { kind: 'provider'; value: string }
  | { kind: 'network_type'; value: NetworkKind }
  | { kind: 'metered'; value: boolean }
  | { kind: 'queue'; value: number }
  | { kind: 'time_window'; from_minute: number; to_minute: number; days: boolean[] }

export type Action =
  | { kind: 'set_category'; value: string }
  | { kind: 'set_folder'; path: string }
  | { kind: 'set_queue'; value: number }
  | { kind: 'set_priority'; value: 'low' | 'normal' | 'high' }
  | { kind: 'set_speed_limit'; bps: number | null }
  | { kind: 'set_acceleration'; single_connection: boolean }
  | { kind: 'avoid_metered' }
  | { kind: 'add_tag'; value: string }
  | { kind: 'dont_start' }
  | { kind: 'export_to'; destination: number; delete_local: boolean }

export type RuleField = 'category' | 'folder' | 'queue' | 'priority' | 'speed_limit' | 'acceleration' | 'metered' | 'start' | 'tags' | 'export'

export interface RuleInput {
  name: string
  enabled: boolean
  priority: number
  match_all: boolean
  conditions: Condition[]
  actions: Action[]
  stop: boolean
}

export interface Rule extends RuleInput {
  id: number
  version: number
}

export interface RuleRef {
  id: number
  version: number
}

export interface RuleTrace {
  rule: RuleRef
  name: string
  matched: boolean
  conditions: boolean[]
  applied: Action[]
  stopped: boolean
}

export interface RuleOutcome {
  category: string | null
  folder: string | null
  queue: number | null
  priority: 'low' | 'normal' | 'high' | null
  speed_limit: number | null | undefined
  single_connection: boolean | null
  avoid_metered: boolean
  tags: string[]
  dont_start: boolean
  set_by: Partial<Record<RuleField, RuleRef>>
  trace: RuleTrace[]
  conflicts: { field: RuleField; kept: RuleRef | null; ignored: RuleRef }[]
}

export interface AppliedRule {
  field: RuleField
  rule: number
  version: number
  name: string
}

// ── organisation ─────────────────────────────────────────────────────────

export type TransferKind = 'http' | 'ftp' | 'media' | 'torrent' | 'debrid'
export type GroupBy = 'domain' | 'day' | 'month' | 'category' | 'kind' | 'state' | 'tag'

export interface SearchQuery {
  text?: string | null
  domain?: string | null
  states?: CoreDownloadState[]
  kinds?: TransferKind[]
  category?: string | null
  tags?: string[]
  created_from?: number | null
  created_to?: number | null
  min_bytes?: number | null
  max_bytes?: number | null
}

export interface TagInfo {
  name: string
  color?: string | null
  description?: string
}

export interface SavedFilter {
  id: number
  name: string
  query: SearchQuery
  group_by?: GroupBy | null
}

export interface Organization {
  tags: TagInfo[]
  filters: SavedFilter[]
}

export type DuplicateKind = 'exact_verified_duplicate' | 'same_request' | 'unfinished_counterpart' | 'different_version' | 'likely_same_content'

export interface DuplicateMatch {
  id: number
  kind: DuplicateKind
}

// ── journal, analytics, advice ───────────────────────────────────────────

export type EventKind =
  | 'created'
  | 'started'
  | 'paused'
  | 'resumed'
  | 'waiting'
  | 'retry_scheduled'
  | 'retry_started'
  | 'source_changed'
  | 'network_changed'
  | 'quota_blocked'
  | 'schedule_blocked'
  | 'verification_started'
  | 'verification_failed'
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'removed'
  | 'scan_state_changed'
  | 'extraction_started'
  | 'extraction_completed'
  | 'extraction_failed'
  | 'rule_applied'
  | 'provider_used'
  | 'dropped'

export interface JournalEvent {
  seq: number
  at_ms: number
  download?: number | null
  kind: EventKind
  code?: string | null
  detail?: string | null
}

export interface JournalQuery {
  download?: number | null
  since_ms?: number | null
  kinds?: EventKind[]
  limit?: number | null
}

export interface Retention {
  max_days: number
  max_bytes: number
}

export interface JournalStats {
  segments: number
  bytes: number
  oldest_day: string | null
  dropped: number
}

export interface DomainStat {
  domain: string
  bytes: number
  completed: number
  failed: number
  average_bps: number | null
}

export interface VaultItem {
  id: number
  name: string
  value: number
}

export interface AnalyticsSummary {
  from: string
  to: string
  per_day: { day: string; completed: number; failed: number; bytes: number }[]
  completed: number
  failed: number
  cancelled: number
  bytes: number
  transfer_millis: number
  retries: number
  multi_link_downloads: number
  success_rate: number | null
  average_bps: number | null
  average_completion_secs: number | null
  average_queue_wait_secs: number | null
  bytes_by_kind: Record<string, number>
  by_category: Record<string, number>
  bytes_by_adapter: Record<string, number>
  top_domains: DomainStat[]
  slowest_domains: DomainStat[]
  top_failures: [string, number][]
  largest: VaultItem[]
  most_retried: VaultItem[]
  longest_waiting: VaultItem[]
}

export type Situation =
  | 'fine'
  | 'waiting_for_network'
  | 'failed_offline'
  | 'waiting_for_schedule'
  | 'waiting_for_quota'
  | 'waiting_for_slot'
  | 'queue_stopped'
  | 'waiting_to_retry'
  | 'needs_decision'
  | 'login_required'
  | 'proxy_login_required'
  | 'source_gone'
  | 'source_refused'
  | 'mirror_available'
  | 'file_changed'
  | 'integrity_failed'
  | 'destination_unavailable'
  | 'disk_full'
  | 'storage_failed'
  | 'provider_not_connected'
  | 'provider_unavailable'
  | 'helper_missing'
  | 'blocked_for_safety'
  | 'threat_found'
  | 'scan_failed'
  | 'no_peers'
  | 'no_adapter'
  | 'temporary_failure'
  | 'permanent_failure'
  | 'paused'
  | 'cancelled'

export type Automatic = 'nothing' | 'resumes_when_online' | 'starts_at_scheduled_time' | 'starts_when_quota_resets' | 'starts_when_slot_frees' | 'retries_at' | 'resumes_when_login_changes'

export type RecoveryAction =
  | 'retry'
  | 'resume'
  | 'restart'
  | 'update_login'
  | 'update_proxy_login'
  | 'add_source'
  | 'use_mirror'
  | 'choose_folder'
  | 'free_space'
  | 'connect_provider'
  | 'install_helper'
  | 'decide'
  | 'start_queue'
  | 'review_security'
  | 'check_network_adapters'

export interface Advice {
  situation: Situation
  automatic: Automatic
  action: RecoveryAction | null
  at_unix_ms?: number | null
}

// ── sources, checksums, the Vault's details ──────────────────────────────

export type Compatibility = 'unknown' | 'same_by_checksum' | 'same_by_validator' | 'same_by_fingerprint' | 'same_by_size_and_date_confirmed' | 'unproven' | 'different'

/** What the browser sent with a link taken from it again (ENG-045). */
export interface RefreshContext {
  referrer: string | null
  cookie: string | null
  user_agent: string | null
}

/** What Refresh Download Address found a new link to be (ENG-045). */
export interface RefreshCheck {
  compatibility: Compatibility
  size: number | null
  /** Why it could not be checked, when it could not. */
  reason: string | null
}

export interface SourceEntry {
  id: number
  url: string
  added_by: 'user' | 'rule' | 'provider' | 'browser'
  added_unix: number
  compatibility: Compatibility
  last_success_unix?: number | null
  last_failure_unix?: number | null
  last_failure_code?: string | null
  bytes_delivered: number
}

export interface Sources {
  list: SourceEntry[]
  active: number
  switches: { at_unix: number; from: number; to: number; because?: string | null; compatibility: Compatibility; resumed: boolean }[]
}

export type ChecksumAlgorithm = 'sha256' | 'sha512' | 'md5'

export interface ChecksumRecord {
  spec: { algorithm: ChecksumAlgorithm; value: string; trust: 'user' | 'same_source' }
  verified?: boolean | null
  actual?: string | null
  checked_unix?: number | null
}

export interface VaultDetails {
  started_at_unix?: number | null
  history?: { at_unix: number; state: CoreDownloadState; reason?: string | null }[]
  retries?: { at_unix: number; code: string; attempt: number }[]
  rules_applied?: AppliedRule[]
  sources?: Sources | null
  checksum?: ChecksumRecord | null
  advice?: Advice | null
}

// ── providers, security, local API, portability ─────────────────────────

export type ProviderHealth =
  | { state: 'ready' }
  | { state: 'disabled' }
  | { state: 'not_connected' }
  | { state: 'failing'; reason: string }
  | { state: 'broken'; reason: string }

export interface ProviderDescriptor {
  id: string
  name: string
  version: string
  api_version: number
  kind: 'debrid' | 'url_resolver'
  capabilities: string[]
  permissions: { hosts: string[]; holds_secret: boolean; runs_program: boolean }
  health: ProviderHealth
  timeout_secs: number
  builtin: boolean
  enabled: boolean
}

export interface SecurityItem {
  id: number
  name: string
  code: string
  detail?: string | null
}

export interface SecurityOverview {
  threats: SecurityItem[]
  awaiting_scan: SecurityItem[]
  scan_failures: SecurityItem[]
  checksum_failures: SecurityItem[]
  refused: SecurityItem[]
  archive_findings: SecurityItem[]
  disguised: SecurityItem[]
  unmarked: SecurityItem[]
  recent: JournalEvent[]
  marks_checked: number
}

export interface LocalApiStatus {
  enabled: boolean
  listening: boolean
  pipe: string
}

export interface ImportPlan {
  new: number[]
  already_here: number[]
  invalid: number[]
}

export interface ImportReport {
  created: number[]
  already_here: number
  invalid: number
  failed: number
  rules: number
}

/** One download an IDM list would add, as shown before importing: no login, cookie or signed query value (ENG-076). */
export interface Ef2Preview {
  url: string
  referer?: string | null
  file_name?: string | null
}

/** What importing an IDM list would add (ENG-076). `new` holds at most the first 500. */
export interface Ef2Plan {
  new: Ef2Preview[]
  total_new: number
  already_here: number
  invalid: number
  over_limit: number
  /** How many carry a saved login or cookies: imported only when asked, and sealed. */
  with_credentials: number
}

export interface RestorePlan {
  created_unix: number
  app_version: string
  contract_version: number
  newer: boolean
  credentials: boolean
  downloads_now: number
  downloads_in_backup: number
  unreadable_downloads: number
  /** Made by another Windows account: restored as untrusted input. */
  foreign: boolean
  /** What the restore will not take as it is (diagnostic English). */
  changed: string[]
  rules: number
  categories: number
  watches: number
  quotas: number
  has_ui: boolean
  has_analytics: boolean
}

export interface RestoreApplied {
  previous_store?: string | null
  created_unix: number
}

export const platform = {
  rules: () => invoke<Rule[]>('rules'),
  addRule: (rule: RuleInput) => invoke<number>('add_rule', { rule }),
  updateRule: (id: number, rule: RuleInput) => invoke<void>('update_rule', { id, rule }),
  removeRule: (id: number) => invoke<void>('remove_rule', { id }),
  /** What the rules would do with a download of this address. Nothing is created. */
  testRules: (url: string, fileName?: string | null) =>
    invoke<RuleOutcome>('test_rules', { sample: { url, destination_dir: '', file_name: fileName || null, policy: { limit_bps: null, interfaces: { allowed: [], exclude_metered: false }, strict_resume: null }, start_immediately: false } }),
  setTags: (ids: number[], add: string[], remove: string[]) => invoke<void>('set_tags', { ids, add, remove }),
  organization: () => invoke<Organization | null>('organization').then((o): Organization => ({ tags: o?.tags ?? [], filters: o?.filters ?? [] })),
  setTagInfo: (info: TagInfo) => invoke<void>('set_tag_info', { info }),
  removeTagInfo: (name: string) => invoke<void>('remove_tag_info', { name }),
  saveFilter: (id: number | null, name: string, query: SearchQuery, groupBy: GroupBy | null) => invoke<number>('save_filter', { id, name, query, groupBy }),
  removeFilter: (id: number) => invoke<void>('remove_filter', { id }),
  duplicatesOf: (url: string, fileName: string | null, size: number | null) => invoke<DuplicateMatch[]>('duplicates_of', { url, fileName, size }),
  journal: (query: JournalQuery) => invoke<JournalEvent[]>('journal', { query }),
  journalStats: () => invoke<JournalStats>('journal_stats'),
  setJournalRetention: (retention: Retention) => invoke<void>('set_journal_retention', { retention }),
  analytics: (days: number) => invoke<AnalyticsSummary>('analytics', { days }),
  advice: (id: number) => invoke<Advice>('download_advice', { id }),
  securityOverview: () => invoke<SecurityOverview>('security_overview'),
  addSource: (id: number, url: string) => invoke<number>('add_source', { id, url }),
  removeSource: (id: number, source: number) => invoke<void>('remove_source', { id, source }),
  checkSources: (id: number) => invoke<Sources>('check_sources', { id }),
  useSource: (id: number, source: number, restart: boolean) => invoke<void>('use_source', { id, source, restart }),
  /** Refresh Download Address (ENG-045): judge a new link; nothing changes. */
  refreshCheck: (id: number, url: string, context: RefreshContext | null) => invoke<RefreshCheck>('refresh_check', { id, url, context }),
  /** Use the checked link: the same file continues, otherwise only `restart`. */
  refreshApply: (id: number, restart: boolean) => invoke<void>('refresh_apply', { id, restart }),
  refreshCancel: (id: number) => invoke<void>('refresh_cancel', { id }),
  /** The next link the browser sends from this download's sites is for it; opens its page. True when a page opened. */
  refreshArm: (id: number) => invoke<boolean>('browser_refresh_arm', { id }),
  refreshDisarm: (id: number) => invoke<void>('browser_refresh_disarm', { id }),
  providers: () => invoke<ProviderDescriptor[]>('providers'),
  setProviderEnabled: (id: string, enabled: boolean) => invoke<void>('set_provider_enabled', { id, enabled }),
  openProvidersFolder: () => invoke<void>('open_providers_folder'),
  localApiStatus: () => invoke<LocalApiStatus>('local_api_status'),
  setLocalApiEnabled: (enabled: boolean) => invoke<void>('set_local_api_enabled', { enabled }),
  exportDownloads: () => invoke<boolean>('export_downloads'),
  pickImport: () => invoke<ImportPlan | null>('pick_import'),
  importPicked: () => invoke<ImportReport>('import_picked'),
  /** Pick an IDM list (Tasks › Export, `.ef2`) and see what it would add; nothing is added (ENG-076). */
  pickImportIdm: () => invoke<Ef2Plan | null>('pick_import_idm'),
  /** Add what the picked IDM list holds; its logins only when asked, sealed. */
  importIdmPicked: (withCredentials: boolean) => invoke<ImportReport>('import_idm_picked', { withCredentials }),
  /** Save a redacted diagnostics bundle where the user chooses; `false` when they cancelled (ENG-093). */
  exportDiagnostics: () => invoke<boolean>('export_diagnostics'),
  createBackup: (includeCredentials: boolean) => invoke<boolean>('create_backup', { includeCredentials }),
  pickRestore: () => invoke<RestorePlan | null>('pick_restore'),
  stagePickedRestore: () => invoke<RestorePlan>('stage_picked_restore'),
  restoreApplied: () => invoke<RestoreApplied | null>('restore_applied')
}

/** How much the UI shows (B14); the same product underneath. */
export type DetailLevel = 'simple' | 'advanced' | 'expert'

export const LEVEL_RANK: Record<DetailLevel, number> = { simple: 0, advanced: 1, expert: 2 }

/** Whether something meant for `needed` shows at `level`. Absent means advanced. */
export const shows = (level: DetailLevel | undefined, needed: DetailLevel): boolean => LEVEL_RANK[level ?? 'advanced'] >= LEVEL_RANK[needed]
