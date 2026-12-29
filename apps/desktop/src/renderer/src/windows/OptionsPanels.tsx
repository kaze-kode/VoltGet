// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Options window's pages. Each control writes to its owner — the Core
 * for anything that changes what downloads do, the shell's preference store
 * for how windows look — and reads the value back from it; nothing is kept
 * locally as a second copy.
 */

import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { FolderOpen, Pencil, Plus, Trash2 } from 'lucide-react'
import { NATIVE_NAMES, SUPPORTED_LOCALES, useI18n, type LanguagePref, type T } from '../i18n'
import { dateTime, limitSpeed, ltr } from '../i18n/format'
import { useCore, usePrefs } from '../app/context'
import { commandError } from '../app/errors'
import { categoryLabel, SPEED_PRESETS } from '../model/downloads'
import { AltSpeedSection, CategoryTorrentRules, TorrentNetworkSection } from './TorrentOptions'
import { parseLimit, splitLimit, type LimitUnit } from '../model/speedLimit'
import { adapterKindKey, isSelectableAdapter, selectableAdapters, vpnAdapters } from '../model/adapters'
import { browserApi, browserName, type BridgePolicy, type ConnectedBrowser, type TargetBrowser, needsRepair } from '../tauri/browser'
import { absentBrowsers, browserRows, extensionLabel, Guide, hostLabel, statusLabel, useBrowserFacts, useConnecting } from './BrowserSetup'
import { archiveApi } from '../tauri/archive'
import { autostartApi, type AutostartStatus } from '../tauri/autostart'
import { debridApi } from '../tauri/debrid'
import { windowsIntegrationApi, type Association, type WindowsIntegrationStatus } from '../tauri/windowsIntegration'
import { scanApi } from '../tauri/scan'
import { updateApi } from '../tauri/update'
import { useUpdateStatus } from '../app/useUpdate'
import { productVersion } from '../app/version'
import { UpdateCheck } from './UpdateCheck'
import type { Acceleration, ArchiveConflict, ArchivePolicy, CoreArchiveSettings, CoreInterface, CoreScanSettings, CoreTorrentPortStatus, CustomScannerConfig, MeteredPolicy, RetryPolicy, ServerLimit, SiteLogin, WindowsSignIn } from '../tauri/contract'
import { chooseFolder, CLIPBOARD_EXCLUSION_LIMIT, COMPLETION_CLOSE_SECONDS, core } from '../tauri/native'
import { MAIN_QUEUE, MAX_ACTIVE_LIMIT, MAX_CONNECTIONS_PER_DOWNLOAD, powerApi, type CoreCategory, type CoreProxy, type ProxyInput, type ProxyKind, type WindowsProxyImport, DEFAULT_MAX_ACTIVE_DOWNLOADS, MAX_ACTIVE_DOWNLOADS, type HelperState, type MediaHelpers, type SiteReaderStatus, DEFAULT_SEED_POLICY, type SeedMode, type SeedPolicy } from '../tauri/power'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { Field } from './Frame'
import { openTool } from '../app/windows'
import { LAYOUT_KEY } from '../model/columns'
import { TOOLBAR_KEYS } from '../main/Toolbar'
import { ICON } from '../ui/icons'
import { shows } from '../tauri/platform'
import { DEFAULT_PREFS, type UiPrefs } from '../tauri/native'
import { DirtyNote, MoreSettings, SaveHint, useFieldRun, useOptionsDraft, useSavedDraft, useStructSetting } from './optionsModel'
import { usePoll } from '../ui/usePoll'

/** Run a Core command; a refusal becomes a readable toast. */
export function useRun(): [boolean, (work: () => Promise<unknown>) => Promise<boolean>] {
  const { t } = useI18n()
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  const run = useCallback(
    async (work: () => Promise<unknown>): Promise<boolean> => {
      setBusy(true)
      try {
        await work()
        return true
      } catch (e) {
        const { text, detail } = commandError(e, t)
        toast(text, 'warn', undefined, detail)
        return false
      } finally {
        setBusy(false)
      }
    },
    [t, toast]
  )
  return [busy, run]
}

/**
 * What VoltGet tells the user about, and where. One master switch for the
 * desktop, and one switch per kind of event; all on unless turned off. The
 * kinds are few on purpose: finished, failed, a link copied while hidden,
 * and an archive's result. Everything else is visible in the list.
 */
/** `HH:MM` for minutes after midnight, as a time input takes it. */
export function clockOf(minutes: number): string {
  const h = Math.floor(minutes / 60)
  const m = minutes % 60
  return `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}`
}

/** Minutes after midnight for a time input's `HH:MM`, or null for anything else. */
export function minutesOf(clock: string): number | null {
  const match = /^(\d{2}):(\d{2})$/.exec(clock)
  if (!match) return null
  const h = Number(match[1])
  const m = Number(match[2])
  return h < 24 && m < 60 ? h * 60 + m : null
}

/**
 * "Restore defaults" for a page's own preferences (GUI-088): what would
 * change is listed before anything does, and nothing changes that is already
 * at its default. Never used for credentials, destinations or folders.
 */
export function RestorePrefs({ keys, label }: { keys: { key: keyof UiPrefs; name: string }[]; label?: string }): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  const ask = useConfirm()
  const toast = useToast()
  const changed = keys.filter((k) => JSON.stringify(prefs[k.key]) !== JSON.stringify(DEFAULT_PREFS[k.key]))
  const restore = async (): Promise<void> => {
    const i = await ask({
      title: t('options.restoreTitle'),
      body: t('options.restoreBody', { list: changed.map((c) => c.name).join(', ') }),
      tone: 'warn',
      buttons: [
        { label: t('common.cancel'), kind: 'secondary' },
        { label: t('options.restore'), kind: 'primary' }
      ],
      cancelIndex: 0
    })
    if (i !== 1) return
    for (const c of changed) setPref(c.key, DEFAULT_PREFS[c.key] as never)
    toast(t('options.restored'), 'ok')
  }
  return (
    <div className="section-actions start restore-defaults">
      <button className="btn btn-sm btn-ghost" disabled={changed.length === 0} title={changed.length === 0 ? t('options.atDefaults') : undefined} onClick={() => void restore()}>
        {label ?? t('options.restore')}
      </button>
    </div>
  )
}

export function NotificationsPanel(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  const row = (key: 'notifyOnDone' | 'notifyOnFail' | 'notifyOnClipboard' | 'notifyOnExtract' | 'notifyOnExtractFail' | 'notifyOnThreat' | 'notifyOnScanFail' | 'notifyOnUpdate', label: string, help?: string): JSX.Element => (
    <label className="check-row">
      <input type="checkbox" checked={prefs[key]} onChange={(e) => setPref(key, e.target.checked)} />
      <span>
        {label}
        {help && <small>{help}</small>}
      </span>
    </label>
  )
  return (
    <>
      <Section title={t('options.notifications.desktop')}>
        <label className="check-row">
          <input type="checkbox" checked={prefs.notifications} onChange={(e) => setPref('notifications', e.target.checked)} />
          <span>
            {t('options.notifications.enabled')}
            <small>{t('options.notifications.enabledHelp')}</small>
          </span>
        </label>
        <label className="check-row">
          <input type="checkbox" checked={prefs.quietHours} disabled={!prefs.notifications} onChange={(e) => setPref('quietHours', e.target.checked)} />
          <span>
            {t('options.notifications.quiet')}
            <small>{t('options.notifications.quietHelp')}</small>
          </span>
        </label>
        <div className="field-inline">
          <label className="field-label" htmlFor="quiet-from">{t('options.notifications.quietFrom')}</label>
          <input
            id="quiet-from"
            className="input"
            type="time"
            dir="ltr"
            aria-describedby="quiet-times-help"
            value={clockOf(prefs.quietFrom)}
            disabled={!prefs.notifications || !prefs.quietHours}
            onChange={(e) => {
              const m = minutesOf(e.target.value)
              if (m !== null) setPref('quietFrom', m)
            }}
          />
          <label className="field-label" htmlFor="quiet-to">{t('options.notifications.quietTo')}</label>
          <input
            id="quiet-to"
            className="input"
            type="time"
            dir="ltr"
            aria-describedby="quiet-times-help"
            value={clockOf(prefs.quietTo)}
            disabled={!prefs.notifications || !prefs.quietHours}
            onChange={(e) => {
              const m = minutesOf(e.target.value)
              if (m !== null) setPref('quietTo', m)
            }}
          />
        </div>
        <p id="quiet-times-help" className="field-help">
          {t('options.notifications.quietTimesHelp')}
        </p>
      </Section>
      <Section title={t('options.notifications.events')} help={t('options.notifications.eventsHelp')}>
        {row('notifyOnDone', t('options.notifications.done'), t('options.notifications.doneHelp'))}
        {row('notifyOnFail', t('options.notifications.fail'))}
        {row('notifyOnClipboard', t('options.notifications.clipboard'))}
        {row('notifyOnExtract', t('options.notifications.extract'))}
        {row('notifyOnExtractFail', t('options.notifications.extractFail'))}
        {row('notifyOnThreat', t('options.notifications.threat'))}
        {row('notifyOnScanFail', t('options.notifications.scanFailed'))}
        {row('notifyOnUpdate', t('options.notifications.update'))}
      </Section>
      <RestorePrefs
        keys={[
          { key: 'notifications', name: t('options.notifications.enabled') },
          { key: 'quietHours', name: t('options.notifications.quiet') },
          { key: 'quietFrom', name: t('options.notifications.quietFrom') },
          { key: 'quietTo', name: t('options.notifications.quietTo') },
          { key: 'notifyOnDone', name: t('options.notifications.done') },
          { key: 'notifyOnFail', name: t('options.notifications.fail') },
          { key: 'notifyOnClipboard', name: t('options.notifications.clipboard') },
          { key: 'notifyOnExtract', name: t('options.notifications.extract') },
          { key: 'notifyOnExtractFail', name: t('options.notifications.extractFail') },
          { key: 'notifyOnThreat', name: t('options.notifications.threat') },
          { key: 'notifyOnScanFail', name: t('options.notifications.scanFailed') },
          { key: 'notifyOnUpdate', name: t('options.notifications.update') }
        ]}
      />
    </>
  )
}

/**
 * Starting with Windows. Off until the user turns it on.
 *
 * Whether it is on is asked of Windows each time the page opens, so an entry
 * turned off in Task Manager's Startup apps shows as off here, with a line
 * saying where — and turning it on here turns it back on. A copy of VoltGet
 * that may not register itself (a development build) shows the switch
 * disabled and says why, rather than failing when pressed.
 */
function StartupSection(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  const [busy, run] = useRun()
  const [status, setStatus] = useState<AutostartStatus | null>(null)

  useEffect(() => {
    let live = true
    void autostartApi
      .get()
      .then((s) => live && setStatus(s))
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [])

  const on = !!status && status.enabled && !status.blocked
  const toggle = (enabled: boolean): void => {
    void run(async () => setStatus(await autostartApi.set(enabled)))
  }

  return (
    <Section title={t('options.general.startup')}>
      <label className="check-row">
        <input type="checkbox" checked={on} disabled={!status || busy || (!status.available && !status.enabled)} onChange={(e) => toggle(e.target.checked)} />
        <span>
          {t('options.general.autostart')}
          <small>{t('options.general.autostartHelp')}</small>
          {status && !status.available && <small>{t('options.general.autostartUnavailable')}</small>}
          {status?.blocked && <small>{t('options.general.autostartBlocked')}</small>}
        </span>
      </label>
      <label className="check-row indent">
        <input type="checkbox" checked={prefs.startMinimized} disabled={!on} onChange={(e) => setPref('startMinimized', e.target.checked)} />
        <span>
          {t('options.general.autostartMinimized')}
          <small>{t('options.general.autostartMinimizedHelp')}</small>
        </span>
      </label>
    </Section>
  )
}

/**
 * Magnet links and `.torrent` files from the browser and Explorer.
 *
 * Registering makes VoltGet *able* to open them; which app Windows uses is
 * the user's choice, made in Windows Settings, and no app may make it for
 * them. So there is no switch that pretends to set a default: each row says
 * what Windows does today, and one button opens Default apps.
 */
export function WindowsIntegrationSection(): JSX.Element {
  const { t } = useI18n()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [status, setStatus] = useState<WindowsIntegrationStatus | null>(null)
  // Unregistering changes what Explorer and the browser do with magnets and
  // .torrent files, for every copy of VoltGet: asked first (GUI-072, GUI-081).
  const unregister = async (a: Association, label: string): Promise<void> => {
    const i = await ask({
      title: t('options.windows.unregisterTitle', { what: label }),
      body: t('options.windows.unregisterBody'),
      tone: 'warn',
      buttons: [
        { label: t('common.cancel'), kind: 'secondary' },
        { label: t('options.windows.unregister'), kind: 'danger' }
      ],
      cancelIndex: 0
    })
    if (i === 1) await run(async () => setStatus(await windowsIntegrationApi.set(a, false)))
  }

  useEffect(() => {
    let live = true
    void windowsIntegrationApi
      .get()
      .then((s) => live && setStatus(s))
      .catch(() => undefined)
    return () => {
      live = false
    }
  }, [])

  const can = !!status?.available
  const registered = !!status && [status.magnet, status.torrent].some((s) => s.state !== 'not_registered')

  const row = (a: Association, label: string): JSX.Element => {
    const s = status?.[a]
    const state = !s
      ? ''
      : s.state === 'stale'
        ? t('options.windows.stale')
        : s.state === 'not_registered'
          ? t('options.windows.notRegistered')
          : s.default
            ? t('options.windows.isDefault')
            : t('options.windows.notDefault')
    return (
      <Field label={label}>
        <div className="win-assoc" data-association={a}>
          <span className="win-assoc-state" data-state={s?.state ?? ''} data-default={s?.default ? 'true' : 'false'}>
            {state}
          </span>
          <span className="win-assoc-actions">
            {s?.state === 'not_registered' && (
              <button className="btn" disabled={busy || !can} onClick={() => void run(async () => setStatus(await windowsIntegrationApi.set(a, true)))}>
                {t('options.windows.register')}
              </button>
            )}
            {s?.state === 'stale' && (
              <button className="btn" disabled={busy || !can} onClick={() => void run(async () => setStatus(await windowsIntegrationApi.repair(a)))}>
                {t('options.windows.repair')}
              </button>
            )}
            {/* A copy that cannot register (a development build) must not
                remove what the installed copy registered (GUI-072). */}
            {s && s.state !== 'not_registered' && (
              <button className="btn" disabled={busy || !can} aria-describedby={can ? undefined : 'win-unavailable'} onClick={() => void unregister(a, label)}>
                {t('options.windows.unregister')}
              </button>
            )}
          </span>
        </div>
      </Field>
    )
  }

  return (
    <Section title={t('options.windows.title')} help={t('options.windows.help', { ext: ltr('.torrent') })}>
      {row('magnet', t('options.windows.magnet'))}
      {row('torrent', t('options.windows.torrent', { ext: ltr('.torrent') }))}
      {status && !status.available && (
        <p id="win-unavailable" className="small muted">
          {t('options.general.autostartUnavailable')}
        </p>
      )}
      <div className="section-actions start">
        <button className="btn" disabled={busy || !registered} onClick={() => void run(() => windowsIntegrationApi.openDefaults())}>
          {t('options.windows.openDefaults')}
        </button>
      </div>
    </Section>
  )
}

/**
 * Updates: whether VoltGet looks for them by itself, which version this is,
 * when it last looked, and a way to look now. No channels: Stable is the
 * only one.
 */
function UpdatesSection(): JSX.Element {
  const { t, locale } = useI18n()
  const s = useUpdateStatus()
  const [busy, run] = useRun()
  return (
    <Section title={t('options.updates.title')}>
      <label className="check-row">
        <input
          type="checkbox"
          checked={s?.auto_check ?? true}
          disabled={!s?.configured || busy}
          onChange={(e) => void run(() => updateApi.setAutoCheck(e.target.checked))}
        />
        <span>
          {t('options.updates.auto')}
          <small>{t('options.updates.autoHelp')}</small>
        </span>
      </label>
      <Field label={t('options.updates.current')}>
        <span className="update-version" dir="ltr">{productVersion(s?.current_version ?? '')}</span>
      </Field>
      <Field label={t('options.updates.lastChecked')}>
        <span>{s?.last_checked_unix ? <bdi>{dateTime(s.last_checked_unix * 1000, locale)}</bdi> : t('options.updates.never')}</span>
      </Field>
      <UpdateCheck />
    </Section>
  )
}

let lineIds = 0

/**
 * Give every control in an Options section one line of help as its
 * description (GUI-087): a check row's own line under it, else the section's
 * help. A control that already has a description of its own (a `Field`'s help,
 * an error) keeps it. A check row's line is its description, not part of its
 * name, so a screen reader says it once. Returns how to take back what it set.
 */
export function describeControls(section: HTMLElement, sectionHelp: string | null, prefix: string): () => void {
  const added: Array<[HTMLElement, string]> = []
  const hidden: HTMLElement[] = []
  const add = (el: HTMLElement, id: string): void => {
    const ids = (el.getAttribute('aria-describedby') ?? '').split(/\s+/).filter(Boolean)
    if (ids.includes(id)) return
    el.setAttribute('aria-describedby', [...ids, id].join(' '))
    added.push([el, id])
  }
  section.querySelectorAll<HTMLLabelElement>('label.check-row').forEach((row) => {
    const input = row.querySelector<HTMLElement>('input')
    const line = row.querySelector<HTMLElement>('small')
    if (!input || !line?.textContent?.trim()) return
    line.id ||= `${prefix}-line-${++lineIds}`
    if (!line.hasAttribute('aria-hidden')) {
      line.setAttribute('aria-hidden', 'true')
      hidden.push(line)
    }
    add(input, line.id)
  })
  section.querySelectorAll<HTMLElement>('input:not([type="hidden"]), select, textarea').forEach((el) => {
    if (el.getAttribute('aria-describedby')) return
    // The help of the group it is in (a "More settings" or sub-form), else the section's.
    const group = el.closest('details, .subform, fieldset')?.querySelector<HTMLElement>(':scope > .opt-help')
    if (group?.textContent?.trim() && section.contains(group)) {
      group.id ||= `${prefix}-group-${++lineIds}`
      add(el, group.id)
    } else if (sectionHelp) {
      add(el, sectionHelp)
    }
  })
  return () => {
    for (const [el, id] of added) {
      const left = (el.getAttribute('aria-describedby') ?? '').split(/\s+/).filter((x) => x && x !== id)
      if (left.length) el.setAttribute('aria-describedby', left.join(' '))
      else el.removeAttribute('aria-describedby')
    }
    for (const line of hidden) line.removeAttribute('aria-hidden')
  }
}

export function Section({ title, help, children }: { title: string; help?: string; children: ReactNode }): JSX.Element {
  const ref = useRef<HTMLElement>(null)
  const id = useId().replace(/:/g, '')
  const helpId = help ? `${id}-help` : null
  // After every render, as `Field` does: controls come and go with the page.
  useLayoutEffect(() => (ref.current ? describeControls(ref.current, helpId, id) : undefined))
  return (
    <section className="opt-section" ref={ref}>
      <h2 className="opt-title">{title}</h2>
      {help && (
        <p id={helpId ?? undefined} className="opt-help">
          {help}
        </p>
      )}
      <div className="opt-body">{children}</div>
    </section>
  )
}

// ── Archives ───────────────────────────────────────────────────────────────

/**
 * Archive handling.
 *
 * Four settings and one read-only fact. The defaults are the cautious ones
 * and they are cautious on purpose: finishing a download must not write,
 * replace or delete anything the user did not ask for, so extraction waits
 * (`Ask`), a file already in the way is kept and the new one numbered
 * (`Rename`), and an archive is never deleted after it has been extracted.
 *
 * The engine's location and version are shown rather than set. VoltGet finds
 * 7-Zip in the places it is installed and never on `PATH`, and a build it
 * will not use says why here rather than failing at the first archive.
 */
export function ArchivesPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const stored = view.settings.archive ?? null
  // Changed a field at a time on the last value asked for (GUI-076).
  const [local, change] = useStructSetting<CoreArchiveSettings>(stored ?? ({} as CoreArchiveSettings), archiveApi.setSettings, run)
  const settings = stored ? local : null

  const save = (c: Partial<CoreArchiveSettings>): void => {
    if (settings) change(c)
  }
  // The Core checks what was picked; a file that is not a usable 7-Zip is
  // refused there, and the toast says why.
  const chooseEngine = async (): Promise<void> => {
    const path = await archiveApi.chooseEngine(settings?.engine_path)
    if (path) await run(() => archiveApi.setEnginePath(path))
  }

  return (
    <>
      <Section title={t('options.archive.title')} help={t('options.archive.help')}>
        <Field label={t('options.archive.policy')} help={t('options.archive.policyHelp')} htmlFor="opt-archive-policy">
          <select
            id="opt-archive-policy"
            className="input"
            value={settings?.policy ?? 'ask'}
            disabled={busy || !settings}
            onChange={(e) => save({ policy: e.target.value as ArchivePolicy })}
          >
            <option value="off">{t('options.archive.policy.off')}</option>
            <option value="ask">{t('options.archive.policy.ask')}</option>
            <option value="auto">{t('options.archive.policy.auto')}</option>
          </select>
        </Field>
        <Field label={t('options.archive.conflict')} help={t('options.archive.conflictHelp')} htmlFor="opt-archive-conflict">
          <select
            id="opt-archive-conflict"
            className="input"
            value={settings?.conflict ?? 'rename'}
            disabled={busy || !settings}
            onChange={(e) => save({ conflict: e.target.value as ArchiveConflict })}
          >
            <option value="rename">{t('options.archive.conflict.rename')}</option>
            <option value="skip">{t('options.archive.conflict.skip')}</option>
            <option value="overwrite">{t('options.archive.conflict.overwrite')}</option>
          </select>
        </Field>
        <Field label={t('options.archive.concurrency')} help={t('options.archive.concurrencyHelp')} htmlFor="opt-archive-concurrency">
          <select
            id="opt-archive-concurrency"
            className="input"
            value={String(settings?.concurrency ?? 1)}
            disabled={busy || !settings}
            onChange={(e) => save({ concurrency: Number(e.target.value) })}
          >
            {[1, 2, 3, 4].map((n) => (
              <option key={n} value={String(n)}>{n}</option>
            ))}
          </select>
        </Field>
        <label className="check-row">
          <input
            type="checkbox"
            checked={settings?.delete_after === true}
            disabled={busy || !settings}
            onChange={(e) => save({ delete_after: e.target.checked })}
          />
          <span>
            {t('options.archive.deleteAfter')}
            <small>{t('options.archive.deleteAfterHelp')}</small>
          </span>
        </label>
      </Section>
      <Section title={t('options.archive.engine')} help={t('options.archive.engineHelp')}>
        <Field label={t('props.status')}>
          <span className={'field-value ' + (settings?.engine_path ? 'ok-text' : 'muted')}>
            {settings?.engine_version
              ? t('options.archive.engineFound', { version: settings.engine_version })
              : t('options.archive.engineMissing')}
          </span>
        </Field>
        {settings?.engine_path && (
          <Field label={t('archive.enginePath')}>
            <span className="field-value path" dir="ltr">{settings.engine_path}</span>
          </Field>
        )}
        {settings?.engine_problem && (
          <Field label={t('inspector.details')}>
            <span className="field-value warn-text">{settings.engine_problem}</span>
          </Field>
        )}
        {settings?.custom_engine && <p className="opt-help">{t('options.archive.engineChosen')}</p>}
        {!settings?.engine_version && <p className="opt-help">{t('options.archive.engineGet')}</p>}
        <div className="section-actions">
          <button className="btn" disabled={busy || !settings} onClick={() => void chooseEngine()}>
            {t('options.archive.engineChoose')}
          </button>
          {settings?.custom_engine && (
            <button className="btn" disabled={busy} onClick={() => void run(() => archiveApi.setEnginePath(null))}>
              {t('options.archive.engineSearch')}
            </button>
          )}
        </div>
      </Section>
    </>
  )
}

// ── Integrations ───────────────────────────────────────────────────────────

/**
 * The debrid account.
 *
 * Two switches, deliberately: connecting proves the token works, and turning
 * it on is what lets VoltGet spend the account. Connecting alone changes
 * nothing about how anything downloads, which means trying a token is safe.
 *
 * The token is write-only. It goes to the Core, which checks it with the
 * service and seals it with Windows' own secret store; there is no command
 * that reads one back, and nothing here keeps a copy.
 */
export function IntegrationsPanel(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const toast = useToast()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [token, setToken] = useState('')
  const debrid = view.settings.debrid ?? null
  const account = debrid?.account ?? null

  const connect = async (): Promise<void> => {
    const ok = await run(() => debridApi.connect('real_debrid', token.trim()))
    if (ok) {
      setToken('')
      toast(t('options.debrid.saved'), 'ok')
    }
  }

  const verify = async (): Promise<void> => {
    if (await run(() => debridApi.verify())) toast(t('options.debrid.verified'), 'ok')
  }

  const disconnect = async (): Promise<void> => {
    const i = await ask({
      title: t('options.debrid.disconnect'),
      body: t('options.debrid.disconnectBody'),
      tone: 'warn',
      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('options.debrid.disconnect'), kind: 'danger' }],
      cancelIndex: 0
    })
    if (i !== 1) return
    if (await run(() => debridApi.disconnect())) toast(t('options.debrid.removed'), 'ok')
  }

  return (
    <Section title={t('options.debrid.title')} help={t('options.debrid.help')}>
      <Field label={t('options.debrid.service')}>
        <span className="field-value">{t('options.debrid.realDebrid')}</span>
      </Field>
      <Field label={t('props.status')}>
        {debrid?.connected && debrid.attention ? (
          // The provider refused the account while it was in use: say what
          // to do, next to the buttons that do it.
          <span className="field-value warn-text" role="status">
            {t(debrid.attention === 'token_rejected' ? 'options.debrid.attention.tokenRejected' : 'options.debrid.attention.notPermitted')}
          </span>
        ) : (
          <span className={'field-value ' + (debrid?.connected ? 'ok-text' : 'muted')}>
            {t(debrid?.connected ? 'options.debrid.connected' : 'options.debrid.notConnected')}
          </span>
        )}
      </Field>
      {debrid?.connected ? (
        <>
          {account && (
            <>
              {account.username && (
                <Field label={t('options.debrid.account')}>
                  <span className="field-value" dir="ltr">{account.username}</span>
                </Field>
              )}
              <Field label={t('options.debrid.plan')}>
                <span className="field-value">{t(`options.debrid.plan.${account.kind}`)}</span>
              </Field>
              {account.expires_unix ? (
                <Field label={t('options.debrid.expires')}>
                  <span className="field-value">{dateTime(account.expires_unix * 1000, locale)}</span>
                </Field>
              ) : null}
            </>
          )}
          <Field label={t('options.debrid.sites')} help={t('options.debrid.sitesHelp')}>
            <span className="field-value num" dir="ltr">
              {debrid.host_count ? debrid.host_count.toLocaleString(locale) : t('options.debrid.sitesUnknown')}
            </span>
          </Field>
          <label className="check-row">
            <input type="checkbox" checked={debrid.enabled} disabled={busy} onChange={(e) => void run(() => debridApi.setEnabled(e.target.checked))} />
            <span>
              {t('options.debrid.use')}
              <small>{t('options.debrid.useHelp')}</small>
            </span>
          </label>
          <div className="section-actions">
            <button className="btn" disabled={busy} onClick={() => void verify()}>{t('options.debrid.verify')}</button>
            <button className="btn" disabled={busy} onClick={() => void disconnect()}>{t('options.debrid.disconnect')}</button>
          </div>
        </>
      ) : (
        <>
          <Field label={t('options.debrid.token')} help={t('options.debrid.tokenHelp')} htmlFor="db-token">
            <input
              id="db-token"
              className="input"
              dir="ltr"
              type="password"
              value={token}
              autoComplete="off"
              spellCheck={false}
              onChange={(e) => setToken(e.target.value)}
            />
          </Field>
          <div className="section-actions">
            <button className="btn btn-primary" disabled={busy || !token.trim()} onClick={() => void connect()}>
              {t('options.debrid.connect')}
            </button>
          </div>
        </>
      )}
    </Section>
  )
}

// ── General ────────────────────────────────────────────────────────────────

export function GeneralPanel(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  return (
    <>
      <Section title={t('options.general.language')} help={t('options.general.languageHelp')}>
        <Field label={t('options.general.language')} htmlFor="opt-lang">
          <select id="opt-lang" className="input" value={prefs.language ?? 'system'} onChange={(e) => setPref('language', e.target.value as LanguagePref)}>
            <option value="system">{t('options.general.systemLanguage')}</option>
            {SUPPORTED_LOCALES.map((l) => (
              <option key={l} value={l} lang={l}>{NATIVE_NAMES[l]}</option>
            ))}
          </select>
        </Field>
      </Section>
      <Section title={t('options.general.detail')} help={t('options.general.detailHelp')}>
        <fieldset className="radio-group">
          <legend className="sr-only">{t('options.general.detail')}</legend>
          {(['simple', 'advanced', 'expert'] as const).map((level) => (
            <label key={level} className="check-row level-row">
              <input type="radio" name="detail" checked={prefs.detailLevel === level} onChange={() => setPref('detailLevel', level)} />
              <span>
                <strong>{t(`level.${level}`)}</strong>
                <span className="muted"> — {t(`level.${level}.help`)}</span>
              </span>
            </label>
          ))}
        </fieldset>
      </Section>
      <Section title={t('options.general.appearance')} help={t('options.general.appearanceAlso')}>
        <Field label={t('menu.theme')} htmlFor="opt-theme">
          <select id="opt-theme" className="input" value={prefs.theme} onChange={(e) => setPref('theme', e.target.value as typeof prefs.theme)}>
            <option value="system">{t('theme.system')}</option>
            <option value="light">{t('theme.light')}</option>
            <option value="dark">{t('theme.dark')}</option>
          </select>
        </Field>
        <Field label={t('menu.density')} htmlFor="opt-density">
          <select id="opt-density" className="input" value={prefs.density} onChange={(e) => setPref('density', e.target.value as typeof prefs.density)}>
            <option value="normal">{t('menu.densityComfortable')}</option>
            <option value="compact">{t('menu.densityCompact')}</option>
          </select>
        </Field>
      </Section>
      <Section title={t('options.general.window')} help={t('options.general.windowHelp')}>
        <fieldset className="radio-group">
          <legend>{t('options.general.closeAction')}</legend>
          <label className="check-row">
            <input type="radio" name="close" checked={prefs.closeAction === 'tray'} onChange={() => setPref('closeAction', 'tray')} />
            <span>{t('options.general.closeToTray')}</span>
          </label>
          <label className="check-row">
            <input type="radio" name="close" checked={prefs.closeAction === 'exit'} onChange={() => setPref('closeAction', 'exit')} />
            <span>{t('options.general.closeExits')}</span>
          </label>
        </fieldset>
        <label className="check-row">
          <input type="checkbox" checked={prefs.minimizeToTray} onChange={(e) => setPref('minimizeToTray', e.target.checked)} />
          <span>
            {t('options.general.minimizeToTray')}
            <small>{t('options.general.minimizeToTrayHelp')}</small>
          </span>
        </label>
      </Section>
      <StartupSection />
      <UpdatesSection />
      <InterfaceSection />
      <RestorePrefs
        keys={[
          { key: 'theme', name: t('menu.theme') },
          { key: 'density', name: t('menu.density') },
          { key: 'detailLevel', name: t('options.general.detail') },
          { key: 'closeAction', name: t('options.general.closeAction') },
          { key: 'minimizeToTray', name: t('options.general.minimizeToTray') }
        ]}
      />
    </>
  )
}

/**
 * Watching the clipboard for links. One switch, and it is the whole feature:
 * turning it off unregisters the Windows listener rather than leaving it
 * running and quiet.
 */
export function ClipboardSection(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  return (
    <Section title={t('options.general.clipboard')}>
      <label className="check-row">
        <input type="checkbox" checked={prefs.clipboardMonitor} onChange={(e) => setPref('clipboardMonitor', e.target.checked)} />
        <span>
          {t('options.general.clipboardMonitor')}
          <small>{t('options.general.clipboardMonitorHelp')}</small>
        </span>
      </label>
      {prefs.clipboardMonitor && <ClipboardExclusions />}
    </Section>
  )
}

/**
 * Options › Browser & clipboard: what VoltGet takes from outside it — the
 * browsers' hand-offs, copied links, and the magnets and .torrent files
 * Windows gives it.
 */
export function BrowserPagePanel(): JSX.Element {
  return (
    <>
      <BrowserIntegrationPanel part="policy" />
      <ClipboardSection />
      <WindowsIntegrationSection />
    </>
  )
}

/**
 * Options › Privacy & security: scanning finished files, the logins VoltGet
 * keeps for sites, and when Windows' own sign-in may answer one.
 */
export function PrivacyPanel(): JSX.Element {
  const { prefs } = usePrefs()
  const advanced = shows(prefs.detailLevel, 'advanced')
  return (
    <>
      <SecuritySection />
      <MoreSettings shown={advanced}>
        <SiteLoginsSection />
        <WindowsSignInSection />
      </MoreSettings>
    </>
  )
}

// ── Downloads ──────────────────────────────────────────────────────────────

/** Seconds a completion window may stay, all within the shell's bounds. */
const COMPLETION_CLOSE_CHOICES = [3, 5, 10, 15, 30, 60].filter((n) => n >= COMPLETION_CLOSE_SECONDS.min && n <= COMPLETION_CLOSE_SECONDS.max)

/** Downloads at once across every queue: a few steps, up to the Core's ceiling. */
const GLOBAL_MAX_CHOICES = [1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 32, MAX_ACTIVE_DOWNLOADS]

export function DownloadsPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const { prefs, setPref } = usePrefs()
  const [busy, run] = useRun()
  const field = useFieldRun()
  // The typed folder survives snapshots from running downloads (GUI-074).
  const saved = view.settings.download_dir ?? ''
  const [dir, setDir, dirDirty, resetDir] = useSavedDraft(saved)
  useOptionsDraft(dirDirty)
  // A folder the Core refuses is said at the field, which shows the stored
  // folder again (GUI-080).
  const commitDir = (v: string): void =>
    void field.run(() => powerApi.setDownloadDir(v.trim() || null)).then((ok) => {
      if (!ok) resetDir()
    })
  return (
    <>
      <Section title={t('options.downloads.folder')} help={t('options.downloads.folderHelp')}>
        <Field label={t('options.downloads.folder')} help={t('options.downloads.folderChange')} error={field.error} htmlFor="opt-dir">
          <div className="input-row">
            <input
              id="opt-dir"
              className="input"
              dir="ltr"
              value={dir}
              placeholder={view.defaultDir}
              onChange={(e) => {
                field.clear()
                setDir(e.target.value)
              }}
              onBlur={() => dir !== saved && commitDir(dir)}
            />
            <button className="btn" disabled={busy || field.busy} onClick={() => void chooseFolder(dir || view.defaultDir).then((p) => p && (setDir(p), commitDir(p)))}>
              <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('common.browse')}
            </button>
          </div>
        </Field>
        <label className="check-row">
          <input type="checkbox" checked={view.settings.category_folders} disabled={busy} onChange={(e) => void run(() => powerApi.setCategoryFolders(e.target.checked))} />
          <span>
            {t('options.downloads.categoryFolders')}
            <small>{view.settings.category_folders ? t('options.downloads.categoryFoldersOn') : t('options.downloads.categoryFoldersOff')}</small>
          </span>
        </label>
        <p className="opt-help">{t('options.downloads.duplicatesHelp')}</p>
      </Section>
      <Section title={t('options.downloads.power')}>
        <label className="check-row">
          <input type="checkbox" checked={prefs.keepAwake} onChange={(e) => setPref('keepAwake', e.target.checked)} />
          <span>
            {t('options.downloads.keepAwake')}
            <small>{t('options.downloads.keepAwakeHelp')}</small>
          </span>
        </label>
        <label className="check-row">
          <input type="checkbox" checked={prefs.wakeForSchedule} onChange={(e) => setPref('wakeForSchedule', e.target.checked)} />
          <span>
            {t('options.downloads.wakeForSchedule')}
            <small>{t('options.downloads.wakeHelp')}</small>
          </span>
        </label>
      </Section>
      <Section title={t('options.downloads.windows')}>
        <label className="check-row">
          <input type="checkbox" checked={prefs.showProgressWindow} onChange={(e) => setPref('showProgressWindow', e.target.checked)} />
          <span>
            {t('options.downloads.showProgress')}
            <small>{t('options.downloads.showProgressHelp')}</small>
          </span>
        </label>
        <label className="check-row">
          <input type="checkbox" checked={prefs.showCompletionWindow} onChange={(e) => setPref('showCompletionWindow', e.target.checked)} />
          <span>
            {t('options.downloads.showCompletion')}
            <small>{t('options.downloads.showCompletionHelp')}</small>
          </span>
        </label>
        <fieldset className="radio-group indent" disabled={!prefs.showCompletionWindow}>
          <legend>{t('options.downloads.completionClose')}</legend>
          <p className="opt-help">{t('options.downloads.completionCloseHelp')}</p>
          <label className="check-row">
            <input type="radio" name="completion-close" checked={prefs.completionClose === 'stay'} onChange={() => setPref('completionClose', 'stay')} />
            <span>{t('options.downloads.completionStay')}</span>
          </label>
          <label className="check-row">
            <input type="radio" name="completion-close" checked={prefs.completionClose === 'auto'} onChange={() => setPref('completionClose', 'auto')} />
            <span className="inline-control">
              {t('options.downloads.completionAutoBefore')}
              <select
                className="input narrow"
                aria-label={t('options.downloads.completionSeconds')}
                value={prefs.completionCloseSeconds}
                disabled={prefs.completionClose !== 'auto'}
                onChange={(e) => setPref('completionCloseSeconds', Number(e.target.value))}
              >
                {COMPLETION_CLOSE_CHOICES.map((n) => (
                  <option key={n} value={n}>{n}</option>
                ))}
              </select>
              {t('options.downloads.completionAutoAfter')}
            </span>
          </label>
        </fieldset>
        <label className="check-row">
          <input type="checkbox" checked={prefs.soundOnDone} onChange={(e) => setPref('soundOnDone', e.target.checked)} />
          <span>
            {t('options.general.sound')}
            <small>{t('options.general.soundHelp')}</small>
          </span>
        </label>
      </Section>
      <RestorePrefs
        keys={[
          { key: 'keepAwake', name: t('options.downloads.keepAwake') },
          { key: 'wakeForSchedule', name: t('options.downloads.wakeForSchedule') },
          { key: 'showProgressWindow', name: t('options.downloads.showProgress') },
          { key: 'showCompletionWindow', name: t('options.downloads.showCompletion') },
          { key: 'completionClose', name: t('options.downloads.completionClose') },
          { key: 'completionCloseSeconds', name: t('options.downloads.completionSeconds') },
          { key: 'soundOnDone', name: t('options.general.sound') }
        ]}
      />
    </>
  )
}

/**
 * How many downloads run at once: one place for both numbers, said together
 * so the user sees which applies (GUI-083). The overall maximum caps every
 * queue; the Main queue's own maximum is one of them. Other queues keep
 * theirs in the Queue Manager.
 */
function DownloadsAtOnceSection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const main = view.queues.find((q) => q.id === MAIN_QUEUE)
  // Absent from an older Core: its default.
  const globalMax = view.settings.max_active_downloads === undefined ? DEFAULT_MAX_ACTIVE_DOWNLOADS : view.settings.max_active_downloads
  return (
    <Section title={t('options.atOnce.title')} help={t('options.downloads.globalMaxHelp')}>
      <Field label={t('options.downloads.globalMax')} htmlFor="opt-global-max">
        <select
          id="opt-global-max"
          className="input narrow"
          value={globalMax === null ? 'none' : String(globalMax)}
          disabled={busy}
          onChange={(e) => void run(() => powerApi.setMaxActiveDownloads(e.target.value === 'none' ? null : Number(e.target.value)))}
        >
          {GLOBAL_MAX_CHOICES.map((n) => (
            <option key={n} value={n}>{n}</option>
          ))}
          {!GLOBAL_MAX_CHOICES.includes(globalMax ?? 0) && globalMax !== null && <option value={globalMax}>{globalMax}</option>}
          <option value="none">{t('options.downloads.noGlobalMax')}</option>
        </select>
      </Field>
      {main && (
        <Field label={t('options.downloads.simultaneous')} help={t('options.downloads.simultaneousHelp')} htmlFor="opt-max">
          <select id="opt-max" className="input narrow" value={main.max_active} disabled={busy} onChange={(e) => void run(() => powerApi.setQueueMaxActive(MAIN_QUEUE, Number(e.target.value)))}>
            {Array.from({ length: MAX_ACTIVE_LIMIT }, (_, i) => i + 1).map((n) => (
              <option key={n} value={n}>{n}</option>
            ))}
          </select>
        </Field>
      )}
      {main && (
        <p className="opt-help" role="note">
          {globalMax === null
            ? t('options.atOnce.nowNoCap', { main: main.max_active })
            : t('options.atOnce.now', { all: globalMax, main: Math.min(main.max_active, globalMax) })}{' '}
          <button className="link-button small" onClick={() => void openTool('queues', t).catch(() => undefined)}>
            {t('options.atOnce.queues')}
          </button>
        </p>
      )}
    </Section>
  )
}

/**
 * Scanning finished downloads for malware. One switch, a subordinate one,
 * and which scanner that means — or plainly that there is none, rather than
 * a switch that looks like protection when nothing is behind it. VoltGet is
 * not an antivirus, and this is not a dashboard.
 */
/**
 * Options › Torrents: the settings every torrent shares, in one place —
 * what a finished torrent does and the port it listens on; connections,
 * upload slots, encryption and the IP filter; the alternative speed; and a
 * category's own torrent rules. One torrent's settings are its Properties.
 */
export function TorrentsPanel(): JSX.Element {
  return (
    <>
      <SeedingSection />
      <TorrentNetworkSection />
      <AltSpeedSection />
      <CategoryTorrentRules />
    </>
  )
}

/** Exit codes typed as a list: "0" or "1, 2, 50". `null` when one is not a number. */
function codes(text: string): number[] | null {
  const parts = text.split(/[\s,;]+/).filter(Boolean)
  const out = parts.map((p) => Number(p))
  return out.every((n) => Number.isInteger(n)) ? out : null
}

/**
 * Another antivirus program's command-line scanner instead of Windows
 * Security (ENG-077): run directly, never through a shell, with the file in
 * place of `{path}`; its exit codes say clean or threat, and any other code
 * is a failed scan, never "clean". The Core checks it before it is used.
 */
function CustomScannerForm({ current }: { current: CustomScannerConfig | null | undefined }): JSX.Element {
  const { t } = useI18n()
  const toast = useToast()
  const [open, setOpen] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [name, setName] = useState(current?.name ?? '')
  const [exe, setExe] = useState(current?.exe ?? '')
  const [args, setArgs] = useState((current?.args ?? ['{path}']).join('\n'))
  const [clean, setClean] = useState((current?.clean_codes ?? [0]).join(', '))
  const [threat, setThreat] = useState((current?.threat_codes ?? [1]).join(', '))
  const [timeout, setTimeout_] = useState(current?.timeout_secs ? String(current.timeout_secs) : '')
  const cleanCodes = codes(clean)
  const threatCodes = codes(threat)
  const ready = name.trim() && exe.trim() && args.includes('{path}') && cleanCodes?.length && threatCodes?.length && (!timeout || Number.isInteger(Number(timeout)))
  const apply = async (custom: CustomScannerConfig | null): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      await scanApi.setEngine(custom)
      toast(custom ? t('options.scan.custom.saved', { name: custom.name }) : t('options.scan.custom.removed'), 'ok')
      if (!custom) setOpen(false)
    } catch (e) {
      setError(commandError(e, t).text)
    } finally {
      setBusy(false)
    }
  }
  return (
    <details className="cloud-details" open={open || !!current} onToggle={(e) => setOpen((e.target as HTMLDetailsElement).open)}>
      <summary>{t('options.scan.custom.title')}</summary>
      <p className="opt-help">{t('options.scan.custom.help')}</p>
      <Field label={t('options.scan.custom.name')} htmlFor="sc-name">
        <input id="sc-name" className="input" maxLength={60} value={name} onChange={(e) => setName(e.target.value)} />
      </Field>
      <Field label={t('options.scan.custom.exe')} htmlFor="sc-exe">
        <input id="sc-exe" className="input" dir="ltr" placeholder={'C:\\Program Files\\…\\scanner.exe'} value={exe} onChange={(e) => setExe(e.target.value)} />
      </Field>
      <Field label={t('options.scan.custom.args')} htmlFor="sc-args">
        <textarea id="sc-args" className="input" dir="ltr" rows={3} value={args} onChange={(e) => setArgs(e.target.value)} />
      </Field>
      <div className="field-pair">
        <Field label={t('options.scan.custom.clean')} htmlFor="sc-clean">
          <input id="sc-clean" className="input narrow" dir="ltr" aria-invalid={!cleanCodes || undefined} value={clean} onChange={(e) => setClean(e.target.value)} />
        </Field>
        <Field label={t('options.scan.custom.threat')} htmlFor="sc-threat">
          <input id="sc-threat" className="input narrow" dir="ltr" aria-invalid={!threatCodes || undefined} value={threat} onChange={(e) => setThreat(e.target.value)} />
        </Field>
        <Field label={t('options.scan.custom.timeout')} htmlFor="sc-timeout">
          <input id="sc-timeout" className="input narrow" type="number" min={10} value={timeout} onChange={(e) => setTimeout_(e.target.value)} />
        </Field>
      </div>
      {error && (
        <p className="field-error" role="alert">
          {error}
        </p>
      )}
      <div className="section-actions start">
        <button
          className="btn btn-primary"
          disabled={busy || !ready}
          onClick={() =>
            void apply({
              name: name.trim(),
              exe: exe.trim(),
              args: args.split('\n').map((a) => a.trim()).filter(Boolean),
              clean_codes: cleanCodes ?? [],
              threat_codes: threatCodes ?? [],
              timeout_secs: timeout ? Number(timeout) : null
            })
          }
        >
          {t('options.scan.custom.save')}
        </button>
        {current && (
          <button className="btn" disabled={busy} onClick={() => void apply(null)}>
            {t('options.scan.custom.remove')}
          </button>
        )}
      </div>
    </details>
  )
}

/** Sites whose browser downloads start without asking (GUI-019), each revocable. */
function QuickSites(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  const sites = prefs.quickDownloadSites ?? []
  return (
    <Section title={t('quick.title')} help={t('quick.help')}>
      {sites.length === 0 ? (
        <p className="muted">{t('quick.empty')}</p>
      ) : (
        <div className="list-table" role="table" aria-label={t('quick.title')}>
          {sites.map((h) => (
            <div key={h} className="lt-row" role="row">
              <span role="cell" className="lt-name mono" dir="ltr">
                {h}
              </span>
              <span role="cell" className="lt-actions">
                <button className="btn btn-sm" aria-label={`${t('browser.forget')}: ${h}`} onClick={() => setPref('quickDownloadSites', sites.filter((x) => x !== h))}>
                  {t('browser.forget')}
                </button>
              </span>
            </div>
          ))}
        </div>
      )}
    </Section>
  )
}

function SecuritySection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  // Two quick changes both stay (GUI-076).
  const [scan, save] = useStructSetting<CoreScanSettings>(view.settings.scan ?? { enabled: false, scan_extracted: true }, scanApi.setSettings, run)
  return (
    <Section title={t('options.scan.title')}>
      <label className="check-row">
        <input type="checkbox" checked={scan.enabled} disabled={busy} onChange={(e) => save({ enabled: e.target.checked })} />
        <span>
          {t('options.scan.enabled')}
          <small>{t('options.scan.enabledHelp')}</small>
        </span>
      </label>
      <label className="check-row indent">
        <input type="checkbox" checked={scan.scan_extracted} disabled={busy || !scan.enabled} onChange={(e) => save({ scan_extracted: e.target.checked })} />
        <span>
          {t('options.scan.extracted')}
          <small>{t('options.scan.extractedHelp')}</small>
        </span>
      </label>
      <p className={'small scan-scanner' + (scan.scanner_available ? '' : ' warn')} data-available={scan.scanner_available ? 'true' : 'false'}>
        {scan.scanner_available && scan.scanner_name
          ? t('options.scan.scanner', { name: scan.scanner_name })
          : t('options.scan.none')}
      </p>
      <CustomScannerForm current={view.settings.scan?.custom_scanner} />
    </Section>
  )
}

// ── Connections ────────────────────────────────────────────────────────────

export function ConnectionsPanel(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const { prefs } = usePrefs()
  const [busy, run] = useRun()
  const s = view.settings
  const advanced = shows(prefs.detailLevel, 'advanced')
  const limit = s.global_limit_bps
  const start = splitLimit(limit, locale)
  const [custom, setCustom] = useState(start.text)
  const [customUnit, setCustomUnit] = useState<LimitUnit>(start.unit)
  const customParsed = parseLimit(custom, customUnit, locale)
  const preset = limit === null ? 'unlimited' : SPEED_PRESETS.includes(limit) ? String(limit) : 'custom'
  const [mode, setMode] = useState(preset)
  useEffect(() => setMode(preset), [preset])
  const upload = s.global_upload_limit_bps ?? null
  const uploadPreset = upload === null ? 'unlimited' : String(upload)
  const single = s.acceleration !== 'automatic'
  const proxied = !!s.proxy

  return (
    <>
      <Section title={t('options.connections.speed')} help={t('options.connections.speedHelp')}>
        <Field label={t('options.connections.speedLimit')} help={t('options.connections.speedAlso')} htmlFor="opt-limit">
          <div className="input-row">
            <select
              id="opt-limit"
              className="input"
              value={mode}
              disabled={busy}
              onChange={(e) => {
                const v = e.target.value
                setMode(v)
                if (v === 'unlimited') void run(() => core.setGlobalLimit(null))
                else if (v !== 'custom') void run(() => core.setGlobalLimit(Number(v)))
              }}
            >
              <option value="unlimited">{t('speed.unlimited')}</option>
              {SPEED_PRESETS.map((n) => (
                <option key={n} value={String(n)}>{limitSpeed(n, locale)}</option>
              ))}
              <option value="custom">{t('speed.customValue')}</option>
            </select>
            {mode === 'custom' && (
              <>
                <input
                  className="input narrow"
                  inputMode="decimal"
                  dir="ltr"
                  aria-label={t('options.connections.customLimit')}
                  value={custom}
                  aria-invalid={custom && !customParsed.ok ? true : undefined}
                  aria-describedby={custom && !customParsed.ok ? 'opt-limit-bad' : undefined}
                  onChange={(e) => setCustom(e.target.value)}
                />
                <select className="input" aria-label={t('speed.customUnit')} value={customUnit} onChange={(e) => setCustomUnit(e.target.value as LimitUnit)}>
                  <option value="KB">KB/s</option>
                  <option value="MB">MB/s</option>
                </select>
                <button className="btn" disabled={busy || !customParsed.ok} onClick={() => customParsed.ok && void run(() => core.setGlobalLimit(customParsed.bps))}>
                  {t('common.apply')}
                </button>
              </>
            )}
          </div>
          {mode === 'custom' && custom && !customParsed.ok && (
            <span id="opt-limit-bad" className="field-error" role="alert">
              {t('options.connections.badLimit')}
            </span>
          )}
        </Field>
        <Field label={t('options.connections.uploadLimit')} help={t('options.connections.uploadHelp')} htmlFor="opt-upload">
          <select
            id="opt-upload"
            className="input"
            value={uploadPreset}
            disabled={busy}
            onChange={(e) => {
              const v = e.target.value
              void run(() => core.setGlobalUploadLimit(v === 'unlimited' ? null : Number(v)))
            }}
          >
            <option value="unlimited">{t('speed.unlimited')}</option>
            {upload !== null && !SPEED_PRESETS.includes(upload) && <option value={uploadPreset}>{limitSpeed(upload, locale)}</option>}
            {SPEED_PRESETS.map((n) => (
              <option key={n} value={String(n)}>{limitSpeed(n, locale)}</option>
            ))}
          </select>
        </Field>
      </Section>

      <DownloadsAtOnceSection />

      <Section title={t('options.connections.acceleration')} help={single ? t('options.connections.singleHelp') : t('options.connections.accelerationHelp')}>
        <fieldset className="radio-group">
          <legend className="sr-only">{t('options.connections.acceleration')}</legend>
          {(['automatic', 'single_connection'] as Acceleration[]).map((a) => (
            <label key={a} className="check-row">
              <input type="radio" name="accel" checked={s.acceleration === a} disabled={busy} onChange={() => void run(() => powerApi.setAcceleration(a))} />
              <span>{a === 'automatic' ? t('options.connections.automatic') : t('options.connections.single')}</span>
            </label>
          ))}
        </fieldset>
        <MoreSettings shown={advanced}>
          {/* Shown in single-connection mode too, disabled with the reason,
              rather than gone without a word (GUI-084). */}
          <Field label={t('options.connections.maxConnections')} help={single ? t('options.connections.unusedSingle') : t('options.connections.maxConnectionsHelp')} htmlFor="opt-ceiling">
            <select
              id="opt-ceiling"
              className="input narrow"
              value={s.max_connections_per_download ?? 0}
              disabled={busy || single}
              onChange={(e) => {
                const n = Number(e.target.value)
                void run(() => powerApi.setConnectionCeiling(n === 0 ? null : n))
              }}
            >
              <option value={0}>{t('options.connections.automatic')}</option>
              {[2, 4, 8, 16, 32, MAX_CONNECTIONS_PER_DOWNLOAD].map((n) => (
                <option key={n} value={n}>{n}</option>
              ))}
            </select>
          </Field>
          <ServerLimitsField />
          <label className="check-row">
            <input type="checkbox" checked={s.http3 ?? false} disabled={busy} aria-describedby="opt-http3-help" onChange={(e) => void run(() => powerApi.setHttp3(e.target.checked))} />
            <span>{t('options.connections.http3')}</span>
          </label>
          <p id="opt-http3-help" className="field-help">
            {t('options.connections.http3Help')}
            {proxied && (s.http3 ?? false) && <span className="warn-text"> {t('options.connections.http3Proxied')}</span>}
          </p>
        </MoreSettings>
      </Section>

      <MoreSettings shown={advanced}>
        {!single && <VoltBoostMemorySection />}
        <RetrySection />
      </MoreSettings>
      <RestoreConnections />
    </>
  )
}

/**
 * Lines of "site connections" (`example.com 2`), as the field holds them, read
 * into limits for the Core to check. A line without a trailing number is
 * sent with none (0), so the Core says what is wrong with it.
 */
export function parseServerLimits(text: string): ServerLimit[] {
  return text
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean)
    .map((line) => {
      const m = /^(.*?)[\s=]+(\d+)$/.exec(line)
      return m ? { site: m[1].trim(), max_connections: Number(m[2]) } : { site: line, max_connections: 0 }
    })
}

function formatServerLimits(limits: ServerLimit[]): string {
  return limits.map((l) => `${l.site} ${l.max_connections}`).join('\n')
}

/** A site as the Core keeps it (`hosts::kept_site`): folded, without `*.` or outer dots. */
function keptSite(site: string): string {
  return site.trim().toLowerCase().replace(/^(\*\.)+/, '').replace(/^\.+/, '').replace(/\.+$/, '')
}

/**
 * A site's own connection cap (IDM-REA feature 5; IDM's "max. connections
 * number for a server"): for a site that slows down or blocks downloads that
 * open more. Kept like the Windows sign-in sites: one line each, saved
 * together, and the Core's answer shown under the field.
 */
function ServerLimitsField(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const field = useFieldRun()
  const saved = formatServerLimits(view.settings.server_limits ?? [])
  const [text, setText, , reset] = useSavedDraft(saved)
  const listed = parseServerLimits(text)
  const changed = formatServerLimits(listed.map((l) => ({ ...l, site: keptSite(l.site) }))) !== saved
  useOptionsDraft(changed)
  const save = async (): Promise<void> => {
    if (!(await field.run(() => powerApi.setServerLimits(listed)))) reset()
  }
  return (
    <>
      <Field label={t('options.connections.serverLimits')} help={t('options.connections.serverLimitsHelp')} error={field.error} htmlFor="opt-server-limits">
        <textarea
          id="opt-server-limits"
          className="input"
          dir="ltr"
          rows={3}
          spellCheck={false}
          placeholder="example.com 2"
          value={text}
          onChange={(e) => (field.clear(), setText(e.target.value))}
        />
      </Field>
      <div className="section-actions start">
        <button className="btn" disabled={field.busy || !changed} onClick={() => void save()}>
          {t('options.connections.serverLimitsSave')}
        </button>
        <DirtyNote dirty={changed} />
      </div>
    </>
  )
}

/**
 * Restore defaults for Speed & connections and Networks (GUI-088):
 * automatic acceleration and ceiling, HTTP/3 off, every adapter, metered
 * networks asked about, no speed limits, retries as shipped. The changes are
 * listed first; nothing else is touched.
 */
function RestoreConnections(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const toast = useToast()
  const [busy, run] = useRun()
  const s = view.settings
  const retry: RetryPolicy = s.retry ?? DEFAULT_RETRY
  const defaults = s.default_interfaces ?? { allowed: [], exclude_metered: false }
  const work: { name: string; apply: () => Promise<unknown> }[] = []
  if (s.global_limit_bps !== null) work.push({ name: t('options.connections.speedLimit'), apply: () => core.setGlobalLimit(null) })
  if ((s.global_upload_limit_bps ?? null) !== null) work.push({ name: t('options.connections.uploadLimit'), apply: () => core.setGlobalUploadLimit(null) })
  if (s.acceleration !== 'automatic') work.push({ name: t('options.connections.acceleration'), apply: () => powerApi.setAcceleration('automatic') })
  if ((s.max_connections_per_download ?? null) !== null) work.push({ name: t('options.connections.maxConnections'), apply: () => powerApi.setConnectionCeiling(null) })
  if ((s.server_limits ?? []).length > 0) work.push({ name: t('options.connections.serverLimits'), apply: () => powerApi.setServerLimits([]) })
  if (s.http3 ?? false) work.push({ name: t('options.connections.http3'), apply: () => powerApi.setHttp3(false) })
  if ((defaults.excluded ?? []).length > 0 || (defaults.pinned ?? null) !== null)
    work.push({ name: t('options.connections.networks'), apply: () => core.setInterfacePolicy({ ...defaults, excluded: [], pinned: null }) })
  if (s.metered_networks !== 'ask') work.push({ name: t('options.connections.meteredPolicy'), apply: () => powerApi.setMeteredNetworks('ask') })
  if (JSON.stringify(retry) !== JSON.stringify(DEFAULT_RETRY)) work.push({ name: t('options.connections.retry'), apply: () => core.setRetryPolicy(DEFAULT_RETRY) })
  const restore = async (): Promise<void> => {
    const i = await ask({
      title: t('options.restoreTitle'),
      body: t('options.restoreBody', { list: work.map((w) => w.name).join(', ') }),
      tone: 'warn',
      buttons: [
        { label: t('common.cancel'), kind: 'secondary' },
        { label: t('options.restore'), kind: 'primary' }
      ],
      cancelIndex: 0
    })
    if (i !== 1) return
    if (await run(async () => {
      for (const w of work) await w.apply()
    }))
      toast(t('options.restored'), 'ok')
  }
  return (
    <div className="section-actions start restore-defaults">
      <button className="btn btn-sm btn-ghost" disabled={busy || work.length === 0} title={work.length === 0 ? t('options.atDefaults') : undefined} onClick={() => void restore()}>
        {t('options.restore')}
      </button>
    </div>
  )
}

/** Retries as VoltGet ships them. */
const DEFAULT_RETRY: RetryPolicy = { enabled: true, max_attempts: 10, indefinite: false }

/**
 * Options › Networks: which adapters downloads may use, and metered
 * networks. Shown in single-connection mode too, disabled with the reason
 * (GUI-084). The last adapter in use cannot be unticked: that would leave
 * nothing to download over (GUI-081).
 */
export function NetworksPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const s = view.settings
  const single = s.acceleration !== 'automatic'
  // Connected Wi-Fi and Ethernet adapters, each one; any other adapter only
  // while a saved "never use" names it, so a choice in force stays in view.
  const neverIds = s.default_interfaces?.excluded ?? []
  const networks = selectableAdapters(view.interfaces, (i) => i.usable && i.kind !== 'vpn' && neverIds.includes(i.id))
  const inUse = networks.filter((i) => !neverIds.includes(i.id))
  // Connected VPNs, apart: never bonded by default, so never the last adapter in use.
  const vpns = vpnAdapters(view.interfaces, networks)
  const defaults = s.default_interfaces ?? { allowed: [], exclude_metered: false }
  const row = (i: CoreInterface, last: boolean, describedBy?: string): JSX.Element => {
    const never = (defaults.excluded ?? []).includes(i.id)
    return (
      <li key={i.id}>
        <label className="check-row">
          <input
            type="checkbox"
            checked={!never}
            disabled={busy || last}
            aria-label={t('options.connections.useAdapter', { name: i.name })}
            aria-describedby={describedBy}
            onChange={(e) => {
              const excluded = (defaults.excluded ?? []).filter((x) => x !== i.id)
              if (!e.target.checked) excluded.push(i.id)
              void run(() => core.setInterfacePolicy({ ...defaults, excluded, pinned: null }))
            }}
          />
          <bdi>{i.name}</bdi>
          {!isSelectableAdapter(i) && i.kind !== 'vpn' && <span className="muted"> · {t(adapterKindKey(i))}</span>}
          <span className="muted"> · {i.metered === 'likely_metered' ? t('options.connections.metered') : t('options.connections.unmetered')}</span>
        </label>
      </li>
    )
  }
  return (
    <Section title={t('options.connections.networks')} help={t('options.connections.networksHelp')}>
      {single && (
        <p className="notice warn" role="note">
          {t('options.connections.networksSingle')}
        </p>
      )}
      {/* The list's help is the list's description (GUI-093). */}
      <fieldset className="plain" disabled={single} aria-describedby="opt-adapters-help">
        <legend className="sr-only">{t('options.connections.networks')}</legend>
        <ul className="plain-list">
          {networks.length === 0 && <li className="muted">{t('options.connections.noNetworks')}</li>}
          {networks.map((i) => {
            const last = !(defaults.excluded ?? []).includes(i.id) && inUse.length === 1
            return row(i, last, last ? 'opt-last-adapter' : undefined)
          })}
        </ul>
        {/* VPNs under their own heading, the reason they are not bonded beside
            their boxes: ticked means a download may choose one, not that one is used. */}
        {vpns.length > 0 && (
          <div className="adapter-group" role="group" aria-labelledby="opt-vpn-head">
            <h4 id="opt-vpn-head" className="adapter-group-head">{t('netx.kind.vpn')}</h4>
            <p id="opt-vpn-note" className="field-help">{t('options.connections.notOffered')}</p>
            <ul className="plain-list">{vpns.map((i) => row(i, false, 'opt-vpn-note'))}</ul>
          </div>
        )}
        {inUse.length === 1 && (
          <p id="opt-last-adapter" className="field-help">
            {t('options.connections.lastAdapter')}
          </p>
        )}
        <p id="opt-adapters-help" className="field-help">{t('options.connections.neverHelp')}</p>
        <Field label={t('options.connections.meteredPolicy')} help={t('options.connections.meteredHelp')} htmlFor="opt-metered">
          <select id="opt-metered" className="input" value={s.metered_networks} disabled={busy || single} onChange={(e) => void run(() => powerApi.setMeteredNetworks(e.target.value as MeteredPolicy))}>
            <option value="ask">{t('options.connections.meteredAsk')}</option>
            <option value="never">{t('options.connections.meteredNever')}</option>
            <option value="always">{t('options.connections.meteredAlways')}</option>
          </select>
        </Field>
      </fieldset>
    </Section>
  )
}

/**
 * What Volt Boost has learned about where to start, as a count only: the Core
 * never says which sites, because it does not keep their names.
 */
function VoltBoostMemorySection(): JSX.Element {
  const { t } = useI18n()
  const toast = useToast()
  const [busy, run] = useRun()
  const [count, setCount] = useState<number | null>(null)
  const reload = useCallback(async () => {
    try {
      setCount((await powerApi.voltBoostMemory()).remembered)
    } catch {
      setCount(null)
    }
  }, [])
  useEffect(() => {
    void reload()
  }, [reload])
  const forget = async (): Promise<void> => {
    if (await run(() => powerApi.forgetVoltBoostMemory())) {
      toast(t('options.connections.forgotten'), 'ok')
      await reload()
    }
  }
  return (
    <Section title={t('options.connections.memory')} help={t('options.connections.memoryHelp')}>
      <p>{t('options.connections.memoryCount', { count: count ?? 0 })}</p>
      <div className="section-actions">
        <button className="btn" disabled={busy || !count} onClick={() => void forget()}>
          {t('options.connections.forget')}
        </button>
      </div>
    </Section>
  )
}

/**
 * Logins for sites that ask for one (Basic or Digest). The password is sent
 * to the Core once, sealed there, and never shown again; VoltGet answers
 * only that site's own challenge with it.
 */
function SiteLoginsSection(): JSX.Element {
  const { t } = useI18n()
  const [busy, run] = useRun()
  const field = useFieldRun()
  const [logins, setLogins] = useState<SiteLogin[]>([])
  const [site, setSite] = useState('')
  const [user, setUser] = useState('')
  const [pass, setPass] = useState('')
  // Anything typed is a draft the window guards (GUI-073).
  const dirty = !!(site.trim() || user.trim() || pass)
  useOptionsDraft(dirty)
  const reload = useCallback(() => void core.siteLogins().then((l) => setLogins(l ?? [])).catch(() => undefined), [])
  useEffect(reload, [reload])
  const save = async (): Promise<void> => {
    const ok = await field.run(() => core.setSiteLogin(site.trim(), user.trim(), pass))
    if (ok) {
      setSite('')
      setUser('')
      setPass('')
      reload()
    }
  }
  const why = !site.trim() ? t('options.connections.loginNeedSite') : !user.trim() ? t('options.connections.loginNeedUser') : null
  return (
    <Section title={t('options.connections.logins')} help={t('options.connections.loginsHelp')}>
      {logins.length === 0 ? (
        <p className="muted">{t('options.connections.loginsEmpty')}</p>
      ) : (
        <ul className="plain-list">
          {logins.map((l) => (
            <li key={l.origin} className="input-row">
              <bdi dir="ltr">{l.origin}</bdi>
              <span className="muted"> · {l.username}</span>
              <button className="btn" disabled={busy} onClick={() => void run(() => core.removeSiteLogin(l.origin)).then(reload)}>
                {t('options.connections.loginRemove')}
              </button>
            </li>
          ))}
        </ul>
      )}
      <Field label={t('options.connections.loginSite')} error={field.error} htmlFor="opt-login-site">
        <input id="opt-login-site" className="input" dir="ltr" placeholder="https://" value={site} onChange={(e) => (field.clear(), setSite(e.target.value))} />
      </Field>
      <Field label={t('options.connections.loginUser')} htmlFor="opt-login-user">
        <input id="opt-login-user" className="input" dir="ltr" autoComplete="off" value={user} onChange={(e) => setUser(e.target.value)} />
      </Field>
      <Field label={t('options.connections.loginPassword')} htmlFor="opt-login-pass">
        <input id="opt-login-pass" className="input" type="password" dir="ltr" autoComplete="new-password" value={pass} onChange={(e) => setPass(e.target.value)} />
      </Field>
      <div className="section-actions start">
        <button className="btn primary" disabled={busy || field.busy || !!why} aria-describedby={why && dirty ? 'opt-login-why' : undefined} onClick={() => void save()}>
          {t('options.connections.loginSave')}
        </button>
        <DirtyNote dirty={dirty} />
      </div>
      <SaveHint id="opt-login-why" reason={dirty ? why : null} />
    </Section>
  )
}

/**
 * Windows sign-in (Negotiate, NTLM): when the Windows logon of the user
 * running VoltGet answers a site that asks for it. Intranet sites by
 * default, as Windows' own Intranet zone; other sites only when listed. A
 * saved site login answers its site's Windows sign-in regardless.
 */
function WindowsSignInSection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const field = useFieldRun()
  const [policy, change] = useStructSetting<WindowsSignIn>(view.settings.windows_sign_in ?? { intranet: true, sites: [] }, core.setWindowsSignIn, run)
  const [sites, setSites, , resetSites] = useSavedDraft(policy.sites.join('\n'))
  const listed = sites
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter(Boolean)
  const changed = listed.join('\n') !== policy.sites.join('\n')
  useOptionsDraft(changed)
  const saveSites = async (): Promise<void> => {
    if (!(await field.run(() => core.setWindowsSignIn({ ...policy, sites: listed })))) resetSites()
  }
  return (
    <Section title={t('options.connections.windowsSignIn')} help={t('options.connections.windowsSignInHelp')}>
      <label className="check-row">
        <input type="checkbox" checked={policy.intranet} disabled={busy} onChange={(e) => change({ intranet: e.target.checked })} />
        <span>{t('options.connections.windowsSignInIntranet')}</span>
      </label>
      <Field label={t('options.connections.windowsSignInSites')} help={t('options.connections.windowsSignInSitesHelp')} error={field.error} htmlFor="opt-winsign-sites">
        <textarea id="opt-winsign-sites" className="input" dir="ltr" rows={3} spellCheck={false} value={sites} onChange={(e) => (field.clear(), setSites(e.target.value))} />
      </Field>
      <div className="section-actions start">
        <button className="btn" disabled={busy || field.busy || !changed} onClick={() => void saveSites()}>
          {t('options.connections.windowsSignInSave')}
        </button>
        <DirtyNote dirty={changed} />
      </div>
    </Section>
  )
}

/** The attempts a failure that may pass gets, as the Core keeps them. */
const RETRY_ATTEMPTS = [3, 5, 10, 20, 50, 100]

/**
 * Retrying failures that may pass: a dropped connection, a timeout, a server
 * error, a rate limit. Never one the user has to fix, which the help says.
 */
function RetrySection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const [p, set] = useStructSetting<RetryPolicy>(view.settings.retry ?? DEFAULT_RETRY, core.setRetryPolicy, run)
  return (
    <Section title={t('options.connections.retry')} help={t('options.connections.retryHelp')}>
      <label className="check-row">
        <input type="checkbox" checked={p.enabled} disabled={busy} onChange={(e) => set({ enabled: e.target.checked })} />
        <span>{t('options.connections.retryEnabled')}</span>
      </label>
      <Field label={t('options.connections.retryAttempts')} help={t('options.connections.retryAttemptsHelp')} htmlFor="opt-retry-attempts">
        <select
          id="opt-retry-attempts"
          className="input"
          value={p.indefinite ? 'indefinite' : String(p.max_attempts)}
          disabled={busy || !p.enabled}
          onChange={(e) => (e.target.value === 'indefinite' ? set({ indefinite: true }) : set({ indefinite: false, max_attempts: Number(e.target.value) }))}
        >
          {(RETRY_ATTEMPTS.includes(p.max_attempts) ? RETRY_ATTEMPTS : [...RETRY_ATTEMPTS, p.max_attempts].sort((a, b) => a - b)).map((n) => (
            <option key={n} value={String(n)}>{t('options.connections.retryTimes', { count: n })}</option>
          ))}
          <option value="indefinite">{t('options.connections.retryIndefinite')}</option>
        </select>
      </Field>
    </Section>
  )
}

// ── Proxy ──────────────────────────────────────────────────────────────────

/** The proxy form as it is shown, from what is saved. */
interface ProxyForm {
  mode: 'none' | 'system' | 'manual'
  kind: ProxyKind
  host: string
  port: string
  user: string
  bypass: string
  windowsSignIn: boolean
  plainGet: boolean
}

/**
 * The form for the saved proxy. With none saved, the "Connect directly to"
 * list is the one the Core kept when the proxy was turned off (GUI-078), so
 * choosing a proxy again starts from it.
 */
const proxyForm = (saved: CoreProxy | null | undefined, kept: string[] = []): ProxyForm => ({
  mode: !saved ? 'none' : saved.kind === 'system' ? 'system' : 'manual',
  kind: saved && saved.kind !== 'system' ? saved.kind : 'http',
  host: saved?.host ?? '',
  port: String(saved?.port || 8080),
  user: saved?.username ?? '',
  bypass: (saved?.bypass ?? kept).join('\n'),
  windowsSignIn: saved?.windows_sign_in ?? false,
  plainGet: saved?.plain_http_via_get ?? false
})

/** Kinds a user may enter; `system` is its own choice above them. */
const PROXY_KINDS: { kind: ProxyKind; label: string }[] = [
  { kind: 'http', label: 'HTTP' },
  { kind: 'https', label: 'HTTPS' },
  { kind: 'socks5', label: 'SOCKS5' },
  { kind: 'socks4', label: 'SOCKS4a' }
]

/**
 * The password is write-only: the Core never returns it and the field starts
 * empty. What is typed lives in this component until it is submitted, and is
 * a draft the window guards (GUI-073).
 */
export function ProxyPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const toast = useToast()
  const [busy, run] = useRun()
  const field = useFieldRun()
  const saved = view.settings.proxy
  const kept = view.settings.proxy_bypass_kept ?? []
  const [form, setForm, formDirty] = useSavedDraft(proxyForm(saved, kept))
  const set = (change: Partial<ProxyForm>): void => {
    field.clear()
    setForm({ ...form, ...change })
  }
  const { mode, kind, host, port, user, bypass } = form
  const on = mode === 'manual'
  const httpKind = kind === 'http' || kind === 'https'
  const [password, setPassword] = useState('')
  // What a proxy saved now would have: its own list, or the one kept; and
  // what saving No proxy keeps (the saved list, not an unsaved edit).
  const keptOnNone = saved?.bypass ?? kept
  const savedBypass = keptOnNone.join('\n')
  const [testing, setTesting] = useState(false)
  const dirty = formDirty || password !== ''
  useOptionsDraft(dirty)
  const entries = bypass
    .split(/[\r\n;,]+/)
    .map((e) => e.trim())
    .filter(Boolean)

  // The proxy as the form holds it, as Save sends it (null: No proxy).
  const draft = (): ProxyInput | null =>
    mode === 'none'
      ? null
      : mode === 'system'
        ? { kind: 'system', host: '', port: 0, username: null, password: null }
        : // SOCKS4 has a user id and no password; the sign-in and plain-HTTP
          // choices exist for HTTP and HTTPS proxies only.
          {
            kind,
            host: host.trim(),
            port: Number(port),
            username: user.trim() || null,
            password: kind === 'socks4' ? null : password || null,
            ...(httpKind ? { windows_sign_in: form.windowsSignIn, plain_http_via_get: form.plainGet } : {})
          }

  const save = async (): Promise<void> => {
    const ok = await field.run(async () => {
      await powerApi.setProxy(draft())
      if (mode === 'none') return
      if (entries.join('\n') !== savedBypass) await powerApi.setProxyBypass(entries)
    })
    if (ok) {
      setPassword('')
      toast(mode === 'none' ? t('options.proxy.removed') : t('options.proxy.saved'), 'ok')
    }
  }

  // Fill the form from Windows' settings. Nothing is saved until Save.
  const importWindows = async (): Promise<void> => {
    let found: WindowsProxyImport | null = null
    const ok = await run(async () => {
      found = await powerApi.windowsProxy()
    })
    const w = found as WindowsProxyImport | null
    if (!ok || !w) return
    const next: Partial<ProxyForm> = w.bypass.length ? { bypass: w.bypass.join('\n') } : {}
    if (w.kind && w.kind !== 'system' && w.host && w.port) {
      set({ ...next, mode: 'manual', kind: w.kind, host: w.host, port: String(w.port) })
      toast(t('options.proxy.importedFixed'), 'ok')
    } else if (w.auto_detect || w.auto_config_url) {
      set({ ...next, mode: 'system' })
      toast(t('options.proxy.importedAuto'), 'ok')
    } else {
      if (next.bypass) set(next)
      toast(t('options.proxy.importedNone'), 'ok')
    }
  }

  // Tests what the form holds now, saved or not, the way a download would use
  // it (GUI-091). Nothing is saved: the form stays a draft until Save.
  const test = async (): Promise<void> => {
    setTesting(true)
    try {
      const r = await powerApi.testProxyDraft(draft(), mode === 'none' ? null : entries, null)
      if (!r.ok) toast(t('options.proxy.testFailed', { reason: r.message ?? '' }), 'warn')
      else if (r.via) toast(t('options.proxy.testOkVia', { via: r.via, ms: r.millis }), 'ok')
      else toast(t('options.proxy.testOkDirect', { ms: r.millis }), 'ok')
    } catch (e) {
      const { text, detail } = commandError(e, t)
      toast(text, 'warn', undefined, detail)
    } finally {
      setTesting(false)
    }
  }

  // The saved account, unchanged, with an empty password: the Core clears it.
  // (No password at all would keep it; that is what Save sends when the
  // field is left empty.)
  const clearPassword = async (): Promise<void> => {
    if (!saved) return
    const ok = await run(() =>
      powerApi.setProxy({
        kind: saved.kind,
        host: saved.host,
        port: saved.port,
        username: saved.username,
        password: '',
        ...(saved.kind === 'http' || saved.kind === 'https' ? { windows_sign_in: saved.windows_sign_in ?? false, plain_http_via_get: saved.plain_http_via_get ?? false } : {})
      })
    )
    if (ok) {
      setPassword('')
      toast(t('options.proxy.passwordRemoved'), 'ok')
    }
  }

  const why = on && !host.trim() ? t('options.proxy.needHost') : on && !port ? t('options.proxy.needPort') : null

  return (
    <Section title={t('options.proxy.title')} help={t('options.proxy.help')}>
      <fieldset className="radio-group">
        <legend className="sr-only">{t('options.proxy.title')}</legend>
        <label className="check-row">
          <input type="radio" name="proxy" checked={mode === 'none'} onChange={() => set({ mode: 'none' })} aria-describedby={mode === 'none' && keptOnNone.length ? 'proxy-none-bypass' : undefined} />
          <span>{t('options.proxy.none')}</span>
        </label>
        {/* No proxy keeps the "Connect directly to" list, unused, and a proxy
            chosen again takes it back (GUI-078): shown greyed, not lost. */}
        {mode === 'none' && keptOnNone.length > 0 && (
          <div id="proxy-none-bypass" className="field-help muted">
            <p>{t('options.proxy.noneKeepsBypass')}</p>
            <ul className="plain-list" dir="ltr">
              {keptOnNone.map((e) => (
                <li key={e}>{e}</li>
              ))}
            </ul>
          </div>
        )}
        <label className="check-row">
          <input type="radio" name="proxy" checked={mode === 'system'} onChange={() => set({ mode: 'system' })} />
          <span>{t('options.proxy.system')}</span>
        </label>
        <label className="check-row">
          <input type="radio" name="proxy" checked={on} onChange={() => set({ mode: 'manual' })} />
          <span>{t('options.proxy.use')}</span>
        </label>
      </fieldset>
      {mode === 'system' && <p className="field-help">{t('options.proxy.systemHelp')}</p>}
      {on && (
        <>
          <Field label={t('options.proxy.type')} help={kind === 'https' ? t('options.proxy.httpsHelp') : undefined} htmlFor="px-kind">
            <select id="px-kind" className="input narrow" value={kind} onChange={(e) => set({ kind: e.target.value as ProxyKind })}>
              {PROXY_KINDS.map((k) => (
                <option key={k.kind} value={k.kind}>{k.label}</option>
              ))}
            </select>
          </Field>
          <Field label={t('options.proxy.host')} error={field.error} htmlFor="px-host">
            <input id="px-host" className="input" dir="ltr" value={host} placeholder="proxy.example" onChange={(e) => set({ host: e.target.value })} />
          </Field>
          <Field label={t('options.proxy.port')} htmlFor="px-port">
            <input id="px-port" className="input narrow" dir="ltr" inputMode="numeric" value={port} onChange={(e) => set({ port: e.target.value.replace(/\D/g, '') })} />
          </Field>
          <Field label={t('options.proxy.user')} htmlFor="px-user">
            <input id="px-user" className="input" dir="ltr" value={user} autoComplete="off" onChange={(e) => set({ user: e.target.value })} />
          </Field>
          {kind === 'socks4' ? (
            <p className="field-help">{t('options.proxy.socks4User')}</p>
          ) : (
            <Field label={t('options.proxy.password')} help={saved?.has_password ? t('options.proxy.passwordSaved') : undefined} htmlFor="px-pass">
              <input
                id="px-pass"
                className="input"
                dir="ltr"
                type="password"
                value={password}
                autoComplete="new-password"
                placeholder={saved?.has_password ? '••••••••' : t('options.proxy.passwordNone')}
                onChange={(e) => setPassword(e.target.value)}
              />
            </Field>
          )}
          {/* Choices only an HTTP or HTTPS proxy offers (ENG-052, ENG-053). */}
          {httpKind && (
            <>
              <label className="check-row">
                <input type="checkbox" checked={form.windowsSignIn} onChange={(e) => set({ windowsSignIn: e.target.checked })} />
                <span>
                  {t('options.proxy.windowsSignIn')}
                  <small>{t('options.proxy.windowsSignInHelp')}</small>
                </span>
              </label>
              <label className="check-row">
                <input type="checkbox" checked={form.plainGet} onChange={(e) => set({ plainGet: e.target.checked })} />
                <span>
                  {t('options.proxy.plainGet')}
                  <small>{t('options.proxy.plainGetHelp')}</small>
                </span>
              </label>
            </>
          )}
        </>
      )}
      {mode !== 'none' && (
        <Field label={t('options.proxy.bypass')} help={t('options.proxy.bypassHelp')} htmlFor="px-bypass">
          <textarea id="px-bypass" className="input" dir="ltr" rows={3} spellCheck={false} value={bypass} placeholder="*.intranet.example" onChange={(e) => set({ bypass: e.target.value })} />
        </Field>
      )}
      {!on && field.error && (
        <p className="field-error" role="alert">
          {field.error}
        </p>
      )}
      <div className="section-actions">
        <button className="btn btn-primary" disabled={busy || field.busy || !!why} aria-describedby={why ? 'px-why' : undefined} onClick={() => void save()}>{t('common.save')}</button>
        <button className="btn" disabled={busy} onClick={() => void importWindows()}>{t('options.proxy.import')}</button>
        <button className="btn" disabled={busy || testing || !!why} title={t('options.proxy.testHint')} aria-describedby={why ? 'px-why' : undefined} onClick={() => void test()}>{t('options.proxy.test')}</button>
        {on && saved?.has_password && kind !== 'socks4' && (
          <button className="btn" disabled={busy} onClick={() => void clearPassword()}>{t('options.proxy.clearPassword')}</button>
        )}
        <DirtyNote dirty={dirty} />
      </div>
      <SaveHint id="px-why" reason={why} />
      {/* What Save does to running transfers, said before it (GUI-081). */}
      {dirty && <p className="field-help">{t('options.proxy.saveRestarts')}</p>}
      {mode !== 'none' && (
        // Torrents are the one kind of traffic a proxy may not carry; say so.
        <p className="opt-help" role="note">
          {mode === 'manual' && kind === 'socks5' ? t('options.proxy.torrentsThrough') : t('options.proxy.torrentsDirect')}
        </p>
      )}
    </Section>
  )
}

// ── Browser integration ────────────────────────────────────────────────────

/**
 * Browser integration, in two places with one owner each:
 *
 * * `center` — the Browser Integration window: which browsers are here,
 *   their extension and native host, connecting, repairing, and the
 *   browsers already connected. Health and setup.
 * * `policy` — Options › Browser Integration: what VoltGet accepts from
 *   them (private windows, which browsers, plain-HTTP sites). Behaviour,
 *   with a way to the center; setup is never repeated here.
 */
export function BrowserIntegrationPanel({ autoConnect, part = 'center' }: { autoConnect?: TargetBrowser | null; part?: 'center' | 'policy' } = {}): JSX.Element {
  return part === 'policy' ? <BrowserPolicy /> : <BrowserCenter autoConnect={autoConnect} />
}

/**
 * Options › Browser & clipboard, the browser part: what VoltGet accepts from
 * browsers. It reads the policy only — never the browsers' registration
 * status, whose read may rewrite manifests and registry keys (GUI-071) —
 * and links to the Browser Integration window for setup.
 */
function BrowserPolicy(): JSX.Element {
  const { t } = useI18n()
  const [policy, setPolicy] = useState<BridgePolicy | null>(null)
  const [trusted, setTrusted] = useState<string[]>([])
  const [actionError, setActionError] = useState('')
  const [busy, setBusy] = useState<string | null>(null)
  const error = actionError
  const reloadPolicy = useCallback(async () => {
    try {
      const [p, h] = await Promise.all([browserApi.policy(), browserApi.trustedHttpSites()])
      setPolicy(p)
      setTrusted(h)
    } catch (e) {
      setActionError(commandError(e, t).text)
    }
  }, [t])
  useEffect(() => void reloadPolicy(), [reloadPolicy])

  const act = async (id: string, work: () => Promise<unknown>): Promise<void> => {
    setBusy(id)
    setActionError('')
    try {
      await work()
      await reloadPolicy()
    } catch (e) {
      setActionError(commandError(e, t).text)
    } finally {
      setBusy(null)
    }
  }
  const refused = policy?.refused_browsers ?? []
  const setAccepted = (b: TargetBrowser, on: boolean): void =>
    void act('accept:' + b, () =>
      browserApi.setPolicy({ ...(policy as BridgePolicy), refused_browsers: on ? refused.filter((x) => x !== b) : [...refused.filter((x) => x !== b), b] })
    )
  const order: TargetBrowser[] = ['chrome', 'edge', 'brave', 'firefox', 'opera', 'vivaldi']
  const policySections = (
    <>
      <Section title={t('browser.privacy')}>
        <label className="check-row">
          <input
            type="checkbox"
            checked={policy?.allow_private ?? false}
            disabled={policy === null || busy !== null}
            onChange={(e) => void act('policy', () => browserApi.setPolicy({ ...(policy as BridgePolicy), allow_private: e.target.checked }))}
          />
          <span>
            {t('browser.private')}
            <small>{t('browser.privateHelp')}</small>
          </span>
        </label>
        <fieldset className="plain" disabled={policy === null || busy !== null}>
          <legend>{t('browser.accept')}</legend>
          {order.map((b) => (
            <label key={b} className="check-row">
              <input type="checkbox" checked={!refused.includes(b)} onChange={(e) => setAccepted(b, e.target.checked)} />
              <span>{browserName(b)}</span>
            </label>
          ))}
          <p className="opt-help">{t('browser.acceptHelp')}</p>
        </fieldset>
      </Section>

      <QuickSites />
      <Section title={t('browser.trusted')} help={t('browser.trustedHelp')}>
        {trusted.length === 0 ? (
          <p className="muted">{t('browser.trustedEmpty')}</p>
        ) : (
          <div className="list-table" role="table">
            {trusted.map((h) => (
              <div key={h} className="lt-row" role="row">
                <span role="cell" className="lt-name mono" dir="ltr">{h}</span>
                <span role="cell" className="lt-actions">
                  <button className="btn btn-sm" disabled={busy !== null} onClick={() => void act('forget:' + h, () => browserApi.forgetHttpSite(h))}>{t('browser.forget')}</button>
                </span>
              </div>
            ))}
          </div>
        )}
      </Section>
    </>
  )

  return (
    <>
      {error && <div className="notice error" role="alert">{error}</div>}
      <Section title={t('options.browser.setupTitle')} help={t('options.browser.setupHelp')}>
        <div className="section-actions start">
          <button className="btn btn-sm" onClick={() => void openTool('browser', t).catch((e) => setActionError(commandError(e, t).text))}>
            {t('options.browser.openCenter')}
          </button>
        </div>
      </Section>
      {policySections}
    </>
  )
}

function BrowserCenter({ autoConnect }: { autoConnect?: TargetBrowser | null }): JSX.Element {
  const { t, locale } = useI18n()
  const ask = useConfirm()
  const [actionError, setActionError] = useState('')
  const [notice, setNotice] = useState('')
  const [busy, setBusy] = useState<string | null>(null)
  // Browsers with a Connect, Repair or Remove in flight. Per browser, so one
  // row's action never holds up — or stands in for — another's.
  const [working, setWorking] = useState<ReadonlySet<TargetBrowser>>(new Set())
  const [watch, setWatch] = useState(false)
  const facts = useBrowserFacts(watch, (e) => commandError(e, t).text)
  const { status, clients, pending } = facts
  const flow = useConnecting(clients)
  useEffect(() => setWatch(flow.connecting.size > 0), [flow.connecting.size])
  const error = actionError || facts.error
  const reload = facts.reload


  const act = async (id: string, work: () => Promise<unknown>): Promise<void> => {
    setBusy(id)
    setActionError('')
    try {
      await work()
      await reload()
    } catch (e) {
      setActionError(commandError(e, t).text)
    } finally {
      setBusy(null)
    }
  }

  // The row shows what the shell reports after the change, never an assumed result.
  const actOn = async (b: TargetBrowser, work: () => Promise<unknown>): Promise<void> => {
    setWorking((w) => new Set(w).add(b))
    setActionError('')
    try {
      await work()
    } catch (e) {
      setActionError(commandError(e, t).text)
    } finally {
      await facts.reload()
      setWorking((w) => {
        const next = new Set(w)
        next.delete(b)
        return next
      })
    }
  }

  // Removing takes VoltGet out of that browser: asked first (GUI-081).
  const removeBrowser = async (b: TargetBrowser): Promise<void> => {
    const i = await ask({
      title: t('browser.removeTitle', { browser: browserName(b) }),
      body: t('browser.removeBody'),
      tone: 'warn',
      buttons: [
        { label: t('common.cancel'), kind: 'secondary' },
        { label: t('browser.remove'), kind: 'danger' }
      ],
      cancelIndex: 0
    })
    if (i === 1) await actOn(b, () => browserApi.unregister([b]))
  }

  // Connect: the host (no user step), then the extension's install route,
  // then watching until it pairs (`BrowserSetup`).
  const connect = (b: TargetBrowser): Promise<void> =>
    actOn(b, async () => {
      const s = status?.find((x) => x.browser === b)
      if (!s?.registered || needsRepair(s.health)) await browserApi.register([b])
      const via = await browserApi.installExtension(b)
      flow.start(b, via)
    })

  // Connect asked for from elsewhere (the first-launch card), once the rows
  // are known.
  const asked = useRef<TargetBrowser | null>(null)
  useEffect(() => {
    if (!autoConnect || status === null || asked.current === autoConnect) return
    asked.current = autoConnect
    if (!clients.some((c) => c.kind === autoConnect)) void connect(autoConnect)
  }, [autoConnect, status]) // eslint-disable-line react-hooks/exhaustive-deps

  const hostMissing = status !== null && status.some((s) => !s.host_installed)
  const when = (unix: number): string => (unix > 0 ? dateTime(unix * 1000, locale) : '—')
  const rows = status ? browserRows(status, clients, pending, flow.connecting) : []
  const absent = status ? absentBrowsers(status) : []
  const permissions = (c: ConnectedBrowser): string[] => {
    const out: string[] = []
    if (c.state?.host_access === false) out.push(t('browser.permSitesOff'))
    if (c.state?.incognito_allowed === false) out.push(t('browser.permPrivateOff'))
    return out
  }
  const repairAll = (): Promise<void> =>
    act('repairAll', async () => {
      const done = await browserApi.repairAll()
      setNotice(done.length ? t('browser.repairedAll', { browsers: done.map(browserName).join(', ') }) : t('browser.repairedNone'))
    })

  return (
    <>
      {error && <div className="notice error" role="alert">{error}</div>}
      <Section title={t('browser.browsers')} help={hostMissing ? t('browser.hostMissing') : t('browser.browsersHelp')}>
        <div className="section-actions start">
          <button className="btn btn-sm" disabled={busy !== null || hostMissing || status === null} aria-busy={busy === 'repairAll'} onClick={() => void repairAll()}>
            {t('browser.repairAll')}
          </button>
          <button className="btn btn-sm btn-ghost" disabled={busy !== null} onClick={() => void act('ext', () => browserApi.openExtensionFolder())}>{t('browser.openExtensionFolder')}</button>
        </div>
        {notice && <p className="opt-help" role="status">{notice}</p>}
        <div className="list-table bs-table" role="table" aria-label={t('browser.browsers')} aria-busy={status === null}>
          <div className="lt-row lt-head bs-row" role="row">
            <span role="columnheader">{t('browser.col.browser')}</span>
            <span role="columnheader">{t('browser.col.extension')}</span>
            <span role="columnheader">{t('browser.col.host')}</span>
            <span role="columnheader">{t('browser.col.status')}</span>
            <span role="columnheader">
              <span className="sr-only">{t('browser.col.actions')}</span>
            </span>
          </div>
          {status === null && (
            <div className="lt-row" role="row">
              <span role="cell" className="muted">…</span>
            </div>
          )}
          {rows.map((r) => {
            // Everything in a row comes from that browser's own id: Chrome,
            // Edge and Brave are separate products, not one "Chromium".
            const b = r.browser
            const pendingRow = working.has(b)
            return (
              <div key={b} className="bs-block" role="rowgroup">
                <div className={'lt-row bs-row' + (r.status === 'connected' ? ' ok' : '')} role="row" data-browser={b}>
                  <span role="cell" className="lt-name">
                    {browserName(b)}
                    {!r.verified && <small className="bs-tag">{t('browser.untested')}</small>}
                  </span>
                  <span role="cell">{extensionLabel(r.extension, t)}</span>
                  <span role="cell">{hostLabel(r.host, t)}</span>
                  <span role="cell" className={'lt-state' + (r.status === 'repair' ? ' warn-text' : '')}>
                    {statusLabel(r.status, t)}
                    {r.status === 'connected' && <span aria-hidden="true"> ✓</span>}
                  </span>
                  <span role="cell" className="lt-actions">
                    {r.status === 'repair' ? (
                      <button className="btn btn-sm btn-primary" disabled={pendingRow} aria-busy={pendingRow} onClick={() => void actOn(b, () => browserApi.register([b]))}>{t('browser.repair')}</button>
                    ) : r.status !== 'connected' && r.host !== 'unavailable' ? (
                      <button
                        className="btn btn-sm btn-primary"
                        disabled={pendingRow || r.extension === 'connecting'}
                        aria-busy={pendingRow}
                        aria-label={t('browser.connectOne', { browser: browserName(b) })}
                        onClick={() => void connect(b)}
                      >
                        {r.extension === 'waiting' ? t('browser.connectAgain') : t('browser.connect')}
                      </button>
                    ) : null}
                    {r.registered && (
                      <button className="btn btn-sm" disabled={pendingRow} aria-label={t('browser.removeOne', { browser: browserName(b) })} onClick={() => void removeBrowser(b)}>{t('browser.remove')}</button>
                    )}
                  </span>
                </div>
                {r.extension === 'waiting' && flow.opened.get(b) === 'folder' && <Guide browser={b} />}
                {r.extension === 'connecting' && <p className="bs-note muted small">{t('browser.approveInVoltGet')}</p>}
              </div>
            )
          })}
        </div>
        {absent.length > 0 && <p className="opt-help">{t('browser.notFound', { browsers: absent.map(browserName).join(', ') })}</p>}
      </Section>

      <Section title={t('browser.connected')}>
        {clients.length === 0 ? (
          <p className="muted">{t('browser.connectedEmpty')}</p>
        ) : (
          <div className="list-table" role="table">
            {clients.map((c) => (
              <div key={c.install_id} className="lt-row" role="row">
                <span role="cell" className="lt-name" dir="ltr">{`${c.browser} ${c.browser_version.split('.')[0]}`}</span>
                <span role="cell" className="lt-state muted">
                  {t('browser.pairedLastUsed', { paired: when(c.paired_at_unix), used: when(c.last_seen_unix) })}
                  {permissions(c).map((p) => (
                    <small key={p} className="warn-text">{p}</small>
                  ))}
                </span>
                <span role="cell" className="lt-actions">
                  <button
                    className="btn btn-sm"
                    disabled={busy !== null}
                    onClick={() =>
                      void ask({
                        title: t('browser.disconnectTitle', { browser: c.browser }),
                        body: t('browser.disconnectBody'),
                        tone: 'warn',
                        buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('browser.disconnect'), kind: 'danger' }],
                        cancelIndex: 0
                      }).then((i) => (i === 1 ? act('rev:' + c.install_id, () => browserApi.revokeClient(c.install_id)) : undefined))
                    }
                  >
                    {t('browser.disconnect')}
                  </button>
                </span>
              </div>
            ))}
          </div>
        )}
      </Section>

      <p className="opt-help">{t('browser.policyElsewhere')}</p>
    </>
  )
}

// ── Categories ─────────────────────────────────────────────────────────────

/** The folder a category gets automatically, as the Core defines it. */
const autoFolder = (c: CoreCategory): string | null => c.default_folder ?? null

type FolderMode = 'auto' | 'main' | 'custom'
const modeOf = (c: CoreCategory): FolderMode => (c.folder === autoFolder(c) ? 'auto' : c.folder === null ? 'main' : 'custom')

interface Draft {
  id: string | null
  name: string
  extensions: string
  mode: FolderMode
  custom: string
}

/**
 * Categories and where their downloads go. A category folder is a subfolder
 * of the download folder (the Core keeps every automatic destination inside
 * it); folder names are stored as they are and never follow the UI language.
 */
export function CategoriesPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [draft, setDraft] = useState<Draft | null>(null)
  // An open add or edit form is a draft the window guards (GUI-073).
  useOptionsDraft(draft !== null)
  const field = useFieldRun()
  const counts = new Map<string, number>()
  for (const d of view.downloads) counts.set(d.categoryId, (counts.get(d.categoryId) ?? 0) + 1)
  const organised = view.settings.category_folders

  const folderText = (c: CoreCategory): string => {
    if (!organised) return t('options.categories.folderMain')
    const m = modeOf(c)
    return m === 'main' ? t('options.categories.folderMain') : m === 'auto' ? t('options.categories.folderAuto', { folder: c.folder ?? '' }) : c.folder ?? ''
  }

  const save = async (): Promise<void> => {
    if (!draft) return
    const cat = draft.id ? view.categories.find((c) => c.id === draft.id) : undefined
    const auto = cat ? autoFolder(cat) : draft.name.trim()
    const folder = draft.mode === 'main' ? null : draft.mode === 'auto' ? auto : draft.custom.trim() || null
    const input = { name: draft.name.trim(), extensions: draft.extensions.split(',').map((x) => x.trim()).filter(Boolean), folder }
    const ok = await field.run(() => (draft.id ? powerApi.updateCategory(draft.id, input) : powerApi.addCategory(input)))
    if (ok) setDraft(null)
  }

  // "All in subfolders" replaces each category's own folder: the categories
  // it changes are named first (GUI-079), then the Core applies it as one
  // change saved once, all of it or none of it. The folders are the Core's
  // own rule, never a label shown here.
  const resetFolders = async (): Promise<boolean> => {
    const changing = view.categories.filter((c) => c.folder !== autoFolder(c))
    const custom = changing.filter((c) => modeOf(c) === 'custom')
    if (changing.length) {
      const i = await ask({
        title: t('options.categories.allInSubfoldersTitle'),
        body: t('options.categories.allInSubfoldersBody', { list: changing.map((c) => categoryLabel(c, t)).join(', ') }),
        detail: custom.length ? custom.map((c) => `${categoryLabel(c, t)}: ${c.folder ?? ''}`).join('\n') : undefined,
        tone: 'warn',
        buttons: [
          { label: t('common.cancel'), kind: 'secondary' },
          { label: t('options.categories.allInSubfolders'), kind: 'primary' }
        ],
        cancelIndex: 0
      })
      if (i !== 1) return false
    }
    return run(() => powerApi.putCategoriesInSubfolders())
  }

  return (
    <>
      <Section title={t('options.categories.title')} help={organised ? t('options.categories.help') : t('options.categories.helpOff')}>
        <div className="list-table" role="table">
          <div className="lt-row lt-head cols4" role="row">
            <span role="columnheader">{t('options.categories.name')}</span>
            <span role="columnheader">{t('options.categories.extensions')}</span>
            <span role="columnheader">{t('options.categories.folder')}</span>
            <span role="columnheader" />
          </div>
          {view.categories.map((c) => (
            <div key={c.id} className="lt-row cols4" role="row">
              <span role="cell" className="lt-name">
                {categoryLabel(c, t)}
                {counts.get(c.id) ? <small className="muted"> · {t('common.downloadsCount', { count: counts.get(c.id) ?? 0 })}</small> : null}
              </span>
              <span role="cell" className="truncate muted" dir="ltr" title={c.extensions.join(', ')}>{c.extensions.join(', ') || '—'}</span>
              <span role="cell" className="truncate muted" title={folderText(c)}>{folderText(c)}</span>
              <span role="cell" className="lt-actions">
                <button
                  className="btn btn-sm btn-ghost icon-only"
                  aria-label={t('common.edit')}
                  title={t('common.edit')}
                  onClick={() => setDraft({ id: c.id, name: c.name, extensions: c.extensions.join(', '), mode: modeOf(c), custom: modeOf(c) === 'custom' ? c.folder ?? '' : '' })}
                >
                  <Pencil size={ICON.inline} />
                </button>
                {!c.builtin && (
                  <button
                    className="btn btn-sm btn-ghost icon-only"
                    aria-label={t('common.remove')}
                    title={t('common.remove')}
                    disabled={busy}
                    onClick={() =>
                      void ask({
                        title: t('options.categories.removeTitle', { name: c.name }),
                        body: t('options.categories.removeBody'),
                        tone: 'warn',
                        buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }],
                        cancelIndex: 0
                      }).then((i) => (i === 1 ? run(() => powerApi.removeCategory(c.id)) : undefined))
                    }
                  >
                    <Trash2 size={ICON.inline} />
                  </button>
                )}
              </span>
            </div>
          ))}
        </div>
        {draft ? (
          <div className="subform">
            <Field label={t('options.categories.name')} htmlFor="cat-name">
              <input id="cat-name" className="input" autoFocus value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
            </Field>
            <Field label={t('options.categories.extensions')} help={t('options.categories.extensionsHelp')} htmlFor="cat-ext">
              <input id="cat-ext" className="input" dir="ltr" value={draft.extensions} onChange={(e) => setDraft({ ...draft, extensions: e.target.value })} />
            </Field>
            <fieldset className="radio-group">
              <legend>{t('options.categories.folder')}</legend>
              <label className="check-row">
                <input type="radio" name="cat-folder" checked={draft.mode === 'auto'} onChange={() => setDraft({ ...draft, mode: 'auto' })} />
                <span>{t('options.categories.modeAuto')}</span>
              </label>
              <label className="check-row">
                <input type="radio" name="cat-folder" checked={draft.mode === 'main'} onChange={() => setDraft({ ...draft, mode: 'main' })} />
                <span>{t('options.categories.modeMain')}</span>
              </label>
              <label className="check-row">
                <input type="radio" name="cat-folder" checked={draft.mode === 'custom'} onChange={() => setDraft({ ...draft, mode: 'custom' })} />
                <span>{t('options.categories.modeCustom')}</span>
              </label>
              {draft.mode === 'custom' && (
                <Field label={t('options.categories.subfolder')} help={t('options.categories.subfolderHelp')} htmlFor="cat-custom">
                  <input id="cat-custom" className="input" dir="ltr" value={draft.custom} placeholder="Media/Movies" onChange={(e) => setDraft({ ...draft, custom: e.target.value })} />
                </Field>
              )}
            </fieldset>
            {field.error && (
              <p className="field-error" role="alert">
                {field.error}
              </p>
            )}
            <div className="section-actions">
              <button className="btn" onClick={() => (field.clear(), setDraft(null))}>{t('common.cancel')}</button>
              <button
                className="btn btn-primary"
                disabled={busy || field.busy || !draft.name.trim() || (draft.mode === 'custom' && !draft.custom.trim())}
                aria-describedby={!draft.name.trim() || (draft.mode === 'custom' && !draft.custom.trim()) ? 'cat-why' : undefined}
                onClick={() => void save()}
              >
                {t('common.save')}
              </button>
            </div>
            <SaveHint id="cat-why" reason={!draft.name.trim() ? t('options.categories.needName') : draft.mode === 'custom' && !draft.custom.trim() ? t('options.categories.needFolder') : null} />
          </div>
        ) : (
          <div className="section-actions start">
            <button className="btn" onClick={() => setDraft({ id: null, name: '', extensions: '', mode: 'auto', custom: '' })}>
              <Plus size={ICON.inline} aria-hidden="true" /> {t('options.categories.add')}
            </button>
          </div>
        )}
      </Section>
      <Section title={t('options.categories.bulk')} help={t('options.categories.bulkHelp')}>
        <div className="section-actions start">
          <button className="btn" disabled={busy || !organised} onClick={() => void run(() => powerApi.setCategoryFolders(false))}>
            {t('options.categories.allInMain')}
          </button>
          <button className="btn" disabled={busy} onClick={() => void resetFolders()}>
            {t('options.categories.allInSubfolders')}
          </button>
        </div>
      </Section>
    </>
  )
}

// ── Advanced ───────────────────────────────────────────────────────────────

/**
 * How the main window is laid out (part of General). Each reset forgets what was
 * saved, and the main window takes the default at once (a storage event).
 * The toolbar's every saved version goes, or an older one would be
 * migrated back in place of the default.
 */
export function InterfaceSection(): JSX.Element {
  const { t } = useI18n()
  const toast = useToast()
  const forget = (keys: string[], said: string): void => {
    try {
      for (const k of keys) localStorage.removeItem(k)
    } catch {
      /* nothing stored */
    }
    toast(said, 'ok')
  }
  return (
    <Section title={t('options.advanced.layout')} help={t('options.advanced.layoutHelp')}>
      <div className="section-actions start">
        <button className="btn" onClick={() => forget([LAYOUT_KEY], t('options.interface.columnsReset'))}>
          {t('menu.resetColumns')}
        </button>
        <button className="btn" onClick={() => forget([...TOOLBAR_KEYS], t('options.interface.toolbarReset'))}>
          {t('options.interface.resetToolbar')}
        </button>
      </div>
    </Section>
  )
}

/**
 * Copies the clipboard monitor never offers. Each list is saved when its box
 * loses focus; the shell applies it to the next copy. Copies a password
 * manager marks private are skipped without any list.
 */
/** UTF-8 bytes, the unit the shell's preference store limits each entry by. */
export const utf8Length = (s: string): number => new TextEncoder().encode(s).length

/**
 * One exclusion list's text as the shell will keep it: entries by bytes, as
 * the shell counts them (GUI-077), and what does not fit, so it can be said.
 */
export function exclusionEntries(text: string): { kept: string[]; tooLong: string[]; tooMany: number } {
  const all = text
    .split(/[\r\n,;]+/)
    .map((x) => x.trim())
    .filter((x) => x.length > 0)
  const tooLong = all.filter((x) => utf8Length(x) > CLIPBOARD_EXCLUSION_LIMIT.length)
  const fit = all.filter((x) => utf8Length(x) <= CLIPBOARD_EXCLUSION_LIMIT.length)
  return { kept: fit.slice(0, CLIPBOARD_EXCLUSION_LIMIT.items), tooLong, tooMany: Math.max(0, fit.length - CLIPBOARD_EXCLUSION_LIMIT.items) }
}

function ClipboardExclusions(): JSX.Element {
  const { t } = useI18n()
  const { prefs, setPref } = usePrefs()
  const [dropped, setDropped] = useState<Record<string, string>>({})
  const lists = [
    { key: 'clipboardExcludeHosts', label: t('options.clipboard.hosts'), help: t('options.clipboard.hostsHelp'), placeholder: 'example.com' },
    { key: 'clipboardExcludeExtensions', label: t('options.clipboard.extensions'), help: t('options.clipboard.extensionsHelp'), placeholder: 'html' },
    { key: 'clipboardExcludePatterns', label: t('options.clipboard.patterns'), help: t('options.clipboard.patternsHelp'), placeholder: '*/login*' }
  ] as const
  return (
    <fieldset className="radio-group" aria-describedby="clip-exclusions-help">
      <legend>{t('options.clipboard.exclusions')}</legend>
      <p id="clip-exclusions-help" className="field-help">{t('options.clipboard.exclusionsHelp')}</p>
      {lists.map((l) => (
        <Field key={l.key} label={l.label} help={l.help} error={dropped[l.key]} htmlFor={`clip-${l.key}`}>
          <textarea
            id={`clip-${l.key}`}
            className="input mono"
            dir="ltr"
            rows={2}
            spellCheck={false}
            placeholder={l.placeholder}
            defaultValue={prefs[l.key].join('\n')}
            onBlur={(e) => {
              const { kept, tooLong, tooMany } = exclusionEntries(e.target.value)
              // What the shell would refuse is said, never dropped quietly.
              const why = [
                tooLong.length ? t('options.clipboard.tooLong', { count: tooLong.length, max: CLIPBOARD_EXCLUSION_LIMIT.length }) : '',
                tooMany ? t('options.clipboard.tooMany', { count: tooMany, max: CLIPBOARD_EXCLUSION_LIMIT.items }) : ''
              ]
                .filter(Boolean)
                .join(' ')
              setDropped((d) => ({ ...d, [l.key]: why }))
              setPref(l.key, kept)
            }}
          />
        </Field>
      ))}
    </fieldset>
  )
}

// ── Media helpers ───────────────────────────────────────────────────────────

/**
 * FFmpeg and yt-dlp, installed with VoltGet. The user may point it at a folder
 * with their own copies; the Core runs a file only if it is one of the
 * approved builds, and refuses anything that needs a helper it cannot run.
 * The site reader (yt-dlp) takes signed updates from VoltGet and can go back.
 */
export function MediaPanel(): JSX.Element {
  const { t } = useI18n()
  const toast = useToast()
  const [busy, run] = useRun()
  const [status, setStatus] = useState<MediaHelpers | null>(null)
  const [reader, setReader] = useState<SiteReaderStatus | null>(null)
  useEffect(() => {
    void powerApi.mediaHelpers().then(setStatus).catch(() => undefined)
    void powerApi.siteReader().then(setReader).catch(() => undefined)
  }, [])
  const apply = (work: () => Promise<MediaHelpers>): void => void run(async () => setStatus(await work()))
  const afterReader = async (): Promise<void> => {
    setReader(await powerApi.siteReader())
    setStatus(await powerApi.mediaHelpers())
  }
  const checkReader = (): void =>
    void run(async () => {
      const r = await powerApi.updateSiteReader()
      toast(r.result === 'current' ? t('media.siteReader.current') : t('media.siteReader.installedVersion', { version: r.version }), 'ok')
      await afterReader()
    })
  const rollBackReader = (): void =>
    void run(async () => {
      setReader(await powerApi.rollBackSiteReader())
      setStatus(await powerApi.mediaHelpers())
    })
  const line = (label: string, h: HelperState | undefined, uses: string): JSX.Element => (
    <div className="lt-row" role="row">
      <span role="cell" className="lt-name">{label}</span>
      <span role="cell" className="lt-state">
        {!h
          ? '…'
          : h.status === 'ready'
            ? t('media.ready', { version: h.version ?? '' })
            : h.status === 'missing'
              ? t('media.missing')
              : h.status === 'not_approved'
                ? t('media.notApproved')
                : t('media.unusable')}
        {h?.detail && h.status !== 'ready' && <small className="warn-text">{h.detail}</small>}
        <small className="muted">{uses}</small>
      </span>
    </div>
  )
  return (
    <>
      <Section title={t('media.title')} help={t('media.help')}>
        <div className="list-table" role="table" aria-busy={status === null}>
          {line('FFmpeg', status?.ffmpeg, t('media.ffmpegUses'))}
          {line('yt-dlp', status?.yt_dlp, t('media.ytDlpUses'))}
        </div>
        {status && status.accepted.length > 0 && (
          <p className="opt-help">
            {t('media.accepted')} <bdi dir="ltr">{status.accepted.join(' · ')}</bdi>
          </p>
        )}
      </Section>
      <Section title={t('media.siteReader.title')} help={t('media.siteReader.help')}>
        <p className="opt-help" aria-live="polite">
          {reader === null
            ? '…'
            : t('media.siteReader.inUse', {
                version: `${reader.active ?? reader.installed ?? '—'} (${reader.active ? t('media.siteReader.updated') : t('media.siteReader.installedWith')})`
              })}
        </p>
        {reader && !reader.can_update && <p className="opt-help muted">{t('media.siteReader.unavailable')}</p>}
        <div className="section-actions">
          <button className="btn" disabled={busy || !reader?.can_update} onClick={checkReader}>{t('media.siteReader.check')}</button>
          <button className="btn" disabled={busy || !reader?.active} onClick={rollBackReader}>{t('media.siteReader.rollBack')}</button>
        </div>
      </Section>
      <Section title={t('media.folder')} help={t('media.folderHelp')}>
        <Field label={t('media.folder')} htmlFor="media-folder">
          <div className="input-row">
            <input id="media-folder" className="input" dir="ltr" readOnly value={status?.folder ?? ''} placeholder={t('media.noFolder')} />
            <button className="btn" disabled={busy} onClick={() => void chooseFolder(status?.folder ?? '').then((f) => f && apply(() => powerApi.setHelpersDir(f)))}>
              <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('common.browse')}
            </button>
          </div>
        </Field>
        <div className="section-actions">
          <button className="btn" disabled={busy || !status?.folder} onClick={() => apply(() => powerApi.setHelpersDir(null))}>{t('media.clear')}</button>
          <button className="btn" disabled={busy} onClick={() => apply(() => powerApi.refreshMediaHelpers())}>{t('media.check')}</button>
        </div>
      </Section>
    </>
  )
}

// ── Seeding ─────────────────────────────────────────────────────────────────

const SEED_MODES: SeedMode[] = ['stop', 'ratio', 'time', 'forever']

/**
 * What a torrent does when it finishes. Stop by default: VoltGet is a
 * download manager. Seeding never takes a download slot.
 */
function SeedingSection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const policy = view.settings.seeding ?? DEFAULT_SEED_POLICY
  const [ratio, setRatio] = useState(String(policy.ratio))
  const [minutes, setMinutes] = useState(String(policy.minutes))
  const [atOnce, setAtOnce] = useState(String(policy.max_active ?? ''))
  useEffect(() => setRatio(String(policy.ratio)), [policy.ratio])
  useEffect(() => setMinutes(String(policy.minutes)), [policy.minutes])
  useEffect(() => setAtOnce(String(policy.max_active ?? '')), [policy.max_active])
  // Empty: no limit.
  const atOnceValue = atOnce.trim() === '' ? null : Math.round(Number(atOnce))
  // The engine's ranges, checked here as a category's rules check them
  // (GUI-058): an empty or out-of-range value is said at its field and never
  // sent. Empty is not 0.
  const ratioOk = ratio.trim() !== '' && Number(ratio) >= 0.1 && Number(ratio) <= 100
  const minutesOk = minutes.trim() !== '' && Number.isInteger(Number(minutes)) && Number(minutes) >= 1 && Number(minutes) <= 10080
  // A refused value is said at its field, which shows the stored one again (GUI-080).
  const seedField = useFieldRun()
  const save = (next: SeedPolicy): void =>
    void seedField.run(() => powerApi.setSeedingPolicy(next)).then((ok) => {
      if (ok) return
      setRatio(String(policy.ratio))
      setMinutes(String(policy.minutes))
      setAtOnce(String(policy.max_active ?? ''))
    })
  const [port, setPort] = useState(String(view.settings.torrent_listen_port ?? ''))
  useEffect(() => setPort(String(view.settings.torrent_listen_port ?? '')), [view.settings.torrent_listen_port])
  const portField = useFieldRun()
  return (
    <Section title={t('options.torrents.title')} help={t('options.torrents.help')}>
      <Field label={t('options.torrents.after')} error={seedField.error} htmlFor="opt-seed">
        <select id="opt-seed" className="input" value={policy.mode} disabled={busy} onChange={(e) => save({ ...policy, mode: e.target.value as SeedMode })}>
          {SEED_MODES.map((m) => (
            <option key={m} value={m}>{t(`options.torrents.mode.${m}`)}</option>
          ))}
        </select>
      </Field>
      {policy.mode === 'ratio' && (
        <Field label={t('options.torrents.ratio')} htmlFor="opt-seed-ratio" help={t('options.torrents.ratioHelp')}>
          <input
            id="opt-seed-ratio"
            className="input narrow"
            type="number"
            dir="ltr"
            min={0.1}
            max={100}
            step={0.1}
            value={ratio}
            aria-invalid={!ratioOk}
            aria-errormessage={ratioOk ? undefined : 'opt-seed-ratio-error'}
            onChange={(e) => setRatio(e.target.value)}
            onBlur={() => ratioOk && Number(ratio) !== policy.ratio && save({ ...policy, ratio: Number(ratio) })}
          />
          {!ratioOk && (
            <span id="opt-seed-ratio-error" className="field-error" role="alert">
              {t('options.catTorrent.badRatio')}
            </span>
          )}
        </Field>
      )}
      {policy.mode === 'time' && (
        <Field label={t('options.torrents.minutes')} htmlFor="opt-seed-minutes">
          <input
            id="opt-seed-minutes"
            className="input narrow"
            type="number"
            dir="ltr"
            min={1}
            max={10080}
            step={1}
            value={minutes}
            aria-invalid={!minutesOk}
            aria-errormessage={minutesOk ? undefined : 'opt-seed-minutes-error'}
            onChange={(e) => setMinutes(e.target.value)}
            onBlur={() => minutesOk && Number(minutes) !== policy.minutes && save({ ...policy, minutes: Number(minutes) })}
          />
          {!minutesOk && (
            <span id="opt-seed-minutes-error" className="field-error" role="alert">
              {t('options.catTorrent.badMinutes')}
            </span>
          )}
        </Field>
      )}
      {policy.mode !== 'stop' && (
        <Field label={t('options.torrents.maxActive')} htmlFor="opt-seed-max" help={t('options.torrents.maxActiveHelp')}>
          <input
            id="opt-seed-max"
            className="input narrow"
            type="number"
            dir="ltr"
            min={1}
            max={64}
            step={1}
            value={atOnce}
            onChange={(e) => setAtOnce(e.target.value)}
            onBlur={() => atOnceValue !== (policy.max_active ?? null) && save({ ...policy, max_active: atOnceValue })}
          />
        </Field>
      )}
      <label className="check-row">
        <input
          type="checkbox"
          checked={view.settings.torrent_port_forwarding ?? false}
          disabled={busy}
          onChange={(e) => void run(() => powerApi.setTorrentPortForwarding(e.target.checked))}
        />
        <span>
          {t('options.torrents.portForwarding')}
          <small>{t('options.torrents.portForwardingHelp')}</small>
        </span>
      </label>
      <Field label={t('options.torrents.listenPort')} htmlFor="opt-listen-port" help={`${t('options.torrents.listenPortHelp')} ${t('options.torrents.portReconnects')}`} error={portField.error}>
        <input
          id="opt-listen-port"
          className="input narrow port-input"
          type="number"
          dir="ltr"
          min={1024}
          max={65535}
          step={1}
          placeholder={t('options.torrents.listenPortRandom')}
          value={port}
          disabled={busy}
          onChange={(e) => (portField.clear(), setPort(e.target.value))}
          onBlur={() => {
            const next = port.trim() === '' ? null : Math.round(Number(port))
            if (next !== (view.settings.torrent_listen_port ?? null))
              void portField.run(() => powerApi.setTorrentListenPort(next)).then((ok) => ok || setPort(String(view.settings.torrent_listen_port ?? '')))
          }}
        />
      </Field>
      <PortStatusLine t={t} />
    </Section>
  )
}

const PROTOCOL_NAME: Readonly<Record<string, string>> = { upnp: 'UPnP', natpmp: 'NAT-PMP' }

/**
 * The port torrents listen on and what the router said about forwarding it,
 * read when Options opens and every few seconds while it stays open.
 */
export function PortStatusLine({ t }: { t: T }): JSX.Element {
  const [status, setStatus] = useState<CoreTorrentPortStatus | null>(null)
  const open = useRef(true)
  useEffect(
    () => () => {
      open.current = false
    },
    []
  )
  usePoll(() => {
    void powerApi
      .torrentPortStatus()
      .then((s) => open.current && setStatus(s))
      .catch(() => open.current && setStatus(null))
  }, 3000)
  if (!status || status.listen_port == null) return <p className="opt-help">{t('options.torrents.portIdle')}</p>
  // A port is a name, not a quantity: never grouped (51413, not 51,413).
  const port = String(status.listen_port)
  const lines: string[] = [
    status.configured_port != null && status.configured_port !== status.listen_port
      ? t('options.torrents.portFallback', { wanted: String(status.configured_port), port })
      : t('options.torrents.portNow', { port })
  ]
  if (status.forwarding_requested) {
    if (!status.answers.length) lines.push(t('options.torrents.mapAsking'))
    for (const a of status.answers) {
      const protocol = PROTOCOL_NAME[a.protocol] ?? a.protocol
      lines.push(
        a.mapped_port != null
          ? t('options.torrents.mapDone', { protocol, port: String(a.mapped_port) })
          : t('options.torrents.mapFailed', { protocol, reason: a.error ?? '' })
      )
    }
  }
  return (
    <p className="opt-help" dir="auto">
      {lines.join(' ')}
    </p>
  )
}
