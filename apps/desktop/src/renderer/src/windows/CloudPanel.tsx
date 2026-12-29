// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options › Cloud: the plain-language page for sending finished downloads to
 * the services a person already uses. Reached from the toolbar's Cloud
 * button, the Tools menu and Options.
 *
 * What it shows, top to bottom: a first-run explanation (when nothing is
 * connected), one card per service this build ships with its mark, its name
 * and its live status (Connected ✓, Sign-in required, Offline…), the guided
 * way to add one, the connected places with their account, last check and
 * Test Connection, "How Cloud Export works", and Advanced.
 *
 * Every status is the Core's (`cloud_status`): "Connected" only ever means
 * the provider accepted the account in a check made since VoltGet started —
 * never that something is saved. Test Connection asks the provider with its
 * own read-only calls and uploads nothing.
 *
 * Signing in happens on the provider's own page where it offers one (Google
 * Drive and OneDrive: enter the code shown here; Dropbox, Box, pCloud: paste
 * back the code shown; Nextcloud: sign in on the server's page, two-factor
 * included). Keys, bot tokens, (app) passwords and MediaFire's password go to
 * the Core, which checks them with the provider and seals what it keeps
 * (MediaFire's password is used once and never kept); nothing here can read
 * one back, and the form forgets them once sent.
 *
 * An export's progress is its own: nothing here, or anywhere, adds it to a
 * download's speed, its progress or the Progress window's four measures.
 */

import { useCallback, useEffect, useId, useRef, useState } from 'react'
import { AlertTriangle, CheckCircle2, CloudOff, FolderOpen, KeyRound, Loader2, LogIn, MessageCircle, Plus, ShieldAlert, ShieldCheck, Trash2, XCircle } from 'lucide-react'
import { invoke } from '@tauri-apps/api/core'
import { useI18n, type MessageKey, type T } from '../i18n'
import { bytes, dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { commandError } from '../app/errors'
import { noteCloudConnection, useCloudConnections } from '../app/cloudConnections'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { Glyph, ICON } from '../ui/icons'
import { ProviderMark } from '../ui/ProviderMark'
import {
  cloudApi,
  type CloudConflict,
  type CloudConnection,
  type CloudDestination,
  type CloudProvider,
  type CloudProviderInfo,
  type CloudSecretInput,
  type CloudSignInStart,
  type CloudTarget,
  type ConnectionState,
  type S3Preset
} from '../tauri/cloud'
import { accessKey, destinationStatus, presetEndpoint, providerStatus, shippedProviders, signsInOnItsPage, testMessageKey, type CloudStatus } from '../model/cloud'
import { Field } from './Frame'
import { Section, useRun } from './OptionsPanels'
import { openTool } from '../app/windows'
import { platform } from '../tauri/platform'
import { currentWindow, onWindowArgs } from '../tauri/native'
import { categoryLabel } from '../model/downloads'

/** The destination a window asked for (Properties › Sign in again, GUI-102), if any. */
const destinationFrom = (args: unknown): number | null => {
  const v = (args as { destination?: unknown } | null)?.destination
  return typeof v === 'number' ? v : null
}

const providerName = (t: T, p: CloudProvider): string => t(`cloud.provider.${p}` as MessageKey)

function blankTarget(p: CloudProvider): CloudTarget {
  switch (p) {
    case 's3':
      return { provider: 's3', endpoint: '', region: 'us-east-1', bucket: '', prefix: 'VoltGet/', path_style: false }
    case 'telegram':
      return { provider: 'telegram', chat_id: '' }
    case 'nextcloud':
      return { provider: 'nextcloud', server: '', folder: 'VoltGet', private_network: false }
    case 'webdav':
      return { provider: 'webdav', endpoint: '', folder: 'VoltGet', private_network: false }
    default:
      return { provider: p, folder: 'VoltGet' } as CloudTarget
  }
}

const STATUS_ICON: Record<Exclude<CloudStatus, 'connect'>, typeof CheckCircle2> = {
  connected: CheckCircle2,
  testing: Loader2,
  unverified: ShieldAlert,
  limited: AlertTriangle,
  auth_required: KeyRound,
  offline: CloudOff,
  failed: XCircle,
  disconnecting: Loader2,
  unavailable: CloudOff
}

/** A state, said in words and an icon: never by colour alone. */
export function StatusChip({ status }: { status: Exclude<CloudStatus, 'connect'> }): JSX.Element {
  const { t } = useI18n()
  return (
    <span className={`cloud-status ${status}`}>
      <Glyph icon={STATUS_ICON[status]} size={ICON.inline} />
      {t(`cloud.status.${status}` as MessageKey)}
    </span>
  )
}

/** What the provider is and what VoltGet promises about it, from the Core's facts. */
function factsLine(info: CloudProviderInfo, t: T, locale: string): string[] {
  const f = info.facts
  if (!f) return []
  const out = [t(f.resumable ? 'cloud.fact.resumes' : 'cloud.fact.restarts'), t(f.verification === 'size_only' ? 'cloud.fact.checkedSize' : 'cloud.fact.checkedContent')]
  if (f.max_file_bytes) out.push(t('cloud.fact.maxSize', { size: bytes(f.max_file_bytes, locale) }))
  return out
}

function ProviderCard({ info, status, onStart }: { info: CloudProviderInfo; status: CloudStatus; onStart: () => void }): JSX.Element {
  const { t, locale } = useI18n()
  const id = useId()
  const chat = info.facts?.class === 'chat_delivery'
  const cannot = info.sign_in === 'unavailable'
  const facts = factsLine(info, t, locale)
  return (
    <li className={`cloud-card ${status}`} aria-labelledby={id}>
      <div className="cloud-card-head">
        <ProviderMark provider={info.provider} size={ICON.emphasis} />
        <strong id={id}>{providerName(t, info.provider)}</strong>
        {status !== 'connect' && <StatusChip status={status} />}
      </div>
      <span className="muted">
        {chat && <Glyph icon={MessageCircle} size={ICON.inline} />} {t(chat ? 'cloud.card.chat' : 'cloud.card.storage')}
      </span>
      {facts.length > 0 && <span className="cloud-card-facts muted">{facts.join(' · ')}</span>}
      {cannot ? (
        status === 'unavailable' ? null : <span className="muted">{t('cloud.unavailable')}</span>
      ) : (
        <button className={`btn btn-sm${status === 'connect' ? ' btn-primary' : ''}`} aria-describedby={id} onClick={onStart}>
          <Glyph icon={Plus} size={ICON.inline} />
          {t(status === 'connect' ? 'cloud.status.connect' : 'cloud.card.another')}
        </button>
      )}
    </li>
  )
}

/** Where in the provider files go: a folder, a server and folder, a bucket (by service), a chat. */
function WhereFields({
  target,
  onChange,
  presets,
  preset,
  onPreset,
  account,
  onAccount,
  issue,
  serverLocked
}: {
  target: CloudTarget
  onChange: (t: CloudTarget) => void
  presets: S3Preset[]
  preset: S3Preset | null
  onPreset: (p: S3Preset) => void
  account: string
  onAccount: (a: string) => void
  /** The field the Core named (GUI-105). */
  issue?: string | null
  /** Editing: a server's address stays (its password goes to it alone). */
  serverLocked?: boolean
}): JSX.Element {
  const { t } = useI18n()
  const bad = (f: string): { 'aria-invalid'?: true; 'aria-describedby'?: string } => (issue === f ? { 'aria-invalid': true, 'aria-describedby': 'cl-issue' } : {})
  const folder = (value: string, set: (v: string) => void): JSX.Element => (
    <Field label={t('cloud.folder')} htmlFor="cl-folder">
      <input id="cl-folder" className="input" dir="ltr" {...bad('folder')} value={value} onChange={(e) => set(e.target.value)} />
    </Field>
  )
  const ownServer = (on: boolean, set: (v: boolean) => void): JSX.Element => (
    <label className="check-row">
      <input type="checkbox" checked={on} aria-describedby="cl-private-help" onChange={(e) => set(e.target.checked)} />
      <span>
        {t('cloud.privateNet')}
        <small id="cl-private-help" className="muted block">
          {t('cloud.privateNetHelp')}
        </small>
      </span>
    </label>
  )
  switch (target.provider) {
    case 's3': {
      const typed = !preset || !preset.endpoint
      const regionShown = typed || (preset?.endpoint.includes('{region}') ?? false)
      return (
        <>
          {presets.length > 0 && (
            <Field label={t('cloud.providerLabel')} htmlFor="cl-preset">
              <select
                id="cl-preset"
                className="input"
                value={preset?.id ?? ''}
                onChange={(e) => {
                  const p = presets.find((x) => x.id === e.target.value)
                  if (p) onPreset(p)
                }}
              >
                {presets.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.id === 'custom' ? t('cloud.s3.preset.custom') : p.name}
                  </option>
                ))}
              </select>
            </Field>
          )}
          {typed && (
            <Field label={t('cloud.s3.endpoint')} htmlFor="cl-endpoint">
              <input id="cl-endpoint" className="input" dir="ltr" placeholder="https://" {...bad('endpoint')} value={target.endpoint} onChange={(e) => onChange({ ...target, endpoint: e.target.value })} />
            </Field>
          )}
          {preset?.needs_account && (
            <Field label={t('cloud.s3.account')} htmlFor="cl-account">
              <input id="cl-account" className="input" dir="ltr" autoComplete="off" spellCheck={false} value={account} onChange={(e) => onAccount(e.target.value)} />
            </Field>
          )}
          {regionShown && (
            <Field label={t('cloud.s3.region')} htmlFor="cl-region">
              <input id="cl-region" className="input narrow" dir="ltr" {...bad('region')} value={target.region} onChange={(e) => onChange({ ...target, region: e.target.value })} />
            </Field>
          )}
          <Field label={t('cloud.s3.bucket')} htmlFor="cl-bucket">
            <input id="cl-bucket" className="input" dir="ltr" {...bad('bucket')} value={target.bucket} onChange={(e) => onChange({ ...target, bucket: e.target.value })} />
          </Field>
          <Field label={t('cloud.s3.prefix')} htmlFor="cl-prefix">
            <input id="cl-prefix" className="input" dir="ltr" {...bad('prefix')} value={target.prefix} onChange={(e) => onChange({ ...target, prefix: e.target.value })} />
          </Field>
        </>
      )
    }
    case 'telegram':
      return (
        <Field label={t('cloud.telegram.chat')} help={t('cloud.telegram.chatHelp')} htmlFor="cl-chat">
          <input id="cl-chat" className="input" dir="ltr" placeholder="-1001234567890" {...bad('chat_id')} value={target.chat_id} onChange={(e) => onChange({ ...target, chat_id: e.target.value })} />
        </Field>
      )
    case 'nextcloud':
      return (
        <>
          <Field label={t('cloud.nc.server')} help={t('cloud.nc.serverHelp')} htmlFor="cl-server">
            <input id="cl-server" className="input" dir="ltr" placeholder="https://" readOnly={serverLocked} {...bad('server')} value={target.server} onChange={(e) => onChange({ ...target, server: e.target.value })} />
          </Field>
          {folder(target.folder, (v) => onChange({ ...target, folder: v }))}
          {ownServer(target.private_network, (v) => onChange({ ...target, private_network: v }))}
        </>
      )
    case 'webdav':
      return (
        <>
          <Field label={t('cloud.dav.endpoint')} help={t('cloud.dav.endpointHelp')} htmlFor="cl-endpoint">
            <input id="cl-endpoint" className="input" dir="ltr" placeholder="https://" readOnly={serverLocked} {...bad('endpoint')} value={target.endpoint} onChange={(e) => onChange({ ...target, endpoint: e.target.value })} />
          </Field>
          {folder(target.folder, (v) => onChange({ ...target, folder: v }))}
          {ownServer(target.private_network, (v) => onChange({ ...target, private_network: v }))}
        </>
      )
    default:
      return folder(target.folder, (v) => onChange({ ...target, folder: v } as CloudTarget))
  }
}

/** The input that holds each field the Core may name (GUI-105). */
const FIELD_INPUT: Record<string, string> = {
  label: 'cl-name',
  folder: 'cl-folder',
  endpoint: 'cl-endpoint',
  server: 'cl-server',
  region: 'cl-region',
  bucket: 'cl-bucket',
  prefix: 'cl-prefix',
  chat_id: 'cl-chat',
  api_base: 'cl-tgserver',
  conflict: 'cl-conflict'
}

/** The guided way in: 1 choose a service, 2 where files go, 3 sign in; then done. */
interface Flow {
  step: 1 | 2 | 3 | 4
  provider: CloudProvider | null
  /** Signing in again to a place that exists: its id. */
  reconnect: number | null
  /** Changing a place that exists (its name, folder, bucket or chat): its id (GUI-100). */
  edit?: number | null
  /** The connected place's name, once done. */
  done?: string
}

const STEPS = 3

/** "My account uses 2FA": how an app password is used instead. */
function TwoFactorHelp(): JSX.Element {
  const { t } = useI18n()
  return (
    <details className="cloud-details cloud-2fa">
      <summary>{t('cloud.twoFactor.q')}</summary>
      <p>{t('cloud.twoFactor.help')}</p>
    </details>
  )
}

/** What a Test Connection found, said from the Core's evidence. */
function TestResult({ c, provider }: { c: CloudConnection; provider: CloudProvider }): JSX.Element {
  const { t } = useI18n()
  const ok = c.state === 'connected'
  const access = accessKey(c)
  const reason = c.access?.kind === 'unavailable' ? c.access.reason : c.error?.message
  return (
    <div className={`notice${ok ? ' ok' : c.state === 'offline' ? '' : ' error'}`} role="status">
      <Glyph icon={ok ? CheckCircle2 : c.state === 'offline' ? CloudOff : AlertTriangle} size={ICON.inline} />
      <span>
        {t(testMessageKey(c, provider))}
        {c.account && (
          <small className="block">
            {t('cloud.accountIs')} <bdi dir="ltr">{c.account}</bdi>
          </small>
        )}
        {access && <small className="block">{t(access)}</small>}
        {!ok && reason && (
          <small className="mono block" dir="ltr">
            {reason}
          </small>
        )}
      </span>
    </div>
  )
}

/**
 * Send new downloads here automatically (GUI-108), at the Simple level: a
 * rule made in a click or two, for every download or one category, shown
 * with a way to the rule itself. A rule's export waits for the malware
 * scan and never removes the local copy (that stays a Rules choice).
 */
function AutoSend({ d }: { d: CloudDestination }): JSX.Element | null {
  const { t } = useI18n()
  const view = useCore()
  const toast = useToast()
  const [rules, setRules] = useState<{ name: string; enabled: boolean }[] | null>(null)
  const [open, setOpen] = useState(false)
  const [category, setCategory] = useState('')
  const [saving, setSaving] = useState(false)
  const load = useCallback(() => {
    void cloudApi
      .destinationRules(d.id)
      .then((r) => setRules(r))
      .catch(() => setRules([]))
  }, [d.id])
  useEffect(() => load(), [load])
  if (rules === null) return null
  const on = rules.filter((r) => r.enabled)
  if (on.length > 0) {
    return (
      <span className="cloud-auto muted">
        {t('cloud.auto.on', { names: on.map((r) => r.name).join(', ') })}{' '}
        <button className="btn btn-sm btn-ghost" onClick={() => void openTool('options', t, { args: { focus: 'rules' } })}>
          {t('cloud.auto.openRules')}
        </button>
      </span>
    )
  }
  if (!open) {
    return (
      <button className="btn btn-sm btn-ghost" aria-label={`${t('cloud.auto.set')}: ${d.label}`} onClick={() => setOpen(true)}>
        {t('cloud.auto.set')}
      </button>
    )
  }
  const save = async (): Promise<void> => {
    setSaving(true)
    try {
      // A rule needs a condition: "every download" is any of the categories
      // (every download has one); otherwise the category chosen.
      const cats = category ? [category] : view.categories.map((c) => c.id)
      await platform.addRule({
        name: t('cloud.auto.ruleName', { name: d.label }),
        enabled: true,
        priority: 100,
        match_all: false,
        conditions: cats.map((value) => ({ kind: 'category' as const, value })),
        actions: [{ kind: 'export_to', destination: d.id, delete_local: false }],
        stop: false
      })
      toast(t('cloud.auto.saved', { name: d.label }), 'ok')
      setOpen(false)
      load()
    } catch (e) {
      toast(commandError(e, t).text, 'warn')
    } finally {
      setSaving(false)
    }
  }
  return (
    <span className="cloud-auto" role="group" aria-label={`${t('cloud.auto.set')}: ${d.label}`}>
      <select className="input narrow" aria-label={t('cloud.auto.category')} value={category} onChange={(e) => setCategory(e.target.value)}>
        <option value="">{t('cloud.auto.all')}</option>
        {view.categories.map((c) => (
          <option key={c.id} value={c.id}>
            {categoryLabel(c, t)}
          </option>
        ))}
      </select>
      <button className="btn btn-sm btn-primary" disabled={saving || view.categories.length === 0} onClick={() => void save()}>
        {t('common.save')}
      </button>
      <button className="btn btn-sm btn-ghost" onClick={() => setOpen(false)}>
        {t('common.cancel')}
      </button>
    </span>
  )
}

/** One connected place: its status, account, last check, and what can be done. */
function DestinationRow({
  d,
  c,
  busy,
  asked,
  onTest,
  onCancelTest,
  onReconnect,
  onEdit,
  onRemove
}: {
  d: CloudDestination
  c: CloudConnection | undefined
  busy: boolean
  /** Asked for by name: brought into view, the keyboard on its sign-in (or its first button). */
  asked: boolean
  onTest: () => void
  onCancelTest: () => void
  onReconnect: () => void
  onEdit: () => void
  onRemove: () => void
}): JSX.Element {
  const browsable = d.target.provider === 'nextcloud' || d.target.provider === 'webdav'
  const { t, locale } = useI18n()
  const state: ConnectionState = destinationStatus(d, c)
  const again = state === 'auth_required' || d.attention === 'sign_in_again'
  const access = accessKey(c)
  const account = c?.account ?? d.account
  const verified = c?.verified_unix ?? d.verified_unix
  const detail = (): string | null => {
    switch (state) {
      case 'unverified':
        return verified ? t('cloud.previously', { time: dateTime(verified * 1000, locale) }) : t('cloud.verifiedNever')
      case 'limited':
        return c?.access?.kind === 'unavailable' ? c.access.reason : (c?.error?.message ?? null)
      case 'offline':
        return t('cloud.test.offline')
      case 'failed':
        return c?.error?.message ?? null
      default:
        return null
    }
  }
  const why = detail()
  const rowRef = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const row = rowRef.current
    if (!asked || !row) return
    row.scrollIntoView?.({ block: 'nearest' })
    ;(row.querySelector<HTMLElement>('.btn-primary:not([disabled])') ?? row.querySelector<HTMLElement>('button:not([disabled])'))?.focus({ preventScroll: true })
  }, [asked])
  return (
    <div className="cloud-row" aria-label={d.label} ref={rowRef}>
      <ProviderMark provider={d.target.provider} size={ICON.emphasis} />
      <span className="cloud-row-name">
        <bdi>{d.label}</bdi>{' '}
        <span className="muted">
          · {t(`cloud.provider.${d.target.provider}` as MessageKey)}
          {account ? ' · ' : ''}
          <bdi dir="ltr">{account ?? ''}</bdi>
          {c?.server ? ' · ' : ''}
          <bdi dir="ltr">{c?.server ?? ''}</bdi>
        </span>
        <span className="cloud-row-detail muted" role="status">
          {access && <span>{t(access)}</span>}
          {state === 'connected' && c?.checked_unix && <span>{t('cloud.verifiedAt', { time: dateTime(c.checked_unix * 1000, locale) })}</span>}
          {c?.quota?.total ? <span>{t('cloud.quota', { used: bytes(c.quota.used ?? 0, locale), total: bytes(c.quota.total, locale) })}</span> : null}
          {why && (
            <span className={state === 'failed' || state === 'limited' ? 'warn-text' : undefined} dir="auto">
              {why}
            </span>
          )}
        </span>
      </span>
      <StatusChip status={state} />
      {d.attention === 'storage_full' && <span className="warn-text">{t('cloud.attention.full')}</span>}
      {again && <span className="warn-text">{t('cloud.attention.signIn')}</span>}
      <AutoSend d={d} />
      <span className="section-actions">
        {state === 'testing' ? (
          <button className="btn btn-sm" onClick={onCancelTest} aria-label={`${t('common.cancel')}: ${t('cloud.test')}`}>
            {t('common.cancel')}
          </button>
        ) : (
          <button className="btn btn-sm" disabled={busy || state === 'disconnecting'} aria-label={`${t('cloud.test')}: ${d.label}`} onClick={onTest}>
            {t('cloud.test')}
          </button>
        )}
        {again && (
          <button className="btn btn-sm btn-primary" disabled={busy} onClick={onReconnect}>
            {t(signsInOnItsPage(d.target.provider) ? 'cloud.reconnect' : 'cloud.list.newKeys')}
          </button>
        )}
        {browsable && (
          <button
            className="btn btn-sm btn-primary"
            disabled={state === 'disconnecting'}
            aria-label={`${t('explorer.browse')}: ${d.label}`}
            onClick={() => void openTool('cloud_explorer', t, { args: { destination: d.id } }).catch(() => undefined)}
          >
            <FolderOpen size={ICON.inline} aria-hidden="true" />
            {t('explorer.browse')}
          </button>
        )}
        <button className="btn btn-sm" disabled={busy || state === 'disconnecting'} aria-label={`${t('common.edit')}: ${d.label}`} onClick={onEdit}>
          {t('common.edit')}
        </button>
        <button className="btn btn-sm btn-ghost icon-only" aria-label={`${t('cloud.remove')}: ${d.label}`} title={t('cloud.remove')} disabled={busy || state === 'disconnecting'} onClick={onRemove}>
          <Trash2 size={ICON.inline} />
        </button>
      </span>
    </div>
  )
}

export function CloudPanel(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const toast = useToast()
  const ask = useConfirm()
  const [busy, run] = useRun()
  // The Core's statuses; opening the page checks what is unverified or stale.
  const connections = useCloudConnections(true)
  // A destination asked for when the window opened, or later while it is open.
  const [asked, setAsked] = useState<number | null>(() => destinationFrom(currentWindow().args))
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onWindowArgs((a) => {
      const d = destinationFrom(a)
      if (d !== null) setAsked(d)
    }).then((u) => (gone ? u() : (off = u)))
    return () => {
      gone = true
      off?.()
    }
  }, [])
  const [providers, setProviders] = useState<CloudProviderInfo[]>([])
  // The provider list could not be read: said, with Retry (GUI-107).
  const [providersFailed, setProvidersFailed] = useState<string | null>(null)
  // The field the Core would refuse, and its sentence (GUI-105).
  const [issue, setIssue] = useState<{ field: string; message: string } | null>(null)
  // Rules whose place was removed (GUI-104).
  const [orphans, setOrphans] = useState<string[]>([])
  const [flow, setFlow] = useState<Flow | null>(null)
  const [label, setLabel] = useState('')
  const [target, setTarget] = useState<CloudTarget>(blankTarget('google_drive'))
  const [conflict, setConflict] = useState<CloudConflict>('keep_both')
  const [preset, setPreset] = useState<S3Preset | null>(null)
  const [account, setAccount] = useState('')
  const [keyId, setKeyId] = useState('')
  const [secret, setSecret] = useState('')
  const [sessionToken, setSessionToken] = useState('')
  const [username, setUsername] = useState('')
  const [email, setEmail] = useState('')
  const [signIn, setSignIn] = useState<CloudSignInStart | null>(null)
  const [code, setCode] = useState('')
  const [connecting, setConnecting] = useState(false)
  const [connectError, setConnectError] = useState<{ text: string; detail: string } | null>(null)
  // A Test Connection of the form: running, and what it found.
  const [testing, setTesting] = useState(false)
  const [tested, setTested] = useState<{ handle: number | null; connection: CloudConnection } | null>(null)
  // Nextcloud: an app password typed instead of the browser sign-in.
  const [appPassword, setAppPassword] = useState(false)
  const flowTitle = useRef<HTMLHeadingElement>(null)
  // What had the focus when the flow opened: it gets it back when the flow
  // closes (GUI-109).
  const opener = useRef<HTMLElement | null>(null)
  const destinations = view.settings.cloud?.destinations ?? []
  const shipped = shippedProviders(providers)
  const info = flow?.provider ? providers.find((p) => p.provider === flow.provider) : undefined
  const presets = providers.find((p) => p.provider === 's3')?.presets ?? []

  const loadProviders = useCallback(() => {
    setProvidersFailed(null)
    void cloudApi
      .providers()
      .then(setProviders)
      .catch((e) => {
        setProviders([])
        setProvidersFailed(commandError(e, t).detail || commandError(e, t).text)
      })
  }, [t])
  useEffect(() => loadProviders(), [loadProviders])

  // Leaving the page ends any sign-in it started (GUI-106): a code left open
  // on a provider's page connects nothing after the user has gone.
  useEffect(() => () => void cloudApi.cancelAllSignIns().catch(() => undefined), [])

  const destinationCount = (view.settings.cloud?.destinations ?? []).length
  useEffect(() => {
    void cloudApi
      .rulesWithoutDestination()
      .then((r) => setOrphans(r.map((x) => x.name)))
      .catch(() => setOrphans([]))
  }, [destinationCount])

  // Each step of the guided flow takes the focus, so it is announced.
  const step = flow?.step
  useEffect(() => {
    if (step) flowTitle.current?.focus()
  }, [step])

  // A test speaks for the form as it was: any change, and it no longer does.
  useEffect(() => setTested(null), [target, label, keyId, secret, sessionToken, username, email])

  /** Forget every key, token, password and code that was typed (a refused connect too: they are typed again). */
  const forgetTyped = useCallback(() => {
    setKeyId('')
    setSecret('')
    setSessionToken('')
    setUsername('')
    setEmail('')
    setCode('')
    setConnectError(null)
    setTested(null)
  }, [])

  /** Forget everything secret, and any sign-in under way. */
  const forget = useCallback(() => {
    forgetTyped()
    setSignIn(null)
    setAppPassword(false)
  }, [forgetTyped])

  const close = useCallback(() => {
    if (signIn) void cloudApi.cancelSignIn(signIn.handle).catch(() => undefined)
    forget()
    setFlow(null)
    const back = opener.current
    opener.current = null
    // The opener may have been taken away while the flow was open (the
    // onboarding's "Add a service" is): then the one drawn again in its place,
    // by its id (GUI-109). The focus never falls to the page.
    window.setTimeout(() => {
      const target = back?.isConnected ? back : back?.id ? document.getElementById(back.id) : null
      target?.focus()
    }, 0)
  }, [signIn, forget])

  /** Open the flow, remembering what had the focus. */
  const open = (f: Flow): void => {
    if (!flow) opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null
    setFlow(f)
  }

  const choose = (p: CloudProvider, again: CloudDestination | null = null, edit = false): void => {
    forget()
    setIssue(null)
    if (again && edit) {
      setLabel(again.label)
      setTarget(again.target)
      setConflict(again.conflict)
      setPreset(null)
      open({ step: 2, provider: p, reconnect: null, edit: again.id })
      return
    }
    if (again) {
      setLabel(again.label)
      setTarget(again.target)
      setConflict(again.conflict)
      setPreset(null)
      open({ step: 3, provider: p, reconnect: again.id })
      return
    }
    setLabel('')
    setConflict('keep_both')
    setAccount('')
    const blank = blankTarget(p)
    if (blank.provider === 's3' && presets.length > 0) {
      const first = presets[0]
      setPreset(first)
      setTarget({ ...blank, region: first.region, path_style: first.path_style })
    } else {
      setPreset(null)
      setTarget(blank)
    }
    open({ step: 2, provider: p, reconnect: null })
  }

  const pickPreset = (p: S3Preset): void => {
    setPreset(p)
    if (target.provider === 's3') setTarget({ ...target, region: p.region, path_style: p.path_style, endpoint: p.endpoint ? '' : target.endpoint })
  }

  /** The target as the Core gets it: a preset's endpoint filled in, addresses trimmed. */
  const resolved = (): CloudTarget | null => {
    if (target.provider === 'nextcloud') return { ...target, server: target.server.trim() }
    if (target.provider === 'webdav') return { ...target, endpoint: target.endpoint.trim() }
    if (target.provider !== 's3' || flow?.reconnect !== null || flow?.edit) return target
    if (preset?.endpoint) {
      const endpoint = presetEndpoint(preset, target.region, account)
      if (!endpoint) return null
      return { ...target, endpoint, region: preset.endpoint.includes('{region}') ? target.region.trim() : preset.region }
    }
    const endpoint = target.endpoint.trim()
    return endpoint.startsWith('https://') && endpoint.length > 8 ? { ...target, endpoint } : null
  }

  const whereReady = (): boolean => {
    const r = resolved()
    if (!r) return false
    if (r.provider === 's3') return r.bucket.trim().length >= 3 && r.region.trim().length > 0
    if (r.provider === 'telegram') return r.chat_id.trim().length > 0
    if (r.provider === 'nextcloud') return r.server.startsWith('https://') && r.server.length > 8
    if (r.provider === 'webdav') return r.endpoint.startsWith('https://') && r.endpoint.length > 8
    return true
  }

  const name = (): string => label.trim() || (flow?.provider ? providerName(t, flow.provider) : '')
  const input = () => ({ label: name(), target: resolved() ?? target, conflict })

  /**
   * Step 2's Next (or Save, editing): the Core says first what it would
   * refuse, in which field, before any service is asked (GUI-105). Editing,
   * the change is saved at once; a change of place is checked with the
   * stored keys, and refused while an export to it is running (GUI-100).
   */
  const next = async (): Promise<void> => {
    if (!flow) return
    setIssue(null)
    let found: { field: string; message: string } | null = null
    try {
      found = await cloudApi.checkDestination(input())
    } catch (e) {
      found = { field: 'provider', message: commandError(e, t).text }
    }
    if (found) {
      setIssue(found)
      const el = document.getElementById(FIELD_INPUT[found.field] ?? '')
      el?.focus()
      return
    }
    if (flow.edit) {
      const id = flow.edit
      if (await run(() => cloudApi.update(id, input()))) {
        toast(t('cloud.saved'), 'ok')
        setFlow(null)
      }
      return
    }
    setFlow({ ...flow, step: 3 })
  }

  const finished = (connected: string): void => {
    forget()
    toast(t('cloud.connected'), 'ok')
    setFlow((f) => (f ? { ...f, step: 4, done: connected } : f))
  }

  /** The secret the form holds, for a test or a connect; `null` while it is incomplete. */
  const typedSecret = (): CloudSecretInput | null => {
    switch (info?.sign_in) {
      case 'keys': {
        const token = sessionToken.trim()
        return keyId.trim() && secret ? { kind: 's3_keys', access_key_id: keyId.trim(), secret_access_key: secret, ...(token ? { session_token: token } : {}) } : null
      }
      case 'bot_token':
        return secret.trim() ? { kind: 'bot_token', token: secret.trim() } : null
      case 'user_password':
      case 'server_login':
        return username.trim() && secret ? { kind: 'webdav_password', username: username.trim(), password: secret } : null
      case 'email_password':
        return email.trim() && secret ? { kind: 'mediafire_password', email: email.trim(), password: secret } : null
      default:
        return null
    }
  }

  /**
   * Test Connection: the Core checks the typed credentials with the service,
   * read-only, and saves nothing. A verified test is what Connect then
   * saves, without sending the password again.
   */
  const testForm = async (): Promise<void> => {
    const s = typedSecret()
    if (!flow || !s || testing) return
    setTesting(true)
    setConnectError(null)
    setTested(null)
    try {
      const r = await cloudApi.testConnection(input(), s)
      setTested({ handle: r.handle ?? null, connection: r.connection })
    } catch (e) {
      setConnectError(commandError(e, t))
    } finally {
      setTesting(false)
    }
  }

  /**
   * Keys, a token or a password, checked by the Core against the service. A
   * refusal is said here, under the fields, with the service's own reason in
   * full — not in a toast that is gone in seconds — and only the secret is
   * cleared: the key ID, user name, bucket and chat stay, so trying again is
   * one paste (GUI-095).
   */
  const connectWithSecret = async (s: CloudSecretInput, connected: string): Promise<void> => {
    if (!flow || connecting) return
    setConnecting(true)
    setConnectError(null)
    try {
      await cloudApi.addWithSecret(input(), s, flow.reconnect)
      finished(connected)
    } catch (e) {
      setConnectError(commandError(e, t))
      setSecret('')
      setSessionToken('')
    } finally {
      setConnecting(false)
    }
  }

  const connect = async (): Promise<void> => {
    if (!flow || !info) return
    const connected = name()
    const typed = typedSecret()
    if (typed) {
      // What a test verified is saved as it was verified.
      await connectWithSecret(tested?.handle ? { kind: 'tested', handle: tested.handle } : typed, connected)
      return
    }
    let started: CloudSignInStart | null = null
    if (await run(async () => (started = await cloudApi.beginSignIn(input(), flow.reconnect)))) {
      setSignIn(started)
      if (started) void invoke('cloud_open_sign_in', { handle: (started as CloudSignInStart).handle }).catch(() => undefined)
    }
  }

  // A device or browser sign-in finishes on the provider's page: ask the
  // Core how it went until it is over.
  const connectedName = name()
  useEffect(() => {
    if (signIn?.kind !== 'device' && signIn?.kind !== 'browser') return
    const handle = signIn.handle
    const timer = window.setInterval(() => {
      void cloudApi.signInState(handle).then((s) => {
        if (!s || s.state === 'waiting') return
        window.clearInterval(timer)
        if (s.state === 'connected') finished(connectedName)
        else {
          toast(s.state === 'failed' ? s.message : t(s.state === 'denied' ? 'cloud.denied' : 'cloud.expired'), 'warn')
          setSignIn(null)
        }
      })
    }, 2000)
    return () => window.clearInterval(timer)
    // Polls for one sign-in; restarting it on every keystroke would not help.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signIn])

  const finishCode = async (): Promise<void> => {
    if (signIn?.kind !== 'paste_code') return
    const connected = name()
    if (await run(() => cloudApi.finishSignIn(signIn.handle, code.trim()))) finished(connected)
    else setCode('')
  }

  const remove = async (d: CloudDestination): Promise<void> => {
    // What else it changes, said before it does (GUI-104, GUI-110): the rules
    // that send here, and what happens to the access VoltGet was given.
    const rules = await cloudApi.destinationRules(d.id).catch(() => [])
    const onRemove = providers.find((p) => p.provider === d.target.provider)?.facts?.on_remove
    const detail = [
      rules.length ? t('cloud.removeRules', { names: rules.map((r) => r.name).join(', ') }) : '',
      onRemove ? t(`cloud.onRemove.${onRemove}` as MessageKey, { provider: providerName(t, d.target.provider) }) : ''
    ]
      .filter(Boolean)
      .join(' ')
    const i = await ask({
      title: t('cloud.remove'),
      body: t('cloud.removeBody', { name: d.label }),
      detail: detail || undefined,
      tone: 'warn',
      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('cloud.remove'), kind: 'danger' }],
      cancelIndex: 0
    })
    if (i === 1) await run(() => cloudApi.remove(d.id))
  }

  /** Test a saved place now; its row says what was found (no dialog, no toast). */
  const testSaved = (id: number): void => {
    void cloudApi
      .testDestination(id)
      .then(noteCloudConnection)
      .catch((e) => toast(commandError(e, t).text, 'warn'))
  }

  const limitKb = view.settings.cloud?.upload_limit_bps ? Math.round(view.settings.cloud.upload_limit_bps / 1024) : 0
  const connectable = shipped.filter((p) => p.sign_in !== 'unavailable')
  const telegramShipped = shipped.some((p) => p.provider === 'telegram')
  const title = (f: Flow): string =>
    f.step === 1 ? t('cloud.flow.choose') : f.step === 2 ? t('cloud.flow.where') : f.step === 3 ? t('cloud.flow.signIn') : t('cloud.flow.done', { name: f.done ?? '' })
  const typed = typedSecret()
  const secretKinds = info?.sign_in === 'keys' || info?.sign_in === 'bot_token' || info?.sign_in === 'user_password' || info?.sign_in === 'email_password' || (info?.sign_in === 'server_login' && appPassword)

  return (
    <>
      {destinations.length === 0 && !flow && (
        <section className="cloud-onboard subform" aria-labelledby="cl-onboard">
          <h2 id="cl-onboard" className="subform-title">
            {t('cloud.onboard.title')}
          </h2>
          <ol className="cloud-steps">
            <li>{t('cloud.onboard.step1')}</li>
            <li>{t('cloud.onboard.step2')}</li>
            <li>{t('cloud.onboard.step3')}</li>
          </ol>
          <div className="section-actions start">
            <button id="cl-onboard-cta" className="btn btn-primary" disabled={connectable.length === 0} onClick={() => open({ step: 1, provider: null, reconnect: null })}>
              {t('cloud.onboard.cta')}
            </button>
          </div>
        </section>
      )}

      <Section title={t('cloud.services.title')} help={t('cloud.help')}>
        {providersFailed !== null && (
          <div className="notice error" role="alert">
            <AlertTriangle size={ICON.inline} aria-hidden="true" />
            <span>
              {t('cloud.providersFailed')}
              {providersFailed && (
                <small className="mono" dir="ltr">
                  {providersFailed}
                </small>
              )}
            </span>
            <button className="btn btn-sm" onClick={loadProviders}>
              {t('common.retry')}
            </button>
          </div>
        )}
        {orphans.length > 0 && (
          <div className="notice" role="status">
            <AlertTriangle size={ICON.inline} aria-hidden="true" />
            <span>{t('cloud.rulesOrphaned', { names: orphans.join(', ') })}</span>
          </div>
        )}
        <ul className="cloud-cards">
          {shipped.map((p) => (
            <ProviderCard key={p.provider} info={p} status={providerStatus(p, destinations, connections)} onStart={() => choose(p.provider)} />
          ))}
        </ul>
      </Section>

      {flow && (
        <section
          className="cloud-flow subform"
          aria-labelledby="cl-flow-title"
          onKeyDown={(e) => {
            // Escape leaves the flow, forgetting what was typed (GUI-109).
            if (e.key === 'Escape' && !e.defaultPrevented) {
              e.preventDefault()
              e.stopPropagation()
              close()
            }
          }}
        >
          {flow.step < 4 && !flow.edit && <p className="muted cloud-flow-step">{t('cloud.flow.step', { step: flow.step, total: STEPS })}</p>}
          <h2 id="cl-flow-title" className="subform-title" tabIndex={-1} ref={flowTitle}>
            {title(flow)}
          </h2>

          {flow.step === 1 && (
            <>
              <div className="cloud-choose" role="group" aria-labelledby="cl-flow-title">
                {connectable.map((p) => (
                  <button key={p.provider} className="btn" onClick={() => choose(p.provider)}>
                    {providerName(t, p.provider)}
                  </button>
                ))}
              </div>
              <div className="section-actions start">
                <button className="btn btn-ghost" onClick={close}>
                  {t('common.cancel')}
                </button>
              </div>
            </>
          )}

          {flow.step === 2 && flow.provider && (
            <>
              <Field label={t('cloud.name')} htmlFor="cl-name">
                <input id="cl-name" className="input" maxLength={60} placeholder={providerName(t, flow.provider)} aria-invalid={issue?.field === 'label' || undefined} aria-describedby={issue?.field === 'label' ? 'cl-issue' : undefined} value={label} onChange={(e) => setLabel(e.target.value)} />
              </Field>
              <WhereFields target={target} onChange={setTarget} presets={presets} preset={preset} onPreset={pickPreset} account={account} onAccount={setAccount} issue={issue?.field} serverLocked={!!flow.edit} />
              <details className="cloud-details">
                <summary>{t('cloud.advanced.title')}</summary>
                {info?.facts?.conflict_fail && (
                  <Field label={t('cloud.conflict.label')} help={flow.provider === 'google_drive' ? t('cloud.conflict.driveNote') : undefined} htmlFor="cl-conflict">
                    <select id="cl-conflict" className="input" value={conflict} onChange={(e) => setConflict(e.target.value as CloudConflict)}>
                      <option value="keep_both">{t('cloud.conflict.keepBoth')}</option>
                      <option value="fail">{t('cloud.conflict.fail')}</option>
                    </select>
                  </Field>
                )}
                {target.provider === 's3' && (!preset || !preset.endpoint) && (
                  <label className="check-row">
                    <input type="checkbox" checked={target.path_style} onChange={(e) => setTarget({ ...target, path_style: e.target.checked })} />
                    <span>{t('cloud.s3.pathStyle')}</span>
                  </label>
                )}
                {target.provider === 'telegram' && (
                  <Field label={t('cloud.telegram.server')} htmlFor="cl-tgserver">
                    <input
                      id="cl-tgserver"
                      className="input"
                      dir="ltr"
                      placeholder="https://"
                      value={target.api_base ?? ''}
                      onChange={(e) => setTarget({ ...target, api_base: e.target.value.trim() || null })}
                    />
                  </Field>
                )}
              </details>
              {issue && (
                <p id="cl-issue" className="field-error" role="alert">
                  {issue.message}
                </p>
              )}
              <div className="section-actions start">
                {flow.edit ? (
                  <button className="btn btn-ghost" onClick={close}>
                    {t('common.cancel')}
                  </button>
                ) : (
                  <button className="btn btn-ghost" onClick={() => setFlow({ ...flow, step: 1, provider: null })}>
                    {t('cloud.flow.back')}
                  </button>
                )}
                <button className="btn btn-primary" disabled={busy || !whereReady()} onClick={() => void next()}>
                  {flow.edit ? t('common.save') : t('cloud.flow.next')}
                </button>
              </div>
            </>
          )}

          {flow.step === 3 && flow.provider && info && (
            <>
              <p className="cloud-trust">
                <Glyph icon={ShieldCheck} size={ICON.inline} />
                <span>
                  {t('cloud.trust')}
                  {signsInOnItsPage(flow.provider) && !secretKinds ? ' · ' + t('cloud.trust.ownPage', { provider: providerName(t, flow.provider) }) : ''}
                </span>
              </p>
              {signIn?.kind === 'device' ? (
                <div role="status">
                  <p>{t('cloud.device', { code: signIn.user_code })}</p>
                  <p className="cloud-code" dir="ltr">
                    {signIn.user_code}
                  </p>
                  <div className="section-actions start">
                    <button className="btn" onClick={() => void invoke('cloud_open_sign_in', { handle: signIn.handle })}>
                      {t('cloud.openPage')}
                    </button>
                    <button className="btn btn-ghost" onClick={close}>
                      {t('common.cancel')}
                    </button>
                  </div>
                </div>
              ) : signIn?.kind === 'browser' ? (
                <div role="status">
                  <p className="cloud-waiting">
                    <Glyph icon={Loader2} size={ICON.inline} /> {t('cloud.nc.waiting')}
                  </p>
                  <div className="section-actions start">
                    <button className="btn" onClick={() => void invoke('cloud_open_sign_in', { handle: signIn.handle })}>
                      {t('cloud.openPage')}
                    </button>
                    <button className="btn btn-ghost" onClick={close}>
                      {t('common.cancel')}
                    </button>
                  </div>
                </div>
              ) : signIn?.kind === 'paste_code' ? (
                <>
                  <p>{t(flow.provider === 'box' ? 'cloud.paste.state' : 'cloud.paste')}</p>
                  <Field label={t('cloud.code')} htmlFor="cl-code">
                    <input id="cl-code" className="input" dir="ltr" autoComplete="off" spellCheck={false} value={code} onChange={(e) => setCode(e.target.value)} />
                  </Field>
                  <div className="section-actions start">
                    <button className="btn" onClick={() => void invoke('cloud_open_sign_in', { handle: signIn.handle })}>
                      {t('cloud.openPage')}
                    </button>
                    <button className="btn btn-primary" disabled={busy || !code.trim()} onClick={() => void finishCode()}>
                      {t('cloud.finish')}
                    </button>
                    <button className="btn btn-ghost" onClick={close}>
                      {t('common.cancel')}
                    </button>
                  </div>
                </>
              ) : (
                <>
                  {info.sign_in === 'server_login' && !appPassword && (
                    <>
                      <p className="muted">{t('cloud.nc.browserHint')}</p>
                      <div className="section-actions start">
                        <button className="btn btn-primary" disabled={busy} onClick={() => void connect()}>
                          <Glyph icon={LogIn} size={ICON.inline} />
                          {t('cloud.nc.browser')}
                        </button>
                        <button className="btn btn-ghost" onClick={() => setAppPassword(true)}>
                          {t('cloud.nc.orAppPassword')}
                        </button>
                      </div>
                    </>
                  )}
                  {info.sign_in === 'keys' && (
                    <>
                      <Field label={t('cloud.s3.keyId')} htmlFor="cl-key">
                        <input id="cl-key" className="input" dir="ltr" autoComplete="off" spellCheck={false} value={keyId} onChange={(e) => setKeyId(e.target.value)} />
                      </Field>
                      <Field label={t('cloud.s3.secret')} htmlFor="cl-secret">
                        <input id="cl-secret" className="input" type="password" autoComplete="off" value={secret} aria-invalid={!!connectError || undefined} aria-describedby={connectError ? 'cl-refused' : undefined} onChange={(e) => setSecret(e.target.value)} />
                      </Field>
                      <Field label={t('cloud.s3.sessionToken')} help={t('cloud.s3.sessionTokenHelp')} htmlFor="cl-session">
                        <input id="cl-session" className="input" type="password" autoComplete="off" value={sessionToken} onChange={(e) => setSessionToken(e.target.value)} />
                      </Field>
                      <p className="muted">{t('cloud.s3.permissions')}</p>
                    </>
                  )}
                  {info.sign_in === 'bot_token' && (
                    <Field label={t('cloud.telegram.token')} help={t('cloud.telegram.tokenHelp')} htmlFor="cl-token">
                      <input id="cl-token" className="input" type="password" autoComplete="off" value={secret} aria-invalid={!!connectError || undefined} aria-describedby={connectError ? 'cl-refused' : undefined} onChange={(e) => setSecret(e.target.value)} />
                    </Field>
                  )}
                  {(info.sign_in === 'user_password' || (info.sign_in === 'server_login' && appPassword)) && (
                    <>
                      <Field label={t('cloud.dav.user')} htmlFor="cl-user">
                        <input id="cl-user" className="input" dir="ltr" autoComplete="off" spellCheck={false} value={username} onChange={(e) => setUsername(e.target.value)} />
                      </Field>
                      <Field label={t('cloud.dav.password')} htmlFor="cl-password">
                        <input id="cl-password" className="input" type="password" autoComplete="off" value={secret} aria-invalid={!!connectError || undefined} aria-describedby={connectError ? 'cl-refused' : undefined} onChange={(e) => setSecret(e.target.value)} />
                      </Field>
                      <TwoFactorHelp />
                    </>
                  )}
                  {info.sign_in === 'email_password' && (
                    <>
                      <Field label={t('cloud.mf.email')} htmlFor="cl-email">
                        <input id="cl-email" className="input" dir="ltr" type="email" autoComplete="off" spellCheck={false} value={email} onChange={(e) => setEmail(e.target.value)} />
                      </Field>
                      <Field label={t('cloud.mf.password')} help={t('cloud.mf.passwordHint')} htmlFor="cl-password">
                        <input id="cl-password" className="input" type="password" autoComplete="off" value={secret} aria-invalid={!!connectError || undefined} aria-describedby={connectError ? 'cl-refused' : undefined} onChange={(e) => setSecret(e.target.value)} />
                      </Field>
                    </>
                  )}
                  {tested && <TestResult c={tested.connection} provider={flow.provider} />}
                  {connectError && (
                    <div id="cl-refused" className="notice error" role="alert">
                      <span>
                        {connectError.text}
                        {connectError.detail && (
                          <small className="mono" dir="ltr">
                            {connectError.detail}
                          </small>
                        )}
                      </span>
                    </div>
                  )}
                  <div className="section-actions start">
                    {flow.reconnect === null && (
                      <button
                        className="btn btn-ghost"
                        onClick={() => {
                          forgetTyped()
                          setFlow({ ...flow, step: 2 })
                        }}
                      >
                        {t('cloud.flow.back')}
                      </button>
                    )}
                    {secretKinds && (
                      <button className="btn" disabled={busy || connecting || testing || !typed} aria-busy={testing || undefined} onClick={() => void testForm()}>
                        {testing && <Glyph icon={Loader2} size={ICON.inline} />}
                        {t(testing ? 'cloud.status.testing' : 'cloud.test')}
                      </button>
                    )}
                    {(secretKinds || (info.sign_in !== 'server_login' && !secretKinds)) && (
                      <button className="btn btn-primary" disabled={busy || connecting || testing || (secretKinds && !typed)} onClick={() => void connect()}>
                        {t(secretKinds ? 'cloud.finish' : 'cloud.signIn')}
                      </button>
                    )}
                    <button className="btn btn-ghost" onClick={close}>
                      {t('common.cancel')}
                    </button>
                  </div>
                </>
              )}
            </>
          )}

          {flow.step === 4 && (
            <>
              <p role="status">{t('cloud.flow.doneHint')}</p>
              <div className="section-actions start">
                <button className="btn btn-primary" onClick={close}>
                  {t('common.close')}
                </button>
              </div>
            </>
          )}
        </section>
      )}

      {destinations.length > 0 && (
        <Section title={t('cloud.title')}>
          {destinations.map((d) => (
            <DestinationRow
              key={d.id}
              d={d}
              c={connections.get(d.id)}
              busy={busy}
              asked={asked === d.id}
              onTest={() => testSaved(d.id)}
              onCancelTest={() => void cloudApi.cancelTest(d.id).catch(() => undefined)}
              onReconnect={() => choose(d.target.provider, d)}
              onEdit={() => choose(d.target.provider, d, true)}
              onRemove={() => void remove(d)}
            />
          ))}
        </Section>
      )}

      <details className="cloud-details cloud-how" open={destinations.length === 0}>
        <summary>{t('cloud.how.title')}</summary>
        <ul>
          <li>{t('cloud.how.after')}</li>
          <li>{t('cloud.how.verified')}</li>
          <li>{t('cloud.how.localStays')}</li>
          <li>{t('cloud.how.separate')}</li>
          <li>{t('cloud.how.test')}</li>
          {telegramShipped && <li>{t('cloud.how.chat')}</li>}
        </ul>
      </details>

      <details className="cloud-details">
        <summary>{t('cloud.advanced.exports')}</summary>
        <Field label={t('cloud.concurrent')} help={t('cloud.concurrentHelp')} htmlFor="cl-conc">
          <select
            id="cl-conc"
            className="input narrow"
            value={view.settings.cloud?.max_concurrent ?? 2}
            onChange={(e) => void run(() => cloudApi.setSettings(Number(e.target.value), view.settings.cloud?.upload_limit_bps ?? null))}
          >
            {[1, 2, 3, 4].map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
        </Field>
        <Field label={t('cloud.uploadLimit')} help={t('cloud.uploadLimitHelp')} htmlFor="cl-limit">
          <span className="input-row">
            <input
              id="cl-limit"
              className="input narrow"
              type="number"
              min={0}
              defaultValue={limitKb}
              onBlur={(e) => void run(() => cloudApi.setSettings(view.settings.cloud?.max_concurrent ?? null, Number(e.target.value) > 0 ? Number(e.target.value) * 1024 : null))}
            />
            <span className="muted">{t('rules.kbps')}</span>
          </span>
        </Field>
      </details>
    </>
  )
}
