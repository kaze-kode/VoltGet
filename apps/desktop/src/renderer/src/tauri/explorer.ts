// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Cloud File Explorer, as the Core exposes it (`cloud_explorer`):
 * browsing and changing a connected Nextcloud or WebDAV account, uploads and
 * downloads.
 *
 * No command returns a credential, and no command takes a local path to
 * upload: files come from the system pickers the shell opens
 * (`pickUpload`) or from a drop Windows handed to the shell, named here by a
 * single-use token (`uploadDropped`).
 */

import { invoke } from '@tauri-apps/api/core'
import type { UnlistenFn } from '@tauri-apps/api/event'
import { getCurrentWindow } from '@tauri-apps/api/window'
import type { CloudProvider } from './cloud'

export type RemotePath = string[]

export type ExplorerErrorCode =
  | 'auth_required'
  | 'not_found'
  | 'forbidden'
  | 'already_exists'
  | 'parent_missing'
  | 'locked'
  | 'quota_exceeded'
  | 'invalid_name'
  | 'unsupported'
  | 'offline'
  | 'rate_limited'
  | 'untrusted'
  | 'too_large'
  | 'cancelled'
  | 'failed'

export interface ExplorerError {
  code: ExplorerErrorCode
  message: string
}

export interface Permissions {
  known: boolean
  rename: boolean
  move: boolean
  delete: boolean
  write: boolean
  add_files: boolean
  add_folders: boolean
}

export interface Checksums {
  sha256?: string | null
  sha1?: string | null
  md5?: string | null
}

export interface RemoteItem {
  name: string
  path: RemotePath
  folder: boolean
  size?: number | null
  modified_unix?: number | null
  etag?: string | null
  content_type?: string | null
  file_id?: string | null
  checksums?: Checksums
  permissions: Permissions
  shared?: boolean
  mounted?: boolean
}

export interface Listing {
  folder: RemoteItem
  items: RemoteItem[]
  /** Entries the server answered that were not this folder's own, left out. */
  hidden: number
  quota_used?: number | null
  quota_available?: number | null
}

export interface Capabilities {
  kind: 'nextcloud' | 'webdav'
  search: boolean
  trash?: boolean | null
  moves: boolean
  dav: string[]
  resumable_uploads: boolean
}

export interface ExplorerAccount {
  destination: number
  label: string
  provider: CloudProvider
  account?: string | null
  capabilities: Capabilities
  start: RemotePath
  export_folder: RemotePath
}

export interface ItemRef {
  path: RemotePath
  folder: boolean
  size?: number | null
  etag?: string | null
  checksums?: Checksums
}

export interface Outcome {
  path: RemotePath
  ok: boolean
  new_path?: RemotePath | null
  error?: ExplorerError | null
  already_gone?: boolean
  refused?: [RemotePath, number][]
}

export type UploadConflict = 'keep_both' | 'skip' | 'replace'
export type TransferState = 'queued' | 'running' | 'verifying' | 'retrying' | 'completed' | 'skipped' | 'failed' | 'cancelled'

export interface TransferSummary {
  id: number
  batch: number
  destination: number
  name: string
  local_path: string
  folder: RemotePath
  size: number
  sent: number
  committed: number
  speed_bps?: number | null
  state: TransferState
  error?: ExplorerError | null
  remote_name?: string | null
  resumable: boolean
  conflict: UploadConflict
  attempts: number
  retry_at_unix?: number | null
  created_unix: number
  finished_unix?: number | null
}

export interface UploadsQueued {
  batch: number
  queued: number[]
  refused: [string, ExplorerError][]
}

export interface DownloadsQueued {
  created: number[]
  refused: [RemotePath, ExplorerError][]
}

/** Files dragged over the explorer window, as the shell reports them. */
export interface DragNews {
  phase: 'enter' | 'over' | 'leave' | 'drop'
  token?: number
  count: number
  names: string[]
  x?: number
  y?: number
}

export const EV_CLOUD_TRANSFER = 'voltget://cloud_transfer'
export const EV_EXPLORER_DRAG = 'voltget://explorer_drag'

export const isFinished = (s: TransferState): boolean => s === 'completed' || s === 'skipped' || s === 'failed' || s === 'cancelled'

/** The `{ kind, message }` a failed command carries, as an explorer error. */
export function explorerError(e: unknown): ExplorerError {
  const o = e as { kind?: unknown; message?: unknown } | null
  const code = typeof o?.kind === 'string' ? (o.kind as ExplorerErrorCode) : 'failed'
  const message = typeof o?.message === 'string' ? o.message : String(e)
  return { code, message }
}

let nextOp = 1
/** A fresh operation id, so the window can cancel what it started. */
export const newOp = (): number => nextOp++

export const explorerApi = {
  open: (destination: number) => invoke<ExplorerAccount>('cloud_explorer_open', { destination }),
  list: (destination: number, path: RemotePath, op?: number) => invoke<Listing>('cloud_explorer_list', { destination, path, op: op ?? null }),
  search: (destination: number, under: RemotePath, query: string, op?: number) => invoke<RemoteItem[]>('cloud_explorer_search', { destination, under, query, op: op ?? null }),
  mkdir: (destination: number, parent: RemotePath, name: string) => invoke<RemotePath>('cloud_explorer_mkdir', { destination, parent, name }),
  rename: (destination: number, path: RemotePath, folder: boolean, name: string) => invoke<RemotePath>('cloud_explorer_rename', { destination, path, folder, name }),
  move: (destination: number, items: ItemRef[], into: RemotePath, op?: number) => invoke<Outcome[]>('cloud_explorer_move', { destination, items, into, op: op ?? null }),
  /** Only after the user confirmed it in the window's dialog. */
  delete: (destination: number, items: ItemRef[], op?: number) => invoke<Outcome[]>('cloud_explorer_delete', { destination, items, op: op ?? null }),
  cancel: (op: number) => invoke<boolean>('cloud_explorer_cancel', { op }),
  download: (destination: number, items: ItemRef[], localDir: string, op?: number) => invoke<DownloadsQueued>('cloud_explorer_download', { destination, items, localDir, op: op ?? null }),
  /** The system picker for files (or folders), then queued. `null`: closed. */
  pickUpload: (destination: number, folder: RemotePath, conflict: UploadConflict, folders: boolean) => invoke<UploadsQueued | null>('cloud_explorer_pick_upload', { destination, folder, conflict, folders }),
  uploadDropped: (token: number, destination: number, folder: RemotePath, conflict: UploadConflict) => invoke<UploadsQueued>('cloud_explorer_upload_dropped', { token, destination, folder, conflict }),
  forgetDrop: (token: number) => invoke<void>('cloud_explorer_forget_drop', { token }),
  transfers: () => invoke<TransferSummary[]>('cloud_explorer_transfers'),
  cancelTransfer: (id: number) => invoke<void>('cloud_explorer_cancel_transfer', { id }),
  retryTransfer: (id: number) => invoke<void>('cloud_explorer_retry_transfer', { id }),
  clearTransfers: (destination: number | null) => invoke<number>('cloud_explorer_clear_transfers', { destination })
}

/** Files dragged over this window (the shell tells this window alone). */
export const onExplorerDrag = (cb: (n: DragNews) => void): Promise<UnlistenFn> => getCurrentWindow().listen<DragNews>(EV_EXPLORER_DRAG, (e) => cb(e.payload))
