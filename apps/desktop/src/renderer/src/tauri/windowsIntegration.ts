// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Magnet links and `.torrent` files from Windows.
 *
 * Everything is asked of the shell every time, never remembered here: the
 * registry is the setting (see `protocol.rs`). Which app Windows uses by
 * default is the user's choice, made in Windows Settings; `default` reports
 * what Windows would actually do.
 */

import { invoke } from '@tauri-apps/api/core'
import type { AutostartRefusal } from './autostart'

export type Association = 'magnet' | 'torrent'
export type AssociationState = 'not_registered' | 'registered' | 'stale'

export interface AssociationStatus {
  association: Association
  state: AssociationState
  /** Windows opens these with VoltGet today. */
  default: boolean
}

export interface WindowsIntegrationStatus {
  /** This copy of VoltGet may register itself; `refusal` says why not. */
  available: boolean
  refusal: AutostartRefusal | null
  magnet: AssociationStatus
  torrent: AssociationStatus
}

export const windowsIntegrationApi = {
  get: (): Promise<WindowsIntegrationStatus> => invoke<WindowsIntegrationStatus>('windows_integration_get'),
  set: (association: Association, enabled: boolean): Promise<WindowsIntegrationStatus> =>
    invoke<WindowsIntegrationStatus>('windows_integration_set', { association, enabled }),
  repair: (association: Association): Promise<WindowsIntegrationStatus> =>
    invoke<WindowsIntegrationStatus>('windows_integration_repair', { association }),
  /** Settings → Default apps, on VoltGet's page. */
  openDefaults: (): Promise<boolean> => invoke<boolean>('windows_integration_open_defaults')
}
