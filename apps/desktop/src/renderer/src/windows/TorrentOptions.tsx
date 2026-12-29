// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options › Torrents (the toolbar’s Torrent), the sections added after the
 * first torrent release: connections and upload slots for every torrent, encryption, the
 * IP filter, the alternative speed and its schedule, and a category's own
 * torrent rules. Progressive: the common choice is on top, the rest behind
 * "More torrent settings".
 */

import { useCallback, useEffect, useState } from 'react'
import { Plus, Trash2 } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { categoryLabel } from '../model/downloads'
import type { SeedMode } from '../tauri/power'
import { torrentTools, type AltSpeed, type SpeedMode, type SpeedWindow, type TorrentAltSpeedState, type TorrentCategoryPolicy, type TorrentEncryption } from '../tauri/torrentTools'
import { SpeedLimitSelect } from '../ui/SpeedLimitSelect'
import { Field } from './Frame'
import { Section, useRun } from './OptionsPanels'
import { useOptionsDraft } from './optionsModel'
import { usePoll } from '../ui/usePoll'
import { ICON } from '../ui/icons'

const ENCRYPTION: TorrentEncryption[] = ['allow', 'prefer', 'require']
const DAYS = [0, 1, 2, 3, 4, 5, 6] as const

/** A whole number from `min`, or empty for "libtorrent's own". */
function countOrNull(text: string, min: number): number | null | 'bad' {
  const s = text.trim()
  if (s === '') return null
  const n = Number(s)
  return Number.isInteger(n) && n >= min && n <= 65535 ? n : 'bad'
}

/** Minutes after midnight as "HH:MM", and back. */
export const hhmm = (m: number): string => `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`
export const minutesOf = (s: string): number | null => {
  const m = /^(\d{1,2}):(\d{2})$/.exec(s.trim())
  if (!m) return null
  const h = Number(m[1])
  const mi = Number(m[2])
  return h < 24 && mi < 60 ? h * 60 + mi : null
}

/** Connections and upload slots for every torrent, encryption, IP filter. */
export function TorrentNetworkSection(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const s = view.settings
  const [conns, setConns] = useState(String(s.torrent_connections_limit ?? ''))
  const [slots, setSlots] = useState(String(s.torrent_upload_slots ?? ''))
  useEffect(() => setConns(String(s.torrent_connections_limit ?? '')), [s.torrent_connections_limit])
  useEffect(() => setSlots(String(s.torrent_upload_slots ?? '')), [s.torrent_upload_slots])
  // A value the engine would refuse is said at the field and not saved
  // (GUI-058); before, the field kept the text and looked saved.
  const c0 = countOrNull(conns, 2)
  const u0 = countOrNull(slots, 1)
  const [touched, setTouched] = useState(false)
  const saveCounts = (): void => {
    setTouched(true)
    const c = countOrNull(conns, 2)
    const u = countOrNull(slots, 1)
    if (c === 'bad' || u === 'bad') return
    if (c === (s.torrent_connections_limit ?? null) && u === (s.torrent_upload_slots ?? null)) return
    void run(() => torrentTools.setConnectionLimits(c, u))
  }
  const filter = s.torrent_ip_filter ?? null
  return (
    <Section title={t('options.torrentNet.title')} help={t('options.torrentNet.help')}>
      <div className="field-pair">
        <Field label={t('options.torrentNet.connections')} htmlFor="opt-tconns" help={t('options.torrentNet.connectionsHelp')}>
          <input id="opt-tconns" className={'input narrow' + (touched && c0 === 'bad' ? ' invalid' : '')} type="number" dir="ltr" min={2} max={65535} placeholder="200" value={conns} disabled={busy} aria-invalid={touched && c0 === 'bad'} aria-errormessage={touched && c0 === 'bad' ? 'opt-tconns-error' : undefined} onChange={(e) => setConns(e.target.value)} onBlur={saveCounts} />
          {touched && c0 === 'bad' && (
            <span id="opt-tconns-error" className="field-error" role="alert">
              {t('options.torrentNet.badCount', { min: 2 })}
            </span>
          )}
        </Field>
        <Field label={t('options.torrentNet.slots')} htmlFor="opt-tslots" help={t('options.torrentNet.slotsHelp')}>
          <input id="opt-tslots" className={'input narrow' + (touched && u0 === 'bad' ? ' invalid' : '')} type="number" dir="ltr" min={1} max={65535} placeholder="8" value={slots} disabled={busy} aria-invalid={touched && u0 === 'bad'} aria-errormessage={touched && u0 === 'bad' ? 'opt-tslots-error' : undefined} onChange={(e) => setSlots(e.target.value)} onBlur={saveCounts} />
          {touched && u0 === 'bad' && (
            <span id="opt-tslots-error" className="field-error" role="alert">
              {t('options.torrentNet.badCount', { min: 1 })}
            </span>
          )}
        </Field>
      </div>
      <Field label={t('options.torrentNet.encryption')} htmlFor="opt-tenc" help={`${t(`options.torrentNet.encryptionHelp.${s.torrent_encryption ?? 'allow'}`)} ${t('options.torrents.portReconnects')}`}>
        <select id="opt-tenc" className="input" value={s.torrent_encryption ?? 'allow'} disabled={busy} onChange={(e) => void run(() => torrentTools.setEncryption(e.target.value as TorrentEncryption))}>
          {ENCRYPTION.map((e) => (
            <option key={e} value={e}>{t(`options.torrentNet.encryption.${e}`)}</option>
          ))}
        </select>
      </Field>
      {/* No single control: the group of them is what its help describes (GUI-093). */}
      <Field label={t('options.torrentNet.ipFilter')} help={t('options.torrentNet.ipFilterHelp')} htmlFor="opt-ipfilter">
        <div id="opt-ipfilter" role="group" aria-label={t('options.torrentNet.ipFilter')}>
          <p className="opt-help" role="status">
            {filter
              ? t('options.torrentNet.ipFilterOn', { ranges: filter.ranges, rejected: filter.rejected, when: dateTime(filter.updated_unix * 1000, locale) })
              : t('options.torrentNet.ipFilterOff')}
          </p>
          <div className="section-actions">
            <button className="btn btn-sm" disabled={busy} onClick={() => void run(() => torrentTools.chooseIpFilter())}>
              {t('options.torrentNet.ipFilterLoad')}
            </button>
            {filter && (
              <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => void run(() => torrentTools.setIpFilter(null))}>
                {t('options.torrentNet.ipFilterRemove')}
              </button>
            )}
          </div>
        </div>
      </Field>
    </Section>
  )
}

/** The alternative torrent speed: its limits, when it applies, and a switch. */
export function AltSpeedSection(): JSX.Element {
  return <SpeedScheduleSection />
}

/**
 * A speed limit that follows the clock: off, on, or on during the windows
 * set here. For torrents, the alternative download and upload speeds; with
 * `http`, the limit for every HTTP download (ENG-027), which the Core applies
 * to running downloads at each window's boundary.
 */
export function SpeedScheduleSection({ http = false }: { http?: boolean }): JSX.Element {
  const { t, locale } = useI18n()
  const [busy, run] = useRun()
  const [state, setState] = useState<TorrentAltSpeedState | null>(null)
  const [draft, setDraft] = useState<AltSpeed | null>(null)
  useOptionsDraft(draft !== null)
  const api = http
    ? { get: torrentTools.limitSchedule, set: torrentTools.setLimitSchedule, flip: torrentTools.switchLimitSchedule }
    : { get: torrentTools.altSpeed, set: torrentTools.setAltSpeed, flip: torrentTools.switchAltSpeed }
  const title = http ? t('options.limitSchedule.title') : t('options.altSpeed.title')
  const help = http ? t('options.limitSchedule.help') : t('options.altSpeed.help')
  // eslint-disable-next-line react-hooks/exhaustive-deps
  const reload = useCallback(async () => setState(await api.get().catch(() => null)), [http])
  usePoll(() => void reload(), 15000)
  if (!state) return <Section title={title} help={help}><p className="opt-help">…</p></Section>
  const alt = draft ?? state.settings
  const windows = alt.windows ?? []
  const set = (next: Partial<AltSpeed>): void => setDraft({ ...alt, ...next })
  const setWindow = (i: number, w: SpeedWindow): void => set({ windows: windows.map((x, j) => (j === i ? w : x)) })
  const valid = alt.mode !== 'scheduled' || (windows.length > 0 && windows.every((w) => w.days.some(Boolean)))
  const save = async (): Promise<void> => {
    if (!draft || !valid) return
    if (await run(() => api.set({ ...draft, override_until: null }))) {
      setDraft(null)
      await reload()
    }
  }
  const status = state.active ? t('options.altSpeed.onNow') : t('options.altSpeed.offNow')
  const next = state.next_change_unix ? t('options.altSpeed.nextChange', { when: dateTime(state.next_change_unix * 1000, locale) }) : null
  return (
    <Section title={title} help={help}>
      <p className="opt-help" role="status">
        {status}
        {next ? ` ${next}` : ''}
      </p>
      <div className="section-actions">
        <button className="btn btn-sm" disabled={busy || !!draft} onClick={() => void run(() => api.flip(!state.active)).then(() => reload())}>
          {state.active ? t('options.altSpeed.switchOff') : t('options.altSpeed.switchOn')}
        </button>
      </div>
      <Field label={t('options.altSpeed.mode')} help={t('options.altSpeed.modeHelp')} htmlFor="opt-alt-mode">
        <select id="opt-alt-mode" className="input" value={alt.mode} disabled={busy} onChange={(e) => set({ mode: e.target.value as SpeedMode })}>
          {(['normal', 'alternative', 'scheduled'] as SpeedMode[]).map((m) => (
            <option key={m} value={m}>{t(`options.altSpeed.mode.${m}`)}</option>
          ))}
        </select>
      </Field>
      <div className="field-pair">
        <Field label={http ? t('options.limitSchedule.limit') : t('options.altSpeed.download')} htmlFor={http ? 'opt-ls-down' : 'opt-alt-down'}>
          <SpeedLimitSelect id={http ? 'opt-ls-down' : 'opt-alt-down'} value={alt.download_bps ?? null} disabled={busy} onChange={(v) => set({ download_bps: v })} />
        </Field>
        {/* HTTP downloads send nothing to limit. */}
        {!http && (
          <Field label={t('options.altSpeed.upload')} htmlFor="opt-alt-up">
            <SpeedLimitSelect id="opt-alt-up" value={alt.upload_bps ?? null} disabled={busy} onChange={(v) => set({ upload_bps: v })} />
          </Field>
        )}
      </div>
      {alt.mode === 'scheduled' && (
        <div className="subform" role="group" aria-label={t('options.altSpeed.schedule')}>
          {windows.map((w, i) => (
            <ScheduleRow key={i} w={w} t={t} locale={locale} disabled={busy} onChange={(nw) => setWindow(i, nw)} onRemove={() => set({ windows: windows.filter((_, j) => j !== i) })} />
          ))}
          <button
            className="btn btn-sm"
            disabled={busy || windows.length >= 32}
            onClick={() => set({ windows: [...windows, { days: [true, true, true, true, true, false, false], from: 9 * 60, to: 17 * 60 }] })}
          >
            <Plus size={ICON.inline} aria-hidden="true" /> {t('options.altSpeed.addWindow')}
          </button>
          <p className="opt-help">{t('options.altSpeed.scheduleHelp')}</p>
          {!valid && <p className="opt-help warn">{t('options.altSpeed.needDays')}</p>}
        </div>
      )}
      {draft && (
        <div className="section-actions">
          <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
          <button className="btn btn-primary" disabled={busy || !valid} onClick={() => void save()}>{t('common.save')}</button>
        </div>
      )}
    </Section>
  )
}

function ScheduleRow({ w, t, locale, disabled, onChange, onRemove }: { w: SpeedWindow; t: T; locale: string; disabled: boolean; onChange: (w: SpeedWindow) => void; onRemove: () => void }): JSX.Element {
  // Monday first, in the reader's language.
  const dayName = (i: number): string => new Date(Date.UTC(2024, 0, 1 + i)).toLocaleDateString(locale, { weekday: 'short', timeZone: 'UTC' })
  return (
    <div className="schedule-row">
      <span className="day-toggles" role="group" aria-label={t('options.altSpeed.days')}>
        {DAYS.map((i) => (
          <label key={i} className="day-toggle">
            <input
              type="checkbox"
              checked={w.days[i]}
              disabled={disabled}
              onChange={(e) => onChange({ ...w, days: w.days.map((d, j) => (j === i ? e.target.checked : d)) as SpeedWindow['days'] })}
            />
            <span>{dayName(i)}</span>
          </label>
        ))}
      </span>
      <input
        className="input narrow"
        type="time"
        aria-label={t('options.altSpeed.from')}
        value={hhmm(w.from)}
        disabled={disabled}
        onChange={(e) => {
          const m = minutesOf(e.target.value)
          if (m !== null) onChange({ ...w, from: m })
        }}
      />
      <span aria-hidden="true">–</span>
      <input
        className="input narrow"
        type="time"
        aria-label={t('options.altSpeed.to')}
        value={hhmm(w.to)}
        disabled={disabled}
        onChange={(e) => {
          const m = minutesOf(e.target.value)
          if (m !== null) onChange({ ...w, to: m })
        }}
      />
      <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} title={t('common.remove')} disabled={disabled} onClick={onRemove}>
        <Trash2 size={ICON.inline} />
      </button>
    </div>
  )
}

/** A category's own torrent rules, over the global ones. */
export function CategoryTorrentRules(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const [id, setId] = useState(view.categories[0]?.id ?? '')
  const cat = view.categories.find((c) => c.id === id)
  const [policy, setPolicy] = useState<TorrentCategoryPolicy>(cat?.torrent ?? {})
  const [existing, setExisting] = useState(false)
  // A snapshot from a running download is a new object with the same rules:
  // only a real change, or another category, resets the form (GUI-074).
  const savedKey = JSON.stringify(cat?.torrent ?? {})
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => setPolicy(cat?.torrent ?? {}), [savedKey, id])
  useOptionsDraft(savedKey !== JSON.stringify(policy))
  const mode = policy.seed_mode ?? null
  // A ratio or a time the engine would not take is never saved as 0 (GUI-058).
  const ratioOk = mode !== 'ratio' || (policy.seed_ratio_x100 ?? 100) >= 10 && (policy.seed_ratio_x100 ?? 100) <= 10000
  const minutesOk = mode !== 'time' || (Number.isInteger(policy.seed_minutes ?? 60) && (policy.seed_minutes ?? 60) >= 1 && (policy.seed_minutes ?? 60) <= 10080)
  const save = (): void => {
    if (!ratioOk || !minutesOk) return
    const empty = Object.values(policy).every((v) => v === null || v === undefined)
    void run(() => torrentTools.setCategoryPolicy(id, empty ? null : policy, existing))
  }
  if (!view.categories.length) return <></>
  return (
    <Section title={t('options.catTorrent.title')} help={t('options.catTorrent.help')}>
      <Field label={t('options.categories.name')} htmlFor="opt-ct-cat">
        <select id="opt-ct-cat" className="input" value={id} onChange={(e) => setId(e.target.value)}>
          {view.categories.map((c) => (
            <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
          ))}
        </select>
      </Field>
      <div className="field-pair">
        <Field label={t('options.catTorrent.download')} htmlFor="opt-ct-down">
          <SpeedLimitSelect id="opt-ct-down" value={policy.download_limit_bps ?? null} noneLabel={t('options.catTorrent.global')} disabled={busy} onChange={(v) => setPolicy({ ...policy, download_limit_bps: v })} />
        </Field>
        <Field label={t('options.catTorrent.upload')} htmlFor="opt-ct-up">
          <SpeedLimitSelect id="opt-ct-up" value={policy.upload_limit_bps ?? null} noneLabel={t('options.catTorrent.global')} disabled={busy} onChange={(v) => setPolicy({ ...policy, upload_limit_bps: v })} />
        </Field>
      </div>
      <Field label={t('options.catTorrent.after')} help={t('options.catTorrent.afterHelp')} htmlFor="opt-ct-seed">
        <select
          id="opt-ct-seed"
          className="input"
          value={mode ?? ''}
          disabled={busy}
          onChange={(e) => setPolicy({ ...policy, seed_mode: e.target.value === '' ? null : (e.target.value as SeedMode) })}
        >
          <option value="">{t('options.catTorrent.global')}</option>
          {(['stop', 'ratio', 'time', 'forever'] as SeedMode[]).map((m) => (
            <option key={m} value={m}>{t(`options.torrents.mode.${m}`)}</option>
          ))}
        </select>
      </Field>
      {mode === 'ratio' && (
        <Field label={t('options.torrents.ratio')} htmlFor="opt-ct-ratio" help={t('options.torrents.ratioHelp')}>
          <input
            id="opt-ct-ratio"
            className="input narrow"
            type="number"
            dir="ltr"
            min={0.1}
            max={100}
            step={0.1}
            value={(policy.seed_ratio_x100 ?? 100) / 100}
            aria-invalid={!ratioOk}
            aria-errormessage={ratioOk ? undefined : 'opt-ct-ratio-error'}
            onChange={(e) => setPolicy({ ...policy, seed_ratio_x100: Math.round(Number(e.target.value) * 100) })}
          />
          {!ratioOk && (
            <span id="opt-ct-ratio-error" className="field-error" role="alert">
              {t('options.catTorrent.badRatio')}
            </span>
          )}
        </Field>
      )}
      {mode === 'time' && (
        <Field label={t('options.torrents.minutes')} htmlFor="opt-ct-min">
          <input id="opt-ct-min" className="input narrow" type="number" dir="ltr" min={1} max={10080} value={policy.seed_minutes ?? 60} aria-invalid={!minutesOk} aria-errormessage={minutesOk ? undefined : 'opt-ct-min-error'} onChange={(e) => setPolicy({ ...policy, seed_minutes: Math.round(Number(e.target.value)) })} />
          {!minutesOk && (
            <span id="opt-ct-min-error" className="field-error" role="alert">
              {t('options.catTorrent.badMinutes')}
            </span>
          )}
        </Field>
      )}
      <label className="check-row">
        <input type="checkbox" checked={existing} onChange={(e) => setExisting(e.target.checked)} />
        <span>
          {t('options.catTorrent.existing')}
          <small>{t('options.catTorrent.existingHelp')}</small>
        </span>
      </label>
      <div className="section-actions">
        <button className="btn btn-primary" disabled={busy || !id || !ratioOk || !minutesOk} onClick={save}>{t('common.save')}</button>
      </div>
    </Section>
  )
}
