// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The command executor. Every surface — toolbar, menu bar, context menu,
 * shortcuts, tray — calls `run`, so each command in the registry
 * (`model/commands.ts`) has exactly one implementation and one set of
 * confirmations, following the registry's `confirm` policy.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useI18n } from '../i18n'
import { canCancel, canPause, canResume, COMMANDS, enabled, hasSourceUrl, reach, type CommandId } from '../model/commands'
import { CONFIRM_TEXT, needsConfirmation } from './confirmations'
import { hasLimit, hasPriority, isRunning } from '../model/downloads'
import { allows } from '../model/status'
import type { Priority } from '../tauri/contract'
import { appExit, core, exportUrlFile, importUrlFile, openDownloadFolder, previewDownload, revealDownload, showMainWindow, watchProgress } from '../tauri/native'
import { scanApi } from '../tauri/scan'
import { torrentApi } from '../tauri/torrent'
import { useOpenDownload } from './useOpenDownload'
import { archiveApi } from '../tauri/archive'
import { cloudApi } from '../tauri/cloud'
import { copyText, takeRecentLink, linkNow } from '../tauri/clipboard'
import { powerApi } from '../tauri/power'
import { platform } from '../tauri/platform'
import type { DownloadItem } from '../tauri/store'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { commandError } from './errors'
import { openTool } from './windows'
import { useCore } from './context'
import { useSupportInfo } from '../help/useSupportInfo'
import { isArticle } from '../help/articles'

export interface Commands {
  enabled: (cmd: CommandId) => boolean
  /** How much of a selection of several the command acts on (`model/commands`). */
  reach: (cmd: CommandId) => { count: number; total: number } | null
  run: (cmd: CommandId, arg?: number | string) => Promise<void>
  /**
   * Sent and not yet confirmed: a transfer command whose downloads the Core
   * has not yet reported in a new state. The button says so at once; the
   * Core's state, not the click, settles it.
   */
  pending: (cmd: CommandId) => boolean
}

/** The commands a button acknowledges before the Core confirms them. */
export const ACKNOWLEDGED: ReadonlySet<CommandId> = new Set<CommandId>(['pause', 'resume', 'pauseAll', 'resumeAll', 'retryNow'])

/** How long a sent command may go unconfirmed before its button stops waiting. */
export const PENDING_MS = 8000

/** Commands that act on the main window's own view; it supplies them. */
export interface ViewHandlers {
  shortcuts?: () => void
  /** Tags for the selection: the main window's dialog. */
  tags?: (items: readonly DownloadItem[]) => void
  /** Open the update dialog and check. */
  checkUpdates?: () => void
  refresh?: () => void
  find?: () => void
  selectAll?: () => void
  /** A new link for one download: the main window's dialog (GUI-120). */
  refreshAddress?: (d: DownloadItem) => void
}

/**
 * The executor follows the registry: a command that is not enabled for the
 * selection does nothing (whichever surface sent it, the tray included), one
 * that works on one download gets only the first, and one with a `confirm`
 * policy asks exactly when its policy says so, with the wording from
 * `confirmations.ts`.
 */
export function useCommands(selected: readonly DownloadItem[], extra: ViewHandlers = {}): Commands {
  const { t } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const toast = useToast()
  const openGated = useOpenDownload()
  const copySupport = useSupportInfo()
  const all = view.downloads

  // A failure's follow-up (Network Inspector for "no usable network", say)
  // runs through this same executor, so it is the registry's command too.
  const runRef = useRef<Commands['run'] | null>(null)
  // The command sent, the downloads it was sent for and their states then.
  const [sent, setSent] = useState<{ cmd: CommandId; ids: number[]; states: string } | null>(null)
  // Commands on their way, by command, argument and downloads (GUI-026): a
  // double-click, or a click while the confirmation for the first is open,
  // sends nothing more until the first has its answer.
  const inflight = useRef(new Set<string>())
  const statesOf = useCallback((ids: readonly number[]) => ids.map((id) => view.byId.get(id)?.state ?? 'gone').join(','), [view.byId])
  useEffect(() => {
    if (sent && statesOf(sent.ids) !== sent.states) setSent(null)
  }, [sent, statesOf])
  useEffect(() => {
    if (!sent) return
    const h = window.setTimeout(() => setSent(null), PENDING_MS)
    return () => window.clearTimeout(h)
  }, [sent])
  const fail = useCallback(
    (e: unknown) => {
      setSent(null)
      const { text, detail, action } = commandError(e, t)
      const follow = action ? { label: t(COMMANDS[action.command].label), onClick: () => void runRef.current?.(action.command, action.arg) } : undefined
      toast(text, 'warn', follow, detail)
    },
    [t, toast]
  )

  /** Run `f` for each item; one failure does not stop the rest. */
  const each = useCallback(
    async (items: readonly DownloadItem[], f: (d: DownloadItem) => Promise<unknown>) => {
      let first: unknown = null
      for (const d of items) {
        try {
          await f(d)
        } catch (e) {
          first ??= e
        }
      }
      if (first) fail(first)
    },
    [fail]
  )

  /**
   * Undo for Remove (GUI-048): bring the removed downloads back. Each comes
   * back as it was, or, past its time (or with its name taken by a download
   * added since), stays removed and is said not to have come back.
   */
  const undoRemove = useCallback(
    async (ids: readonly number[]) => {
      let back = 0
      let refused: unknown = null
      for (const id of ids) {
        try {
          await core.restoreRemoved(id)
          back++
        } catch (e) {
          refused ??= e
        }
      }
      if (back) toast(t('toast.restoredRemoved', { count: back }), 'ok')
      if (refused) toast(t('toast.undoFailed'), 'warn', undefined, commandError(refused, t).detail)
    },
    [t, toast]
  )

  /** Ask first if `cmd`'s registry policy says so for these targets. */
  const confirmed = useCallback(
    async (cmd: CommandId, targets: readonly DownloadItem[], count = targets.length): Promise<boolean> => {
      const policy = COMMANDS[cmd].confirm
      if (!policy || !needsConfirmation(policy, targets, count, all)) return true
      const text = CONFIRM_TEXT[cmd]?.(targets, count, t)
      if (!text) return true
      // A question from the tray is answered in the main window.
      if (policy === 'running') await showMainWindow()
      const i = await ask({
        title: text.title,
        body: text.body,
        detail: text.detail,
        tone: text.tone,
        buttons: [{ label: text.keep, kind: 'secondary' }, { label: text.confirm, kind: text.confirmKind }],
        cancelIndex: 0
      })
      return i === 1
    },
    [all, ask, t]
  )

  const run = useCallback(
    async (cmd: CommandId, arg?: number | string): Promise<void> => {
      const def = COMMANDS[cmd]
      // Not enabled here means not now, whichever surface asked: the menu
      // greys it, and the tray and shortcuts are held to the same rule.
      if (!enabled(cmd, selected, all)) {
        if (cmd === 'pauseAll') toast(t('toast.nothingToPause'), 'info')
        else if (cmd === 'resumeAll') toast(t('toast.nothingToResume'), 'info')
        else if (cmd === 'removeCompleted') toast(t('toast.nothingCompleted'), 'info')
        return
      }
      const sel = def.selection === 'none' ? [] : def.selection === 'one' ? selected.slice(0, 1) : selected
      const one = sel[0]
      const key = `${cmd}|${arg ?? ''}|${sel.map((d) => d.id).join(',')}`
      if (inflight.current.has(key)) return
      inflight.current.add(key)
      if (ACKNOWLEDGED.has(cmd)) {
        const ids = (def.selection === 'none' ? all : sel).map((d) => d.id)
        setSent({ cmd, ids, states: statesOf(ids) })
      }
      try {
        switch (cmd) {
          case 'add': {
            // A link copied a moment ago, which the clipboard monitor offered:
            // Add starts with it, selected, so typing replaces it (GUI-119).
            // Or the one the clipboard holds now, read for this request (W2).
            const url = takeRecentLink() ?? (await linkNow())
            return await openTool('add', t, url ? { args: { url } } : {})
          }
          case 'batch':
            return await openTool('batch', t)
          case 'torrent':
            return await openTool('torrent', t)
          case 'importUrls': {
            const text = await importUrlFile()
            if (text) await openTool('batch', t, { args: { text } })
            return
          }
          case 'exportUrls': {
            const list = (selected.length ? selected : all).filter(hasSourceUrl).map((d) => d.url)
            if (await exportUrlFile(list)) toast(t('toast.exported', { count: list.length }), 'ok')
            return
          }
          case 'resume': {
            const targets = sel.filter(canResume)
            await each(targets, (d) => core.resumeItem(d))
            // One download started by itself shows its progress; several at
            // once run in the list without a window each.
            if (targets.length === 1) await watchProgress(targets[0].id).catch(() => undefined)
            return
          }
          case 'retryNow':
            return await each(sel.filter((d) => allows(d, 'retryNow')), (d) => core.retryNow(d.id))
          case 'pause':
            return await each(sel.filter(canPause), (d) => core.pause(d.id))
          case 'togglePause':
            // Space: pause what runs; otherwise resume what can.
            return await run(sel.some((d) => isRunning(d) || d.state === 'queued') && sel.some(canPause) ? 'pause' : 'resume')
          case 'cancel': {
            const targets = sel.filter(canCancel)
            if (!targets.length || !(await confirmed(cmd, targets))) return
            return await each(targets, (d) => core.cancel(d.id))
          }
          case 'refreshAddress':
            if (one) extra.refreshAddress?.(one)
            return
          case 'redownload':
            // The Core repeats the original request: name, folder, category,
            // queue, priority, limit, route and media choice included.
            if (!one) return
            await core.downloadAgain(one.id)
            toast(t('toast.redownloadAdded'), 'ok')
            return
          // Extraction, over whatever in the selection can take it. A
          // password is never asked for here: it belongs to one archive, and
          // Properties is where one download's own questions are answered.
          case 'extract':
            return await each(sel.filter((d) => allows(d, 'extract')), (d) => archiveApi.extract(d.id))
          case 'stopExtract':
            return await each(sel.filter((d) => allows(d, 'stopExtract')), (d) => archiveApi.cancel(d.id))
          case 'open':
            return one ? void (await openGated(one.id, one.name)) : undefined
          case 'rescan':
            return await each(sel.filter((d) => allows(d, 'rescan')), (d) => scanApi.rescan(d.id))
          case 'cancelScan':
            return await each(sel.filter((d) => allows(d, 'cancelScan')), (d) => scanApi.cancel(d.id))
          case 'seed':
            return await each(sel.filter((d) => allows(d, 'seed')), (d) => torrentApi.seed(d.id))
          case 'stopSeeding':
            return await each(sel.filter((d) => allows(d, 'stopSeeding')), (d) => torrentApi.stopSeeding(d.id))
          case 'recheck':
            return await each(sel.filter((d) => allows(d, 'recheck')), (d) => torrentApi.recheck(d.id))
          case 'openFolder':
            return one ? await revealDownload(one.id) : undefined
          case 'copyUrl': {
            // Only what has an address: a torrent added from a file, say,
            // has none to copy, and a blank line would be worse than nothing.
            const urls = sel.filter(hasSourceUrl).map((d) => d.url)
            await copyText(urls.join('\r\n'))
            toast(t('toast.copiedUrl', { count: urls.length }), 'ok')
            return
          }
          case 'copyPath':
            await copyText(sel.map((d) => d.destination).join('\r\n'))
            toast(t('toast.copiedPath', { count: sel.length }), 'ok')
            return
          // A tab's id as the argument opens Properties at that tab (Torrent Tools).
          case 'properties':
            return one ? await openTool('properties', t, { download: one.id, name: one.name, ...(typeof arg === 'string' ? { args: { tab: arg } } : {}) }) : undefined
          case 'showProgress':
            return one ? await openTool('progress', t, { download: one.id, name: one.name }) : undefined
          case 'preview':
            return one ? await previewDownload(one.id) : undefined
          // What was removed is said, so a removal is never silent, and it
          // can be undone while the notice shows (GUI-048): the Core keeps
          // each download, data and all, until then. Only the list changed;
          // no file was deleted.
          case 'remove': {
            if (!sel.length || !(await confirmed(cmd, sel))) return
            const removed: number[] = []
            await each(sel, async (d) => {
              await core.removeUndoable(d.id)
              removed.push(d.id)
            })
            if (removed.length) {
              toast(t('toast.removedCompleted', { count: removed.length }), 'ok', {
                label: t('common.undo'),
                onClick: () => void undoRemove(removed)
              })
            }
            return
          }
          case 'removeDelete': {
            if (!sel.length || !(await confirmed(cmd, sel))) return
            let n = 0
            await each(sel, async (d) => {
              await core.remove(d.id, true)
              n++
            })
            if (n) toast(t('toast.removedDeleted', { count: n }), 'ok')
            return
          }
          case 'useMetered':
            return await each(sel.filter((d) => d.meteredAvailable), (d) => core.setDownloadMetered(d.id, true))
          case 'moveTop': {
            // In reverse, so the selection keeps its own order at the top.
            const items = sel.filter((d) => d.state === 'queued' || d.state === 'paused')
            return await each([...items].reverse(), (d) => powerApi.moveDownload(d.id, 0))
          }
          case 'moveBottom': {
            const items = sel.filter((d) => d.state === 'queued' || d.state === 'paused')
            return await each(items, (d) => {
              const q = view.queues.find((x) => x.id === d.queueId)
              return powerApi.moveDownload(d.id, Math.max(0, (q?.order.length ?? 1) - 1))
            })
          }
          case 'exportTo': {
            // A completed file to a cloud destination; the Core refuses what
            // cannot go (a torrent's folder) and says why.
            const items = sel.filter((d) => d.state === 'completed')
            // "Export started" only for what the Core took (GUI-103): a refusal
            // is said by `each`, and is not followed by a success.
            let accepted = 0
            await each(items, async (d) => {
              await cloudApi.exportDownload(d.id, Number(arg))
              accepted++
            })
            if (accepted) toast(t('toast.exportStarted'), 'ok')
            return
          }
          case 'moveToQueue':
            return await each(sel, (d) => (d.queueId === arg ? Promise.resolve() : powerApi.setDownloadQueue(d.id, Number(arg))))
          case 'setCategory':
            return await each(sel, (d) => powerApi.setDownloadCategory(d.id, String(arg)))
          case 'setPriority':
            return await each(sel.filter(hasPriority), (d) => core.setPriority(d.id, arg as Priority))
          case 'setSpeedLimit': {
            // Bytes per second; 0 (or nothing) is unlimited.
            const bps = Number(arg) > 0 ? Number(arg) : null
            return await each(sel.filter(hasLimit), (d) => core.setDownloadLimit(d.id, bps))
          }
          case 'setGlobalLimit': {
            // The same convention for everything at once: 0 is unlimited.
            const bps = Number(arg) > 0 ? Number(arg) : null
            return await core.setGlobalLimit(bps)
          }
          // One Core command each: the Core decides what is eligible and
          // respects queue rules; nothing is looped over here.
          case 'resumeAll': {
            const n = await core.resumeAll()
            // Nothing changed, so nothing keeps pulsing as if on its way (GUI-040).
            if (n === 0) setSent(null)
            toast(n > 0 ? t('toast.resumedAll', { count: n }) : t('toast.nothingToResume'), n > 0 ? 'ok' : 'info')
            return
          }
          case 'pauseAll': {
            const n = await core.pauseAll()
            if (n === 0) setSent(null)
            toast(n > 0 ? t('toast.pausedAll', { count: n }) : t('toast.nothingToPause'), n > 0 ? 'ok' : 'info')
            return
          }
          case 'cancelAll': {
            // The Core says which downloads are eligible, the confirmation
            // counts exactly those, and the Core cancels only those of them
            // still active when the user says yes.
            const ids = await core.cancelAllCandidates()
            if (!ids.length) {
              toast(t('toast.nothingToCancel'), 'info')
              return
            }
            if (await confirmed(cmd, [], ids.length)) await core.cancelAll(ids)
            return
          }
          case 'removeCompleted': {
            const count = all.filter((d) => d.state === 'completed').length
            if (!(await confirmed(cmd, [], count))) return
            const n = await core.removeCompleted()
            toast(t('toast.removedCompleted', { count: n }), 'ok')
            return
          }
          case 'scheduler':
          case 'queues':
          case 'browser':
          case 'network':
          case 'options':
          case 'about':
            return await openTool(cmd, t, typeof arg === 'string' || typeof arg === 'number' ? { args: { focus: arg } } : {})
          case 'cloud':
            return await openTool('options', t, { args: { focus: 'cloud' } })
          // Every torrent's settings — never one download's Properties.
          case 'torrentSettings':
            return await openTool('options', t, { args: { focus: 'torrents' } })
          case 'watches':
            return await openTool('watch', t)
          case 'rssFeeds':
            return await openTool('rss', t)
          case 'createTorrent':
            return await openTool('creator', t)
          case 'insights':
            return await openTool('insights', t)
          case 'securityCenter':
            return await openTool('insights', t, { args: { focus: 'security' } })
          case 'rules':
            return await openTool('options', t, { args: { focus: 'rules' } })
          case 'tags':
            extra.tags?.(sel)
            return
          case 'openDownloadFolder':
            return await openDownloadFolder()
          case 'showMain':
            return await showMainWindow()
          case 'help':
            return await openTool('help', t, isArticle(arg) ? { args: { article: arg } } : {})
          case 'supportInfo':
            return await copySupport()
          case 'exportDiagnostics':
            if (await platform.exportDiagnostics()) toast(t('diag.saved'), 'ok')
            return
          case 'shortcuts':
            extra.shortcuts?.()
            return
          case 'checkUpdates':
            extra.checkUpdates?.()
            return
          case 'refresh':
            extra.refresh?.()
            return
          case 'find':
            extra.find?.()
            return
          case 'selectAll':
            extra.selectAll?.()
            return
          case 'exit':
            if (!(await confirmed(cmd, [], all.filter(isRunning).length))) return
            await appExit()
            return
          default: {
            const unhandled: never = cmd
            return unhandled
          }
        }
      } catch (e) {
        fail(e)
      } finally {
        inflight.current.delete(key)
      }
    },
    [selected, all, view.queues, t, toast, each, fail, extra, confirmed, copySupport, statesOf, undoRemove]
  )

  runRef.current = run
  const isEnabled = useCallback((cmd: CommandId) => enabled(cmd, selected, all), [selected, all])
  const reachOf = useCallback((cmd: CommandId) => reach(cmd, selected), [selected])
  const isPending = useCallback((cmd: CommandId) => sent?.cmd === cmd, [sent])
  return useMemo(() => ({ run, enabled: isEnabled, reach: reachOf, pending: isPending }), [run, isEnabled, reachOf, isPending])
}
