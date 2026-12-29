// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options › Data quotas: how much VoltGet may download in an hour, a day, a
 * week or a month — over everything, one queue, or one adapter. The Core
 * counts, resets and enforces; a used-up quota never fails a download, it
 * holds it until the reset (or until the user allows more).
 */

import { useCallback, useState } from 'react'
import { usePoll } from '../ui/usePoll'
import { Pencil, Plus, Trash2 } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { bytes, dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { queueLabel } from '../model/downloads'
import { selectableAdapters } from '../model/adapters'
import { MIN_QUOTA_BYTES, quotaApi, type QuotaAction, type QuotaInput, type QuotaPeriod, type QuotaScope, type QuotaStatus } from '../tauri/quota'
import { useConfirm } from '../ui/ConfirmDialog'
import { Field } from './Frame'
import { Section, useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

const MIB = 1024 * 1024
const GIB = 1024 * MIB

type PeriodKind = QuotaPeriod['kind']
type ScopeKind = QuotaScope['kind']

export function periodLabel(p: QuotaPeriod, t: T): string {
  return p.kind === 'monthly' ? t('quota.period.monthlyFrom', { day: p.reset_day }) : t(`quota.period.${p.kind}`)
}

export function scopeLabel(s: QuotaScope, t: T, queues: { id: number; name: string }[]): string {
  if (s.kind === 'all') return t('quota.scope.all')
  if (s.kind === 'metered') return t('quota.scope.metered')
  if (s.kind === 'adapter') return t('quota.scope.adapterNamed', { name: s.value })
  const q = queues.find((x) => x.id === s.value)
  return t('quota.scope.queueNamed', { name: q ? queueLabel(q, t) : String(s.value) })
}

interface Draft {
  id: number | null
  scope: ScopeKind
  queue: number
  adapter: string
  period: PeriodKind
  resetDay: number
  amount: number
  unit: 'mib' | 'gib'
  enabled: boolean
  action: QuotaAction
  /** 0: no warning share. */
  warnPercent: number
}

export function QuotasPanel(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [quotas, setQuotas] = useState<QuotaStatus[] | null>(null)
  const [draft, setDraft] = useState<Draft | null>(null)
  const reload = useCallback(async () => setQuotas(await quotaApi.list().catch(() => [])), [])
  usePoll(() => void reload(), 2000)

  // The names offered: connected Wi-Fi and Ethernet adapters. The field still
  // takes any name, and a saved quota keeps the one it has.
  const adapters = selectableAdapters(view.interfaces).map((i) => i.name)
  const blank = (): Draft => ({
    id: null,
    scope: 'all',
    queue: view.queues[0]?.id ?? 1,
    adapter: adapters[0] ?? '',
    period: 'monthly',
    resetDay: 1,
    amount: 50,
    unit: 'gib',
    enabled: true,
    action: 'hold',
    warnPercent: 0
  })
  const limitOf = (d: Draft): number => Math.round(d.amount * (d.unit === 'gib' ? GIB : MIB))
  const inputOf = (d: Draft): QuotaInput => ({
    scope:
      d.scope === 'all'
        ? { kind: 'all' }
        : d.scope === 'metered'
          ? { kind: 'metered' }
          : d.scope === 'queue'
            ? { kind: 'queue', value: d.queue }
            : { kind: 'adapter', value: d.adapter.trim() },
    period: d.period === 'monthly' ? { kind: 'monthly', reset_day: d.resetDay } : ({ kind: d.period } as QuotaPeriod),
    limit_bytes: limitOf(d),
    enabled: d.enabled,
    action: d.action,
    warn_percent: d.warnPercent > 0 ? d.warnPercent : null
  })
  const edit = (s: QuotaStatus): void => {
    const q = s.quota
    const gib = q.limit_bytes % GIB === 0 || q.limit_bytes >= 10 * GIB
    setDraft({
      id: q.id,
      scope: q.scope.kind,
      queue: q.scope.kind === 'queue' ? q.scope.value : view.queues[0]?.id ?? 1,
      adapter: q.scope.kind === 'adapter' ? q.scope.value : adapters[0] ?? '',
      period: q.period.kind,
      resetDay: q.period.kind === 'monthly' ? q.period.reset_day : 1,
      amount: gib ? +(q.limit_bytes / GIB).toFixed(2) : +(q.limit_bytes / MIB).toFixed(1),
      unit: gib ? 'gib' : 'mib',
      enabled: q.enabled,
      action: q.action ?? 'hold',
      warnPercent: q.warn_percent ?? 0
    })
  }
  const ready = !!draft && limitOf(draft) >= MIN_QUOTA_BYTES && (draft.scope !== 'adapter' || draft.adapter.trim().length > 0)
  const save = async (): Promise<void> => {
    if (!draft || !ready) return
    const ok = await run(() => (draft.id === null ? quotaApi.add(inputOf(draft)) : quotaApi.update(draft.id, inputOf(draft))))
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
    <Section title={t('quota.title')} help={t('quota.help')}>
      <div className="list-table grid-quotas" role="table" aria-label={t('quota.title')} aria-busy={quotas === null}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('quota.scope')}</span>
          <span role="columnheader">{t('quota.period')}</span>
          <span role="columnheader">{t('quota.used')}</span>
          <span role="columnheader">{t('quota.resets')}</span>
          <span role="columnheader" />
        </div>
        {quotas !== null && quotas.length === 0 && <div className="lt-empty muted">{t('quota.none')}</div>}
        {(quotas ?? []).map((s) => {
          const fraction = Math.min(1, s.used_bytes / s.quota.limit_bytes)
          return (
            <div key={s.quota.id} className={'lt-row' + (s.quota.enabled ? '' : ' disabled')} role="row">
              <span role="cell" className="truncate" title={scopeLabel(s.quota.scope, t, view.queues)}>{scopeLabel(s.quota.scope, t, view.queues)}</span>
              <span role="cell" className="truncate" title={periodLabel(s.quota.period, t)}>{periodLabel(s.quota.period, t)}</span>
              <span role="cell">
                <span className="quota-bar" role="meter" aria-valuemin={0} aria-valuemax={s.quota.limit_bytes} aria-valuenow={s.used_bytes} aria-label={t('quota.used')}>
                  <span className={'quota-fill' + (s.exhausted ? ' spent' : '')} style={{ width: `${(fraction * 100).toFixed(1)}%` }} />
                </span>
                <span className="small">{t('quota.usedOf', { used: bytes(s.used_bytes, locale), limit: bytes(s.quota.limit_bytes, locale) })}</span>
                {s.exhausted && <span className="small warn"> · {t('quota.spent')}</span>}
                {s.warning && !s.exhausted && <span className="small warn"> · {t('quota.warning')}</span>}
                {s.quota.action === 'warn' && <span className="small muted"> · {t('quota.action.warn')}</span>}
                {s.overridden && <span className="small muted"> · {t('quota.overridden')}</span>}
              </span>
              <span role="cell" className="truncate" title={dateTime(s.resets_at_unix * 1000, locale)}>{dateTime(s.resets_at_unix * 1000, locale)}</span>
              <span role="cell" className="lt-actions">
                {s.exhausted && (
                  <button className="btn btn-sm" disabled={busy} onClick={() => void act(() => quotaApi.allowOverrun(s.quota.id))}>
                    {t('quota.allowMore')}
                  </button>
                )}
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} title={t('common.edit')} disabled={!!draft} onClick={() => edit(s)}>
                  <Pencil size={ICON.inline} />
                </button>
                <button
                  className="btn btn-sm btn-ghost icon-only"
                  aria-label={t('common.remove')}
                  title={t('common.remove')}
                  disabled={busy}
                  onClick={() =>
                    void ask({
                      title: t('quota.removeTitle'),
                      tone: 'warn',
                      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }],
                      cancelIndex: 0
                    }).then((i) => (i === 1 ? act(() => quotaApi.remove(s.quota.id)) : undefined))
                  }
                >
                  <Trash2 size={ICON.inline} />
                </button>
              </span>
            </div>
          )
        })}
      </div>
      {!draft && (
        <div className="section-actions">
          <button className="btn" onClick={() => setDraft(blank())}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('quota.add')}
          </button>
        </div>
      )}
      {draft && (
        <div className="subform" role="group" aria-label={draft.id === null ? t('quota.add') : t('common.edit')}>
          <div className="field-pair">
            <Field label={t('quota.scope')} htmlFor="q-scope">
              <select id="q-scope" className="input" value={draft.scope} onChange={(e) => setDraft({ ...draft, scope: e.target.value as ScopeKind })}>
                <option value="all">{t('quota.scope.all')}</option>
                <option value="queue">{t('quota.scope.queue')}</option>
                <option value="adapter">{t('quota.scope.adapter')}</option>
                <option value="metered">{t('quota.scope.metered')}</option>
              </select>
            </Field>
            {draft.scope === 'queue' && (
              <Field label={t('scheduler.queue')} htmlFor="q-queue">
                <select id="q-queue" className="input" value={draft.queue} onChange={(e) => setDraft({ ...draft, queue: Number(e.target.value) })}>
                  {view.queues.map((q) => (
                    <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
                  ))}
                </select>
              </Field>
            )}
            {draft.scope === 'adapter' && (
              <Field label={t('quota.adapterName')} htmlFor="q-adapter">
                <input id="q-adapter" className="input" list="q-adapters" value={draft.adapter} onChange={(e) => setDraft({ ...draft, adapter: e.target.value })} />
                <datalist id="q-adapters">
                  {adapters.map((a) => (
                    <option key={a} value={a} />
                  ))}
                </datalist>
              </Field>
            )}
          </div>
          <div className="field-pair">
            <Field label={t('quota.period')} htmlFor="q-period">
              <select id="q-period" className="input" value={draft.period} onChange={(e) => setDraft({ ...draft, period: e.target.value as PeriodKind })}>
                {(['hourly', 'daily', 'weekly', 'monthly'] as PeriodKind[]).map((p) => (
                  <option key={p} value={p}>{t(`quota.period.${p}`)}</option>
                ))}
              </select>
            </Field>
            {draft.period === 'monthly' && (
              <Field label={t('quota.resetDay')} htmlFor="q-day">
                <input id="q-day" className="input narrow" type="number" min={1} max={28} value={draft.resetDay} onChange={(e) => setDraft({ ...draft, resetDay: Math.min(28, Math.max(1, Number(e.target.value) || 1)) })} />
              </Field>
            )}
            <Field label={t('quota.limit')} htmlFor="q-limit">
              <div className="input-row">
                <input id="q-limit" className="input narrow" type="number" min={1} step="any" value={draft.amount} onChange={(e) => setDraft({ ...draft, amount: Math.max(0, Number(e.target.value) || 0) })} />
                <select className="input" aria-label={t('quota.unit')} value={draft.unit} onChange={(e) => setDraft({ ...draft, unit: e.target.value as Draft['unit'] })}>
                  <option value="mib">MB</option>
                  <option value="gib">GB</option>
                </select>
              </div>
            </Field>
          </div>
          <div className="field-pair">
            <Field label={t('quota.action')} htmlFor="q-action">
              <select id="q-action" className="input" value={draft.action} onChange={(e) => setDraft({ ...draft, action: e.target.value as QuotaAction })}>
                <option value="hold">{t('quota.action.hold')}</option>
                <option value="warn">{t('quota.action.warn')}</option>
              </select>
            </Field>
            <Field label={t('quota.warnAt')} htmlFor="q-warn">
              <input
                id="q-warn"
                className="input narrow"
                type="number"
                min={0}
                max={99}
                value={draft.warnPercent || ''}
                placeholder="-"
                onChange={(e) => setDraft({ ...draft, warnPercent: Math.min(99, Math.max(0, Math.round(Number(e.target.value) || 0))) })}
              />
            </Field>
          </div>
          <label className="check-row">
            <input type="checkbox" checked={draft.enabled} onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })} />
            <span>{t('quota.enabled')}</span>
          </label>
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
            <button className="btn btn-primary" disabled={busy || !ready} onClick={() => void save()}>{t('common.save')}</button>
          </div>
        </div>
      )}
    </Section>
  )
}
