// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Data quotas: how much VoltGet may download in a period, over everything,
 * one queue or one adapter. Mirrors `voltget-app-api/src/quota.rs`; the Core
 * decides what a used-up quota holds back, this file only names it.
 */

import { invoke } from '@tauri-apps/api/core'

/** `quota::MIN_LIMIT_BYTES`. */
export const MIN_QUOTA_BYTES = 1024 * 1024
/** `quota::MAX_QUOTAS`. */
export const MAX_QUOTAS = 32

export type QuotaScope = { kind: 'all' } | { kind: 'queue'; value: number } | { kind: 'adapter'; value: string } | { kind: 'metered' }

/** What a used-up quota does: hold what it covers, or only warn. */
export type QuotaAction = 'hold' | 'warn'

export type QuotaPeriod = { kind: 'hourly' } | { kind: 'daily' } | { kind: 'weekly' } | { kind: 'monthly'; reset_day: number }

export interface QuotaInput {
  scope: QuotaScope
  period: QuotaPeriod
  limit_bytes: number
  enabled: boolean
  /** Absent from an older Core: hold. */
  action?: QuotaAction
  /** Also warn at this share of the limit, 1-99. */
  warn_percent?: number | null
}

export interface Quota extends QuotaInput {
  id: number
}

export interface QuotaStatus {
  quota: Quota
  used_bytes: number
  /** Of used_bytes, estimated: on its way when a connection closed. */
  estimated_bytes?: number
  /** Seconds since 1970. */
  resets_at_unix: number
  /** Used up and not allowed over: what it covers waits. */
  exhausted: boolean
  overridden: boolean
  /** Past its warning share, or its limit for a quota that only warns. */
  warning?: boolean
}

/** `quota::QuotaWarning`, as the `quota_warning` event carries it. */
export interface QuotaWarning {
  quota: Quota
  used_bytes: number
  reached_limit: boolean
  resets_at_unix: number
}

export const quotaApi = {
  list: () => invoke<QuotaStatus[]>('quotas'),
  add: (quota: QuotaInput) => invoke<number>('add_quota', { quota }),
  update: (id: number, quota: QuotaInput) => invoke<void>('update_quota', { id, quota }),
  remove: (id: number) => invoke<void>('remove_quota', { id }),
  /** Let it go over until its period ends. */
  allowOverrun: (id: number) => invoke<void>('allow_quota_overrun', { id })
}
