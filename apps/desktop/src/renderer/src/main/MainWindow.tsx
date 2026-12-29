// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The main window: menu bar, toolbar, sidebar, filter bar, the table,
 * the optional inspector, the status bar.
 *
 * It owns view state only — where the sidebar points, the filters, the
 * selection, the table layout. Every change to a download goes through the
 * command model (`useCommands`) to the Core.
 */

import { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from 'react'
import { useI18n, type MessageKey } from '../i18n'
import { bytes, dateTime, limitSpeed, ltr, rate } from '../i18n/format'
import { scopeLabel } from '../windows/QuotasPanel'
import { useCore, usePrefs, useStore } from '../app/context'
import { commandError, downloadError } from '../app/errors'
import { openTool } from '../app/windows'
import { useCommands } from '../app/useCommands'
import { applyFilter, categoryLabel, counts, hasLimit, hasPriority, hasTag, isRunning, matchesQuery, tagsInUse, PRIORITIES, PRIORITY_LABEL, queueLabel, refinements, SPEED_PRESETS, type ProtocolFilter, type Scope, type StatusFilter } from '../model/downloads'
import { availableColumns, columnDef, defaultLayout, LAYOUT_KEY, loadLayout, saveLayout, sortDownloads, type CellContext, type TableLayout } from '../model/columns'
import { click as clickSelect, contextClick, EMPTY_SELECTION, prune, selectAll, type Selection } from '../model/selection'
import { canResume as resumable, commandForKey, commandForTray, COMMANDS, primaryAction, shortcutOf, type CommandId } from '../model/commands'
import { core, onCompletionOverflow, onTrayCommand, openCategoryFolder, revealDownload, setTrayMenu, setTrayStatus, showMainWindow, trayAck, type TrayActivity } from '../tauri/native'
import { useOpenDownload } from '../app/useOpenDownload'
import { scanApi } from '../tauri/scan'
import { platform, type Organization } from '../tauri/platform'
import { MAIN_QUEUE, powerApi, SCOPED_COMPLETION_KINDS, type CompletionAction, type CompletionScope, type CoreQueue } from '../tauri/power'
import type { DownloadItem } from '../tauri/store'
import { hasCapability, PROTOCOLS } from '../model/transfer'
import { Menu, type MenuEntry } from '../ui/Menu'
import { useToastSpec } from '../ui/Toasts'
import { useConfirm } from '../ui/ConfirmDialog'
import { autoSizeAll, DownloadTable } from './DownloadTable'
import { FilterBar, WorkspaceHeader } from './FilterBar'
import { ScopeBar } from './ScopeBar'
import { Inspector } from './Inspector'
import { MenuBar, type MenuBarHandle, type MenuDef } from './MenuBar'
import { Sidebar } from './Sidebar'
import { StatusBar, useBrowserSummary } from './StatusBar'
import { SpeedLimitDialog } from '../ui/SpeedLimitDialog'
import { BrowserSetupCard, cardWanted, SNOOZE_SECONDS } from './BrowserSetupCard'
import { CustomizeToolbar, loadToolbar, saveToolbar, Toolbar, TOOLBAR_KEY, type ToolbarItem } from './Toolbar'
import { ShortcutsDialog } from './ShortcutsDialog'
import { RefreshAddressDialog } from './RefreshAddressDialog'
import { TagsDialog } from './TagsDialog'
import { BrowserPrompts } from './BrowserPrompts'
import { useClipboardPrompt } from './useClipboardPrompt'
import { downloadWindowOpen, onHiddenToTray, playChime, showNotice } from '../tauri/notice'
import { Coalescer, safeName, type NotificationActionId } from '../notify/model'
import { useNotifier } from '../notify/useNotifier'
import { useExportNotices } from './useExportNotices'
import { refreshCloudConnections, useCloudConnections } from '../app/cloudConnections'
import { isPlaylistFailure } from '../windows/PlaylistChooser'
import { destinationStatus } from '../model/cloud'
import { AlertTriangle, CheckCircle2, KeyRound } from 'lucide-react'
import { ICON } from '../ui/icons'
import { DropOverlay, EmptyState } from './EmptyState'
import { useDropImport } from './useDropImport'
import { UpdateDialog } from './UpdateDialog'
import { CompletionCountdown } from './CompletionCountdown'
import { useUpdateStatus } from '../app/useUpdate'
import { faultText } from '../model/updateView'
import { onOpenUpdateDialog, updateApi } from '../tauri/update'
import { productVersion } from '../app/version'
import { TitleBar } from './TitleBar'
import { useMaximized, useWindowActive } from '../windows/ProgressChrome'

/** A menu entry that runs something: what `item` makes, relabelled where a surface needs it. */
type MenuItem = Extract<MenuEntry, { onSelect: () => void }>

type OpenMenu = {
  items: MenuEntry[]
  at: { x: number; y: number } | { rect: DOMRect; side: 'below' | 'beside' }
  label: string
  /** What had the keyboard when it opened: focus goes back there. */
  returnTo?: HTMLElement | null
}

const storage = typeof localStorage !== 'undefined' ? localStorage : undefined

/** What an empty status view says: that view has nothing, not that a filter hides it. */
const EMPTY_STATUS: Record<Exclude<StatusFilter, 'all'>, MessageKey> = {
  active: 'empty.status.active',
  queued: 'empty.status.queued',
  paused: 'empty.status.paused',
  completed: 'empty.status.completed',
  failed: 'empty.status.failed',
  seeding: 'empty.status.seeding'
}

export function MainWindow(): JSX.Element {
  const view = useCore()
  const store = useStore()
  const { t, locale } = useI18n()
  const { prefs, setPref } = usePrefs()
  // Read by callbacks that outlive a render — the tray's menu and the
  // completion notices both ask what the settings are now, not what they
  // were when the handler was created.
  const prefsRef = useRef(prefs)
  prefsRef.current = prefs
  const toastSpec = useToastSpec()
  // For callbacks made before the handler below exists (notifications,
  // the update check): always the current one.
  const actionFailedRef = useRef<(e: unknown) => void>(() => undefined)
  const ask = useConfirm()
  const openGated = useOpenDownload()
  const browser = useBrowserSummary()
  // Custom… in a speed menu: for everything, or for the selected downloads.
  const [customLimit, setCustomLimit] = useState<{ target: 'global' } | { target: 'selected'; value: number | null } | null>(null)
  // A copied link becomes a notice in the corner, never a window in front of
  // whatever the user is doing. Only the main window carries it.
  const notifier = useNotifier()
  useClipboardPrompt(notifier)
  // How each Cloud export ended (GUI-099).
  useExportNotices(notifier)
  // Each destination's connection, as the Core last established it: the
  // export menu says it, and offers a sign-in, never a silent export, to one
  // that needs it.
  const cloudConnections = useCloudConnections()

  const [scope, setScope] = useState<Scope>({ kind: 'all' })
  const [status, setStatus] = useState<StatusFilter>('all')
  const [protocol, setProtocol] = useState<ProtocolFilter>('all')
  const [query, setQuery] = useState('')
  const deferredQuery = useDeferredValue(query)
  const [layout, setLayoutState] = useState<TableLayout>(() => (storage ? loadLayout(storage) : defaultLayout()))
  const [selection, setSelection] = useState<Selection>(EMPTY_SELECTION)
  const [menu, setMenu] = useState<OpenMenu | null>(null)
  const [shortcuts, setShortcuts] = useState(false)
  // The downloads the Tags dialog is open for.
  const [tagging, setTagging] = useState<number[] | null>(null)
  // The download a new link is being given to (GUI-120).
  const [refreshing, setRefreshing] = useState<DownloadItem | null>(null)
  const [toolbarItems, setToolbarItems] = useState<ToolbarItem[]>(() => (storage ? loadToolbar(storage) : []))
  const [customizing, setCustomizing] = useState(false)
  const searchRef = useRef<HTMLInputElement>(null)
  const menubarRef = useRef<MenuBarHandle>(null)
  // The window as its own title bar shows it: maximized (no rounded edge), and
  // active or not (a native caption dims when another window is active).
  const maximized = useMaximized()
  const windowActive = useWindowActive()

  const setLayout = useCallback((l: TableLayout) => {
    setLayoutState(l)
    if (storage) saveLayout(storage, l)
  }, [])

  // Options is another window: when it resets the layout or the toolbar, the
  // browser tells this one through a storage event, and the list and toolbar
  // take the change now rather than at the next start.
  useEffect(() => {
    if (!storage) return
    const onStorage = (e: StorageEvent): void => {
      if (e.key === null || e.key === LAYOUT_KEY) setLayoutState(loadLayout(storage))
      if (e.key === null || e.key === TOOLBAR_KEY) setToolbarItems(loadToolbar(storage))
    }
    window.addEventListener('storage', onStorage)
    return () => window.removeEventListener('storage', onStorage)
  }, [])

  // ── names, filtering, sorting ────────────────────────────────────────────
  const names = useMemo(() => {
    const q = new Map(view.queues.map((x) => [x.id, queueLabel(x, t)]))
    const c = new Map(view.categories.map((x) => [x.id, categoryLabel(x, t)]))
    return { queueName: (id: number) => q.get(id) ?? '', categoryName: (id: string) => c.get(id) ?? id }
  }, [view.queues, view.categories, t])

  // Which rows show, and in what order, is recomputed when the library's
  // structure, the filters or the sort change — or every frame when sorting
  // by a live column (speed, progress). A frame that only moves numbers
  // looks the rows up by id instead of re-filtering and re-sorting.
  const liveSort = layout.sort ? !!columnDef(layout.sort.column).live : false
  // Sorted by a live column, the order moves at most once a second, and not
  // at all while the pointer is over the list or a menu is open: the row
  // under the pointer, or the one a menu is for, stays put (GUI-025). A
  // change of structure (a download added, removed, or changing state)
  // still re-sorts at once.
  const [hoverList, setHoverList] = useState(false)
  const holdOrder = liveSort && (hoverList || menu !== null)
  const [liveTick, setLiveTick] = useState(0)
  useEffect(() => {
    if (!liveSort || holdOrder) return
    const h = window.setInterval(() => setLiveTick((n) => n + 1), 1000)
    return () => window.clearInterval(h)
  }, [liveSort, holdOrder])
  const shape = liveSort && !holdOrder ? `${liveTick}|${view.structure}` : view.structure
  const inScopeCount = useMemo(() => applyFilter(view.downloads, { scope, status: 'all', query: '' }, names).length, [view.structure, scope, names]) // eslint-disable-line react-hooks/exhaustive-deps
  const order = useMemo(() => {
    const filtered = applyFilter(view.downloads, { scope, status, protocol, query: deferredQuery }, names)
    return sortDownloads(filtered, layout.sort, { ...names, locale }).map((d) => d.id)
  }, [shape, scope, status, protocol, deferredQuery, names, layout.sort, locale]) // eslint-disable-line react-hooks/exhaustive-deps
  const rows = useMemo(() => order.map((id) => view.byId.get(id)).filter((d): d is DownloadItem => !!d), [order, view.byId])
  const tally = useMemo(() => counts(view.downloads), [view.structure]) // eslint-disable-line react-hooks/exhaustive-deps
  // Tags and saved filters (Stage B): the tag list and filters come from the
  // Core, read again whenever its configuration changes.
  const [org, setOrg] = useState<Organization>({ tags: [], filters: [] })
  useEffect(() => {
    void platform.organization().then(setOrg).catch(() => undefined)
  }, [view.settings])
  const tagNav = useMemo(() => tagsInUse(view.downloads).map((tag) => ({ tag, count: view.downloads.filter((d) => hasTag(d, tag)).length })), [view.downloads])
  const filterNav = useMemo(() => org.filters.map((filter) => ({ filter, count: view.downloads.filter((d) => matchesQuery(d, filter.query)).length })), [org.filters, view.downloads])

  // Rows that left the view leave the selection too.
  useEffect(() => {
    setSelection((s) => prune(s, new Set(order)))
  }, [order])

  const selected = useMemo(() => [...selection.ids].map((id) => view.byId.get(id)).filter((d): d is DownloadItem => !!d), [selection.ids, view.byId])
  const rowsRef = useRef(rows)
  rowsRef.current = rows
  // The update dialog: opened by the user (Help, Options, About, a notice),
  // never on its own.
  const update = useUpdateStatus()
  const [updateOpen, setUpdateOpen] = useState(false)
  const viewHandlers = useMemo(
    () => ({
      shortcuts: () => setShortcuts(true),
      tags: (items: readonly DownloadItem[]) => setTagging(items.map((d) => d.id)),
      refreshAddress: (d: DownloadItem) => setRefreshing(d),
      checkUpdates: () => {
        setUpdateOpen(true)
        void updateApi.check().catch((e) => actionFailedRef.current(e))
      },
      refresh: () => void store?.resync(),
      find: () => {
        searchRef.current?.focus()
        searchRef.current?.select()
      },
      selectAll: () => setSelection(selectAll(rowsRef.current.map((r) => r.id)))
    }),
    [store]
  )
  const commands = useCommands(selected, viewHandlers)
  const { run, enabled } = commands

  const ceiling = view.settings.max_connections_per_download ?? 64
  const ctx: CellContext = useMemo(
    () => ({ t, locale, queueName: names.queueName, categoryName: names.categoryName, ceiling, singleConnection: view.settings.acceleration === 'single_connection' }),
    [t, locale, names, ceiling, view.settings.acceleration]
  )

  // Double-click and Enter: the owner's matrix (`primaryAction`), decided
  // from the download as the Core last said it is, by its id — never by its
  // row. It only opens (or brings forward) a window; the shell keeps one per
  // download and kind, and a repeat asked for while one is still opening is
  // dropped here rather than raced.
  const opening = useRef(new Set<string>())
  // Read through a ref: a callback that changed with every progress frame
  // made every visible row render again each frame (GUI-023).
  const byIdRef = useRef(view.byId)
  byIdRef.current = view.byId
  const onPrimary = useCallback(
    (d: DownloadItem) => {
      setSelection({ ids: new Set([d.id]), anchor: d.id, focus: d.id })
      const now = byIdRef.current.get(d.id) ?? d
      const kind = primaryAction(now)
      const key = `${kind}:${now.id}`
      if (opening.current.has(key)) return
      opening.current.add(key)
      void openTool(kind, t, { download: now.id, name: now.name })
        .catch(actionFailedRef.current)
        .finally(() => opening.current.delete(key))
    },
    [t]
  )

  // ── menus ────────────────────────────────────────────────────────────────
  // Every menu entry for a command comes from the registry: label, shortcut, danger.
  const item = useCallback(
    (cmd: CommandId, arg?: number | string): MenuItem => {
      const def = COMMANDS[cmd]
      // A mixed selection: say how many of the selected downloads it acts on.
      const r = commands.reach(cmd)
      const label = r && r.count > 0 && r.count < r.total ? t('selection.menuPartial', { label: t(def.label), count: r.count, total: r.total }) : t(def.label)
      return { id: `${cmd}${arg ?? ''}`, label, shortcut: shortcutOf(cmd, t), danger: def.danger, disabled: !enabled(cmd), onSelect: () => void run(cmd, arg) }
    },
    [enabled, run, t, commands]
  )

  const moveToQueueMenu = useCallback(
    (): MenuEntry => ({
      kind: 'submenu',
      id: 'moveToQueue',
      label: t('menu.moveToQueue'),
      disabled: !enabled('moveToQueue'),
      items: view.queues.map((q) => ({
        id: `q${q.id}`,
        label: queueLabel(q, t),
        checked: selected.length > 0 && selected.every((d) => d.queueId === q.id),
        onSelect: () => void run('moveToQueue', q.id)
      }))
    }),
    [view.queues, selected, enabled, run, t]
  )

  // Cloud Export: one item per destination (Options › Cloud). Absent until
  // one exists.
  const exportMenu = useCallback(
    (): MenuEntry => ({
      kind: 'submenu',
      id: 'exportTo',
      label: t('menu.exportTo'),
      disabled: !enabled('exportTo'),
      items: (view.settings.cloud?.destinations ?? []).map((dst): MenuEntry => {
        const state = destinationStatus(dst, cloudConnections.get(dst.id))
        if (state === 'auth_required') {
          // The account must be connected again: the way there, not an
          // export that could only fail.
          return { id: `x${dst.id}`, label: t('cloud.menu.signIn', { name: dst.label }), icon: <KeyRound size={ICON.inline} aria-hidden="true" />, onSelect: () => void run('cloud') }
        }
        const said = state === 'offline' || state === 'limited' || state === 'failed' || state === 'testing' || state === 'disconnecting'
        return {
          id: `x${dst.id}`,
          label: said ? t('cloud.menu.state', { name: dst.label, state: t(`cloud.status.${state}` as MessageKey) }) : dst.label,
          icon: state === 'connected' ? <CheckCircle2 size={ICON.inline} aria-hidden="true" className="ok-text" /> : said ? <AlertTriangle size={ICON.inline} aria-hidden="true" /> : undefined,
          disabled: state === 'disconnecting',
          onSelect: () => void run('exportTo', dst.id)
        }
      })
    }),
    [view.settings.cloud, enabled, run, t, cloudConnections]
  )

  const categoryMenu = useCallback(
    (): MenuEntry => ({
      kind: 'submenu',
      id: 'category',
      label: t('menu.category'),
      disabled: !enabled('setCategory'),
      items: view.categories.map((c) => ({
        id: `c${c.id}`,
        label: categoryLabel(c, t),
        checked: selected.length > 0 && selected.every((d) => d.categoryId === c.id),
        onSelect: () => void run('setCategory', c.id)
      }))
    }),
    [view.categories, selected, enabled, run, t]
  )

  const priorityMenu = useCallback(
    (): MenuEntry => ({
      kind: 'submenu',
      id: 'priority',
      label: t('priority.label'),
      disabled: !enabled('setPriority'),
      items: PRIORITIES.map((p) => ({
        id: `p-${p}`,
        label: t(PRIORITY_LABEL[p]),
        checked: selected.length > 0 && selected.filter(hasPriority).every((d) => d.priority === p),
        onSelect: () => void run('setPriority', p)
      }))
    }),
    [selected, enabled, run, t]
  )

  // A download's own limit, beside its priority: the presets the status bar
  // offers, checked when every eligible selected download has that value.
  const speedLimitMenu = useCallback((): MenuEntry => {
    const limited = selected.filter(hasLimit)
    const all = (v: number | null): boolean => limited.length > 0 && limited.every((d) => d.limitBps === v)
    // One limit the selection shares that no preset names: Custom… is checked
    // and says what it is, so the menu never hides the value the Core holds.
    const shared = limited.length > 0 && limited.every((d) => d.limitBps === limited[0].limitBps) ? limited[0].limitBps : null
    const other = shared !== null && !SPEED_PRESETS.includes(shared) ? shared : null
    return {
      kind: 'submenu',
      id: 'speedLimit',
      label: t('menu.speedLimit'),
      disabled: !enabled('setSpeedLimit'),
      items: [
        { id: 'l-none', label: t('speed.unlimited'), checked: all(null), onSelect: () => void run('setSpeedLimit', 0) },
        { kind: 'separator' },
        ...SPEED_PRESETS.map((bps) => ({ id: `l-${bps}`, label: limitSpeed(bps, locale), checked: all(bps), onSelect: () => void run('setSpeedLimit', bps) })),
        { kind: 'separator' },
        {
          id: 'l-custom',
          label: other ? t('speed.customCurrent', { limit: limitSpeed(other, locale) }) : t('speed.custom'),
          checked: other !== null,
          onSelect: () => setCustomLimit({ target: 'selected', value: shared })
        }
      ]
    }
  }, [selected, enabled, run, t, locale])

  const queueOrderMenu = useCallback(
    (): MenuEntry => ({
      kind: 'submenu',
      id: 'queueOrder',
      label: t('menu.queueOrder'),
      disabled: !enabled('moveTop'),
      items: [item('moveTop'), item('moveBottom')]
    }),
    [enabled, item, t]
  )

  // Per-queue and per-download completion actions (ENG-069): what is armed,
  // read again whenever a menu that shows it opens.
  const [scoped, setScoped] = useState<[CompletionScope, CompletionAction][]>([])
  const readScoped = useCallback(() => void powerApi.scopedCompletionActions().then(setScoped).catch(() => undefined), [])
  useEffect(() => readScoped(), [readScoped])
  const scopedKind = useCallback(
    (scope: CompletionScope): CompletionAction['kind'] =>
      scoped.find(([s]) => (s.kind === 'queue' && scope.kind === 'queue' ? s.queue === scope.queue : s.kind === 'download' && scope.kind === 'download' && s.id === scope.id))?.[1].kind ?? 'none',
    [scoped]
  )
  const whenDoneMenu = useCallback(
    (scope: CompletionScope, name: string): MenuEntry => {
      const now = scopedKind(scope)
      return {
        kind: 'submenu',
        id: scope.kind === 'queue' ? 'queueWhenDone' : 'downloadWhenDone',
        label: t(scope.kind === 'queue' ? 'queue.whenDone' : 'download.whenDone'),
        items: SCOPED_COMPLETION_KINDS.map((k) => ({
          id: `done-${k}`,
          label: t(`completion.action.${k}` as MessageKey),
          checked: now === k,
          onSelect: () => {
            const action = { kind: k } as CompletionAction
            const set = scope.kind === 'queue' ? powerApi.setQueueCompletionAction(scope.queue, action) : powerApi.setDownloadCompletionAction(scope.id, action)
            void set
              .then(() => {
                readScoped()
                toastSpec({
                  text: k === 'none' ? t('completion.scopedOff', { name }) : t(scope.kind === 'queue' ? 'completion.armedQueue' : 'completion.armedDownload', { action: t(`completion.action.${k}` as MessageKey), name }),
                  kind: k === 'none' ? 'info' : 'ok'
                })
              })
              .catch((e) => toastSpec({ text: commandError(e, t).text, kind: 'warn' }))
          }
        }))
      }
    },
    [scopedKind, readScoped, t, toastSpec]
  )

  // The same order as the Downloads menu, only what applies to this
  // selection: open it, move it along, organise it, copy it, what is in it,
  // its details, take it off the list — and last, apart, what discards data.
  const rowMenuItems = useCallback((): MenuEntry[] => {
    const many = selected.length > 1
    const entries: MenuEntry[] = []
    if (!many) entries.push(item('open'), item('openFolder'))
    // A seeding torrent's Progress window is its seeding activity.
    if (!many && enabled('showProgress')) entries.push(selected[0]?.state === 'completed' ? { ...item('showProgress'), label: t('menu.seedingActivity') } : item('showProgress'))
    if (!many && enabled('preview')) entries.push(item('preview'))
    if (!many) entries.push({ kind: 'separator' })
    entries.push(item('resume'), item('pause'))
    if (enabled('retryNow')) entries.push(item('retryNow'))
    if (selected.some((d) => d.meteredAvailable)) entries.push(item('useMetered'))
    entries.push({ kind: 'separator' }, priorityMenu(), speedLimitMenu(), moveToQueueMenu(), categoryMenu(), item('tags'))
    // Queue order only means something for a download still waiting to start.
    if (enabled('moveTop')) entries.push(queueOrderMenu())
    entries.push({ kind: 'separator' })
    // An address is a direct download's: a torrent has none to copy, so a
    // selection of torrents only is not offered the item at all.
    const addressed = selected.some((d) => hasCapability(d, 'sourceUrl'))
    if (addressed) entries.push(item('copyUrl'))
    entries.push(item('copyPath'))
    // One torrent's specialist views, each the Properties window at its tab:
    // one short submenu rather than a row of technical commands.
    const one = !many ? selected[0] : undefined
    if (one && hasCapability(one, 'peers')) {
      const tab = (id: string, label: MessageKey): MenuEntry => ({ ...item('properties', id), label: t(label), shortcut: undefined, icon: undefined })
      entries.push({
        kind: 'submenu',
        id: 'torrentTools',
        label: t('menu.torrentTools'),
        items: [tab('files', 'props.tab.files'), tab('trackers', 'props.tab.trackers'), tab('peers', 'props.tab.peers'), tab('seeding', 'props.tab.seeding')]
      })
    }
    const content = (['rescan', 'cancelScan', 'extract', 'stopExtract', 'seed', 'stopSeeding', 'recheck'] as const).filter((c) => enabled(c))
    if (content.length) entries.push({ kind: 'separator' }, ...content.map((c) => item(c)))
    if (enabled('exportTo') && (view.settings.cloud?.destinations ?? []).length > 0) {
      refreshCloudConnections()
      entries.push(exportMenu())
    }
    // A page that is a playlist or a channel: its videos, to choose from (ENG-083).
    if (!many && selected[0]?.state === 'failed' && isPlaylistFailure(selected[0].error?.message)) {
      const page = selected[0].url
      entries.push({ id: 'playlist', label: t('playlist.choose'), onSelect: () => void openTool('batch', t, { args: { playlist: page } }) })
    }
    // One download not finished yet: what happens when it finishes (ENG-069).
    if (!many && selected[0] && !['completed', 'cancelled'].includes(selected[0].state)) {
      readScoped()
      entries.push(whenDoneMenu({ kind: 'download', id: selected[0].id }, selected[0].name))
    }
    if (!many) entries.push({ kind: 'separator' }, ...(addressed ? [item('redownload')] : []), ...(enabled('refreshAddress') ? [item('refreshAddress')] : []), item('properties'))
    entries.push({ kind: 'separator' }, item('remove'))
    entries.push({ kind: 'separator' }, item('cancel'), item('removeDelete'))
    return entries
  }, [selected, item, priorityMenu, moveToQueueMenu, categoryMenu, queueOrderMenu, exportMenu, view.settings.cloud, enabled, t, whenDoneMenu, readScoped])

  const columnMenuItems = useCallback((): MenuEntry[] => {
    // The list's font is read when Auto-size runs, not each time the menus
    // are built — which is every progress frame (GUI-024).
    const font = (): string => (document.querySelector('.table') ? getComputedStyle(document.querySelector('.table')!).font : '13px sans-serif')
    const cols: MenuEntry[] = availableColumns().map((c) => ({
      id: `col-${c.id}`,
      label: t(c.tip ?? c.title),
      checked: !layout.hidden.includes(c.id),
      disabled: c.id === 'name',
      onSelect: () => setLayout({ ...layout, hidden: layout.hidden.includes(c.id) ? layout.hidden.filter((x) => x !== c.id) : [...layout.hidden, c.id] })
    }))
    return [
      ...cols,
      { kind: 'separator' },
      { id: 'autosize', label: t('menu.autoSizeColumns'), onSelect: () => setLayout(autoSizeAll(layout, rows, ctx, t, font())) },
      { id: 'reset', label: t('menu.resetColumns'), onSelect: () => setLayout(defaultLayout()) }
    ]
  }, [layout, rows, ctx, t, setLayout])

  const speedMenuItems = useCallback((): MenuEntry[] => {
    const limit = view.settings.global_limit_bps
    // Through the executor: a Core refusal is reported like any other.
    const set = (bps: number): void => void run('setGlobalLimit', bps)
    return [
      { id: 'unl', label: t('speed.unlimited'), checked: !limit, onSelect: () => set(0) },
      { kind: 'separator' },
      ...SPEED_PRESETS.map((bps) => ({ id: `s${bps}`, label: limitSpeed(bps, locale), checked: limit === bps, onSelect: () => set(bps) })),
      { kind: 'separator' },
      // A limit no preset names is shown, and checked, as itself.
      {
        id: 'custom',
        label: limit && !SPEED_PRESETS.includes(limit) ? t('speed.customCurrent', { limit: limitSpeed(limit, locale) }) : t('speed.custom'),
        checked: !!limit && !SPEED_PRESETS.includes(limit),
        onSelect: () => setCustomLimit({ target: 'global' })
      }
    ]
  }, [view.settings.global_limit_bps, t, locale, run])

  // A refusal from an action started outside the command registry (a
  // notification's button, a queue's menu) is reported like any other.
  const actionFailed = useCallback((e: unknown) => toastSpec({ ...commandError(e, t), kind: 'warn' }), [toastSpec, t])
  const queueFailed = actionFailed
  actionFailedRef.current = actionFailed
  const queueMenuItems = useCallback(
    (q: CoreQueue): MenuEntry[] => [
      // Every queue action reports a refusal the same way, from wherever it
      // was started: the sidebar, the scope bar or the Queues window.
      { id: 'start', label: t('queue.start'), disabled: q.running, onSelect: () => void powerApi.startQueue(q.id).catch(queueFailed) },
      { id: 'stop', label: t('queue.stop'), disabled: !q.running, onSelect: () => void powerApi.stopQueue(q.id).catch(queueFailed) },
      { kind: 'separator' },
      { id: 'schedule', label: t('queue.schedule'), onSelect: () => void run('scheduler', q.id) },
      whenDoneMenu({ kind: 'queue', queue: q.id }, queueLabel(q, t)),
      // Rename edits the name in place; Properties shows the queue's settings.
      { id: 'rename', label: t('queue.rename'), onSelect: () => void openTool('queues', t, { args: { focus: q.id, rename: true } }).catch(queueFailed) },
      { id: 'props', label: t('queue.properties'), onSelect: () => void run('queues', q.id) },
      { kind: 'separator' },
      {
        id: 'delete',
        label: t('queue.delete'),
        danger: true,
        disabled: q.id === MAIN_QUEUE,
        onSelect: () =>
          void ask({
            title: t('confirm.deleteQueue.title', { name: queueLabel(q, t) }),
            body: t('confirm.deleteQueue.body', { count: q.order.length }),
            tone: 'warn',
            buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('confirm.deleteQueue.confirm'), kind: 'danger' }],
            cancelIndex: 0
          })
            .then((i) => (i === 1 ? powerApi.deleteQueue(q.id) : undefined))
            .catch(queueFailed)
      }
    ],
    [run, ask, t, queueFailed, whenDoneMenu]
  )

  const menus: MenuDef[] = useMemo(() => {
    const theme = (v: 'light' | 'dark' | 'system', label: string): MenuEntry => ({ id: `theme-${v}`, label, checked: prefs.theme === v, onSelect: () => setPref('theme', v) })
    return [
      {
        id: 'file',
        label: t('menu.file'),
        items: [
          item('add'),
          item('batch'),
          item('torrent'),
          item('importUrls'),
          item('exportUrls'),
          { kind: 'separator' },
          item('openDownloadFolder'),
          { kind: 'separator' },
          item('exit')
        ]
      },
      {
        // Selection and clipboard: what every Windows list offers here.
        id: 'edit',
        label: t('menu.edit'),
        items: [item('selectAll'), item('find'), { kind: 'separator' }, item('copyUrl'), item('copyPath')]
      },
      {
        id: 'downloads',
        label: t('menu.downloads'),
        // By intent: the transfer, the file, organising it, what is in it,
        // its details, every download at once, the list — and last, apart,
        // the three that discard something, each asking first.
        items: [
          item('resume'),
          item('pause'),
          item('retryNow'),
          { kind: 'separator' },
          item('open'),
          item('openFolder'),
          item('redownload'),
          item('refreshAddress'),
          { kind: 'separator' },
          priorityMenu(),
          speedLimitMenu(),
          moveToQueueMenu(),
          categoryMenu(),
          item('tags'),
          ...(enabled('moveTop') ? [queueOrderMenu()] : []),
          // From the menu bar too (GUI-098): where to send it, or, before any
          // place is set up, the Cloud page to set one up.
          (view.settings.cloud?.destinations ?? []).length > 0 ? exportMenu() : item('cloud'),
          { kind: 'separator' },
          item('rescan'),
          item('cancelScan'),
          item('extract'),
          item('stopExtract'),
          item('seed'),
          item('stopSeeding'),
          item('recheck'),
          { kind: 'separator' },
          item('properties'),
          selected.length === 1 && selected[0].state === 'completed' && enabled('showProgress') ? { ...item('showProgress'), label: t('menu.seedingActivity') } : item('showProgress'),
          { kind: 'separator' },
          item('resumeAll'),
          item('pauseAll'),
          { kind: 'separator' },
          item('remove'),
          item('removeCompleted'),
          { kind: 'separator' },
          item('cancel'),
          item('cancelAll'),
          item('removeDelete')
        ]
      },
      {
        id: 'view',
        label: t('menu.view'),
        items: [
          { kind: 'submenu', id: 'columns', label: t('menu.columns'), items: columnMenuItems() },
          { kind: 'separator' },
          { id: 'sidebar', label: t('menu.sidebar'), checked: !prefs.sidebarCollapsed, onSelect: () => setPref('sidebarCollapsed', !prefs.sidebarCollapsed) },
          { id: 'toolbar', label: t('menu.toolbar'), checked: prefs.showToolbar, onSelect: () => setPref('showToolbar', !prefs.showToolbar) },
          { id: 'inspector', label: t('menu.inspector'), checked: prefs.showInspector, onSelect: () => setPref('showInspector', !prefs.showInspector) },
          { id: 'statusbar', label: t('menu.statusBar'), checked: prefs.showStatusBar, onSelect: () => setPref('showStatusBar', !prefs.showStatusBar) },
          { kind: 'separator' },
          {
            kind: 'submenu',
            id: 'density',
            label: t('menu.density'),
            items: [
              { id: 'd-normal', label: t('menu.densityComfortable'), checked: prefs.density === 'normal', onSelect: () => setPref('density', 'normal') },
              { id: 'd-compact', label: t('menu.densityCompact'), checked: prefs.density === 'compact', onSelect: () => setPref('density', 'compact') }
            ]
          },
          { kind: 'submenu', id: 'theme', label: t('menu.theme'), items: [theme('system', t('theme.system')), theme('light', t('theme.light')), theme('dark', t('theme.dark'))] },
          { id: 'customize', label: t('toolbar.customize'), onSelect: () => setCustomizing(true) },
          { kind: 'separator' },
          item('refresh')
        ]
      },
      {
        id: 'tools',
        label: t('menu.tools'),
        // By purpose, in the toolbar's order: planning; torrents and where
        // finished files go; what VoltGet sees; automation; then Options.
        items: [
          item('scheduler'),
          item('queues'),
          { kind: 'separator' },
          item('torrentSettings'),
          item('createTorrent'),
          item('rssFeeds'),
          item('cloud'),
          { kind: 'separator' },
          item('insights'),
          item('network'),
          item('browser'),
          { kind: 'separator' },
          item('watches'),
          item('securityCenter'),
          item('rules'),
          { kind: 'separator' },
          item('options')
        ]
      },
      {
        id: 'help',
        label: t('menu.help'),
        // Help that helps: the Guide and its first articles, the topics, the
        // shortcuts; then when something is wrong; then the product itself.
        items: [
          item('help'),
          { ...item('help', 'gettingStarted'), label: t('menu.gettingStarted'), icon: undefined },
          { ...item('help', 'howItWorks'), label: t('menu.howItWorks'), icon: undefined },
          {
            kind: 'submenu',
            id: 'helpTopics',
            label: t('menu.helpTopics'),
            items: (['browser', 'boost', 'queues', 'torrent', 'organize', 'insights', 'security'] as const).map((a) => ({ ...item('help', a), label: t(`help.${a}.title` as MessageKey) }))
          },
          item('shortcuts'),
          { kind: 'separator' },
          { ...item('help', 'tStart'), label: t('menu.troubleshooting') },
          item('supportInfo'),
          item('exportDiagnostics'),
          { kind: 'separator' },
          item('checkUpdates'),
          item('about')
        ]
      }
    ]
  }, [t, item, moveToQueueMenu, categoryMenu, queueOrderMenu, exportMenu, view.settings.cloud, enabled, columnMenuItems, prefs, setPref, store, selected])

  // ── keyboard shortcuts: the registry's, plus menu-bar access ──────────
  // Alt on its own (pressed and released with nothing else) opens the menu
  // bar, as in Windows; Alt with another key is a chord (Alt+Enter).
  const altAlone = useRef(false)
  // What the listener needs, read when a key is pressed: the listener is
  // added once, not again with every progress frame (GUI-024).
  const keyState = useRef({ menu, shortcuts, customizing, run, enabled })
  keyState.current = { menu, shortcuts, customizing, run, enabled }
  useEffect(() => {
    const blocked = (): boolean => {
      const k = keyState.current
      return !!(k.menu || k.shortcuts || k.customizing || document.querySelector('.backdrop'))
    }
    const onKey = (e: KeyboardEvent): void => {
      altAlone.current = e.key === 'Alt' && !e.repeat
      if (blocked()) return
      const typing = /^(INPUT|TEXTAREA|SELECT)$/.test((e.target as HTMLElement)?.tagName ?? '')
      const cmd = commandForKey(e, 'global', typing)
      if (cmd) {
        e.preventDefault()
        // A held key repeats; a command runs once per press (GUI-026).
        if (!e.repeat && keyState.current.enabled(cmd)) void keyState.current.run(cmd)
        return
      }
      if (e.key === 'F10' && !e.shiftKey) return e.preventDefault(), menubarRef.current?.focus()
      if (e.key === 'Alt') e.preventDefault()
      // Alt+letter opens the menu that letter names (Alt+F: File).
      else if (e.altKey && !typing && menubarRef.current?.accessKey(e)) e.preventDefault()
    }
    const onKeyUp = (e: KeyboardEvent): void => {
      if (e.key !== 'Alt' || !altAlone.current || blocked()) return
      altAlone.current = false
      if (/^(INPUT|TEXTAREA|SELECT)$/.test((e.target as HTMLElement)?.tagName ?? '')) return
      e.preventDefault()
      menubarRef.current?.focus()
    }
    window.addEventListener('keydown', onKey)
    window.addEventListener('keyup', onKeyUp)
    return () => {
      window.removeEventListener('keydown', onKey)
      window.removeEventListener('keyup', onKeyUp)
    }
  }, [])

  const onTableKey = useCallback(
    (e: React.KeyboardEvent): boolean => {
      const cmd = commandForKey(e, 'table')
      if (!cmd) return false
      // Holding Space toggles once; holding Delete asks once (GUI-026).
      if (!e.repeat && enabled(cmd)) void run(cmd)
      return true
    },
    [run, enabled]
  )

  // ── the tray: menu in the user's language, status, and its commands ────
  // A short menu, by design: the registry's labels for its commands, and the
  // one setting the tray can change. Everything else is in the window.
  const trayLabels = useMemo(
    () => ({
      open: t(COMMANDS.showMain.label),
      add: t(COMMANDS.add.label),
      torrent: t(COMMANDS.torrent.label),
      clipboard: t('tray.clipboard'),
      resume_all: t(COMMANDS.resumeAll.label),
      pause_all: t(COMMANDS.pauseAll.label),
      exit: t(COMMANDS.exit.label)
    }),
    [t]
  )
  // The tray shows state, it does not keep any: whether Pause All or Resume
  // All is offered is the same question the toolbar asks, and the clipboard
  // check mark is the stored setting, so toggling it in either place moves
  // both.
  const canPause = enabled('pauseAll')
  const canResume = enabled('resumeAll')
  useEffect(() => {
    if (!view.ready) return
    void setTrayMenu({
      labels: trayLabels,
      clipboard_on: prefs.clipboardMonitor,
      can_pause: canPause,
      can_resume: canResume
    }).catch(() => undefined)
  }, [trayLabels, view.ready, prefs.clipboardMonitor, canPause, canResume])

  const running = view.downloads.filter(isRunning)
  const totalSpeed = running.reduce((a, d) => a + d.speed, 0)
  const attention = view.downloads.some((d) => d.held)
  const paused = !running.length && view.downloads.some((d) => d.state === 'paused')
  const trayActivity: TrayActivity = attention ? 'attention' : running.length ? 'active' : paused ? 'paused' : 'idle'
  const trayTip = running.length
    ? `VoltGet\n${t('tray.tipActive', { count: running.length, speed: rate(totalSpeed, locale) })}`
    : paused
      ? `VoltGet\n${t('tray.tipPaused')}`
      : `VoltGet\n${t('tray.tipReady')}`
  // The tray follows the downloads: a change of activity (idle, active,
  // paused, attention) goes at once, the tooltip's speed every 1.5 s at most,
  // so it is never more than 2 s old (W2: at a 2 s spacing, timer slack made
  // gaps of 2004-2015 ms in the real app).
  // A throttle, not a debounce — a debounce reset by every progress frame
  // never fired while anything downloaded (GUI-027).
  const lastTray = useRef({ key: '', activity: '' as TrayActivity | '', at: 0 })
  const trayTimer = useRef<number | undefined>(undefined)
  useEffect(() => {
    const key = `${trayActivity}|${trayTip}`
    const last = lastTray.current
    if (key === last.key) return
    const send = (): void => {
      lastTray.current = { key, activity: trayActivity, at: Date.now() }
      void setTrayStatus(trayTip, trayActivity).catch(() => undefined)
    }
    window.clearTimeout(trayTimer.current)
    const wait = trayActivity !== last.activity ? 0 : Math.max(0, TRAY_TIP_MS - (Date.now() - last.at))
    if (wait === 0) send()
    else trayTimer.current = window.setTimeout(send, wait)
  }, [trayActivity, trayTip])
  useEffect(() => () => window.clearTimeout(trayTimer.current), [])

  const runRef = useRef(run)
  runRef.current = run
  useEffect(() => {
    let off: (() => void) | undefined
    void onTrayCommand((id) => {
      // Alive: the shell need not exit by itself (GUI-049).
      void trayAck().catch(() => undefined)
      const r = runRef.current
      const cmd = commandForTray(id)
      if (cmd) void r(cmd)
      // The one setting the tray can change. It writes the same preference
      // Options writes, so both surfaces follow it rather than each other.
      else if (id === 'clipboard') setPref('clipboardMonitor', !prefsRef.current.clipboardMonitor)
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  // ── what happened while the user was elsewhere ─────────────────────────
  // Completions, failures and finished extractions all go through the
  // notification centre, which puts each in this window when it is on screen
  // and on the desktop when it is not — never both — and only if the user
  // has that kind switched on. A download whose own window is open (its
  // Progress or completion window) already shows what happened to it, and
  // gets nothing more.
  const viewRef = useRef(view)
  viewRef.current = view
  // Brings the window back with the list narrowed to what the notice was about.
  const showStatus = useCallback((status: StatusFilter) => {
    void showMainWindow().catch(() => undefined)
    setScope({ kind: 'all' })
    setStatus(status)
  }, [])

  // With completion windows on (the default), each finished download has its
  // window and gets no notification as well. With them off — or past the
  // number of windows the shell will open at once — one notification covers
  // however many finish together. The chime plays once per burst either way.
  const finished = useRef(new Map<number, boolean>())
  const soundBlockedSaid = useRef(false)
  const flushTimer = useRef<number | undefined>(undefined)
  const noteFinished = useCallback(
    (id: number, notice: boolean) => {
      finished.current.set(id, notice || finished.current.get(id) === true)
      window.clearTimeout(flushTimer.current)
      flushTimer.current = window.setTimeout(() => {
        const batch = finished.current
        finished.current = new Map()
        // A chime the system kept silent is said once, rather than missed
        // without a word (GUI-044).
        if (prefsRef.current.soundOnDone)
          void chime().then((played) => {
            if (played === false && !soundBlockedSaid.current) {
              soundBlockedSaid.current = true
              toastSpec({ text: t('sound.blocked'), kind: 'info' })
            }
          })
        const ids = [...batch].filter(([, n]) => n).map(([i]) => i)
        const d = ids.length === 1 ? viewRef.current.byId.get(ids[0]) : undefined
        if (ids.length === 1 && d) {
          const name = safeName(d.name)
          void notifier.post(
            {
              id: `done:${d.id}`,
              category: 'completed',
              severity: 'success',
              title: t(PROTOCOLS[d.protocol].group === 'torrent' ? 'notify.torrentDone.title' : 'notify.done.title'),
              body: name,
              actions: [
                { id: 'open', label: t('menu.open') },
                { id: 'openFolder', label: t('menu.openFolder') }
              ]
            },
            (a) => {
              if (a === 'open') void openGated(d.id, d.name).catch((e) => actionFailedRef.current(e))
              if (a === 'openFolder') void revealDownload(d.id).catch((e) => actionFailedRef.current(e))
            },
            { inApp: { text: t('toast.completedOne', { name: ltr(name) }) } }
          )
        } else if (ids.length > 1) {
          void notifier.post(
            {
              id: `done:${ids.join(',')}`,
              category: 'completed',
              severity: 'success',
              title: t('toast.completedMany', { count: ids.length }),
              body: '',
              actions: [{ id: 'show', label: t('toast.showCompleted') }]
            },
            (a) => a === 'show' && showStatus('completed')
          )
        }
      }, 600)
    },
    [t, notifier, showStatus]
  )
  useEffect(() => {
    if (!store) return
    return store.onCompleted((id) => noteFinished(id, !prefsRef.current.showCompletionWindow))
  }, [store, noteFinished])
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onCompletionOverflow((id) => noteFinished(id, true))
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [noteFinished])

  // A failure is said once per failure. Several failing together — a network
  // dropping under a whole queue — are one notification.
  const failures = useMemo(
    () =>
      new Coalescer<number>((ids) => {
        const items = [...new Set(ids)].map((i) => viewRef.current.byId.get(i)).filter((d): d is DownloadItem => !!d && d.state === 'failed')
        if (items.length === 1) {
          const [d] = items
          const name = safeName(d.name)
          // The presented reason, never the Core's own words: those can carry
          // a URL, a path or a provider's message.
          const reason = d.error ? downloadError(d.error, t).text : ''
          const actions: { id: NotificationActionId; label: string }[] = resumable(d) ? [{ id: 'retry', label: t('notify.retry') }] : []
          actions.push({ id: 'show', label: t('toast.showCompleted') })
          void notifier.post(
            { id: `fail:${d.id}`, category: 'failed', severity: 'warn', title: t('notify.failed.title'), body: name, actions },
            (a) => {
              if (a === 'retry') void core.resumeItem(d).catch((e) => actionFailedRef.current(e))
              if (a === 'show') showStatus('failed')
            },
            { detail: reason, inApp: { text: t('toast.failedOne', { name: ltr(name), reason }) } }
          )
        } else if (items.length > 1) {
          void notifier.post(
            {
              id: `fail:${items.map((d) => d.id).join(',')}`,
              category: 'failed',
              severity: 'warn',
              title: t('notify.failedMany.title', { count: items.length }),
              body: '',
              actions: [{ id: 'show', label: t('toast.showCompleted') }]
            },
            (a) => a === 'show' && showStatus('failed')
          )
        }
      }),
    [t, notifier, showStatus]
  )
  useEffect(() => () => failures.dispose(), [failures])
  // A data quota's warning: said once per quota and period, by the Core.
  const queuesRef = useRef(view.queues)
  queuesRef.current = view.queues
  useEffect(() => {
    if (!store) return
    return store.onQuotaWarning((w) =>
      toastSpec({
        key: `quota:${w.quota.id}:${w.reached_limit ? 'limit' : 'share'}`,
        text: t(w.reached_limit ? 'quota.toast.limit' : 'quota.toast.share', {
          scope: scopeLabel(w.quota.scope, t, queuesRef.current),
          used: bytes(w.used_bytes, locale),
          limit: bytes(w.quota.limit_bytes, locale)
        }),
        kind: 'warn',
        duration: 12000,
        dismissLabel: t('common.close'),
        actions: []
      })
    )
  }, [store, toastSpec, t, locale])
  useEffect(() => {
    if (!store) return
    return store.onLifecycle((e) => {
      if (e.kind !== 'failed' || e.error?.kind === 'cancelled') return
      void downloadWindowOpen(e.id)
        .catch(() => false)
        .then((open) => open || failures.add(e.id))
    })
  }, [store, failures])

  // An archive finishing — or failing — to extract is not a download event;
  // it is a change in the download's archive state. Only changes seen while
  // running count: what the first view already shows is not news.
  const archives = useRef<Map<number, string> | null>(null)
  useEffect(() => {
    if (!view.ready) return
    const now = new Map(view.downloads.filter((d) => d.archive).map((d) => [d.id, d.archive!.state] as const))
    const before = archives.current
    archives.current = now
    if (!before) return
    for (const [id, state] of now) {
      if (before.get(id) === state || (state !== 'complete' && state !== 'failed')) continue
      const d = view.byId.get(id)
      if (!d) continue
      const name = safeName(d.name)
      const done = state === 'complete'
      void downloadWindowOpen(id)
        .catch(() => false)
        .then((open) => {
          if (open) return
          void notifier.post(
            {
              id: `extract:${id}:${state}`,
              category: done ? 'extracted' : 'extractFailed',
              severity: done ? 'success' : 'warn',
              title: t(done ? 'notify.extracted.title' : 'notify.extractFailed.title'),
              body: name,
              actions: done ? [{ id: 'openFolder', label: t('menu.openFolder') }] : [{ id: 'show', label: t('toast.showCompleted') }]
            },
            (a) => {
              if (a === 'openFolder') void revealDownload(id).catch((e) => actionFailedRef.current(e))
              if (a === 'show') showStatus('all')
            },
            { inApp: { text: t(done ? 'toast.extracted' : 'toast.extractFailed', { name: ltr(name) }) } }
          )
        })
    }
  }, [view, t, notifier, showStatus])

  // A malware scan's result is, like extraction's, a change in the
  // download's state. A threat is always news; a scan that could not be
  // done is news once. A clean result is not announced: it is what the list
  // and the completion window say, and a notice for every file would be
  // noise. The notice names the file only — never a link or a token — and
  // never brings VoltGet forward by itself.
  const scans = useRef<Map<number, string> | null>(null)
  useEffect(() => {
    if (!view.ready) return
    const key = (s: NonNullable<DownloadItem['scan']>): string => (s.state === 'threat' || s.extracted === 'threat' ? 'threat' : s.state)
    const now = new Map(view.downloads.filter((d) => d.scan).map((d) => [d.id, key(d.scan!)] as const))
    const before = scans.current
    scans.current = now
    if (!before) return
    for (const [id, state] of now) {
      if (before.get(id) === state || (state !== 'threat' && state !== 'failed')) continue
      const d = view.byId.get(id)
      if (!d) continue
      const name = safeName(d.name)
      const threat = state === 'threat'
      void notifier.post(
        {
          id: `scan:${id}:${state}`,
          category: threat ? 'threat' : 'scanFailed',
          severity: 'warn',
          title: t(threat ? 'notify.threat.title' : 'notify.scanFailed.title'),
          body: name,
          actions: threat
            ? [
                { id: 'security', label: t('scan.openSecurity') },
                { id: 'show', label: t('toast.showCompleted') }
              ]
            : [{ id: 'show', label: t('toast.showCompleted') }]
        },
        (a) => {
          // A refusal is said, never swallowed (GUI-039).
          if (a === 'security') void scanApi.openWindowsSecurity().catch((e) => actionFailedRef.current(e))
          if (a === 'show') showStatus('all')
        },
        { inApp: { text: t(threat ? 'toast.threatOne' : 'toast.scanFailedOne', { name: ltr(name) }) } }
      )
    }
  }, [view, t, notifier, showStatus])

  // ── the updater ─────────────────────────────────────────────────────────
  // Another window (Options, About) asks for the dialog.
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onOpenUpdateDialog(() => setUpdateOpen(true))
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [])

  // What the updater wants the user to hear about, through the notification
  // centre like everything else: in the window when it is on screen, on the
  // desktop when VoltGet is hidden, never bringing VoltGet forward by
  // itself. Each notice is in exactly one status, told apart by `seq`. The
  // notice names a version, never an address.
  const noticeSeq = useRef(0)
  const updateOpenRef = useRef(updateOpen)
  updateOpenRef.current = updateOpen
  useEffect(() => {
    const u = update
    if (!u?.notice || u.seq <= noticeSeq.current) return
    noticeSeq.current = u.seq
    // The dialog already says it, where the user is looking.
    if (updateOpenRef.current) return
    const version = u.release?.version ?? ''
    const open = (): void => {
      void showMainWindow().catch(() => undefined)
      setUpdateOpen(true)
    }
    const later = (): void => void updateApi.later().catch(() => undefined)
    const n =
      u.notice === 'available'
        ? {
            title: t('notify.update.available.title'),
            body: t('update.available', { version }),
            severity: 'info' as const,
            actions: [
              { id: 'view' as const, label: t('update.view') },
              { id: 'later' as const, label: t('update.later') }
            ]
          }
        : u.notice === 'ready'
          ? {
              title: t('notify.update.ready.title'),
              body: t('update.ready', { version }),
              severity: 'success' as const,
              actions: [
                { id: 'install' as const, label: t('update.install') },
                { id: 'later' as const, label: t('update.later') }
              ]
            }
          : {
              title: t(u.security ? 'update.rejected.title' : 'notify.update.failed.title'),
              body: t(u.fault ? faultText(u.fault) : 'update.fault.generic'),
              severity: 'warn' as const,
              actions: [{ id: 'view' as const, label: t('update.view') }]
            }
    void notifier.post(
      { id: `update:${u.notice}:${version}:${u.seq}`, category: 'update', ...n },
      (a) => {
        // Install opens the dialog at its Ready step: what an installation
        // would interrupt is answered there, never skipped from a notice.
        if (a === 'view' || a === 'install') open()
        if (a === 'later') later()
      },
      { inApp: { text: n.body } }
    )
  }, [update, t, notifier])

  // After an update, say so once.
  const updatedSaid = useRef(false)
  useEffect(() => {
    if (!update?.just_updated || updatedSaid.current) return
    updatedSaid.current = true
    toastSpec({ key: 'updated', text: t('update.justUpdated', { version: ltr(productVersion(update.current_version)) }), kind: 'ok', duration: 8000, dismissLabel: t('common.close'), actions: [] })
  }, [update, t, toastSpec])

  // A job store that had to be recovered, said once. The Core has already
  // kept a copy of it; this says so, and what happened, without the
  // diagnostic detail (which is in the log).
  const recoverySaid = useRef(false)
  useEffect(() => {
    if (recoverySaid.current) return
    recoverySaid.current = true
    // A backup restored at this start is said once, with where the state it
    // replaced was kept.
    void platform
      .restoreApplied()
      .then((r) => {
        if (!r) return
        const text = t('data.restoreDone', { made: dateTime(r.created_unix * 1000, locale), path: ltr(r.previous_store ?? '') })
        toastSpec({ key: 'restore-applied', text, kind: 'ok', duration: 15000, dismissLabel: t('common.close'), actions: [] })
      })
      .catch(() => undefined)
    void core
      .storeRecovery()
      .then((r) => {
        if (!r) return
        // Taken back from the previous save: nothing was lost, and the
        // sentence says that rather than "repaired" (P4-F4, ENG-066).
        const text = r.restored_from_previous_save
          ? t('recovery.store.restored')
          : r.unreadable_store
          ? t('recovery.store.unreadable')
          : r.unreadable_downloads > 0
            ? t('recovery.store.setAside', { count: r.unreadable_downloads })
            : r.newer_contract != null
              ? t('recovery.store.newer')
              : t('recovery.store.repaired')
        toastSpec({ key: 'store-recovery', text, kind: 'warn', duration: 15000, dismissLabel: t('common.close'), actions: [] })
      })
      .catch(() => undefined)
  }, [t, toastSpec, locale])

  // ── where the window went, said once ────────────────────────────────────
  // Close puts VoltGet in the notification area, which is a surprise exactly
  // once. Only the fact that it has been said is remembered.
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onHiddenToTray(() => {
      if (prefsRef.current.closeToTrayNoticeShown) return
      setPref('closeToTrayNoticeShown', true)
      void showNotice({
        id: 'close-to-tray',
        title: t('notice.closeToTray.title'),
        body: t('notice.closeToTray.body'),
        kind: 'info'
      }).catch(() => undefined)
    })
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [t, setPref])

  // ── links, torrent files and magnet links dropped on the window ─────────
  const drop = useDropImport()

  const openMenu = (m: OpenMenu): void => setMenu({ ...m, returnTo: document.activeElement as HTMLElement | null })
  const focusTable = (): void => (document.querySelector('.table') as HTMLElement | null)?.focus()

  // The list's callbacks keep their identity from frame to frame, so a row
  // whose download did not change does not render again (GUI-023).
  const listState = useRef({ rows, selection, item, t })
  listState.current = { rows, selection, item, t }
  const onRowClick = useCallback(
    (id: number, mods: { ctrl: boolean; shift: boolean }) => setSelection((s) => clickSelect(s, id, mods, listState.current.rows.map((r) => r.id))),
    []
  )
  const onRowMenu = useCallback((at: { x: number; y: number }, id: number | null) => {
    const { selection: sel, item: it, t: tt } = listState.current
    if (id === null) {
      setSelection(EMPTY_SELECTION)
      // The empty part of the list offers what the File menu offers
      // for adding, and the whole-list actions.
      setMenu({
        at,
        label: tt('menu.downloads'),
        items: [it('add'), it('batch'), it('torrent'), it('importUrls'), { kind: 'separator' }, it('selectAll'), it('find'), { kind: 'separator' }, it('resumeAll'), it('pauseAll'), it('cancelAll'), it('removeCompleted')],
        returnTo: document.activeElement as HTMLElement | null
      })
      return
    }
    setSelection(contextClick(sel, id))
    // The menu is built from the new selection on the next render.
    window.setTimeout(() => setMenu({ at, label: tt('menu.downloads'), items: [], returnTo: document.activeElement as HTMLElement | null }), 0)
  }, [])
  // A row's menu is built once, from the selection it opened on, and kept as
  // it was while it is open — not rebuilt with every progress frame
  // (GUI-025). What a stale entry asks for, the Core still decides.
  const rowMenuRef = useRef(rowMenuItems)
  rowMenuRef.current = rowMenuItems
  useEffect(() => {
    if (!menu || menu.items.length > 0) return
    const items = rowMenuRef.current()
    setMenu((m) => (m && m.items.length === 0 ? (items.length ? { ...m, items } : null) : m))
  }, [menu])

  // Nothing at all; nothing in this scope (a category with no downloads);
  // a Downloads status view that is simply empty (nothing has failed); or
  // something the search, status or type hides. Clearing the filters keeps the scope
  // the user chose and resets only those refinements.
  const empty = view.downloads.length === 0 ? (
    <EmptyState onAdd={() => void run('add')} onTorrent={() => void run('torrent')} />
  ) : inScopeCount === 0 && scope.kind !== 'all' ? (
    <div className="empty small">
      <p>{t(scope.kind === 'category' ? 'empty.category' : 'empty.scope')}</p>
      <button className="btn btn-sm" onClick={() => void run('add')}>{t('empty.addUrl')}</button>
    </div>
  ) : scope.kind === 'all' && status !== 'all' && !deferredQuery.trim() && protocol === 'all' ? (
    <div className="empty small">
      <p>{t(EMPTY_STATUS[status])}</p>
    </div>
  ) : (
    <div className="empty small">
      <p>{t('empty.filtered')}</p>
      <button className="btn btn-sm" onClick={() => { setQuery(''); setStatus('all'); setProtocol('all') }}>{t('empty.clearFilters')}</button>
    </div>
  )

  const hasVisibleInspector = prefs.showInspector
  // The workspace's title: the scope the sidebar points at, or the status
  // view within All.
  const workspaceTitle =
    scope.kind === 'all'
      ? status === 'all'
        ? t('workspace.all')
        : t(`nav.${status === 'seeding' ? 'completed' : status}` as MessageKey)
      : scope.kind === 'category'
        ? names.categoryName(scope.id)
        : scope.kind === 'queue'
          ? names.queueName(scope.id)
          : scope.kind === 'tag'
            ? scope.tag
            : org.filters.find((f) => f.id === scope.id)?.name ?? t('nav.savedFilters')
  return (
    <div className={'app' + (prefs.sidebarCollapsed ? ' sidebar-collapsed' : '') + (maximized ? ' is-max' : '') + (windowActive ? '' : ' is-inactive')}>
      <TitleBar />
      <MenuBar ref={menubarRef} menus={menus} label={t('menu.label')} />
      {prefs.showToolbar && (
        <Toolbar
          items={toolbarItems}
          commands={commands}
          onAddMenu={(rect) =>
            openMenu({
              at: { rect, side: 'below' },
              label: t('toolbar.addMore'),
              items: [item('add'), item('batch'), item('torrent'), item('importUrls')]
            })
          }
          onOverflow={(rect, cmds) => openMenu({ at: { rect, side: 'below' }, label: t('toolbar.more'), items: cmds.map((c) => item(c)) })}
          // Export in two clicks (GUI-097): Cloud, then where to.
          onCloud={
            enabled('exportTo') && (view.settings.cloud?.destinations ?? []).length > 0
              ? (rect) => {
                  refreshCloudConnections()
                  const m = exportMenu()
                  openMenu({ at: { rect, side: 'below' }, label: m.kind === 'submenu' ? m.label : t('menu.exportTo'), items: [...(m.kind === 'submenu' ? m.items : []), { kind: 'separator' }, item('cloud')] })
                }
              : undefined
          }
          onMenu={(at) =>
            openMenu({ at, label: t('toolbar.label'), items: [{ id: 'customize', label: t('toolbar.customize'), onSelect: () => setCustomizing(true) }, { id: 'hide', label: t('toolbar.hide'), onSelect: () => setPref('showToolbar', false) }] })
          }
        />
      )}
      <div className="workspace">
        <Sidebar
          scope={scope}
          status={status}
          counts={tally}
          queues={view.queues}
          categories={view.categories}
          collapsed={prefs.sidebarCollapsed}
          onNavigate={(s, f) => {
            setScope(s)
            setStatus(f)
          }}
          tags={tagNav}
          tagInfo={org.tags}
          filters={filterNav}
          onQueueMenu={(at, q) => {
            readScoped()
            openMenu({ at, label: queueLabel(q, t), items: queueMenuItems(q) })
          }}
          onCategoryMenu={(at, c) =>
            openMenu({
              at,
              label: categoryLabel(c, t),
              items: [
                { id: 'open', label: t('category.openFolder'), onSelect: () => void openCategoryFolder(c.id).catch((e) => toastSpec({ text: commandError(e, t).text, kind: 'warn', detail: commandError(e, t).detail })) },
                { id: 'edit', label: t('category.edit'), onSelect: () => void run('options', 'categories') }
              ]
            })
          }
          onDropOnQueue={(qid, ids) => {
            const sel = ids.map((id) => view.byId.get(id)).filter((d): d is DownloadItem => !!d)
            void (async () => {
              let failed = 0
              for (const d of sel) if (d.queueId !== qid) await powerApi.setDownloadQueue(d.id, qid).catch(() => failed++)
              if (failed) toastSpec({ text: t('toast.moveFailed', { count: failed }), kind: 'warn' })
            })()
          }}
        />
        <main className="content" aria-label={t('table.region')}>
          <WorkspaceHeader title={workspaceTitle} shown={rows.length} total={inScopeCount} />
          <ScopeBar
            scope={scope}
            queues={view.queues}
            categories={view.categories}
            schedule={view.schedule}
            categoryFolders={view.settings.category_folders}
            onStartQueue={(id) => void powerApi.startQueue(id).catch((e) => toastSpec({ ...commandError(e, t), kind: 'warn' }))}
            onStopQueue={(id) => void powerApi.stopQueue(id).catch((e) => toastSpec({ ...commandError(e, t), kind: 'warn' }))}
            onSchedule={(id) => void run('scheduler', id)}
            onQueueManager={(id) => void run('queues', id)}
            onOpenCategory={(id) => void openCategoryFolder(id).catch((e) => toastSpec({ ...commandError(e, t), kind: 'warn' }))}
            onEditCategory={() => void run('options', 'categories')}
          />
          <FilterBar
            ref={searchRef}
            query={query}
            onQuery={setQuery}
            status={status}
            onStatus={setStatus}
            chips={refinements(scope, protocol)}
            chipOff="completed"
            protocol={protocol}
            onProtocol={(p) => {
              setProtocol(p)
              // Seeding is a torrent's; another type has no such status.
              if (p !== 'torrent' && status === 'seeding') setStatus('completed')
            }}
            shown={rows.length}
            total={inScopeCount}
            onEscapeToTable={focusTable}
          />
          <DownloadTable
            rows={rows}
            layout={layout}
            onLayout={setLayout}
            onLayoutLive={setLayoutState}
            selection={selection}
            onSelection={setSelection}
            onRowClick={onRowClick}
            onRowMenu={onRowMenu}
            onHover={setHoverList}
            onHeaderMenu={(at) => openMenu({ at, label: t('menu.columns'), items: columnMenuItems() })}
            onPrimary={onPrimary}
            onKey={onTableKey}
            ctx={ctx}
            density={prefs.density}
            loading={!view.ready}
            loadError={view.error}
            onRetry={() => void store?.resync()}
            empty={empty}
          />
          <DropOverlay on={drop.over} />
          {hasVisibleInspector && <Inspector items={selected} commands={commands} onDetails={(d) => void openTool('properties', t, { download: d.id, name: d.name }).catch(actionFailed)} />}
        </main>
      </div>
      {cardWanted(browser, prefs.browserCardSnoozedUntil, Math.floor(Date.now() / 1000)) && (
        <BrowserSetupCard
          summary={browser}
          onConnect={(b) => void openTool('browser', t, { args: { connect: b } }).catch(actionFailed)}
          onLater={() => setPref('browserCardSnoozedUntil', Math.floor(Date.now() / 1000) + SNOOZE_SECONDS)}
        />
      )}
      {prefs.showStatusBar && (
        <StatusBar
          view={view}
          browser={browser}
          onSpeedMenu={(rect) => openMenu({ at: { rect, side: 'below' }, label: t('statusbar.speedTip'), items: speedMenuItems() })}
          onBrowser={() => void run('browser')}
          onAbout={() => void run('about')}
          onProxy={() => void run('options', 'proxy')}
          onBoost={() => void run('options', 'connections')}
          onScheduler={() => void run('scheduler')}
        />
      )}
      {menu && menu.items.length > 0 && (
        <Menu
          items={menu.items}
          at={menu.at}
          label={menu.label}
          onClose={() => {
            // Back to what opened it (the toolbar's Add arrow, the speed in
            // the status bar, a column header's menu key); a row's menu, or
            // one opened by the mouse over nothing in particular, goes back
            // to the list.
            const back = menu.returnTo
            setMenu(null)
            const inList = back?.closest('.table') && !back.closest('[role=columnheader]')
            if (back && back.isConnected && back !== document.body && !inList) back.focus()
            else focusTable()
          }}
        />
      )}
      {shortcuts && <ShortcutsDialog onClose={() => setShortcuts(false)} />}
      {refreshing && (
        <RefreshAddressDialog
          d={view.byId.get(refreshing.id) ?? refreshing}
          onClose={() => setRefreshing(null)}
          onDone={(kept) => toastSpec({ text: kept ? t('refresh.doneKept') : t('refresh.doneOver'), kind: 'ok' })}
        />
      )}
      {tagging && (
        <TagsDialog
          items={view.downloads.filter((d) => tagging.includes(d.id))}
          known={tagNav.map((x) => x.tag)}
          onClose={() => setTagging(null)}
          onSave={(add, remove) => {
            const ids = tagging
            setTagging(null)
            void platform.setTags(ids, add, remove).catch(actionFailed)
          }}
        />
      )}
      {updateOpen && update && <UpdateDialog status={update} onClose={() => setUpdateOpen(false)} />}
      {customizing && (
        <CustomizeToolbar
          items={toolbarItems}
          onClose={() => setCustomizing(false)}
          onSave={(items) => {
            setToolbarItems(items)
            if (storage) saveToolbar(storage, items)
          }}
        />
      )}
      {customLimit && (
        <SpeedLimitDialog
          title={customLimit.target === 'global' ? t('speed.customTitle') : t('speed.customTitleSelected')}
          value={customLimit.target === 'global' ? view.settings.global_limit_bps : customLimit.value}
          onApply={(bps) => void run(customLimit.target === 'global' ? 'setGlobalLimit' : 'setSpeedLimit', bps)}
          onClose={() => setCustomLimit(null)}
        />
      )}
      <BrowserPrompts />
      <CompletionCountdown />
    </div>
  )
}

/** How often the tray's tooltip may change while the activity stays the same:
 *  under 2 s with room for timer slack, so it is refreshed within 2 s (GUI-027). */
const TRAY_TIP_MS = 1500

/**
 * A short, quiet chime when a download finishes (Options › General), played
 * by the shell (`chime.rs`). A page's audio context kept the WebView2 audio
 * service and an audio thread running for the rest of the app's life. False
 * when Windows would not play it, null when there is no shell to ask.
 */
async function chime(): Promise<boolean | null> {
  try {
    return await playChime()
  } catch {
    return null
  }
}
