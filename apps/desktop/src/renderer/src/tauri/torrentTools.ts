// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The torrent tools added after the first torrent release: sharing out,
 * making a torrent, moving and renaming its data, its own limits, health and
 * the piece map, the alternative speed, category rules and RSS feeds. The
 * shell's commands of the same names (`torrent_tools.rs`); every rule is the
 * Core's.
 *
 * No address with a secret arrives here unasked: the Core masks tracker and
 * feed addresses; a magnet link carries its passkeys only when the user asked
 * for that copy.
 */

import { invoke } from '@tauri-apps/api/core'
import type { SeedMode } from './power'

// ── sharing out ─────────────────────────────────────────────────────────────

export interface TorrentIdentities {
  v1: string | null
  v2: string | null
}

export interface TorrentLinkCopy {
  link: string
  /** Addresses left out because they may carry a secret. */
  omitted: number
}

export interface ExportedTorrent {
  path: string
  omitted: number
  /** A private torrent: its member-specific trackers are never written. */
  private: boolean
}

// ── making a torrent ────────────────────────────────────────────────────────

export type TorrentFormat = 'v1' | 'v2' | 'hybrid'

export interface CreateTorrentRequest {
  source: string
  output: string
  format: TorrentFormat
  /** Bytes per piece; `null`: chosen from the size. */
  piece_size: number | null
  private: boolean
  /** One address per line; a blank line starts the next tier. */
  trackers: string[]
  web_seeds: string[]
  comment: string | null
  start_seeding: boolean
}

export type CreationState = 'hashing' | 'done' | 'failed' | 'cancelled'

export interface TorrentCreation {
  id: number
  state: CreationState
  source: string
  output: string
  hashed_pieces: number
  total_pieces: number
  info_hash: string | null
  download: number | null
  error: string | null
}

// ── health and the piece map ────────────────────────────────────────────────

export type HealthVerdict = 'complete' | 'available' | 'partial' | 'stalled'

export interface TorrentHealth {
  verdict: HealthVerdict
  seeds_connected: number
  peers_connected: number
  distributed_copies_milli: number
  missing_pieces: number
  unavailable_pieces: number
  /** What its trackers report: not seen by VoltGet itself. */
  reported_seeds: number | null
  reported_peers: number | null
}

export interface PieceCell {
  verified: number
  downloading: number
  missing: number
  unavailable: number
  skipped: number
}

export interface TorrentPieceMap {
  pieces: number
  cells: PieceCell[]
  totals: PieceCell
  availability_min: number | null
  availability_mean_x100: number | null
  stuck: string | null
}

// ── every torrent ───────────────────────────────────────────────────────────

export type TorrentEncryption = 'allow' | 'prefer' | 'require'

export interface IpFilterInfo {
  ranges: number
  rules: number
  rejected: number
  updated_unix: number
}

export type SpeedMode = 'normal' | 'alternative' | 'scheduled'

export interface SpeedWindow {
  /** Monday first. */
  days: [boolean, boolean, boolean, boolean, boolean, boolean, boolean]
  /** Minutes after local midnight. */
  from: number
  to: number
}

export interface AltSpeed {
  mode: SpeedMode
  download_bps?: number | null
  upload_bps?: number | null
  windows?: SpeedWindow[]
  override_until?: [boolean, number] | null
}

export interface TorrentAltSpeedState {
  settings: AltSpeed
  active: boolean
  next_change_unix: number | null
}

export interface TorrentCategoryPolicy {
  download_limit_bps?: number | null
  upload_limit_bps?: number | null
  seed_mode?: SeedMode | null
  seed_ratio_x100?: number | null
  seed_minutes?: number | null
}

// ── RSS ─────────────────────────────────────────────────────────────────────

export interface RssRule {
  name: string
  contains: string[]
  excludes: string[]
  enabled: boolean
}

export interface RssFeedInput {
  name: string
  /** Empty on an update: keep the address it has (the renderer never sees it). */
  url: string
  every_minutes: number
  enabled: boolean
  auto_download: boolean
  rules: RssRule[]
  category: string | null
  destination_dir: string
}

export interface RssFeedView {
  id: number
  name: string
  display_url: string
  secret: boolean
  lost: boolean
  every_minutes: number
  enabled: boolean
  auto_download: boolean
  rules: RssRule[]
  category: string | null
  destination_dir: string
  last_checked_unix: number | null
  next_check_unix: number | null
  failures: number
  last_error: string | null
}

export type RssItemKind = 'magnet' | 'torrent' | 'page'

export interface RssItemView {
  title: string
  kind: RssItemKind
  display_link: string
  matched_rule: string | null
  seen: boolean
}

export interface RssCheck {
  not_modified: boolean
  items: number
  added: number[]
  already_seen: number
}

export const RSS_MIN_MINUTES = 5
export const RSS_MAX_MINUTES = 7 * 24 * 60

export const torrentTools = {
  identities: (id: number) => invoke<TorrentIdentities>('torrent_identities', { id }),
  link: (id: number, withSecrets: boolean) => invoke<TorrentLinkCopy>('torrent_link', { id, withSecrets }),
  /** The save picker, then the export; `null` if cancelled. */
  exportFile: (id: number, name: string) => invoke<ExportedTorrent | null>('export_torrent_file', { id, name }),

  chooseShareFile: () => invoke<string | null>('choose_share_file'),
  chooseOutput: (name: string) => invoke<string | null>('choose_torrent_output', { name }),
  create: (req: CreateTorrentRequest) => invoke<number>('create_torrent', { req }),
  creations: () => invoke<TorrentCreation[]>('torrent_creations'),
  cancelCreation: (id: number) => invoke<void>('cancel_torrent_creation', { id }),

  moveData: (id: number, folder: string) => invoke<void>('move_torrent_data', { id, folder }),
  cancelMove: (id: number) => invoke<void>('cancel_torrent_move', { id }),
  rename: (id: number, file: number, newPath: string) => invoke<void>('rename_torrent_file', { id, file, newPath }),

  setSuperSeeding: (id: number, on: boolean) => invoke<void>('set_torrent_super_seeding', { id, on }),
  setPeerLimits: (id: number, maxConnections: number | null, maxUploads: number | null) => invoke<void>('set_torrent_peer_limits', { id, maxConnections, maxUploads }),
  health: (id: number) => invoke<TorrentHealth | null>('torrent_health', { id }),
  pieceMap: (id: number, cells: number) => invoke<TorrentPieceMap | null>('torrent_piece_map', { id, cells }),

  setConnectionLimits: (connections: number | null, uploadSlots: number | null) => invoke<void>('set_torrent_connection_limits', { connections, uploadSlots }),
  setEncryption: (encryption: TorrentEncryption) => invoke<void>('set_torrent_encryption', { encryption }),
  /** `null` turns the filter off. */
  setIpFilter: (list: string | null) => invoke<IpFilterInfo | null>('set_torrent_ip_filter', { list }),
  chooseIpFilter: () => invoke<IpFilterInfo | null>('choose_torrent_ip_filter'),
  ipFilter: () => invoke<IpFilterInfo | null>('torrent_ip_filter'),
  altSpeed: () => invoke<TorrentAltSpeedState>('torrent_alt_speed'),
  setAltSpeed: (alt: AltSpeed) => invoke<void>('set_torrent_alt_speed', { alt }),
  switchAltSpeed: (on: boolean) => invoke<void>('switch_torrent_alt_speed', { on }),
  /** The scheduled (time-of-day) limit for HTTP downloads (ENG-027): the same model as the torrent alternative speed, download only. */
  limitSchedule: () => invoke<TorrentAltSpeedState>('limit_schedule'),
  setLimitSchedule: (schedule: AltSpeed) => invoke<void>('set_limit_schedule', { schedule }),
  switchLimitSchedule: (on: boolean) => invoke<void>('switch_limit_schedule', { on }),
  setCategoryPolicy: (id: string, policy: TorrentCategoryPolicy | null, applyToExisting: boolean) =>
    invoke<void>('set_category_torrent_policy', { id, policy, applyToExisting }),

  rssFeeds: () => invoke<RssFeedView[]>('rss_feeds'),
  addRssFeed: (input: RssFeedInput) => invoke<number>('add_rss_feed', { input }),
  updateRssFeed: (id: number, input: RssFeedInput) => invoke<void>('update_rss_feed', { id, input }),
  removeRssFeed: (id: number) => invoke<void>('remove_rss_feed', { id }),
  checkRssFeed: (id: number) => invoke<RssCheck>('check_rss_feed', { id }),
  rssPreview: (id: number) => invoke<RssItemView[]>('rss_preview', { id }),
  addRssItem: (id: number, index: number) => invoke<number>('add_rss_item', { id, index })
}
