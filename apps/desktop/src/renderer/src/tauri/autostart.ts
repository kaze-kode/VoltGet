// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Starting VoltGet when the user signs in to Windows.
 *
 * Whether it is on is asked of Windows every time, never remembered here:
 * the shell's registry value is the setting (see `autostart.rs`). Whether a
 * sign-in launch opens the window is an ordinary UI preference,
 * `startMinimized`.
 */

import { invoke } from '@tauri-apps/api/core'

export type AutostartRefusal = 'development_build' | 'temporary_location' | 'unusable_path'

export interface AutostartStatus {
  /** Registered to start at sign-in. */
  enabled: boolean
  /** This copy of VoltGet may register itself; `refusal` says why not. */
  available: boolean
  refusal: AutostartRefusal | null
  /** Registered, but turned off in Windows' Startup apps. */
  blocked: boolean
  /** Registered for another copy of VoltGet. */
  stale: boolean
}

export const autostartApi = {
  get: (): Promise<AutostartStatus> => invoke<AutostartStatus>('autostart_get'),
  set: (enabled: boolean): Promise<AutostartStatus> => invoke<AutostartStatus>('autostart_set', { enabled })
}
