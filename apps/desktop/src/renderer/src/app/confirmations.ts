// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What each confirming command asks. Whether it asks at all is the registry's
 * `confirm` policy (`model/commands.ts`), applied by the executor; this is only
 * the wording, per command, so no surface writes its own confirmation.
 */

import type { T } from '../i18n'
import type { CommandId, ConfirmPolicy } from '../model/commands'
import { removeNeedsConfirmation } from '../model/commands'
import { isRunning } from '../model/downloads'
import type { DownloadItem } from '../tauri/store'

export interface ConfirmText {
  title: string
  body: string
  detail?: string
  tone: 'warn' | 'danger'
  confirm: string
  confirmKind: 'danger' | 'primary'
  keep: string
}

type Builder = (targets: readonly DownloadItem[], count: number, t: T) => ConfirmText

const one = (targets: readonly DownloadItem[], f: (d: DownloadItem) => string): string | undefined =>
  targets.length === 1 ? f(targets[0]) : undefined

/** Every command whose registry entry has a `confirm` policy has wording here. */
export const CONFIRM_TEXT: Partial<Record<CommandId, Builder>> = {
  cancel: (targets, count, t) => ({
    title: t('confirm.cancel.title', { count }),
    body: t('confirm.cancel.body', { count }),
    detail: one(targets, (d) => d.name),
    tone: 'warn',
    confirm: t('confirm.cancel.confirm'),
    confirmKind: 'danger',
    keep: t('common.cancel')
  }),
  remove: (targets, count, t) => ({
    title: t('confirm.remove.title', { count }),
    body: t('confirm.remove.partialBody', { count }),
    detail: one(targets, (d) => d.name),
    tone: 'warn',
    confirm: t('confirm.remove.confirm'),
    confirmKind: 'danger',
    keep: t('common.cancel')
  }),
  removeDelete: (targets, count, t) => ({
    title: t('confirm.delete.title', { count }),
    body: t('confirm.delete.body', { count }),
    detail: one(targets, (d) => d.destination),
    tone: 'danger',
    confirm: t('confirm.delete.confirm'),
    confirmKind: 'danger',
    keep: t('common.cancel')
  }),
  cancelAll: (_targets, count, t) => ({
    title: t('confirm.cancelAll.title'),
    body: t('confirm.cancelAll.body', { count }),
    tone: 'danger',
    confirm: t('confirm.cancelAll.confirm', { count }),
    confirmKind: 'danger',
    keep: t('confirm.cancelAll.keep')
  }),
  removeCompleted: (_targets, count, t) => ({
    title: t('confirm.removeCompleted.title', { count }),
    body: t('confirm.removeCompleted.body', { count }),
    tone: 'warn',
    confirm: t('confirm.removeCompleted.confirm'),
    confirmKind: 'primary',
    keep: t('common.cancel')
  }),
  exit: (_targets, count, t) => ({
    title: t('confirm.exit.title'),
    body: t('confirm.exit.body', { count }),
    tone: 'warn',
    confirm: t('confirm.exit.confirm'),
    confirmKind: 'primary',
    keep: t('common.cancel')
  })
}

/**
 * Whether `policy` asks for these targets: `always` when there is anything
 * to act on, `partialData` when downloaded bytes would be discarded,
 * `running` when transfers are running.
 */
export function needsConfirmation(policy: ConfirmPolicy, targets: readonly DownloadItem[], count: number, all: readonly DownloadItem[]): boolean {
  switch (policy) {
    case 'always':
      return count > 0
    case 'partialData':
      return removeNeedsConfirmation(targets)
    case 'running':
      return all.some(isRunning)
  }
}
