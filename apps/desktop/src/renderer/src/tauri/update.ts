// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The application updater (see `updater.rs` and docs/UPDATER.md).
 *
 * The Core owns the state; every window reads the same status from the same
 * event, and every button calls the same command. Nothing here carries a
 * URL or a signature: the status never contains one.
 */

import { invoke } from '@tauri-apps/api/core'
import { emitTo, listen, type UnlistenFn } from '@tauri-apps/api/event'

export type UpdateState =
  | 'idle'
  | 'checking'
  | 'up_to_date'
  | 'available'
  | 'downloading'
  | 'verifying'
  | 'ready'
  | 'installing'
  | 'failed'

export type UpdateFault =
  | 'not_configured'
  | 'offline'
  | 'timeout'
  | 'server_error'
  | 'rate_limited'
  | 'not_found'
  | 'malformed_manifest'
  | 'manifest_too_large'
  | 'no_windows_asset'
  | 'insecure_url'
  | 'untrusted_host'
  | 'signature_missing'
  | 'signature_invalid'
  | 'version_mismatch'
  | 'package_too_large'
  | 'size_mismatch'
  | 'not_an_installer'
  | 'disk_full'
  | 'storage'
  | 'cancelled'
  | 'install_failed'

export interface ReleaseInfo {
  version: string
  published: string | null
  /** Plain text. Shown as text, never as markup. */
  notes: string
  size: number | null
}

export type UpdateNotice = 'available' | 'ready' | 'failed'

export interface UpdateStatus {
  state: UpdateState
  configured: boolean
  current_version: string
  release: ReleaseInfo | null
  received: number
  total: number | null
  fault: UpdateFault | null
  /** The fault is a failure of trust: no retry of that package, no install. */
  security: boolean
  last_checked_unix: number | null
  auto_check: boolean
  dismissed: boolean
  waiting_for_idle: boolean
  just_updated: boolean
  manual: boolean
  notice: UpdateNotice | null
  seq: number
}

export interface ActiveWork {
  downloads: number
  torrents: number
  debrid: number
  extractions: number
  scans: number
}

export const EV_UPDATE = 'voltget://update'
/** Another window asks the main window to show the update dialog. */
export const EV_UPDATE_OPEN = 'voltget://update-open'

export const updateApi = {
  status: (): Promise<UpdateStatus> => invoke<UpdateStatus>('update_status'),
  /** The user's check: its outcome is shown whatever it is. */
  check: (): Promise<UpdateStatus> => invoke<UpdateStatus>('update_check'),
  download: (): Promise<UpdateStatus> => invoke<UpdateStatus>('update_download'),
  cancel: (): Promise<UpdateStatus> => invoke<UpdateStatus>('update_cancel'),
  later: (): Promise<UpdateStatus> => invoke<UpdateStatus>('update_later'),
  setAutoCheck: (enabled: boolean): Promise<UpdateStatus> => invoke<UpdateStatus>('update_set_auto_check', { enabled }),
  activeWork: (): Promise<ActiveWork> => invoke<ActiveWork>('update_active_work'),
  /** `now`: pause what runs, safely, and install. `when_idle`: once it finishes. */
  install: (when: 'now' | 'when_idle'): Promise<UpdateStatus> => invoke<UpdateStatus>('update_install', { when })
}

export function onUpdate(cb: (s: UpdateStatus) => void): Promise<UnlistenFn> {
  return listen<UpdateStatus>(EV_UPDATE, (e) => cb(e.payload))
}

/** Ask the main window to show the update dialog (from About or Options). */
export function openUpdateDialog(): Promise<void> {
  return emitTo('main', EV_UPDATE_OPEN)
}

export function onOpenUpdateDialog(cb: () => void): Promise<UnlistenFn> {
  return listen(EV_UPDATE_OPEN, () => cb())
}

export const isBusy = (w: ActiveWork): boolean => w.downloads + w.torrents + w.debrid + w.extractions + w.scans > 0
