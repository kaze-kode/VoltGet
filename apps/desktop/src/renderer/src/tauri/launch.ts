// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Torrents Windows handed to VoltGet (`--magnet`, `--torrent-file`), waiting
 * for the Torrent window. The shell keeps them in order; this window takes
 * one at a time, when it is ready for it (see `launch.rs`).
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'

export interface LaunchIntent {
  magnet: string | null
  path: string | null
  /** How many more wait behind this one. */
  waiting: number
}

export const nextLaunchIntent = (): Promise<LaunchIntent | null> => invoke<LaunchIntent | null>('launch_next_intent')
export const launchWaiting = (): Promise<number> => invoke<number>('launch_waiting')
/** Another torrent arrived while this window was open. */
export const onLaunchIntent = (cb: () => void): Promise<UnlistenFn> => listen('voltget://launch-intent', () => cb())
