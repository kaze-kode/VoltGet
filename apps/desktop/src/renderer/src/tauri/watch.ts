// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Watched downloads: an address VoltGet looks at on a schedule and fetches
 * again when it changes. Mirrors `voltget-app-api/src/watch.rs`.
 */

import { invoke } from '@tauri-apps/api/core'

/** `watch::MIN_EVERY_MINUTES` and `MAX_EVERY_MINUTES`. */
export const MIN_WATCH_MINUTES = 5
export const MAX_WATCH_MINUTES = 30 * 24 * 60
/** `watch::MAX_KEEP`. */
export const MAX_WATCH_KEEP = 50

export type VersionPolicy = { kind: 'replace' } | { kind: 'keep_both' } | { kind: 'keep_last'; count: number }

export interface WatchInput {
  url: string
  folder: string | null
  file_name: string | null
  every_minutes: number
  policy: VersionPolicy
  queue: number | null
  enabled: boolean
}

export type WatchResult =
  | { kind: 'unchanged' }
  | { kind: 'changed' }
  | { kind: 'unreliable' }
  | { kind: 'cannot_tell' }
  | { kind: 'failed'; message: string }

export interface WatchVersion {
  path: string
  fetched_at_unix: number
  size: number
}

export interface Watch {
  id: number
  url: string
  folder: string
  file_name: string
  every_minutes: number
  policy: VersionPolicy
  queue: number
  enabled: boolean
  created_at_unix: number
  last_check_unix: number | null
  next_check_unix: number
  last_result: WatchResult | null
  last_change_unix: number | null
  versions: WatchVersion[]
  /** The download fetching a change, while one is. */
  pending: [number, unknown] | null
}

export const watchApi = {
  list: () => invoke<Watch[]>('watches'),
  add: (watch: WatchInput) => invoke<number>('add_watch', { watch }),
  update: (id: number, watch: WatchInput) => invoke<void>('update_watch', { id, watch }),
  /** Stop watching; the files it fetched stay. */
  remove: (id: number) => invoke<void>('remove_watch', { id }),
  checkNow: (id: number) => invoke<void>('check_watch_now', { id })
}
