// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Core's contract as the renderer sees it — mirrors `voltget-app-api`'s
 * `dto.rs` (contract 3). Every value here is a machine value: states, kinds
 * and reasons are looked up as translation keys, never shown as they are.
 */

import type { CompletionAction, CoreCategory, CoreProxy, CoreQueue, CoreScheduleRule, SeedPolicy, WaitReason } from './power'
import type { VaultDetails } from './platform'

export const EXPECTED_CONTRACT_VERSION = 3

export type CoreDownloadState =
  | 'queued'
  | 'probing'
  | 'downloading'
  | 'paused'
  | 'verifying'
  | 'completed'
  | 'failed'
  | 'cancelled'

/** `DownloadErrorKind`. */
export type CoreErrorKind =
  | 'network'
  | 'rejected'
  | 'auth_required'
  | 'resource_changed'
  | 'storage'
  | 'integrity'
  | 'no_interface'
  | 'invalid_request'
  | 'unsupported'
  | 'needs_helper'
  | 'cancelled'
  | 'internal'

export interface CoreError {
  kind: CoreErrorKind
  /**
   * The specific failure, a stable code (Core `ErrorCode`, snake_case). The
   * UI's sentence comes from it; `kind` is the fallback for a code this
   * build does not know. Absent from records older than codes.
   */
  code?: string
  /** Technical detail, English, URLs cut to their host. Never the sentence shown. */
  message: string
  retryable: boolean
  /** How long the origin asked VoltGet to wait, when it did. */
  retry_after_secs?: number | null
  /** Set when the failure is VoltGet protecting the user. */
  security?: 'warning' | 'critical' | null
}

/** A download waiting to try again (Core `RetrySummary`). */
export interface CoreRetry {
  /** Which retry comes next: 1 for the first. */
  attempt: number
  /** When, in epoch milliseconds; null while it waits for the network. */
  next_at_unix_ms: number | null
}

/** A saved site login, never with its password (Core `SiteLoginSummary`). */
export interface SiteLogin {
  /** `scheme://host[:port]` */
  origin: string
  username: string
}

/** How failures that may pass are retried (Core `RetryPolicy`). */
export interface RetryPolicy {
  enabled: boolean
  max_attempts: number
  indefinite: boolean
}

export type Acceleration = 'automatic' | 'single_connection'
export type MeteredPolicy = 'ask' | 'never' | 'always'

export interface CoreSummary {
  id: number
  url: string
  file_name: string
  destination: string
  state: CoreDownloadState
  total_bytes: number | null
  downloaded_bytes: number
  speed_bps: number
  eta_seconds: number | null
  created_at_unix: number
  error: CoreError | null
  hold?: 'insecure_connection' | null
  retrying?: boolean
  /** Resuming starts over: no ranges, no length, or no validator. Absent from an older Core: false. */
  restarts_on_resume?: boolean
  queue_id: number
  waiting: WaitReason | null
  /** Until when it waits, when that is known (a schedule, a quota, a retry). Epoch ms. */
  waiting_until_unix_ms?: number | null
  /** Audio or video written in one file from its start, not yet finished: a preview can be asked for. */
  previewable?: boolean
  /** Its tags, as the user or a rule gave them (Stage B). */
  tags?: string[]
  category: string
  metered_available?: boolean
  /** Absent from a Core before priorities: Normal. */
  priority?: Priority
  /** Set for streamed media (HLS/DASH, a video page); absent for a plain file. */
  /** `mms`: a Windows Media stream recorded by FFmpeg. */
  media?: 'stream' | 'page' | 'mms' | null
  /** This download's own speed cap, bytes per second; absent when unlimited. */
  limit_bps?: number | null
  /** A torrent's own upload cap; absent when it follows the global one. */
  upload_limit_bps?: number | null
  /** Set for a torrent; absent for everything else. */
  torrent?: CoreTorrentSummary | null
  /** Set when a debrid account is doing part of the work. */
  debrid?: CoreDebridSummary | null
  /** Set once a completed download is found to hold an archive. */
  archive?: CoreArchiveSummary | null
  /** The malware scan, once the download has finished. */
  scan?: CoreScanSummary | null
  /** Its exports to cloud destinations: their own states and progress, never the download's. */
  exports?: import('./cloud').CoreExportSummary[] | null
  /** The Cloud account file it downloads (the File Explorer). */
  cloud_file?: { destination: number; path: string[]; size?: number | null; etag?: string | null } | null
  /** Waiting to try again after a failure that may pass. */
  retry?: CoreRetry | null
  /** Who serves it and how that source is doing (`source_view`). Never a URL. Absent from an older Core. */
  source?: CoreSourcePresentation
  /** Where the file stood on disk at its last report, in slices (see `RangeMap`); kept only in memory. */
  range_map?: number[] | null
  /** A live stream being captured, or captured: what it kept. While capturing there is no total. */
  capture?: CoreCaptureSummary | null
}

/** Why a live capture ended (Core `CaptureEndReason`). */
export type CaptureEnd = 'ended' | 'stopped' | 'stalled' | 'limit_reached' | 'failed'

/**
 * What a live stream's capture kept (Core `CaptureSummary`): counts and media
 * time only, never an address. `end` is absent while it captures or is paused.
 */
export interface CoreCaptureSummary {
  captured_secs: number
  segments: number
  /** Segments the stream no longer offered when VoltGet looked again (HLS). */
  missed_segments?: number
  /** Media time the stream no longer offered when VoltGet looked again (DASH). */
  missed_secs?: number
  /** Segments offered that could not be fetched. */
  failed_segments?: number
  restarts?: number
  /** Times the capture was started again after a pause or a restart of VoltGet: each a break. */
  resumes?: number
  end?: CaptureEnd | null
}

/** What kind of source a label names. */
export type SourceOrigin = 'site' | 'address' | 'torrent' | 'local'

/**
 * How a download's source is doing, as the Core reads it: not asked yet;
 * being resolved (probed, followed, its page read); a network refreshing or
 * verifying a link of its own; verified (it answered as the file, and every
 * link is proven to serve it); waiting for or needing a sign-in; gone; or
 * serving another file.
 */
export type SourceHealth = 'pending' | 'resolving' | 'refreshing' | 'verifying' | 'verified' | 'waiting_sign_in' | 'sign_in_required' | 'unavailable' | 'mismatch'

/** `source_view::SourcePresentation`: who serves a download and how. */
export interface CoreSourcePresentation {
  /** A provider's or site's display name, or the registrable domain. Absent where the origin says it all. */
  label?: string | null
  origin: SourceOrigin
  health: SourceHealth
}

/** Added to a range-map slice's value while a connection writes into it. */
export const RANGE_ACTIVE = 0x80

/** How a download reaches its source. A route, never a protocol. */
export type DownloadRoute = 'auto' | 'native' | 'debrid'

/** Which debrid service. */
export type DebridProviderId = 'real_debrid'

/**
 * Where a debrid-assisted download is. The first three are the provider's
 * own work; from `downloading` it is VoltGet's, and the ordinary progress
 * means what it always means.
 */
export type DebridPhase = 'submitting' | 'fetching_metadata' | 'preparing_remotely' | 'resolving' | 'downloading' | 'complete'

/** Why a download that could have used the account is not using it. */
export type DebridNote = 'host_not_supported' | 'resolution_failed' | 'link_renewed' | 'account_needs_attention'

/** Why the provider refused the account while it was in use. */
export type DebridAttention = 'token_rejected' | 'not_permitted'

export interface CoreDebridSummary {
  provider: DebridProviderId
  phase: DebridPhase
  /** The provider's own progress, in tenths of a percent. Never the download's. */
  remote_progress_permille?: number | null
  cached?: boolean
}

/** A debrid-assisted download's own details: what Properties shows. */
export interface CoreDebridDetails {
  provider: DebridProviderId
  phase: DebridPhase
  host?: string | null
  remote_id?: string | null
  cached: boolean
  /** True when the account really did the work. */
  used?: boolean
  files?: CoreTorrentFile[]
  note?: DebridNote | null
}

/** What a provider offers. Read instead of its name. */
export interface CoreDebridCapabilities {
  unrestrict_links: boolean
  torrents: boolean
  cached_lookup: boolean
  file_selection: boolean
  host_list: boolean
}

export type DebridAccountKind = 'premium' | 'free' | 'unknown'

export interface CoreDebridAccount {
  username?: string | null
  kind: DebridAccountKind
  /** Unix seconds, when the service says. */
  expires_unix?: number | null
  checked_at_unix: number
}

/** The account as Settings shows it. Never the token: there is no field for one. */
export interface CoreDebridSettings {
  provider: DebridProviderId
  connected: boolean
  enabled: boolean
  account?: CoreDebridAccount | null
  capabilities: CoreDebridCapabilities
  host_count?: number
  /** Set when the provider refused the account in use; cleared by Verify or reconnecting. */
  attention?: DebridAttention | null
}

/** Where a torrent is in its own life, which is not its download state. */
export type TorrentPhase = 'fetching_metadata' | 'checking' | 'downloading' | 'waiting_for_peers' | 'complete' | 'seeding'

/** A torrent's live facts, small enough to ride on every progress event. */
export interface CoreTorrentSummary {
  phase: TorrentPhase
  info_hash: string
  uploaded_bytes: number
  upload_bps: number
  peers_connected: number
  peers_known: number
  /** Time spent seeding since it finished, over every session. */
  seeded_secs?: number
  /** Finished and due to seed by the rule, waiting for a seeding slot. Absent from an older Core. */
  seed_waiting?: boolean
}

/** A torrent's files and trackers: what Properties shows. */
export interface CoreTorrentDetails {
  info_hash: string
  files: CoreTorrentFile[]
  trackers: string[]
  /** Every file in the torrent, whether chosen or not. */
  total_bytes: number
  piece_length: number
  uploaded_bytes: number
  /**
   * Torrents go through a SOCKS5 proxy: UDP trackers and the DHT are not
   * used. Absent from an older Core.
   */
  proxied?: boolean
  /** The order its pieces are asked for in. Absent from an older Core: `rarest`. */
  piece_mode?: PieceMode
  /** `trackers` are the user's, not the torrent's own. Absent from an older Core. */
  custom_trackers?: boolean
  /** Super seeding while it seeds, as chosen. */
  super_seeding?: boolean
  /** Its own connection limit and upload slots (`null`: only the shared ones). */
  max_connections?: number | null
  max_uploads?: number | null
  /**
   * For each of `trackers`: whether the SOCKS5 proxy can carry it (the
   * engine's own rule). Absent from an older Core.
   */
  trackers_proxyable?: boolean[]
}

/** One peer a running torrent is connected to, as the engine counts it. */
export interface CoreTorrentPeer {
  /** `ip:port`, as the engine knows it. */
  address: string
  /** What the peer says it runs, if it said. */
  client: string | null
  /** `tcp`, `utp` or `socks` (through the proxy). */
  connection: string | null
  /** Received from this peer, this session. */
  downloaded_bytes: number
  /** Sent to this peer, this session. */
  uploaded_bytes: number
  /** How much of the torrent the peer has, in millionths. Absent from an older Core, as are the fields below. */
  progress_ppm?: number
  /** It has the whole torrent. */
  seed?: boolean
  /** The connection is encrypted. */
  encrypted?: boolean
  /** It connected to us. */
  incoming?: boolean
  /** It has sent nothing for a while although asked. */
  snubbed?: boolean
  /** How it was found. */
  found_via?: PeerSource[]
  /** The adapter the connection goes over, by name. */
  adapter?: string | null
}

/** How a peer was found: a tracker, the DHT, peer exchange, local discovery, or an address it was given (saved from before, or named by its link). */
export type PeerSource = 'tracker' | 'dht' | 'pex' | 'lsd' | 'resume'

/** What a router said to one way of asking it to forward the torrent port. */
export interface CorePortMapAnswer {
  /** `upnp` or `natpmp`. */
  protocol: string
  mapped_port: number | null
  /** The router's or libtorrent's words, untranslated. */
  error: string | null
}

/** The torrent listening port and the router's answers, while the engine runs. */
export interface CoreTorrentPortStatus {
  listen_port: number | null
  configured_port: number | null
  forwarding_requested: boolean
  answers: CorePortMapAnswer[]
}

/** How much a torrent's file matters against its other files (`skip`: not downloaded). */
export type FilePriority = 'skip' | 'low' | 'normal' | 'high' | 'max'

/** The order a torrent asks for its pieces in. */
export type PieceMode = 'rarest' | 'sequential' | 'first_last'

/** Where a tracker stands with a running torrent. */
export type CoreTorrentTrackerState = 'not_contacted' | 'contacting' | 'working' | 'failing'

/** One tracker of a running torrent, as the engine last heard from it. */
export interface CoreTorrentTracker {
  /** As it may be shown: every part that may carry a secret hidden by the Core. */
  url: string
  /** It carries something that may be a secret (hidden). */
  secret?: boolean
  tier: number
  state: CoreTorrentTrackerState
  /** What it last said (failure reason or warning), addresses removed; the tracker's own text. */
  message: string | null
  next_announce_secs: number | null
  seeds: number | null
  peers: number | null
}

export interface CoreTorrentFile {
  index: number
  path: string
  length: number
  selected: boolean
  /** Absent from an older Core: `normal` when selected, else `skip`. */
  priority?: FilePriority
  downloaded_bytes: number
  /** The torrent's own path for it, when the user renamed it. */
  original_path?: string | null
}

/** Start order in a queue and share of contended bandwidth; never a connection count. */
export type Priority = 'high' | 'normal' | 'low'

export interface CoreContribution {
  interface_id: number
  interface_name: string
  bytes: number
  speed_bps: number
}

export type VoltBoostState = 'single_connection' | 'unavailable' | 'standby' | 'active'

/** Which adapters a download may use. `excluded` wins over everything; a pin allows one adapter only. */
export interface CoreInterfacePolicy {
  allowed: number[]
  exclude_metered: boolean
  excluded?: number[]
  pinned?: number | null
}

/** A link's state as the engine sees it. */
export type LinkState = 'warming' | 'healthy' | 'degraded' | 'offline' | 'recovering' | 'excluded'

/** Why a benched link is out (`LinkFailure`): the server turned this network away, no connection, no byte ranges, busy/failing; or the link it got for itself serves another file, or none could be had. */
export type LinkFailure = 'refused' | 'connection_failed' | 'no_ranges' | 'unavailable' | 'source_mismatch' | 'source_unavailable'

/** Which link a network downloads from when not the download's own (`SourceState`): its own being fetched, checked, in use, or not to be had. */
export type LinkSource = 'refreshing' | 'verifying' | 'own' | 'failed'

export interface CoreVoltBoost {
  mode: Acceleration
  state: VoltBoostState
  active_connections: number
  active_segments: number
  active_interfaces: number
  useful_bps: number
  interfaces: {
    interface_id: number
    name: string
    kind: string
    local_ip: string | null
    connections: number
    useful_bps: number
    state?: LinkState
    target_connections?: number
    bytes?: number
    errors?: number
    failovers?: number
    rejoins?: number
    last_error?: string | null
    failure?: LinkFailure | null
    http_status?: number | null
    source?: LinkSource | null
  }[]
  reason: string | null
  /** Connections the controller allows now, across adapters. */
  target_connections?: number
  /** Bytes read from the network over the same three seconds as `useful_bps`, kept or not. */
  wire_bps?: number
  /** This attempt's traffic beyond the useful bytes (payload only). */
  wire?: CoreWireTraffic
  /** Volt Boost's most recent level change and its reason (`probe`, `no_gain`, `loss`, `throttled`, …). */
  last_change?: { from: number; to: number; reason: string; ago_ms: number } | null
}

/** `dto::WireTraffic`: where every byte of an attempt went. `useful / received` is its efficiency. */
export interface CoreWireTraffic {
  useful_bytes: number
  received_bytes: number
  redundant_bytes: number
  abandoned_estimate_bytes: number
  /** Everything taken from the network, at the sockets: what data quotas count. */
  network_bytes?: number
  /** Of network_bytes, estimated; the rest is measured. */
  network_estimated_bytes?: number
  lease_splits: number
  tail_steals: number
}

/** The Vault's fields (A+B Stage B) are additive to contract 3. */
/** One second of a transfer's throughput as the engine measured it: in total, and per adapter. */
export interface CoreThroughputPoint {
  at_unix_ms: number
  speed_bps: number
  links?: { interface_id: number; speed_bps: number }[]
}

/**
 * What a finished file's consistency rests on (Hybrid Integrity Guard;
 * `dto::FileConsistency`). Absent until it is finished and for a download no
 * check judged. Not shown anywhere yet: how it is shown is an owner decision.
 */
export type CoreFileConsistency =
  | { state: 'digest_verified' }
  | { state: 'validator_consistent' }
  | { state: 'sample_consistent' }
  | { state: 'one_response' }
  | { state: 'unverified'; reason: string }

export interface CoreDetails extends VaultDetails {
  summary: CoreSummary
  final_url: string | null
  content_type: string | null
  range_capable: boolean
  segmentation_note: string | null
  validator: string | null
  resumed_bytes: number
  sha256: string | null
  /** Additive to contract 3. */
  consistency?: CoreFileConsistency | null
  per_interface: CoreContribution[]
  multi_link_active: boolean
  multi_link_reason: string | null
  volt_boost?: CoreVoltBoost | null
  /** Time spent transferring over every run, when a run has ended; each run up to its last byte (RC2 issue 11). */
  transfer_millis?: number | null
  /** Time the finishing work took (final save, checks, publish; a media file's combining and converting), over every run. Absent when never measured. Additive to contract 3. */
  finishing_millis?: number | null
  /** When the run going on now began finishing, in Unix ms. Live, never persisted. Additive to contract 3. */
  finishing_since_unix_ms?: number | null
  completed_at_unix?: number | null
  /** A torrent's files and trackers; absent for everything else. */
  torrent?: CoreTorrentDetails | null
  /** The debrid account's part in this download. */
  debrid?: CoreDebridDetails | null
  /** Archives this download produced, and how extracting them went. */
  archive?: CoreArchiveDetails | null
  scan?: CoreScanSummary | null
  /** This download's adapters: include list, exclusions, pin. */
  interface_policy?: CoreInterfacePolicy
  /** The last two minutes it transferred, one point a second (`DownloadDetails::throughput`). Live, never persisted. Additive to contract 3. */
  throughput?: CoreThroughputPoint[]
  /** How a finished media download's file was made. */
  media_output?: MediaOutput | null
}

/**
 * Archives, as the Core exposes them.
 *
 * Extraction is a second operation on a download that has already finished,
 * never a download state: a row whose `state` is `completed` and whose
 * `archive.state` is `extracting` is exactly what it looks like. The two
 * percentages are never added together, and nothing here belongs on the
 * download's own bar.
 */

/** When VoltGet extracts an archive it has just finished downloading. */
export type ArchivePolicy = 'off' | 'ask' | 'auto'

/** What to do about a file that is already where an entry would go. */
export type ArchiveConflict = 'rename' | 'skip' | 'overwrite'

/** How far extraction has got. */
export type ArchiveState =
  | 'pending'
  | 'inspecting'
  | 'waiting_for_password'
  | 'extracting'
  | 'cancelling'
  | 'complete'
  | 'failed'
  | 'cancelled'
  /** VoltGet closed while it was running. Nothing reached the user's folder. */
  | 'interrupted'

/** Why extraction stopped. A code, so the sentence shown is the user's own. */
export type ArchiveFaultCode =
  | 'unavailable'
  | 'not_an_archive'
  | 'corrupt'
  | 'password_required'
  | 'wrong_password'
  | 'missing_volume'
  | 'unsafe_entry'
  | 'too_large'
  | 'too_many_entries'
  | 'suspicious'
  | 'not_enough_space'
  | 'access_denied'
  | 'output_conflict'
  | 'interrupted'
  | 'unknown'

export interface CoreArchiveFault {
  code: ArchiveFaultCode
  /** What was measured: bytes, a count, or a ratio, depending on the code. */
  value?: number | null
  /** The bound it went past, where there is one. */
  limit?: number | null
  /** A missing volume's name, or why an entry was refused. */
  detail?: string | null
}

/** One logical archive found in a download. A volume set is one of these. */
export interface CoreArchiveTask {
  /** The first volume's file name. */
  name: string
  /** `ZIP`, `7z`, `RAR` … the format's own name, untranslated. */
  format: string
  /** How many files on disk this one archive is made of. */
  volumes: number
  total_bytes?: number | null
  encrypted?: boolean
  /** Where its contents went, once it succeeded. */
  output?: string | null
  done?: boolean
}

export interface CoreArchiveSummary {
  state: ArchiveState
  /** Thousandths, of the whole extraction. Never the download's own progress. */
  permille?: number
  /** How many archives were found. */
  tasks: number
  /** Which one is being worked on, counting from 1. */
  current: number
}

export interface CoreArchiveDetails {
  state: ArchiveState
  permille?: number
  tasks: CoreArchiveTask[]
  /** Index into `tasks`. */
  current: number
  output_dir?: string | null
  fault?: CoreArchiveFault | null
  /** The engine's own last words, for the diagnostic line only. */
  engine_detail?: string | null
}

export interface CoreArchiveSettings {
  policy: ArchivePolicy
  conflict: ArchiveConflict
  delete_after?: boolean
  /** How many extractions may run at once. 1..4. */
  concurrency?: number
  /** Where the extraction engine is. Read by the Core; never set from here. */
  engine_path?: string | null
  engine_version?: string | null
  engine_problem?: string | null
  /** The 7-Zip the user chose, used instead of searching. */
  custom_engine?: string | null
}

export interface CoreInterface {
  id: number
  name: string
  description: string
  kind: string
  is_up: boolean
  usable: boolean
  eligible_by_default: boolean
  /**
   * Whether Multi-WAN offers it: a Wi-Fi, Ethernet or cellular link of its
   * own. The Core rules out Bluetooth, virtual, VPN, tunnel and other
   * pseudo-adapters by Windows' interface table (hardware behind it, physical
   * medium), e.g. the Wi-Fi Direct and Hosted Network virtual adapters that
   * report Wi-Fi's type.
   */
  multiwan_eligible: boolean
  ipv4: string[]
  ipv6: string[]
  unusable_reason: string | null
  /** `unmetered`, `likely_metered`, `unknown`. */
  metered: string
  link_speed_bps: number | null
}

export interface CoreSettings {
  /** The download direction's global budget. */
  global_limit_bps: number | null
  /** The upload direction's: torrents are what upload. */
  global_upload_limit_bps?: number | null
  acceleration: Acceleration
  metered_networks: MeteredPolicy
  download_dir: string | null
  category_folders: boolean
  max_connections_per_download: number | null
  /** Sites with a connection cap of their own (IDM-REA feature 5); absent when there are none, and from older Cores. */
  server_limits?: ServerLimit[]
  /** Use HTTP/3 where a server offers it. Off unless turned on; absent from older Cores. */
  http3?: boolean
  /** Adapters every download may use, and ones none may. */
  default_interfaces?: CoreInterfacePolicy
  proxy: CoreProxy | null
  /**
   * The "Connect directly to" list kept while no proxy is set (GUI-078):
   * unused, and given back to the next proxy. Absent when nothing is kept.
   */
  proxy_bypass_kept?: string[]
  /** The debrid account, when one is configured. */
  debrid?: CoreDebridSettings | null
  /** Archive handling. Always present from a Core that has it. */
  archive?: CoreArchiveSettings | null
  /** Malware scanning, and the scanner found. */
  scan?: CoreScanSettings | null
  /** Cloud Export: destinations (never their credentials), slots and upload speed. */
  cloud?: import('./cloud').CloudSettings | null
  /** Retrying failures that may pass. Absent from a Core before retries. */
  retry?: RetryPolicy | null
  /** Downloads at once across every queue; `null`: no global limit. Absent from an older Core. */
  max_active_downloads?: number | null
  /** What a torrent does when it finishes. Absent from an older Core: stop. */
  seeding?: SeedPolicy
  /** When the Windows logon answers a site's Windows sign-in. Absent from an older Core. */
  windows_sign_in?: WindowsSignIn
  /** Forward the torrent port on the router over UPnP. Absent: off. */
  torrent_port_forwarding?: boolean
  /** Fixed torrent listening port; absent or null: a new one each start. */
  torrent_listen_port?: number | null
  /** Peer connection encryption. Absent: allow. */
  torrent_encryption?: import('./torrentTools').TorrentEncryption
  /** The IP filter, when one is loaded. */
  torrent_ip_filter?: import('./torrentTools').IpFilterInfo | null
  /** Peer connections and upload slots over every torrent; absent or null: libtorrent's own. */
  torrent_connections_limit?: number | null
  torrent_upload_slots?: number | null
}

/**
 * `dto::ServerLimit`: at most `max_connections` (1..=64) connections at once to
 * each server of `site` — a host name and every host under it, or one address.
 * It only ever lowers what a download opens.
 */
export interface ServerLimit {
  site: string
  max_connections: number
}

/**
 * When VoltGet answers a site's Windows sign-in (Negotiate, NTLM) with the
 * Windows logon of the user running it. A login saved for a site answers
 * that site regardless.
 */
export interface WindowsSignIn {
  /** Intranet sites: a name without dots, `localhost`, `.local`, private addresses. */
  intranet: boolean
  /** Also these host names; `*.corp.example` covers a domain. */
  sites: string[]
}

/**
 * The malware scan, as the Core exposes it.
 *
 * A third operation on a finished download, beside extraction, and never a
 * download state or a percentage. VoltGet asks a scanner already on the
 * machine (Microsoft Defender); `clean` means only that the scanner reported
 * no threat in this scan.
 */
export type ScanState =
  | 'queued'
  | 'scanning'
  | 'clean'
  | 'threat'
  /** No verdict; `fault` says why. Never clean. */
  | 'failed'
  /** Scanning is on, but there is no scanner to ask. */
  | 'unavailable'
  | 'cancelled'
  /** VoltGet closed while it was waiting or running. */
  | 'interrupted'
  /** The file changed after it was scanned. */
  | 'changed'

export type ScanFaultCode = 'access_denied' | 'missing' | 'process_failed' | 'timeout' | 'unknown'

export interface CoreScanSummary {
  state: ScanState
  /** The scanner that gave the result. */
  scanner?: string | null
  /** The threat's family name, when the scanner gave one. */
  threat?: string | null
  /** The scanner already removed or quarantined the file. */
  removed?: boolean
  fault?: ScanFaultCode | null
  /** The scan of what an archive was extracted to. */
  extracted?: ScanState | null
  scanned_at_unix?: number | null
}

export interface CoreScanSettings {
  enabled: boolean
  scan_extracted: boolean
  /** Read-only: the scanner found and whether it can be used now. */
  scanner_name?: string | null
  scanner_available?: boolean
  scanner_problem?: string | null
  /** Another antivirus program's command-line scanner, used instead (ENG-077). */
  custom_scanner?: CustomScannerConfig | null
}

/** `voltget_scan::custom::CustomScannerConfig`: run with no shell; any other exit code is a failed scan. */
export interface CustomScannerConfig {
  name: string
  /** Absolute path to an `.exe` or `.com`. */
  exe: string
  /** At least one contains `{path}`. */
  args: string[]
  clean_codes: number[]
  threat_codes: number[]
  timeout_secs?: number | null
}

export interface CoreSnapshot {
  contract_version: number
  downloads: CoreSummary[]
  interfaces: CoreInterface[]
  settings: CoreSettings
  aggregate_speed_bps: number
  queues: CoreQueue[]
  schedule: CoreScheduleRule[]
  categories: CoreCategory[]
  default_download_dir: string
  /** What is armed for when every download has finished. Absent from an older Core. */
  completion_action?: CompletionAction
}

export interface CoreProgress {
  id: number
  state: CoreDownloadState
  downloaded_bytes: number
  total_bytes: number | null
  speed_bps: number
  eta_seconds: number | null
  multi_link_active: boolean
  per_interface: CoreContribution[]
  volt_boost?: CoreVoltBoost | null
  retrying?: boolean
  /** A stream: segments done out of the total; `total_bytes` is then an estimate from them. */
  segments?: { done: number; total: number } | null
  /** For a torrent: the same facts its row carries, so following progress is enough. */
  torrent?: CoreTorrentSummary | null
  /** The same, for a debrid-assisted download. */
  debrid?: CoreDebridSummary | null
  /** Extraction's own progress, so following events is enough to see it move. */
  archive?: CoreArchiveSummary | null
  /** The malware scan, once the download has finished. */
  scan?: CoreScanSummary | null
  /** Its exports to cloud destinations: their own states and progress, never the download's. */
  exports?: import('./cloud').CoreExportSummary[] | null
  /** The source as it is now: a network refreshing or verifying shows here as it happens. */
  source?: CoreSourcePresentation | null
  /** Where the file is on disk and being written, in slices: 0–100 on disk, plus `RANGE_ACTIVE`. */
  range_map?: number[] | null
  /** A live capture: what it has kept so far. */
  capture?: CoreCaptureSummary | null
}

/** What a command failure looks like when it crosses the IPC boundary. */
export interface BridgeError {
  kind: string
  message: string
}

export const isBridgeError = (e: unknown): e is BridgeError =>
  typeof e === 'object' && e !== null && typeof (e as BridgeError).kind === 'string' && typeof (e as BridgeError).message === 'string'

/** The request `create_download` takes. */
/** `dto::ChecksumSpec`: a digest to verify the finished file against (ENG-063). */
export interface ChecksumSpec {
  algorithm: ChecksumAlgorithm
  /** Hex, any case. */
  value: string
  trust?: 'user' | 'same_source'
}

export type ChecksumAlgorithm = 'sha256' | 'sha512' | 'md5'

/** Hex digits each algorithm's digest has. */
export const CHECKSUM_HEX: Record<ChecksumAlgorithm, number> = { sha256: 64, sha512: 128, md5: 32 }

export interface CreateDownloadRequest {
  url: string
  destination_dir: string
  file_name: string | null
  expected_sha256: string | null
  /** Any supported algorithm; `expected_sha256` is the older SHA-256-only way. Additive. */
  checksum?: ChecksumSpec | null
  cookie: string | null
  referer: string | null
  policy: {
    limit_bps: number | null
    interfaces: CoreInterfacePolicy
    strict_resume: boolean | null
    acceleration: Acceleration | null
    use_metered: boolean | null
    /** `null` follows the global setting. */
    route?: DownloadRoute | null
  }
  start_immediately: boolean
  queue: number | null
  category: string | null
  /** A MIME type already known (the Add window's probe), used by the Core only to pick an automatic category. */
  mime_hint?: string | null
  priority?: Priority
  /** A stream manifest the Core downloads segment by segment; absent for a plain file. */
  media?: { kind: 'stream'; quality: MediaQuality; container?: MediaContainer; audio_language?: string } | null
  /** A login for this site, answered only to its own challenge; sealed by the Core. */
  login?: { username: string; password: string } | null
  /** Sent instead of VoltGet's own user agent. */
  user_agent?: string | null
  /** Extra request headers, sent to this site only. */
  headers?: [string, string][]
}

/** A streamed download's quality, as the Core names it. */
export type MediaQuality = 'best' | 'p2160' | 'p1440' | 'p1080' | 'p720' | 'p480' | 'p360' | 'audio' | 'mp3'

/**
 * `dto::MediaContainer`: the file a stream becomes. Every choice copies the
 * streams; none re-encodes. MP4 and MKV need FFmpeg.
 */
export type MediaContainer = 'auto' | 'original' | 'mp4' | 'mkv'
export const MEDIA_CONTAINERS: MediaContainer[] = ['auto', 'original', 'mp4', 'mkv']

/** `dto::MediaOutput`: how a finished media download's file was made. */
export interface MediaOutput {
  /** The delivered track containers, by extension (`ts`, `mp4+m4a`). */
  source: string
  /** The published file's container, by extension. */
  container: string
  operation: 'kept' | 'remuxed' | 'muxed' | 'encoded'
  /** Subtitle files written beside it (Video Intelligence V1). */
  subtitles?: string[]
  /** What VoltGet checked in the finished file (Video Intelligence V1). */
  verified?: MediaVerification | null
}

/** `dto::MediaVerification`. */
export interface MediaVerification {
  format: string
  video_codec?: string | null
  audio_codec?: string | null
  height?: number | null
  duration_ms: number
  expected_ms?: number | null
  audio_language?: string | null
  mp3_frames?: number | null
  decoded: boolean
}

/**
 * `dto::StreamProbe`: what a stream is, read from its manifest before it is
 * downloaded (MP3 Phase J request 1).
 */
export interface StreamProbe {
  format: 'hls_master' | 'hls_media' | 'dash'
  presentation: 'vod' | 'event' | 'live' | 'unknown'
  protection: 'clear' | 'aes128' | 'drm'
  key_systems?: string[]
  /** Video heights offered, highest first. */
  heights?: number[]
  /** Audio languages as the manifest tags them (`en`, `pt-BR`). */
  audio_languages?: string[]
  subtitle_languages?: string[]
  duration_secs?: number | null
  downloadable: boolean
  /** Why not: exactly the error a download of it would fail with. */
  refused?: CoreError | null
}

export function newRequest(url: string, patch: Partial<CreateDownloadRequest> = {}): CreateDownloadRequest {
  return {
    url,
    destination_dir: '',
    file_name: null,
    expected_sha256: null,
    cookie: null,
    referer: null,
    policy: {
      limit_bps: null,
      interfaces: { allowed: [], exclude_metered: false },
      strict_resume: null,
      acceleration: null,
      use_metered: null,
      route: null
    },
    start_immediately: true,
    queue: null,
    category: null,
    ...patch
  }
}

/** What loading the job store had to recover from (Core `StoreRecovery`). */
export interface StoreRecovery {
  unreadable_store: boolean
  newer_contract: number | null
  unreadable_downloads: number
  backup: string | null
  /** What could not be read came back from the store's previous save (ENG-066). Absent from an older Core. */
  restored_from_previous_save?: boolean
  /** Diagnostic English, one line each: for logs and details, not the notice. */
  notes: string[]
}
