// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Watched downloads: addresses VoltGet looks at on a schedule and fetches
 * again when what they serve has changed. One address, one file; nothing is
 * crawled. The Core does the looking and decides what "changed" means; this
 * window lists what it found and edits the watches.
 */

import { useCallback, useState } from 'react'
import { usePoll } from '../ui/usePoll'
import { FolderOpen, Pencil, Plus, RefreshCw, Trash2 } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { queueLabel } from '../model/downloads'
import { chooseFolder, closeThisWindow } from '../tauri/native'
import { MAX_WATCH_KEEP, MAX_WATCH_MINUTES, MIN_WATCH_MINUTES, watchApi, type VersionPolicy, type Watch, type WatchInput, type WatchResult } from '../tauri/watch'
import { useConfirm } from '../ui/ConfirmDialog'
import { Field, Frame } from './Frame'
import { useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

type Unit = 'minutes' | 'hours' | 'days'
const UNIT_MINUTES: Record<Unit, number> = { minutes: 1, hours: 60, days: 24 * 60 }

/** The largest unit the interval is a whole number of. */
function split(minutes: number): { n: number; unit: Unit } {
  if (minutes % UNIT_MINUTES.days === 0) return { n: minutes / UNIT_MINUTES.days, unit: 'days' }
  if (minutes % UNIT_MINUTES.hours === 0) return { n: minutes / UNIT_MINUTES.hours, unit: 'hours' }
  return { n: minutes, unit: 'minutes' }
}

export function everyLabel(minutes: number, t: T): string {
  const { n, unit } = split(minutes)
  return t(`watch.every.${unit}`, { count: n })
}

export function policyLabel(p: VersionPolicy, t: T): string {
  return p.kind === 'keep_last' ? t('watch.policy.keepLastN', { count: p.count }) : t(`watch.policy.${p.kind === 'replace' ? 'replace' : 'keepBoth'}`)
}

export function resultLabel(r: WatchResult | null, pending: boolean, t: T): string {
  if (pending) return t('watch.result.fetching')
  if (!r) return t('watch.result.notYet')
  switch (r.kind) {
    case 'unchanged':
      return t('watch.result.unchanged')
    case 'changed':
      return t('watch.result.changed')
    case 'unreliable':
      return t('watch.result.unreliable')
    case 'cannot_tell':
      return t('watch.result.cannotTell')
    case 'failed':
      return t('watch.result.failed', { reason: r.message })
  }
}

interface Draft {
  id: number | null
  url: string
  folder: string
  fileName: string
  n: number
  unit: Unit
  policy: VersionPolicy['kind']
  keep: number
  queue: number
  enabled: boolean
}

const hostOf = (url: string): string => {
  try {
    return new URL(url).host
  } catch {
    return url
  }
}

export function WatchWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [watches, setWatches] = useState<Watch[] | null>(null)
  const [draft, setDraft] = useState<Draft | null>(null)

  const reload = useCallback(async () => setWatches(await watchApi.list().catch(() => [])), [])
  // What a look found arrives by itself; the list follows it while shown.
  usePoll(() => void reload(), 2000)

  const blank = (): Draft => ({ id: null, url: '', folder: '', fileName: '', n: 1, unit: 'days', policy: 'keep_both', keep: 3, queue: view.queues[0]?.id ?? 1, enabled: true })
  const edit = (w: Watch): void => {
    const { n, unit } = split(w.every_minutes)
    setDraft({ id: w.id, url: w.url, folder: w.folder, fileName: w.file_name, n, unit, policy: w.policy.kind, keep: w.policy.kind === 'keep_last' ? w.policy.count : 3, queue: w.queue, enabled: w.enabled })
  }
  const minutes = draft ? draft.n * UNIT_MINUTES[draft.unit] : 0
  const ready = !!draft && /^https?:\/\//i.test(draft.url.trim()) && minutes >= MIN_WATCH_MINUTES && minutes <= MAX_WATCH_MINUTES
  const inputOf = (d: Draft): WatchInput => ({
    url: d.url.trim(),
    folder: d.folder.trim() || null,
    file_name: d.fileName.trim() || null,
    every_minutes: d.n * UNIT_MINUTES[d.unit],
    policy: d.policy === 'keep_last' ? { kind: 'keep_last', count: Math.min(MAX_WATCH_KEEP, Math.max(2, d.keep)) } : { kind: d.policy },
    queue: d.queue,
    enabled: d.enabled
  })
  const save = async (): Promise<void> => {
    if (!draft || !ready) return
    const ok = await run(() => (draft.id === null ? watchApi.add(inputOf(draft)) : watchApi.update(draft.id, inputOf(draft))))
    if (ok) {
      setDraft(null)
      await reload()
    }
  }
  const act = async (work: () => Promise<unknown>): Promise<void> => {
    await run(work)
    await reload()
  }

  return (
    <Frame
      kind="watch"
      className="watch"
      onEnter={draft ? () => void save() : undefined}
      buttons={
        <>
          <button className="btn" onClick={() => setDraft(blank())} disabled={!!draft}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('watch.add')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      <p className="opt-help">{t('watch.help')}</p>
      <div className="list-table grid-watch" role="table" aria-label={t('window.watch')} aria-busy={watches === null}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('watch.enabled')}</span>
          <span role="columnheader">{t('watch.file')}</span>
          <span role="columnheader">{t('watch.everyHead')}</span>
          <span role="columnheader">{t('watch.lastLook')}</span>
          <span role="columnheader">{t('watch.versions')}</span>
          <span role="columnheader" />
        </div>
        {watches !== null && watches.length === 0 && <div className="lt-empty muted">{t('watch.none')}</div>}
        {(watches ?? []).map((w) => {
          const pending = !!w.pending
          return (
            <div key={w.id} className={'lt-row' + (w.enabled ? '' : ' disabled')} role="row">
              <span role="cell">
                <input type="checkbox" aria-label={t('watch.enabled')} checked={w.enabled} disabled={busy} onChange={(e) => void act(() => watchApi.update(w.id, { ...inputOfWatch(w), enabled: e.target.checked }))} />
              </span>
              <span role="cell" className="truncate" title={w.url}>
                <span className="wt-name">{w.file_name}</span>
                <span className="muted small"> · {hostOf(w.url)}</span>
              </span>
              <span role="cell" className="truncate">{everyLabel(w.every_minutes, t)}</span>
              <span role="cell" className="wt-look" title={resultLabel(w.last_result, pending, t)}>
                <span>{resultLabel(w.last_result, pending, t)}</span>
                {w.last_check_unix ? <span className="muted small">{dateTime(w.last_check_unix * 1000, locale)}</span> : null}
              </span>
              <span role="cell" className="num" title={policyLabel(w.policy, t)}>{w.versions.length}</span>
              <span role="cell" className="lt-actions">
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('watch.checkNow')} title={t('watch.checkNow')} disabled={busy || pending} onClick={() => void act(() => watchApi.checkNow(w.id))}>
                  <RefreshCw size={ICON.inline} />
                </button>
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} title={t('common.edit')} onClick={() => edit(w)}>
                  <Pencil size={ICON.inline} />
                </button>
                <button
                  className="btn btn-sm btn-ghost icon-only"
                  aria-label={t('common.remove')}
                  title={t('common.remove')}
                  disabled={busy}
                  onClick={() =>
                    void ask({
                      title: t('watch.removeTitle'),
                      body: t('watch.removeKeepsFiles'),
                      tone: 'warn',
                      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }],
                      cancelIndex: 0
                    }).then((i) => (i === 1 ? act(() => watchApi.remove(w.id)) : undefined))
                  }
                >
                  <Trash2 size={ICON.inline} />
                </button>
              </span>
            </div>
          )
        })}
      </div>

      {draft && (
        <div className="subform" role="group" aria-label={draft.id === null ? t('watch.add') : t('common.edit')}>
          <Field label={t('watch.url')} htmlFor="w-url">
            <input id="w-url" className="input" dir="ltr" spellCheck={false} placeholder="https://" value={draft.url} disabled={draft.id !== null} onChange={(e) => setDraft({ ...draft, url: e.target.value })} />
          </Field>
          <div className="field-pair">
            <Field label={t('watch.folder')} htmlFor="w-folder">
              <div className="input-row">
                <input id="w-folder" className="input" dir="ltr" placeholder={t('watch.folderDefault')} value={draft.folder} disabled={draft.id !== null} onChange={(e) => setDraft({ ...draft, folder: e.target.value })} />
                <button
                  className="btn btn-sm icon-only"
                  aria-label={t('common.browse')}
                  title={t('common.browse')}
                  disabled={draft.id !== null}
                  onClick={() => void chooseFolder(draft.folder).then((f) => f && setDraft((d) => (d ? { ...d, folder: f } : d)))}
                >
                  <FolderOpen size={ICON.inline} />
                </button>
              </div>
            </Field>
            <Field label={t('watch.fileName')} htmlFor="w-name">
              <input id="w-name" className="input" dir="ltr" placeholder={t('watch.fileNameDefault')} value={draft.fileName} disabled={draft.id !== null} onChange={(e) => setDraft({ ...draft, fileName: e.target.value })} />
            </Field>
          </div>
          <div className="field-pair">
            <Field label={t('watch.lookEvery')} htmlFor="w-every">
              <div className="input-row">
                <input id="w-every" className="input narrow" type="number" min={1} value={draft.n} onChange={(e) => setDraft({ ...draft, n: Math.max(1, Number(e.target.value) || 1) })} />
                <select className="input" aria-label={t('watch.unit')} value={draft.unit} onChange={(e) => setDraft({ ...draft, unit: e.target.value as Unit })}>
                  {(['minutes', 'hours', 'days'] as Unit[]).map((u) => (
                    <option key={u} value={u}>{t(`watch.unit.${u}`)}</option>
                  ))}
                </select>
              </div>
            </Field>
            <Field label={t('watch.policy')} htmlFor="w-policy">
              <select id="w-policy" className="input" value={draft.policy} onChange={(e) => setDraft({ ...draft, policy: e.target.value as Draft['policy'] })}>
                <option value="replace">{t('watch.policy.replace')}</option>
                <option value="keep_both">{t('watch.policy.keepBoth')}</option>
                <option value="keep_last">{t('watch.policy.keepLast')}</option>
              </select>
            </Field>
            {draft.policy === 'keep_last' && (
              <Field label={t('watch.keepCount')} htmlFor="w-keep">
                <input id="w-keep" className="input narrow" type="number" min={2} max={MAX_WATCH_KEEP} value={draft.keep} onChange={(e) => setDraft({ ...draft, keep: Number(e.target.value) || 2 })} />
              </Field>
            )}
            <Field label={t('scheduler.queue')} htmlFor="w-queue">
              <select id="w-queue" className="input" value={draft.queue} onChange={(e) => setDraft({ ...draft, queue: Number(e.target.value) })}>
                {view.queues.map((q) => (
                  <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
                ))}
              </select>
            </Field>
          </div>
          {minutes > 0 && (minutes < MIN_WATCH_MINUTES || minutes > MAX_WATCH_MINUTES) && <p className="opt-help warn">{t('watch.intervalRange')}</p>}
          <p className="opt-help">{t(`watch.policyHelp.${draft.policy === 'replace' ? 'replace' : draft.policy === 'keep_last' ? 'keepLast' : 'keepBoth'}`)}</p>
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
            <button className="btn btn-primary" disabled={busy || !ready} onClick={() => void save()}>{t('common.save')}</button>
          </div>
        </div>
      )}
    </Frame>
  )
}

const inputOfWatch = (w: Watch): WatchInput => ({
  url: w.url,
  folder: w.folder,
  file_name: w.file_name,
  every_minutes: w.every_minutes,
  policy: w.policy,
  queue: w.queue,
  enabled: w.enabled
})
