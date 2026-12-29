// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The torrent commands, as the shell exposes them.
 *
 * Reading a `.torrent` file and picking one are the shell's: the renderer has
 * no file system. Creating the download and changing which files it takes are
 * the Core's, reached the same way as every other Core command.
 */

import { invoke } from '@tauri-apps/api/core'
import type { CoreTorrentDetails, CoreTorrentPeer, CoreTorrentTracker, DownloadRoute, FilePriority, PieceMode } from './contract'

/** A `.torrent` file the shell has read and found sound. */
export interface TorrentFileView {
  /** Where the file is; handed back when the download is created. */
  path: string
  /** The canonical magnet link for it, which the download will carry. */
  magnet: string
  info_hash: string
  name: string
  total_bytes: number
  files: TorrentEntryView[]
}

export interface TorrentEntryView {
  index: number
  /** Relative path inside the torrent, `/` between components. */
  path: string
  length: number
}

/** A torrent to create: a file on this machine, or a link. */
export interface TorrentCreate {
  source: { path?: string; magnet?: string }
  /** File indices to take; `null` means all of them. */
  files: number[] | null
  destination_dir: string
  queue: number | null
  category: string | null
  /** `null` follows the global setting: see `model/transfer`. */
  route: DownloadRoute | null
  start: boolean
}

export const torrentApi = {
  /** Describe a `.torrent` file. Nothing is created. */
  read: (path: string) => invoke<TorrentFileView>('read_torrent_file', { path }),
  /** The system file picker, filtered to torrents. `null` if cancelled. */
  choose: () => invoke<TorrentFileView | null>('choose_torrent_file'),
  create: (create: TorrentCreate) => invoke<number>('create_torrent_download', { create }),
  /**
   * A `.torrent` file dropped on the main window, as its bytes (a web view
   * never sees a dropped file's path). The shell checks and keeps it, and
   * the Torrent window takes it as it takes one opened from Explorer.
   */
  dropFile: (bytes: Uint8Array) => invoke<void>('drop_torrent_file', bytes),
  /** A Metalink file dropped on the main window, as its bytes: the Core adds
   *  a download for each file it names; how many. */
  dropMetalink: (bytes: Uint8Array) => invoke<number>('drop_metalink_file', bytes),
  /** Magnet links dropped or pasted there; how many were queued. */
  dropMagnets: (links: string[]) => invoke<number>('drop_magnets', { links }),
  /** Change which files a torrent downloads; takes effect at once. */
  setFiles: (id: number, files: number[]) => invoke<void>('set_torrent_files', { id, files }),
  seed: (id: number) => invoke<void>('seed_torrent', { id }),
  stopSeeding: (id: number) => invoke<void>('stop_seeding', { id }),
  recheck: (id: number) => invoke<void>('recheck_torrent', { id }),
  /** `null` follows the global upload limit. The Core applies it at once, running or seeding. */
  setUploadLimit: (id: number, bytesPerSec: number | null) => invoke<void>('set_torrent_upload_limit', { id, bytesPerSec }),
  /** The peers a running torrent is connected to now; empty when it is not running. */
  peers: (id: number) => invoke<CoreTorrentPeer[]>('torrent_peers', { id }),
  trackers: (id: number) => invoke<CoreTorrentTracker[]>('torrent_trackers', { id }),
  /** One per file shown in Properties › Files, in that order. */
  setFilePriorities: (id: number, priorities: FilePriority[]) => invoke<void>('set_torrent_file_priorities', { id, priorities }),
  setPieceMode: (id: number, mode: PieceMode) => invoke<void>('set_torrent_piece_mode', { id, mode }),
  /** The whole list, in order; `null`: back to the torrent's own. */
  setTrackers: (id: number, trackers: string[] | null) => invoke<void>('set_torrent_trackers', { id, trackers }),
  reannounce: (id: number) => invoke<void>('reannounce_torrent', { id })
}

/** A torrent's files and trackers, from the download's details. */
export type TorrentDetails = CoreTorrentDetails
