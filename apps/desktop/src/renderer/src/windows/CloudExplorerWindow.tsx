// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Cloud File Explorer: a connected Nextcloud or WebDAV account's files,
 * managed in VoltGet without a browser.
 *
 * Opened from the account's row on the Cloud page (Browse files). One
 * window; the account it shows can be switched in its header.
 *
 * What it does is the Core's (`cloud_explorer`): every listing, change,
 * upload and download is a Core command, every status is the Core's word,
 * and nothing here keeps a credential or names a local file to upload (the
 * shell's pickers and the files Windows hands over on a drop do).
 *
 *   header      the account: its mark, name, live status, Test Connection
 *   toolbar     back · forward · up · the path · search · refresh
 *   actions     upload · new folder · download · rename · move · delete
 *   list        a virtual grid: checkbox, name, size, modified, type
 *   details     the selected item's facts (toggle)
 *   transfers   this account's uploads and downloads, with progress
 *   status      counts, selection, quota, what Delete does here
 *
 * Keyboard: arrows, Home/End, PageUp/PageDown move (Shift extends, Ctrl
 * moves without selecting, Space toggles); Ctrl+A selects all; Enter opens a
 * folder or downloads a file; Backspace or Alt+↑ goes up; Alt+←/→ go back
 * and forward; F2 renames; Delete deletes (after asking); F5 refreshes;
 * Ctrl+F searches; Shift+F10 or the menu key opens the context menu;
 * typing a name's first letters jumps to it.
 */

import { useCallback, useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react'
import {
  ArrowDownToLine,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  ArrowUpFromLine,
  ChevronDown,
  ChevronRight,
  CloudOff,
  Download,
  Folder,
  FolderInput,
  FolderOpen,
  FolderPlus,
  FolderUp,
  Home,
  Info,
  Loader2,
  LogIn,
  PanelRight,
  Pencil,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldAlert,
  Trash2,
  Upload,
  X
} from 'lucide-react'
import { listen } from '@tauri-apps/api/event'
import { useI18n, type MessageKey, type T } from '../i18n'
import { bytes, clock, dateTime, integer, ltr, rate } from '../i18n/format'
import { useCore } from '../app/context'
import { openTool } from '../app/windows'
import { noteCloudConnection, useCloudConnections } from '../app/cloudConnections'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { Menu, type MenuEntry } from '../ui/Menu'
import { ICON } from '../ui/icons'
import { ProviderMark } from '../ui/ProviderMark'
import { FileKindIcon } from '../ui/FileKindIcon'
import { useFocusTrap } from '../ui/focusTrap'
import { chooseFolder, core, currentWindow, onWindowArgs, revealDownload } from '../tauri/native'
import { cloudApi, type CloudDestination } from '../tauri/cloud'
import {
  EV_CLOUD_TRANSFER,
  explorerApi,
  explorerError,
  isFinished,
  newOp,
  onExplorerDrag,
  type DragNews,
  type ExplorerAccount,
  type ExplorerError,
  type ItemRef,
  type Listing,
  type Outcome,
  type RemoteItem,
  type RemotePath,
  type TransferSummary,
  type UploadConflict
} from '../tauri/explorer'
import type { DownloadItem } from '../tauri/store'
import { destinationStatus } from '../model/cloud'
import {
  NO_SELECTION,
  clickSelect,
  crumbs,
  extension,
  filterItems,
  keyOf,
  kindOf,
  nameProblem,
  parentOf,
  pruneSelection,
  samePath,
  selectAll,
  sortItems,
  stemEnd,
  stepSelect,
  toggleSelect,
  totals,
  uploadRow,
  within,
  type NameProblem,
  type Selection,
  type Sort,
  type SortKey,
  type Step
} from '../model/explorer'
import { Frame } from './Frame'
import { StatusChip } from './CloudPanel'

/** A row's height in pixels; the list is drawn for what is in view. */
export const ROW_H = 32
const OVERSCAN = 10
const CONFLICT_KEY = 'voltget.explorer.conflict'

const browsable = (d: CloudDestination): boolean => d.target.provider === 'nextcloud' || d.target.provider === 'webdav'

const refOf = (i: RemoteItem): ItemRef => ({ path: i.path, folder: i.folder, size: i.size ?? null, etag: i.etag ?? null, checksums: i.checksums ?? {} })

function errorText(e: ExplorerError, t: T): string {
  return t(`explorer.error.${e.code}` as MessageKey)
}

function readConflict(): UploadConflict {
  try {
    const v = localStorage.getItem(CONFLICT_KEY)
    return v === 'skip' || v === 'replace' ? v : 'keep_both'
  } catch {
    return 'keep_both'
  }
}

function destinationArg(args: unknown): number | null {
  const d = (args as { destination?: unknown } | null)?.destination
  return typeof d === 'number' && Number.isInteger(d) ? d : null
}

// ── small parts ───────────────────────────────────────────────────────────

function ToolButton({ icon: Icon, label, onClick, disabled, primary, pressed, menu }: { icon: typeof Folder; label: string; onClick: (e: React.MouseEvent<HTMLButtonElement>) => void; disabled?: boolean; primary?: boolean; pressed?: boolean; menu?: boolean }): JSX.Element {
  return (
    <button type="button" className={'btn btn-sm x-tool' + (primary ? ' btn-primary' : '')} disabled={disabled} onClick={onClick} aria-pressed={pressed} aria-haspopup={menu ? 'menu' : undefined}>
      <Icon size={ICON.inline} aria-hidden="true" />
      <span>{label}</span>
      {menu && <ChevronDown size={ICON.inline} aria-hidden="true" />}
    </button>
  )
}

function IconButton({ icon: Icon, label, onClick, disabled }: { icon: typeof Folder; label: string; onClick: () => void; disabled?: boolean }): JSX.Element {
  return (
    <button type="button" className="btn btn-sm btn-ghost icon-only" aria-label={label} title={label} disabled={disabled} onClick={onClick}>
      <Icon size={ICON.inline} aria-hidden="true" />
    </button>
  )
}

/** A thin progress bar with its value for assistive technology. */
function Bar({ fraction, label, state }: { fraction: number | null; label: string; state?: 'error' | 'done' | 'wait' }): JSX.Element {
  const f = fraction === null ? null : Math.max(0, Math.min(1, fraction))
  return (
    <div className={'x-bar' + (state ? ` is-${state}` : '') + (f === null ? ' is-indeterminate' : '')} role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={f === null ? undefined : Math.round(f * 100)}>
      <span style={{ width: f === null ? undefined : `${f * 100}%` }} />
    </div>
  )
}

// ── dialogs ───────────────────────────────────────────────────────────────

function Modal({ title, children, actions, onClose, wide }: { title: string; children: ReactNode; actions: ReactNode; onClose: () => void; wide?: boolean }): JSX.Element {
  const box = useRef<HTMLDivElement>(null)
  useFocusTrap(box)
  const id = useId()
  return (
    <div className="backdrop" onClick={onClose}>
      <div
        ref={box}
        className={'dialog x-dialog' + (wide ? ' is-wide' : '')}
        role="dialog"
        aria-modal="true"
        aria-labelledby={id}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            e.stopPropagation()
            onClose()
          }
        }}
      >
        <h2 className="dialog-title" id={id}>
          {title}
        </h2>
        {children}
        <div className="actions">{actions}</div>
      </div>
    </div>
  )
}

const PROBLEM_KEY: Record<NameProblem, MessageKey> = {
  empty: 'explorer.name.empty',
  dots: 'explorer.name.dots',
  slash: 'explorer.name.slash',
  control: 'explorer.name.control',
  long: 'explorer.name.long',
  taken: 'explorer.name.taken'
}

/** New folder, or Rename: one name, checked as it is typed. */
function NameDialog({ title, initial, folder, siblings, confirm, onSubmit, onClose }: { title: string; initial: string; folder: boolean; siblings: string[]; confirm: string; onSubmit: (name: string) => Promise<ExplorerError | null>; onClose: () => void }): JSX.Element {
  const { t } = useI18n()
  const [name, setName] = useState(initial)
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState<ExplorerError | null>(null)
  const input = useRef<HTMLInputElement>(null)
  const errId = useId()
  useEffect(() => {
    const el = input.current
    if (!el) return
    el.focus()
    el.setSelectionRange(0, stemEnd(initial, folder))
  }, [initial, folder])
  const problem = nameProblem(name, siblings, initial || undefined)
  const unchanged = initial !== '' && name.trim() === initial
  const submit = async (): Promise<void> => {
    if (problem || unchanged || busy) return
    setBusy(true)
    const e = await onSubmit(name.trim())
    setBusy(false)
    if (e) setFailed(e)
    else onClose()
  }
  const message = problem && name !== '' ? t(PROBLEM_KEY[problem]) : failed ? `${errorText(failed, t)} ${failed.message}` : null
  return (
    <Modal
      title={title}
      onClose={onClose}
      actions={
        <>
          <button className="btn btn-secondary" onClick={onClose}>
            {t('common.cancel')}
          </button>
          <button className={'btn btn-primary' + (busy ? ' is-pending' : '')} disabled={!!problem || unchanged || busy} onClick={() => void submit()}>
            {busy && <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />}
            {confirm}
          </button>
        </>
      }
    >
      <label className="x-name">
        <span className="field-label">{t('explorer.name.label')}</span>
        <input
          ref={input}
          className={'input' + (message ? ' invalid' : '')}
          value={name}
          dir="auto"
          spellCheck={false}
          aria-invalid={!!message}
          aria-describedby={message ? errId : undefined}
          onChange={(e) => {
            setName(e.target.value)
            setFailed(null)
          }}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault()
              void submit()
            }
          }}
        />
      </label>
      {message && (
        <p className="field-error" id={errId} role="alert">
          {message}
        </p>
      )}
    </Modal>
  )
}

/** Move to…: browse the account's folders and choose one. */
function MoveDialog({ destination, items, start, onMove, onClose }: { destination: number; items: RemoteItem[]; start: RemotePath; onMove: (into: RemotePath) => void; onClose: () => void }): JSX.Element {
  const { t, locale } = useI18n()
  const [at, setAt] = useState<RemotePath>(start)
  const [folders, setFolders] = useState<RemoteItem[] | null>(null)
  const [failed, setFailed] = useState<ExplorerError | null>(null)
  useEffect(() => {
    let live = true
    setFolders(null)
    setFailed(null)
    explorerApi
      .list(destination, at)
      .then((l) => live && setFolders(sortItems(l.items.filter((i) => i.folder), { key: 'name', desc: false }, locale)))
      .catch((e) => live && setFailed(explorerError(e)))
    return () => {
      live = false
    }
  }, [destination, at, locale])
  // Not into itself or below it, and not where it already is.
  const intoSelf = items.some((i) => i.folder && within(at, i.path))
  const already = items.every((i) => samePath(parentOf(i.path), at))
  const why = intoSelf ? t('explorer.move.intoSelf') : already ? t('explorer.move.already') : null
  return (
    <Modal
      wide
      title={t('explorer.move.title', { count: items.length })}
      onClose={onClose}
      actions={
        <>
          <button className="btn btn-secondary" onClick={onClose}>
            {t('common.cancel')}
          </button>
          <button className="btn btn-primary" disabled={!!why || folders === null} onClick={() => onMove(at)}>
            {t('explorer.move.here')}
          </button>
        </>
      }
    >
      <nav className="x-crumbs is-small" aria-label={t('explorer.path')}>
        <button className="x-crumb" onClick={() => setAt([])}>
          <Home size={ICON.inline} aria-hidden="true" />
          <span>{t('explorer.root')}</span>
        </button>
        {at.map((seg, i) => (
          <span key={i} className="x-crumb-wrap">
            <ChevronRight size={ICON.inline} className="x-crumb-sep flip-rtl" aria-hidden="true" />
            <button className="x-crumb" onClick={() => setAt(at.slice(0, i + 1))}>
              <bdi>{seg}</bdi>
            </button>
          </span>
        ))}
      </nav>
      <div className="x-move-list" role="listbox" aria-label={t('explorer.move.folders')}>
        {failed && <p className="warn-text">{errorText(failed, t)}</p>}
        {folders === null && !failed && (
          <p className="muted x-move-wait">
            <Loader2 size={ICON.inline} className="spin" aria-hidden="true" /> {t('explorer.loading')}
          </p>
        )}
        {folders?.length === 0 && <p className="muted x-move-wait">{t('explorer.move.noFolders')}</p>}
        {folders?.map((f) => {
          const blocked = items.some((i) => i.folder && within(f.path, i.path))
          return (
            <button key={keyOf(f.path)} role="option" aria-selected={false} className="x-move-row" disabled={blocked} onDoubleClick={() => setAt(f.path)} onClick={() => setAt(f.path)}>
              <Folder size={ICON.inline} aria-hidden="true" />
              <bdi>{f.name}</bdi>
            </button>
          )
        })}
      </div>
      {why && <p className="muted">{why}</p>}
    </Modal>
  )
}

/** What a bulk action did, item by item, when not everything worked. */
function ReportDialog({ title, outcomes, onClose }: { title: string; outcomes: { name: string; error: ExplorerError; extra?: string }[]; onClose: () => void }): JSX.Element {
  const { t } = useI18n()
  return (
    <Modal
      wide
      title={title}
      onClose={onClose}
      actions={
        <button className="btn btn-primary" onClick={onClose}>
          {t('common.close')}
        </button>
      }
    >
      <ul className="x-report">
        {outcomes.slice(0, 200).map((o, i) => (
          <li key={i}>
            <bdi className="x-report-name">{o.name}</bdi>
            <span className="warn-text">{errorText(o.error, t)}</span>
            {o.extra && <span className="muted">{o.extra}</span>}
          </li>
        ))}
      </ul>
      {outcomes.length > 200 && <p className="muted">{t('explorer.report.more', { count: outcomes.length - 200 })}</p>}
    </Modal>
  )
}

// ── transfers ─────────────────────────────────────────────────────────────

const UPLOAD_STATE_KEY: Record<TransferSummary['state'], MessageKey> = {
  queued: 'explorer.transfer.queued',
  running: 'explorer.transfer.uploading',
  verifying: 'explorer.transfer.verifying',
  retrying: 'explorer.transfer.retrying',
  completed: 'explorer.transfer.uploaded',
  skipped: 'explorer.transfer.skipped',
  failed: 'explorer.transfer.failed',
  cancelled: 'explorer.transfer.cancelled'
}

const DOWNLOAD_ACTIVE = new Set(['queued', 'probing', 'downloading', 'verifying'])

function TransfersPanel({
  uploads,
  downloads,
  open,
  onToggle,
  onShowFolder,
  onClear
}: {
  uploads: TransferSummary[]
  downloads: DownloadItem[]
  open: boolean
  onToggle: () => void
  onShowFolder: (folder: RemotePath) => void
  onClear: () => void
}): JSX.Element {
  const { t, locale } = useI18n()
  const toast = useToast()
  const rows = [
    ...uploads.map(uploadRow),
    ...downloads.map((d) => ({ size: d.total, done: d.done, speed: d.speed, active: DOWNLOAD_ACTIVE.has(d.state) || d.state === 'paused', failed: d.state === 'failed' }))
  ]
  const sum = totals(rows)
  const finishedUploads = uploads.filter((u) => isFinished(u.state)).length
  const act = (p: Promise<unknown>): void => void p.catch((e) => toast(String((e as { message?: string })?.message ?? e), 'warn'))
  return (
    <section className={'x-transfers' + (open ? ' is-open' : '')} aria-label={t('explorer.transfers')}>
      <header className="x-transfers-head">
        <button className="x-transfers-toggle" aria-expanded={open} onClick={onToggle}>
          <ChevronDown size={ICON.inline} className={open ? '' : 'flip-closed'} aria-hidden="true" />
          <span>{t('explorer.transfers')}</span>
          <span className="muted">{sum.active > 0 ? t('explorer.transfers.active', { count: sum.active }) : t('explorer.transfers.none')}</span>
          {sum.failed > 0 && <span className="warn-text">{t('explorer.transfers.failed', { count: sum.failed })}</span>}
        </button>
        {sum.active > 0 && (
          <span className="x-transfers-sum">
            <Bar fraction={sum.total > 0 ? sum.done / sum.total : null} label={t('explorer.transfers')} />
            <span className="num" dir="ltr">
              {bytes(sum.done, locale)} / {bytes(sum.total, locale)}
            </span>
            {sum.speed > 0 && (
              <span className="num" dir="ltr">
                {rate(sum.speed, locale)}
              </span>
            )}
            {sum.eta !== null && <span className="num">{t('explorer.eta', { time: clock(sum.eta) })}</span>}
          </span>
        )}
        <span className="spacer" />
        {finishedUploads > 0 && (
          <button className="btn btn-sm btn-ghost" onClick={onClear}>
            {t('explorer.transfers.clear')}
          </button>
        )}
      </header>
      {open && (
        <ul className="x-transfer-list">
          {uploads.length === 0 && downloads.length === 0 && <li className="muted x-transfer-empty">{t('explorer.transfers.empty')}</li>}
          {uploads.map((u) => {
            const f = u.size > 0 ? u.sent / u.size : u.state === 'completed' ? 1 : null
            const running = u.state === 'running' || u.state === 'verifying'
            const eta = running && u.speed_bps ? (u.size - u.sent) / u.speed_bps : null
            return (
              <li key={`u${u.id}`} className={'x-transfer is-' + u.state}>
                <ArrowUpFromLine size={ICON.inline} className="x-transfer-dir" aria-label={t('explorer.transfer.upload')} />
                <span className="x-transfer-name">
                  <bdi>{u.remote_name ?? u.name}</bdi>
                  <span className="muted x-transfer-where">
                    {t('explorer.transfer.to', { folder: u.folder.length ? u.folder.join(' / ') : t('explorer.root') })}
                    {!u.resumable && u.state !== 'completed' ? ` · ${t('explorer.transfer.restarts')}` : ''}
                  </span>
                </span>
                <Bar fraction={u.state === 'queued' ? 0 : f} state={u.state === 'failed' ? 'error' : u.state === 'completed' ? 'done' : u.state === 'queued' || u.state === 'retrying' ? 'wait' : undefined} label={u.name} />
                <span className="x-transfer-nums num" dir="ltr">
                  {bytes(u.sent, locale)} / {bytes(u.size, locale)}
                </span>
                <span className="x-transfer-speed num" dir="ltr">
                  {running && u.speed_bps ? rate(u.speed_bps, locale) : ''}
                </span>
                <span className="x-transfer-state" title={u.error?.message ?? undefined}>
                  {u.state === 'failed' && u.error ? errorText(u.error, t) : t(UPLOAD_STATE_KEY[u.state])}
                  {eta !== null && eta > 0 ? ` · ${clock(eta)}` : ''}
                </span>
                <span className="x-transfer-actions">
                  {!isFinished(u.state) && <IconButton icon={X} label={`${t('common.cancel')}: ${u.name}`} onClick={() => act(explorerApi.cancelTransfer(u.id))} />}
                  {(u.state === 'failed' || u.state === 'cancelled' || u.state === 'retrying') && <IconButton icon={RotateCcw} label={`${t('explorer.retry')}: ${u.name}`} onClick={() => act(explorerApi.retryTransfer(u.id))} />}
                  {u.state === 'completed' && <IconButton icon={FolderOpen} label={`${t('explorer.transfer.showRemote')}: ${u.name}`} onClick={() => onShowFolder(u.folder)} />}
                </span>
              </li>
            )
          })}
          {downloads.map((d) => {
            const f = d.total ? d.done / d.total : d.state === 'completed' ? 1 : null
            const active = DOWNLOAD_ACTIVE.has(d.state)
            return (
              <li key={`d${d.id}`} className={'x-transfer is-' + d.state}>
                <ArrowDownToLine size={ICON.inline} className="x-transfer-dir" aria-label={t('explorer.transfer.download')} />
                <span className="x-transfer-name">
                  <bdi>{d.name}</bdi>
                  <span className="muted x-transfer-where" dir="ltr">
                    {d.destination}
                  </span>
                </span>
                <Bar fraction={f} state={d.state === 'failed' ? 'error' : d.state === 'completed' ? 'done' : undefined} label={d.name} />
                <span className="x-transfer-nums num" dir="ltr">
                  {bytes(d.done, locale)} / {d.total !== null ? bytes(d.total, locale) : '—'}
                </span>
                <span className="x-transfer-speed num" dir="ltr">
                  {active && d.speed > 0 ? rate(d.speed, locale) : ''}
                </span>
                <span className="x-transfer-state" title={d.error?.message ?? undefined}>
                  {t(`explorer.download.${d.state === 'completed' ? 'done' : d.state === 'failed' ? 'failed' : d.state === 'paused' ? 'paused' : d.state === 'cancelled' ? 'cancelled' : 'running'}` as MessageKey)}
                  {active && d.eta ? ` · ${clock(d.eta)}` : ''}
                </span>
                <span className="x-transfer-actions">
                  {active && <IconButton icon={X} label={`${t('common.cancel')}: ${d.name}`} onClick={() => act(core.cancel(d.id))} />}
                  {(d.state === 'failed' || d.state === 'paused') && <IconButton icon={RotateCcw} label={`${t('explorer.retry')}: ${d.name}`} onClick={() => act(core.resumeItem(d))} />}
                  {d.state === 'completed' && <IconButton icon={FolderOpen} label={`${t('explorer.transfer.showLocal')}: ${d.name}`} onClick={() => act(revealDownload(d.id))} />}
                </span>
              </li>
            )
          })}
        </ul>
      )}
    </section>
  )
}

// ── details ───────────────────────────────────────────────────────────────

function DetailsPane({ items, kind }: { items: RemoteItem[]; kind: 'nextcloud' | 'webdav' }): JSX.Element {
  const { t, locale } = useI18n()
  if (items.length === 0) return <aside className="x-details muted">{t('explorer.details.none')}</aside>
  if (items.length > 1) {
    const size = items.reduce((n, i) => n + (i.folder ? 0 : (i.size ?? 0)), 0)
    return (
      <aside className="x-details" aria-label={t('explorer.details')}>
        <h3>{t('explorer.selected', { count: items.length })}</h3>
        <dl>
          <dt>{t('explorer.details.files')}</dt>
          <dd>{integer(items.filter((i) => !i.folder).length, locale)}</dd>
          <dt>{t('explorer.details.folders')}</dt>
          <dd>{integer(items.filter((i) => i.folder).length, locale)}</dd>
          <dt>{t('explorer.col.size')}</dt>
          <dd className="num" dir="ltr">
            {bytes(size, locale)}
          </dd>
        </dl>
      </aside>
    )
  }
  const i = items[0]
  const p = i.permissions
  const can = [p.rename && t('explorer.perm.rename'), p.move && t('explorer.perm.move'), p.delete && t('explorer.perm.delete'), i.folder ? p.add_files && t('explorer.perm.add') : p.write && t('explorer.perm.write')].filter(Boolean)
  return (
    <aside className="x-details" aria-label={t('explorer.details')}>
      <div className="x-details-icon" aria-hidden="true">
        {i.folder ? <Folder size={32} /> : <FileKindIcon name={i.name} category={kindOf(i.name)} size={32} />}
      </div>
      <h3>
        <bdi>{i.name}</bdi>
      </h3>
      <dl>
        <dt>{t('explorer.col.type')}</dt>
        <dd>{i.folder ? t('explorer.type.folder') : i.content_type || (extension(i.name) ? t('explorer.type.file', { ext: extension(i.name).toUpperCase() }) : t('explorer.type.plain'))}</dd>
        <dt>{t('explorer.details.location')}</dt>
        <dd dir="auto">/{parentOf(i.path).join('/')}</dd>
        {i.size !== null && i.size !== undefined && (
          <>
            <dt>{t('explorer.col.size')}</dt>
            <dd className="num" dir="ltr">
              {bytes(i.size, locale)} ({integer(i.size, locale)} B)
            </dd>
          </>
        )}
        {i.modified_unix && (
          <>
            <dt>{t('explorer.col.modified')}</dt>
            <dd>{dateTime(i.modified_unix * 1000, locale)}</dd>
          </>
        )}
        <dt>{t('explorer.details.access')}</dt>
        <dd>{p.known ? (can.length ? can.join(', ') : t('explorer.perm.readOnly')) : t('explorer.perm.unknown')}</dd>
        {(i.shared || i.mounted) && (
          <>
            <dt>{t('explorer.details.sharing')}</dt>
            <dd>{[i.shared && t('explorer.details.shared'), i.mounted && t('explorer.details.mounted')].filter(Boolean).join(', ')}</dd>
          </>
        )}
        {i.checksums?.sha256 || i.checksums?.md5 || i.checksums?.sha1 ? (
          <>
            <dt>{t('explorer.details.checksum')}</dt>
            <dd className="x-hash" dir="ltr">
              {i.checksums.sha256 ? `SHA-256 ${i.checksums.sha256}` : i.checksums.sha1 ? `SHA-1 ${i.checksums.sha1}` : `MD5 ${i.checksums.md5}`}
            </dd>
          </>
        ) : null}
        {kind === 'nextcloud' && i.file_id && (
          <>
            <dt>{t('explorer.details.id')}</dt>
            <dd className="num" dir="ltr">
              {i.file_id}
            </dd>
          </>
        )}
      </dl>
    </aside>
  )
}

// ── the list ──────────────────────────────────────────────────────────────

const COLUMNS: { key: SortKey; label: MessageKey; className: string }[] = [
  { key: 'name', label: 'explorer.col.name', className: 'x-c-name' },
  { key: 'size', label: 'explorer.col.size', className: 'x-c-size' },
  { key: 'modified', label: 'explorer.col.modified', className: 'x-c-mod' },
  { key: 'type', label: 'explorer.col.type', className: 'x-c-type' }
]

interface ListProps {
  items: RemoteItem[]
  sel: Selection
  sort: Sort
  showLocation: boolean
  onSort: (k: SortKey) => void
  onClick: (key: string, e: React.MouseEvent) => void
  onCheck: (key: string) => void
  onCheckAll: () => void
  onOpen: (i: RemoteItem) => void
  onMenu: (e: { x: number; y: number }, key: string | null) => void
  onKey: (e: React.KeyboardEvent, page: number) => void
  listRef: React.RefObject<HTMLDivElement>
  label: string
  dropTarget: string | null
}

function FileList({ items, sel, sort, showLocation, onSort, onClick, onCheck, onCheckAll, onOpen, onMenu, onKey, listRef, label, dropTarget }: ListProps): JSX.Element {
  const { t, locale } = useI18n()
  const [top, setTop] = useState(0)
  const [height, setHeight] = useState(0)
  const base = useId()
  useEffect(() => {
    const el = listRef.current
    if (!el || typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(() => setHeight(el.clientHeight))
    ro.observe(el)
    setHeight(el.clientHeight)
    return () => ro.disconnect()
  }, [listRef])
  const view = height || 640
  const page = Math.max(1, Math.floor((view - ROW_H) / ROW_H) - 1)
  const first = Math.max(0, Math.floor(top / ROW_H) - OVERSCAN)
  const last = Math.min(items.length, Math.ceil((top + view) / ROW_H) + OVERSCAN)
  const focusIndex = sel.focus ? items.findIndex((i) => keyOf(i.path) === sel.focus) : -1
  // The row the keyboard is on stays in view.
  useEffect(() => {
    const el = listRef.current
    if (!el || focusIndex < 0) return
    const y = focusIndex * ROW_H
    const head = ROW_H
    if (y < el.scrollTop) el.scrollTop = y
    else if (y + ROW_H > el.scrollTop + el.clientHeight - head) el.scrollTop = y + ROW_H - el.clientHeight + head
  }, [focusIndex, listRef])
  const all = items.length > 0 && sel.keys.size === items.length
  const some = sel.keys.size > 0 && !all
  const rowId = (i: number): string => `${base}-r${i}`
  return (
    <div
      ref={listRef}
      className="x-list"
      role="grid"
      aria-label={label}
      aria-multiselectable="true"
      aria-rowcount={items.length + 1}
      aria-activedescendant={focusIndex >= 0 ? rowId(focusIndex) : undefined}
      tabIndex={0}
      onScroll={(e) => setTop(e.currentTarget.scrollTop)}
      onKeyDown={(e) => onKey(e, page)}
      onContextMenu={(e) => {
        if ((e.target as HTMLElement).closest('.x-row')) return
        e.preventDefault()
        onMenu({ x: e.clientX, y: e.clientY }, null)
      }}
    >
      <div className={'x-row x-head' + (showLocation ? ' has-location' : '')} role="row" aria-rowindex={1}>
        <span className="x-c-check" role="columnheader">
          <input
            type="checkbox"
            aria-label={all ? t('explorer.deselectAll') : t('explorer.selectAll')}
            checked={all}
            ref={(el) => {
              if (el) el.indeterminate = some
            }}
            onChange={onCheckAll}
            tabIndex={-1}
          />
        </span>
        {COLUMNS.map((c) => (
          <span key={c.key} className={c.className} role="columnheader" aria-sort={sort.key === c.key ? (sort.desc ? 'descending' : 'ascending') : 'none'}>
            <button className="x-sort" tabIndex={-1} onClick={() => onSort(c.key)}>
              {t(c.label)}
              {sort.key === c.key && <ChevronDown size={ICON.inline} className={sort.desc ? '' : 'flip-up'} aria-hidden="true" />}
            </button>
          </span>
        ))}
        {showLocation && (
          <span className="x-c-loc" role="columnheader">
            {t('explorer.details.location')}
          </span>
        )}
      </div>
      <div className="x-rows" role="rowgroup" style={{ height: items.length * ROW_H }}>
        {items.slice(first, last).map((item, k) => {
          const i = first + k
          const key = keyOf(item.path)
          const selected = sel.keys.has(key)
          return (
            <div
              key={key}
              id={rowId(i)}
              className={'x-row' + (selected ? ' is-selected' : '') + (sel.focus === key ? ' is-focus' : '') + (dropTarget === key ? ' is-drop' : '') + (showLocation ? ' has-location' : '')}
              role="row"
              aria-rowindex={i + 2}
              aria-selected={selected}
              data-key={key}
              data-folder={item.folder ? key : undefined}
              style={{ transform: `translateY(${i * ROW_H}px)` }}
              onClick={(e) => onClick(key, e)}
              onDoubleClick={() => onOpen(item)}
              onContextMenu={(e) => {
                e.preventDefault()
                if (!selected) onClick(key, e)
                onMenu({ x: e.clientX, y: e.clientY }, key)
              }}
            >
              <span className="x-c-check" role="gridcell">
                <input
                  type="checkbox"
                  checked={selected}
                  tabIndex={-1}
                  aria-label={t('explorer.select', { name: item.name })}
                  onClick={(e) => e.stopPropagation()}
                  onChange={() => onCheck(key)}
                />
              </span>
              <span className="x-c-name" role="gridcell">
                <span className="x-icon" aria-hidden="true">
                  {item.folder ? <Folder size={18} /> : <FileKindIcon name={item.name} category={kindOf(item.name)} />}
                </span>
                <bdi className="x-name-text" title={item.name}>
                  {item.name}
                </bdi>
                {item.shared && <span className="x-badge">{t('explorer.details.shared')}</span>}
              </span>
              <span className="x-c-size num" role="gridcell" dir="ltr">
                {item.size !== null && item.size !== undefined ? bytes(item.size, locale) : ''}
              </span>
              <span className="x-c-mod" role="gridcell">
                {item.modified_unix ? dateTime(item.modified_unix * 1000, locale) : ''}
              </span>
              <span className="x-c-type" role="gridcell">
                {item.folder ? t('explorer.type.folder') : extension(item.name) ? t('explorer.type.file', { ext: extension(item.name).toUpperCase() }) : t('explorer.type.plain')}
              </span>
              {showLocation && (
                <span className="x-c-loc muted" role="gridcell" dir="auto">
                  /{parentOf(item.path).join('/')}
                </span>
              )}
            </div>
          )
        })}
      </div>
    </div>
  )
}

// ── the window ────────────────────────────────────────────────────────────

type Dialog =
  | { kind: 'mkdir' }
  | { kind: 'rename'; item: RemoteItem }
  | { kind: 'move'; items: RemoteItem[] }
  | { kind: 'report'; title: string; outcomes: { name: string; error: ExplorerError; extra?: string }[] }

export function CloudExplorerWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const connections = useCloudConnections(true)
  const ask = useConfirm()
  const toast = useToast()
  const destinations = useMemo(() => (view.settings.cloud?.destinations ?? []).filter(browsable), [view.settings.cloud])
  const [destination, setDestination] = useState<number | null>(() => destinationArg(currentWindow().args))
  const dest = destinations.find((d) => d.id === destination) ?? null
  const [account, setAccount] = useState<ExplorerAccount | null>(null)
  const [openError, setOpenError] = useState<ExplorerError | null>(null)
  const [path, setPath] = useState<RemotePath>([])
  const [back, setBack] = useState<RemotePath[]>([])
  const [forward, setForward] = useState<RemotePath[]>([])
  const [listing, setListing] = useState<Listing | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<ExplorerError | null>(null)
  const [query, setQuery] = useState('')
  const [results, setResults] = useState<RemoteItem[] | null>(null)
  const [searching, setSearching] = useState(false)
  const [sort, setSort] = useState<Sort>({ key: 'name', desc: false })
  const [sel, setSel] = useState<Selection>(NO_SELECTION)
  const [details, setDetails] = useState(false)
  const [transfersOpen, setTransfersOpen] = useState(true)
  const [uploads, setUploads] = useState<Map<number, TransferSummary>>(new Map())
  const [dialog, setDialog] = useState<Dialog | null>(null)
  const [menu, setMenu] = useState<{ at: { x: number; y: number } | { rect: DOMRect; side: 'below' }; items: MenuEntry[] } | null>(null)
  const [conflict, setConflictState] = useState<UploadConflict>(readConflict)
  const [drag, setDrag] = useState<DragNews | null>(null)
  const [dropTarget, setDropTarget] = useState<string | null>(null)
  const [testing, setTesting] = useState(false)
  const [busy, setBusy] = useState<string | null>(null)
  const listRef = useRef<HTMLDivElement>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  const listOp = useRef<number | null>(null)
  const typed = useRef<{ text: string; at: number }>({ text: '', at: 0 })
  const announced = useRef(new Set<number>())
  const opened = useRef(Date.now())
  const listedOnce = useRef(false)
  const connection = destination !== null ? connections.get(destination) : undefined
  const status = dest ? destinationStatus(dest, connection) : 'unverified'
  const kind = account?.capabilities.kind ?? (dest?.target.provider === 'nextcloud' ? 'nextcloud' : 'webdav')

  const setConflict = (c: UploadConflict): void => {
    setConflictState(c)
    try {
      localStorage.setItem(CONFLICT_KEY, c)
    } catch {
      /* a per-viewer convenience only */
    }
  }

  // The account to show: the window's argument, a later Browse files, or
  // the only one there is.
  useEffect(() => {
    let off: (() => void) | undefined
    let live = true
    void onWindowArgs((a) => {
      const d = destinationArg(a)
      if (d !== null) setDestination(d)
    }).then((u) => (live ? (off = u) : u()))
    return () => {
      live = false
      off?.()
    }
  }, [])
  useEffect(() => {
    if (destination === null && destinations.length > 0) setDestination(destinations[0].id)
  }, [destination, destinations])

  // ── listing ─────────────────────────────────────────────────────────────

  const load = useCallback(
    (d: number, p: RemotePath, quiet = false) => {
      if (listOp.current !== null) void explorerApi.cancel(listOp.current).catch(() => undefined)
      const op = newOp()
      listOp.current = op
      if (!quiet) setLoading(true)
      setError(null)
      explorerApi
        .list(d, p, op)
        .then((l) => {
          if (listOp.current !== op) return
          setListing(l)
          setLoading(false)
        })
        .catch((e) => {
          if (listOp.current !== op) return
          const err = explorerError(e)
          if (err.code === 'cancelled') return
          setError(err)
          setLoading(false)
          if (!quiet) setListing(null)
        })
    },
    []
  )

  const openAccount = useCallback(
    (d: number) => {
      // Another account: the keyboard goes back to its list once it is shown.
      listedOnce.current = false
      setAccount(null)
      setOpenError(null)
      setListing(null)
      setResults(null)
      setQuery('')
      setSel(NO_SELECTION)
      setBack([])
      setForward([])
      setLoading(true)
      explorerApi
        .open(d)
        .then((a) => {
          setAccount(a)
          setPath(a.start)
          load(d, a.start)
        })
        .catch((e) => {
          setOpenError(explorerError(e))
          setLoading(false)
        })
    },
    [load]
  )
  useEffect(() => {
    if (destination !== null) openAccount(destination)
  }, [destination, openAccount])

  // The keyboard starts in the list (Frame gives a new window's first field
  // the focus, which here is the search box), unless the user is typing in it.
  useEffect(() => {
    if (!listing || listedOnce.current) return
    listedOnce.current = true
    const a = document.activeElement
    if (!a || a === document.body || a.closest('.x-account') || (a === searchRef.current && !searchRef.current?.value)) requestAnimationFrame(() => listRef.current?.focus())
  }, [listing])

  const go = useCallback(
    (p: RemotePath, how: 'push' | 'back' | 'forward' = 'push') => {
      if (destination === null) return
      if (how === 'push' && !samePath(p, path)) {
        setBack((b) => [...b.slice(-49), path])
        setForward([])
      }
      setPath(p)
      setResults(null)
      setQuery('')
      setSel(NO_SELECTION)
      load(destination, p)
    },
    [destination, path, load]
  )
  const goBack = (): void => {
    const prev = back[back.length - 1]
    if (!prev) return
    setBack((b) => b.slice(0, -1))
    setForward((f) => [path, ...f])
    go(prev, 'back')
  }
  const goForward = (): void => {
    const next = forward[0]
    if (!next) return
    setForward((f) => f.slice(1))
    setBack((b) => [...b, path])
    go(next, 'forward')
  }
  const refresh = (): void => {
    if (destination !== null) load(destination, path, true)
  }

  // ── what is shown ───────────────────────────────────────────────────────

  // One array per listing: a fresh `[]` each render would turn every
  // memo below over, and the selection effect with it, without end.
  const base = useMemo(() => results ?? listing?.items ?? [], [results, listing])
  const shown = useMemo(() => sortItems(results ? base : filterItems(base, query, locale), sort, locale), [base, results, query, sort, locale])
  const order = useMemo(() => shown.map((i) => keyOf(i.path)), [shown])
  useEffect(() => setSel((s) => {
    const next = pruneSelection(s, order)
    // Nothing gone: the same selection, so nothing renders again.
    return next.keys.size === s.keys.size && next.anchor === s.anchor && next.focus === s.focus ? s : next
  }), [order])
  const selected = useMemo(() => shown.filter((i) => sel.keys.has(keyOf(i.path))), [shown, sel])
  const folderPerm = listing?.folder.permissions
  const canAdd = !results && !!listing && (folderPerm?.add_files ?? true)
  const canMkdir = !results && !!listing && (folderPerm?.add_folders ?? true)
  const canRename = selected.length === 1 && selected[0].permissions.rename
  const canMove = selected.length > 0 && (account?.capabilities.moves ?? true) && selected.every((i) => i.permissions.move)
  const canDelete = selected.length > 0 && selected.every((i) => i.permissions.delete)
  const siblings = useMemo(() => (listing?.items ?? []).map((i) => i.name), [listing])

  // ── transfers ───────────────────────────────────────────────────────────

  useEffect(() => {
    let live = true
    void explorerApi
      .transfers()
      .then((list) => live && setUploads(new Map(list.map((u) => [u.id, u]))))
      .catch(() => undefined)
    let off: (() => void) | undefined
    void listen<{ event: string } & TransferSummary>(EV_CLOUD_TRANSFER, (e) => {
      const u = e.payload
      if (!u || typeof u.id !== 'number') return
      setUploads((m) => new Map(m).set(u.id, u))
    }).then((u) => (live ? (off = u) : u()))
    return () => {
      live = false
      off?.()
    }
  }, [])
  const mine = useMemo(() => [...uploads.values()].filter((u) => u.destination === destination).sort((a, b) => b.id - a.id), [uploads, destination])
  const myDownloads = useMemo(() => view.downloads.filter((d) => d.cloudFile?.destination === destination).sort((a, b) => b.id - a.id), [view.downloads, destination])

  // A batch that has ended is said once; the folder it went to is shown
  // again when it is the one open.
  const pathKey = keyOf(path)
  useEffect(() => {
    const batches = new Map<number, TransferSummary[]>()
    for (const u of mine) batches.set(u.batch, [...(batches.get(u.batch) ?? []), u])
    let refreshHere = false
    for (const [batch, list] of batches) {
      if (announced.current.has(batch) || !list.every((u) => isFinished(u.state))) continue
      announced.current.add(batch)
      // A batch already over when the window opened is not news.
      if (list.every((u) => (u.finished_unix ?? 0) * 1000 < opened.current)) continue
      const ok = list.filter((u) => u.state === 'completed').length
      const failed = list.filter((u) => u.state === 'failed').length
      const skipped = list.filter((u) => u.state === 'skipped').length
      if (list.some((u) => u.state === 'completed' && keyOf(u.folder) === pathKey)) refreshHere = true
      if (failed > 0) {
        toast(t('explorer.toast.uploadPartial', { ok, failed }), 'warn', {
          label: t('explorer.toast.details'),
          onClick: () => setDialog({ kind: 'report', title: t('explorer.report.upload'), outcomes: list.filter((u) => u.state === 'failed').map((u) => ({ name: u.name, error: u.error ?? { code: 'failed', message: '' } })) })
        })
      } else if (ok > 0 || skipped > 0) {
        toast(skipped > 0 ? t('explorer.toast.uploadedSkipped', { ok, skipped }) : t('explorer.toast.uploaded', { count: ok }), 'ok')
      }
    }
    if (refreshHere && destination !== null) load(destination, path, true)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mine])

  // ── actions ─────────────────────────────────────────────────────────────

  const report = (title: string, outcomes: Outcome[]): void => {
    const failed = outcomes.filter((o) => !o.ok && o.error && o.error.code !== 'cancelled')
    if (failed.length === 0) return
    setDialog({
      kind: 'report',
      title,
      outcomes: failed.map((o) => ({
        name: o.path[o.path.length - 1] ?? '',
        error: o.error as ExplorerError,
        extra: o.refused && o.refused.length ? t('explorer.report.refused', { names: o.refused.slice(0, 5).map(([p]) => p[p.length - 1]).join(', ') }) : undefined
      }))
    })
  }

  const run = async (label: string, work: () => Promise<void>): Promise<void> => {
    setBusy(label)
    try {
      await work()
    } catch (e) {
      const err = explorerError(e)
      if (err.code !== 'cancelled') toast(`${errorText(err, t)} ${err.message}`, 'warn')
    } finally {
      setBusy(null)
    }
  }

  const download = async (items: RemoteItem[], choose = false): Promise<void> => {
    if (destination === null || items.length === 0) return
    let dir: string | null = view.defaultDir
    if (choose || !dir) dir = await chooseFolder(view.defaultDir).catch(() => null)
    if (!dir) return
    const target = dir
    await run('download', async () => {
      const r = await explorerApi.download(destination, items.map(refOf), target, newOp())
      if (r.created.length > 0) {
        setTransfersOpen(true)
        toast(t('explorer.toast.downloading', { count: r.created.length }), 'info')
      }
      if (r.refused.length > 0) setDialog({ kind: 'report', title: t('explorer.report.download'), outcomes: r.refused.map(([p, e]) => ({ name: p[p.length - 1] ?? '', error: e })) })
    })
  }

  const upload = async (folders: boolean): Promise<void> => {
    if (destination === null || !canAdd) return
    if (conflict === 'replace' && !(await confirmReplace())) return
    await run('upload', async () => {
      const r = await explorerApi.pickUpload(destination, path, conflict, folders)
      if (!r) return
      afterQueued(r.queued.length, r.refused)
    })
  }

  const confirmReplace = async (): Promise<boolean> => {
    const i = await ask({ title: t('explorer.replace.title'), body: t('explorer.replace.body'), tone: 'warn', buttons: [{ label: t('explorer.replace.confirm'), kind: 'danger' }, { label: t('common.cancel') }], cancelIndex: 1 })
    return i === 0
  }

  const afterQueued = (count: number, refused: [string, ExplorerError][]): void => {
    if (count > 0) {
      setTransfersOpen(true)
      toast(t('explorer.toast.uploadQueued', { count }), 'info')
    }
    if (refused.length > 0) setDialog({ kind: 'report', title: t('explorer.report.upload'), outcomes: refused.map(([p, e]) => ({ name: p.split(/[\\/]/).pop() || p, error: e })) })
  }

  const remove = async (items: RemoteItem[]): Promise<void> => {
    if (destination === null || items.length === 0 || !canDelete) return
    const names = items.slice(0, 5).map((i) => i.name).join('\n') + (items.length > 5 ? `\n${t('explorer.delete.andMore', { count: items.length - 5 })}` : '')
    const trash = account?.capabilities.trash
    const i = await ask({
      title: t('explorer.delete.title', { count: items.length }),
      body: trash === true ? t('explorer.delete.trash') : trash === false ? t('explorer.delete.permanent') : t('explorer.delete.unknown'),
      detail: names,
      tone: 'danger',
      buttons: [{ label: t('explorer.delete.confirm'), kind: 'danger' }, { label: t('common.cancel') }],
      cancelIndex: 1
    })
    if (i !== 0) return
    await run('delete', async () => {
      const out = await explorerApi.delete(destination, items.map(refOf), newOp())
      const ok = out.filter((o) => o.ok).length
      if (ok > 0) toast(t('explorer.toast.deleted', { count: ok }), 'ok')
      report(t('explorer.report.delete'), out)
      setSel(NO_SELECTION)
      refresh()
    })
  }

  const moveTo = async (items: RemoteItem[], into: RemotePath): Promise<void> => {
    if (destination === null) return
    setDialog(null)
    await run('move', async () => {
      const out = await explorerApi.move(destination, items.map(refOf), into, newOp())
      const ok = out.filter((o) => o.ok).length
      if (ok > 0) toast(t('explorer.toast.moved', { count: ok, folder: into.length ? into[into.length - 1] : t('explorer.root') }), 'ok')
      report(t('explorer.report.move'), out)
      setSel(NO_SELECTION)
      refresh()
    })
  }

  const open = (i: RemoteItem): void => {
    if (i.folder) go(i.path)
    else void download([i])
  }

  const test = (): void => {
    if (destination === null) return
    setTesting(true)
    void cloudApi
      .testDestination(destination)
      .then(noteCloudConnection)
      .catch(() => undefined)
      .finally(() => setTesting(false))
  }

  const signInAgain = (): void => void openTool('options', t, { args: { focus: 'cloud' } }).catch(() => undefined)

  const runSearch = (): void => {
    if (destination === null || !account?.capabilities.search || !query.trim()) return
    setSearching(true)
    setSel(NO_SELECTION)
    explorerApi
      .search(destination, path, query.trim(), newOp())
      .then((r) => setResults(r))
      .catch((e) => toast(errorText(explorerError(e), t), 'warn'))
      .finally(() => setSearching(false))
  }

  // ── menus ───────────────────────────────────────────────────────────────

  const itemMenu = (key: string | null): MenuEntry[] => {
    const targets = key ? (sel.keys.has(key) ? selected : shown.filter((i) => keyOf(i.path) === key)) : []
    if (!key || targets.length === 0) {
      return [
        { id: 'upload', label: t('explorer.upload.files'), icon: <Upload size={ICON.inline} />, disabled: !canAdd, onSelect: () => void upload(false) },
        { id: 'uploadFolder', label: t('explorer.upload.folder'), icon: <FolderUp size={ICON.inline} />, disabled: !canAdd, onSelect: () => void upload(true) },
        { id: 'mkdir', label: t('explorer.newFolder'), icon: <FolderPlus size={ICON.inline} />, disabled: !canMkdir, onSelect: () => setDialog({ kind: 'mkdir' }) },
        { kind: 'separator' },
        { id: 'refresh', label: t('explorer.refresh'), shortcut: 'F5', icon: <RefreshCw size={ICON.inline} />, onSelect: refresh },
        { id: 'all', label: t('explorer.selectAll'), shortcut: 'Ctrl+A', disabled: shown.length === 0, onSelect: () => setSel((s) => selectAll(order, s)) }
      ]
    }
    const one = targets.length === 1 ? targets[0] : null
    const moves = (account?.capabilities.moves ?? true) && targets.every((i) => i.permissions.move)
    const deletes = targets.every((i) => i.permissions.delete)
    return [
      ...(one?.folder ? [{ id: 'open', label: t('explorer.openFolder'), icon: <FolderOpen size={ICON.inline} />, onSelect: () => go(one.path) } as MenuEntry] : []),
      { id: 'download', label: targets.length > 1 ? t('explorer.downloadCount', { count: targets.length }) : t('explorer.download'), icon: <Download size={ICON.inline} />, onSelect: () => void download(targets) },
      { id: 'downloadTo', label: t('explorer.downloadTo'), onSelect: () => void download(targets, true) },
      { kind: 'separator' },
      { id: 'rename', label: t('explorer.rename'), shortcut: 'F2', icon: <Pencil size={ICON.inline} />, disabled: !one || !one.permissions.rename, onSelect: () => one && setDialog({ kind: 'rename', item: one }) },
      { id: 'move', label: t('explorer.moveTo'), icon: <FolderInput size={ICON.inline} />, disabled: !moves, onSelect: () => setDialog({ kind: 'move', items: targets }) },
      { id: 'copyName', label: t('explorer.copyName'), onSelect: () => void navigator.clipboard?.writeText(targets.map((i) => i.name).join('\n')).catch(() => undefined) },
      ...(results && one ? [{ id: 'reveal', label: t('explorer.showInFolder'), icon: <FolderOpen size={ICON.inline} />, onSelect: () => go(parentOf(one.path)) } as MenuEntry] : []),
      { id: 'details', label: t('explorer.details'), icon: <Info size={ICON.inline} />, onSelect: () => setDetails(true) },
      { kind: 'separator' },
      { id: 'delete', label: t('explorer.delete'), shortcut: 'Del', danger: true, icon: <Trash2 size={ICON.inline} />, disabled: !deletes, onSelect: () => void remove(targets) }
    ]
  }

  const uploadMenu = (rect: DOMRect): void =>
    setMenu({
      at: { rect, side: 'below' },
      items: [
        { id: 'files', label: t('explorer.upload.files'), icon: <Upload size={ICON.inline} />, onSelect: () => void upload(false) },
        { id: 'folder', label: t('explorer.upload.folder'), icon: <FolderUp size={ICON.inline} />, onSelect: () => void upload(true) },
        { kind: 'separator' },
        { kind: 'label', id: 'conflictLabel', label: t('explorer.conflict.label') },
        { id: 'keep', label: t('explorer.conflict.keep_both'), checked: conflict === 'keep_both', onSelect: () => setConflict('keep_both') },
        { id: 'skip', label: t('explorer.conflict.skip'), checked: conflict === 'skip', onSelect: () => setConflict('skip') },
        { id: 'replace', label: t('explorer.conflict.replace'), checked: conflict === 'replace', onSelect: () => setConflict('replace') }
      ]
    })

  const accountMenu = (rect: DOMRect): void =>
    setMenu({
      at: { rect, side: 'below' },
      items: destinations.map((d) => ({ id: `d${d.id}`, label: d.label, checked: d.id === destination, icon: <ProviderMark provider={d.target.provider} size={ICON.inline} />, onSelect: () => setDestination(d.id) }))
    })

  // ── keyboard ────────────────────────────────────────────────────────────

  const onListKey = (e: React.KeyboardEvent, page: number): void => {
    const steps: Record<string, Step> = { ArrowUp: 'up', ArrowDown: 'down', PageUp: 'pageUp', PageDown: 'pageDown', Home: 'home', End: 'end' }
    const step = steps[e.key]
    if (step && !e.altKey) {
      e.preventDefault()
      setSel((s) => stepSelect(s, order, step, page, { ctrl: e.ctrlKey, shift: e.shiftKey }))
      return
    }
    const focused = sel.focus ? shown.find((i) => keyOf(i.path) === sel.focus) : undefined
    if (e.key === ' ' && sel.focus) {
      e.preventDefault()
      setSel((s) => (e.ctrlKey || !s.keys.has(s.focus ?? '') ? toggleSelect(s, s.focus ?? '') : s))
    } else if (e.key === 'a' && e.ctrlKey) {
      e.preventDefault()
      setSel((s) => selectAll(order, s))
    } else if (e.key === 'Enter' && focused) {
      e.preventDefault()
      if (selected.length > 1 && !focused.folder) void download(selected)
      else open(focused)
    } else if ((e.key === 'Backspace' || (e.key === 'ArrowUp' && e.altKey)) && path.length > 0 && !results) {
      e.preventDefault()
      go(parentOf(path))
    } else if (e.key === 'F2' && canRename) {
      e.preventDefault()
      setDialog({ kind: 'rename', item: selected[0] })
    } else if (e.key === 'Delete' && canDelete) {
      e.preventDefault()
      void remove(selected)
    } else if ((e.key === 'F10' && e.shiftKey) || e.key === 'ContextMenu') {
      e.preventDefault()
      const row = sel.focus ? [...(listRef.current?.querySelectorAll<HTMLElement>('[data-key]') ?? [])].find((el) => el.dataset.key === sel.focus) : null
      const r = (row ?? listRef.current)?.getBoundingClientRect()
      if (r) setMenu({ at: { x: r.left + 40, y: r.top + ROW_H / 2 }, items: itemMenu(sel.focus) })
    } else if (e.key === 'Escape' && sel.keys.size > 0) {
      e.preventDefault()
      e.stopPropagation()
      setSel(NO_SELECTION)
    } else if (e.key.length === 1 && !e.ctrlKey && !e.altKey && !e.metaKey && e.key !== ' ') {
      // Typing a name's first letters jumps to it.
      const now = Date.now()
      const text = (now - typed.current.at < 700 ? typed.current.text : '') + e.key.toLocaleLowerCase(locale)
      typed.current = { text, at: now }
      const hit = shown.find((i) => i.name.toLocaleLowerCase(locale).startsWith(text))
      if (hit) setSel({ keys: new Set([keyOf(hit.path)]), anchor: keyOf(hit.path), focus: keyOf(hit.path) })
    }
  }

  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (dialog || menu || document.querySelector('.backdrop')) return
      if (e.key === 'F5' || (e.key === 'r' && e.ctrlKey)) {
        e.preventDefault()
        refresh()
      } else if (e.key === 'f' && e.ctrlKey) {
        e.preventDefault()
        searchRef.current?.focus()
        searchRef.current?.select()
      } else if (e.altKey && e.key === 'ArrowLeft') {
        e.preventDefault()
        goBack()
      } else if (e.altKey && e.key === 'ArrowRight') {
        e.preventDefault()
        goForward()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  })

  // ── files dropped from Windows ──────────────────────────────────────────

  useEffect(() => {
    let off: (() => void) | undefined
    let live = true
    void onExplorerDrag((n) => {
      if (n.phase === 'leave') {
        setDrag(null)
        setDropTarget(null)
        return
      }
      const under = n.x !== undefined && n.y !== undefined && typeof document.elementFromPoint === 'function' ? (document.elementFromPoint(n.x, n.y) as HTMLElement | null)?.closest<HTMLElement>('[data-folder]') : null
      const folderKey = under?.dataset.folder ?? null
      if (n.phase === 'enter' || n.phase === 'over') {
        setDrag((d) => (n.phase === 'enter' ? n : d ? { ...d, x: n.x, y: n.y } : n))
        setDropTarget(folderKey)
        return
      }
      // A drop.
      setDrag(null)
      setDropTarget(null)
      const token = n.token
      if (token === undefined) return
      dropRef.current(token, folderKey)
    }).then((u) => (live ? (off = u) : u()))
    return () => {
      live = false
      off?.()
    }
  }, [])
  const dropRef = useRef<(token: number, folderKey: string | null) => void>(() => undefined)
  dropRef.current = (token, folderKey) => {
    const folder = folderKey ? (shown.find((i) => keyOf(i.path) === folderKey)?.path ?? path) : path
    const target = folderKey ? shown.find((i) => keyOf(i.path) === folderKey) : listing?.folder
    if (destination === null || results || !(target?.permissions.add_files ?? canAdd)) {
      toast(t('explorer.drop.refused'), 'warn')
      void explorerApi.forgetDrop(token).catch(() => undefined)
      return
    }
    void (async () => {
      if (conflict === 'replace' && !(await confirmReplace())) {
        void explorerApi.forgetDrop(token).catch(() => undefined)
        return
      }
      await run('upload', async () => {
        const r = await explorerApi.uploadDropped(token, destination, folder, conflict)
        afterQueued(r.queued.length, r.refused)
      })
    })()
  }

  // ── rendering ───────────────────────────────────────────────────────────

  const folderName = path.length ? path[path.length - 1] : t('explorer.root')
  const listLabel = results ? t('explorer.results', { query }) : t('explorer.contents', { folder: folderName })

  let body: ReactNode
  if (destinations.length === 0) {
    body = (
      <div className="x-state">
        <CloudOff size={ICON.file} aria-hidden="true" />
        <h2>{t('explorer.noAccount.title')}</h2>
        <p className="muted">{t('explorer.noAccount.body')}</p>
        <button className="btn btn-primary" onClick={signInAgain}>
          {t('explorer.noAccount.connect')}
        </button>
      </div>
    )
  } else if (openError || (error && !listing)) {
    const e = (openError ?? error) as ExplorerError
    body = (
      <div className="x-state" role="alert">
        {e.code === 'offline' ? <CloudOff size={ICON.file} aria-hidden="true" /> : <ShieldAlert size={ICON.file} aria-hidden="true" />}
        <h2>{errorText(e, t)}</h2>
        <p className="muted x-state-detail">{t(`explorer.hint.${e.code}` as MessageKey)}</p>
        <p className="muted x-state-server" dir="auto">
          {e.message}
        </p>
        <div className="x-state-actions">
          {e.code === 'auth_required' && (
            <button className="btn btn-primary" onClick={signInAgain}>
              <LogIn size={ICON.inline} aria-hidden="true" /> {t('explorer.signInAgain')}
            </button>
          )}
          {e.code === 'not_found' && path.length > 0 && (
            <button className="btn btn-secondary" onClick={() => go([])}>
              {t('explorer.goTop')}
            </button>
          )}
          <button className={e.code === 'auth_required' ? 'btn btn-secondary' : 'btn btn-primary'} onClick={() => (account && destination !== null ? load(destination, path) : destination !== null && openAccount(destination))}>
            <RefreshCw size={ICON.inline} aria-hidden="true" /> {t('explorer.retry')}
          </button>
        </div>
      </div>
    )
  } else if (!listing && loading) {
    body = (
      <div className="x-state" role="status">
        <Loader2 size={32} className="spin" aria-hidden="true" />
        <p className="muted">{t('explorer.loading')}</p>
      </div>
    )
  } else {
    const empty = shown.length === 0
    body = (
      <div className={'x-main' + (details ? ' has-details' : '')}>
        <div className="x-list-wrap">
          <FileList
            items={shown}
            sel={sel}
            sort={sort}
            showLocation={!!results}
            onSort={(k) => setSort((s) => ({ key: k, desc: s.key === k ? !s.desc : false }))}
            onClick={(key, e) => setSel((s) => clickSelect(s, order, key, { ctrl: e.ctrlKey || e.metaKey, shift: e.shiftKey }))}
            onCheck={(key) => setSel((s) => toggleSelect(s, key))}
            onCheckAll={() => setSel((s) => (s.keys.size === order.length ? NO_SELECTION : selectAll(order, s)))}
            onOpen={open}
            onMenu={(at, key) => setMenu({ at, items: itemMenu(key) })}
            onKey={onListKey}
            listRef={listRef}
            label={listLabel}
            dropTarget={dropTarget}
          />
          {empty && (
            <div className="x-empty" role="status">
              {results ? (
                <>
                  <Search size={32} aria-hidden="true" />
                  <p>{t('explorer.empty.search', { query })}</p>
                </>
              ) : query ? (
                <>
                  <Search size={32} aria-hidden="true" />
                  <p>{t('explorer.empty.filter', { query })}</p>
                  {account?.capabilities.search && (
                    <button className="btn btn-secondary" onClick={runSearch}>
                      {t('explorer.searchBelow')}
                    </button>
                  )}
                </>
              ) : (
                <>
                  <FolderOpen size={ICON.file} aria-hidden="true" />
                  <p>{t('explorer.empty.folder')}</p>
                  {canAdd && (
                    <>
                      <p className="muted">{t('explorer.empty.drop')}</p>
                      <button className="btn btn-primary" onClick={() => void upload(false)}>
                        <Upload size={ICON.inline} aria-hidden="true" /> {t('explorer.upload.files')}
                      </button>
                    </>
                  )}
                </>
              )}
            </div>
          )}
          {loading && listing && (
            <div className="x-reloading" role="status" aria-label={t('explorer.loading')}>
              <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />
            </div>
          )}
          {error && listing && (
            <div className="x-inline-error" role="alert">
              <ShieldAlert size={ICON.inline} aria-hidden="true" /> {errorText(error, t)}
              {error.code === 'auth_required' && (
                <button className="btn btn-sm btn-primary" onClick={signInAgain}>
                  {t('explorer.signInAgain')}
                </button>
              )}
              <button className="btn btn-sm" onClick={refresh}>
                {t('explorer.retry')}
              </button>
            </div>
          )}
        </div>
        {details && <DetailsPane items={selected} kind={kind} />}
      </div>
    )
  }

  // The account's storage as the server reports it for the account (Nextcloud's
  // OCS), else what the folder's WebDAV quota properties say.
  const quotaUsed = connection?.quota?.used ?? listing?.quota_used ?? null
  const quotaTotal = connection?.quota?.total ?? (listing?.quota_available !== null && listing?.quota_available !== undefined && quotaUsed !== null ? quotaUsed + listing.quota_available : null)
  const selSize = selected.reduce((n, i) => n + (i.folder ? 0 : (i.size ?? 0)), 0)

  return (
    <Frame kind="cloud_explorer" className="explorer" cancellable={false}>
      <header className="x-account">
        {dest && <ProviderMark provider={dest.target.provider} size={ICON.emphasis} />}
        <button className="x-account-name" disabled={destinations.length < 2} onClick={(e) => accountMenu(e.currentTarget.getBoundingClientRect())} aria-haspopup="menu" aria-label={t('explorer.account.switch')}>
          <bdi>{dest?.label ?? t('explorer.noAccount.title')}</bdi>
          {destinations.length > 1 && <ChevronDown size={ICON.inline} aria-hidden="true" />}
        </button>
        <span className="muted x-account-who">
          {dest && t(`cloud.provider.${dest.target.provider}` as MessageKey)}
          {(connection?.account ?? dest?.account) && (
            <>
              {' · '}
              <bdi dir="ltr">{connection?.account ?? dest?.account}</bdi>
            </>
          )}
          {connection?.server && (
            <>
              {' · '}
              <bdi dir="ltr">{connection.server}</bdi>
            </>
          )}
        </span>
        <span className="spacer" />
        {dest && <StatusChip status={status} />}
        {status === 'auth_required' && (
          <button className="btn btn-sm btn-primary" onClick={signInAgain}>
            <LogIn size={ICON.inline} aria-hidden="true" /> {t('explorer.signInAgain')}
          </button>
        )}
        <button className={'btn btn-sm' + (testing ? ' is-pending' : '')} disabled={!dest || testing} onClick={test}>
          {testing && <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />}
          {t('cloud.test')}
        </button>
      </header>
      <div className="x-nav" role="toolbar" aria-label={t('explorer.navigation')}>
        <IconButton icon={ArrowLeft} label={t('explorer.back')} disabled={back.length === 0} onClick={goBack} />
        <IconButton icon={ArrowRight} label={t('explorer.forward')} disabled={forward.length === 0} onClick={goForward} />
        <IconButton icon={ArrowUp} label={t('explorer.up')} disabled={path.length === 0 || !!results} onClick={() => go(parentOf(path))} />
        <nav className="x-crumbs" aria-label={t('explorer.path')}>
          <button className="x-crumb" onClick={() => go([])} aria-current={path.length === 0 ? 'page' : undefined}>
            <Home size={ICON.inline} aria-hidden="true" />
            <span>{t('explorer.root')}</span>
          </button>
          {crumbs(path).map((c, i, all) => (
            <span key={i} className="x-crumb-wrap">
              <ChevronRight size={ICON.inline} className="x-crumb-sep flip-rtl" aria-hidden="true" />
              <button className="x-crumb" onClick={() => go(c.path)} aria-current={i === all.length - 1 ? 'page' : undefined} title={'/' + c.path.join('/')}>
                <bdi>{c.label ?? '…'}</bdi>
              </button>
            </span>
          ))}
          {results && (
            <span className="x-crumb-wrap">
              <ChevronRight size={ICON.inline} className="x-crumb-sep flip-rtl" aria-hidden="true" />
              <span className="x-crumb is-static">{t('explorer.results', { query })}</span>
            </span>
          )}
        </nav>
        <span className="x-search">
          <Search size={ICON.inline} aria-hidden="true" />
          <input
            ref={searchRef}
            className="input"
            type="search"
            dir="auto"
            value={query}
            placeholder={account?.capabilities.search ? t('explorer.search.placeholder') : t('explorer.filter.placeholder')}
            aria-label={account?.capabilities.search ? t('explorer.search.placeholder') : t('explorer.filter.placeholder')}
            onChange={(e) => {
              setQuery(e.target.value)
              if (results) setResults(null)
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                runSearch()
              } else if (e.key === 'Escape' && (query || results)) {
                e.preventDefault()
                e.stopPropagation()
                setQuery('')
                setResults(null)
              } else if (e.key === 'ArrowDown') {
                e.preventDefault()
                listRef.current?.focus()
              }
            }}
          />
          {searching && <Loader2 size={ICON.inline} className="spin" aria-label={t('explorer.searching')} />}
          {(query || results) && <IconButton icon={X} label={t('explorer.search.clear')} onClick={() => (setQuery(''), setResults(null))} />}
        </span>
        <IconButton icon={RefreshCw} label={t('explorer.refresh')} disabled={!account} onClick={refresh} />
      </div>
      <div className="x-actions" role="toolbar" aria-label={t('explorer.actions')}>
        <ToolButton icon={Upload} label={t('explorer.upload')} primary menu disabled={!canAdd || busy === 'upload'} onClick={(e) => uploadMenu(e.currentTarget.getBoundingClientRect())} />
        <ToolButton icon={FolderPlus} label={t('explorer.newFolder')} disabled={!canMkdir} onClick={() => setDialog({ kind: 'mkdir' })} />
        <span className="x-sep" />
        <ToolButton icon={Download} label={t('explorer.download')} disabled={selected.length === 0 || busy === 'download'} onClick={() => void download(selected)} />
        <ToolButton icon={Pencil} label={t('explorer.rename')} disabled={!canRename} onClick={() => canRename && setDialog({ kind: 'rename', item: selected[0] })} />
        <ToolButton icon={FolderInput} label={t('explorer.move')} disabled={!canMove || busy === 'move'} onClick={() => setDialog({ kind: 'move', items: selected })} />
        <ToolButton icon={Trash2} label={t('explorer.delete')} disabled={!canDelete || busy === 'delete'} onClick={() => void remove(selected)} />
        <span className="spacer" />
        {busy && <Loader2 size={ICON.inline} className="spin" aria-label={t('explorer.working')} />}
        {selected.length > 0 && (
          <span className="x-selcount" role="status">
            {t('explorer.selected', { count: selected.length })}
            <button className="btn btn-sm btn-ghost" onClick={() => setSel(NO_SELECTION)}>
              {t('explorer.deselectAll')}
            </button>
          </span>
        )}
        <IconButton icon={PanelRight} label={details ? t('explorer.details.hide') : t('explorer.details.show')} onClick={() => setDetails((d) => !d)} />
      </div>
      {body}
      <TransfersPanel uploads={mine} downloads={myDownloads} open={transfersOpen} onToggle={() => setTransfersOpen((o) => !o)} onShowFolder={go} onClear={() => void explorerApi.clearTransfers(destination).then(() => explorerApi.transfers().then((l) => setUploads(new Map(l.map((u) => [u.id, u]))))).catch(() => undefined)} />
      <footer className="x-status" role="status" aria-live="polite">
        <span>{listing ? t('explorer.count', { count: shown.length }) : ''}</span>
        {selected.length > 0 && (
          <span>
            {t('explorer.selected', { count: selected.length })}
            {selSize > 0 && (
              <>
                {' · '}
                <span className="num" dir="ltr">
                  {bytes(selSize, locale)}
                </span>
              </>
            )}
          </span>
        )}
        {listing && listing.hidden > 0 && (
          <span className="warn-text" title={t('explorer.hidden.why')}>
            {t('explorer.hidden', { count: listing.hidden })}
          </span>
        )}
        <span className="spacer" />
        {quotaUsed !== null && (
          <span className="num">{quotaTotal ? t('explorer.quota', { used: ltr(bytes(quotaUsed, locale)), total: ltr(bytes(quotaTotal, locale)) }) : t('explorer.quotaUsed', { used: ltr(bytes(quotaUsed, locale)) })}</span>
        )}
        {account && <span className="muted">{account.capabilities.trash === true ? t('explorer.trashOn') : account.capabilities.trash === false ? t('explorer.trashOff') : t('explorer.trashUnknown')}</span>}
      </footer>
      {drag && (
        <div className="x-drop" aria-live="assertive">
          <div className="x-drop-card">
            <Upload size={ICON.file} aria-hidden="true" />
            <p>
              {canAdd || dropTarget
                ? t('explorer.drop.into', {
                    count: drag.count,
                    folder: dropTarget ? (shown.find((i) => keyOf(i.path) === dropTarget)?.name ?? folderName) : folderName
                  })
                : t('explorer.drop.refused')}
            </p>
            {drag.names.length > 0 && (
              <p className="muted x-drop-names">
                <bdi>{drag.names.slice(0, 3).join(', ')}</bdi>
                {drag.count > 3 ? ` ${t('explorer.delete.andMore', { count: drag.count - 3 })}` : ''}
              </p>
            )}
          </div>
        </div>
      )}
      {menu && <Menu items={menu.items} at={menu.at} onClose={() => setMenu(null)} label={t('explorer.actions')} />}
      {dialog?.kind === 'mkdir' && destination !== null && (
        <NameDialog
          title={t('explorer.newFolder')}
          initial=""
          folder
          siblings={siblings}
          confirm={t('explorer.create')}
          onClose={() => setDialog(null)}
          onSubmit={async (name) => {
            try {
              const p = await explorerApi.mkdir(destination, path, name)
              refresh()
              setSel({ keys: new Set([keyOf(p)]), anchor: keyOf(p), focus: keyOf(p) })
              return null
            } catch (e) {
              return explorerError(e)
            }
          }}
        />
      )}
      {dialog?.kind === 'rename' && destination !== null && (
        <NameDialog
          title={t('explorer.rename')}
          initial={dialog.item.name}
          folder={dialog.item.folder}
          siblings={(listing?.items ?? []).filter((i) => samePath(parentOf(i.path), parentOf(dialog.item.path))).map((i) => i.name)}
          confirm={t('explorer.rename')}
          onClose={() => setDialog(null)}
          onSubmit={async (name) => {
            try {
              const p = await explorerApi.rename(destination, dialog.item.path, dialog.item.folder, name)
              refresh()
              setSel({ keys: new Set([keyOf(p)]), anchor: keyOf(p), focus: keyOf(p) })
              return null
            } catch (e) {
              return explorerError(e)
            }
          }}
        />
      )}
      {dialog?.kind === 'move' && destination !== null && <MoveDialog destination={destination} items={dialog.items} start={path} onClose={() => setDialog(null)} onMove={(into) => void moveTo(dialog.items, into)} />}
      {dialog?.kind === 'report' && <ReportDialog title={dialog.title} outcomes={dialog.outcomes} onClose={() => setDialog(null)} />}
    </Frame>
  )
}

export default CloudExplorerWindow
