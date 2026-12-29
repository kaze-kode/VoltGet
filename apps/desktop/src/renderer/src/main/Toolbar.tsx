// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The command toolbar. A curated default; right-click › Customize Toolbar
 * chooses from commands that already exist. Every button asks the command
 * model whether it applies, so it greys out exactly when the menu item does.
 */

import { useLayoutEffect, useRef, useState, type RefObject } from 'react'
import { nextIndex } from '../ui/roving'
import { useOverflowLevel } from '../ui/useOverflowLevel'
import { ChevronDown, ChevronsRight } from 'lucide-react'
import { Glyph, ICON } from '../ui/icons'
import { useI18n, type MessageKey, type T } from '../i18n'
import { COMMANDS, shortcutOf, type CommandId } from '../model/commands'
import type { Commands } from '../app/useCommands'
import { useFocusTrap } from '../ui/focusTrap'

export type ToolbarItem = 'add' | 'batch' | 'resume' | 'pause' | 'pauseAll' | 'resumeAll' | 'remove' | 'removeCompleted' | 'openFolder' | 'scheduler' | 'queues' | 'torrentSettings' | 'cloud' | 'browser' | 'insights' | 'network' | 'options'

/**
 * The commands a toolbar can hold, and their group (a subtle separator
 * falls between groups): adding; transfers, selected and global; managing
 * the list; planning (Scheduler, Queues); where downloads come from and go
 * (Torrent, Cloud); VoltGet's own insight (Insights, Network, Browser);
 * Options. Caption, icon, tooltip and shortcut are the registry's.
 *
 * Nothing here deletes a file or discards downloaded data: Remove and Clear
 * Completed take entries off the list and leave files where they are.
 * Cancel (which discards a partial download) and Remove and Delete File are
 * in the context menu, the Downloads menu and the Progress window, with
 * their confirmations — never one click away on the toolbar.
 */
export const TOOLBAR_ITEMS: { id: ToolbarItem; group: 'add' | 'transfer' | 'list' | 'plan' | 'exchange' | 'tools' | 'settings' }[] = [
  { id: 'add', group: 'add' },
  { id: 'batch', group: 'add' },
  { id: 'resume', group: 'transfer' },
  { id: 'pause', group: 'transfer' },
  { id: 'pauseAll', group: 'transfer' },
  { id: 'resumeAll', group: 'transfer' },
  { id: 'remove', group: 'list' },
  { id: 'removeCompleted', group: 'list' },
  { id: 'openFolder', group: 'list' },
  { id: 'scheduler', group: 'plan' },
  { id: 'queues', group: 'plan' },
  { id: 'torrentSettings', group: 'exchange' },
  { id: 'cloud', group: 'exchange' },
  { id: 'insights', group: 'tools' },
  { id: 'network', group: 'tools' },
  { id: 'browser', group: 'tools' },
  { id: 'options', group: 'settings' }
]

/**
 * Where a separator falls: between two neighbours of different groups (the
 * owner's grouping, Addendum 02 / Override 03) — Add Download | Resume ·
 * Pause · Pause All | Remove · Clear Completed | Scheduler · Queues |
 * Torrent · Cloud | Insights · Network · Browser | Options. Only between two
 * buttons the toolbar shows, so a customised, reordered or thinned toolbar
 * never has one at an end or two together.
 */
export function separatorBefore(items: readonly ToolbarItem[], i: number): boolean {
  if (i <= 0 || i >= items.length) return false
  const group = (id: ToolbarItem): string | undefined => TOOLBAR_ITEMS.find((d) => d.id === id)?.group
  return group(items[i - 1]) !== group(items[i])
}

/** A toolbar button's caption: the short one when the registry has it. */
const caption = (id: CommandId): MessageKey => COMMANDS[id].short ?? COMMANDS[id].label

/**
 * "Add a download (Ctrl+N)": the registry's tooltip and shortcut; with
 * several downloads selected, how many of them it acts on ("Resume the
 * selected downloads — 2 of 5 selected").
 */
export function toolbarTip(id: CommandId, t: T, reach: { count: number; total: number } | null = null): string {
  const d = COMMANDS[id]
  const k = shortcutOf(id, t)
  let tip = t(d.tip ?? d.label)
  if (reach && reach.count > 0) tip += ' — ' + (reach.count < reach.total ? t('selection.tipPartial', { count: reach.count, total: reach.total }) : t('selection.tipAll', { count: reach.total }))
  return k ? `${tip} (${k})` : tip
}

/**
 * Add Download ▾ | Resume · Pause · Pause All | Remove · Clear Completed |
 * Scheduler · Queues | Torrent · Cloud | Insights · Network · Browser |
 * Options (the owner's order). Torrent is the settings every torrent
 * shares (Options › Torrents); adding one is in the Add arrow's menu.
 * Insights and Network are where VoltGet's own intelligence lives
 * (activity, performance and issues; Volt Boost, adapters and Multi-WAN),
 * and Cloud is where finished downloads go next, so they are on the toolbar
 * rather than only in menus. Everything else a Stage B feature added stays where it belongs
 * (Options, Properties, the filter bar, menus).
 */
export const DEFAULT_TOOLBAR: ToolbarItem[] = ['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'torrentSettings', 'cloud', 'insights', 'network', 'browser', 'options']

export const TOOLBAR_KEY = 'voltget.toolbar.v5'
/** The key before Torrent Settings joined the toolbar. */
export const TOOLBAR_KEY_V4 = 'voltget.toolbar.v4'
/** The key before Cloud joined the toolbar. */
export const TOOLBAR_KEY_V3 = 'voltget.toolbar.v3'
/** The key before Cancel left the toolbar and Clear Completed joined it. */
export const TOOLBAR_KEY_V2 = 'voltget.toolbar.v2'
/** The key before Insights and Network joined the default. */
export const TOOLBAR_KEY_V1 = 'voltget.toolbar.v1'
/** Every key a toolbar was ever saved under, newest first (Reset forgets them all). */
export const TOOLBAR_KEYS: readonly string[] = [TOOLBAR_KEY, TOOLBAR_KEY_V4, TOOLBAR_KEY_V3, TOOLBAR_KEY_V2, TOOLBAR_KEY_V1]
/** The v4 default, exactly: a toolbar still showing it takes the new one. */
const DEFAULT_V4 = ['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'cloud', 'browser', 'insights', 'network', 'options']
/** The v3 default, exactly: a toolbar still showing it takes the new one. */
const DEFAULT_V3 = ['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'browser', 'insights', 'network', 'options']
/** The v2 default, exactly: a toolbar still showing it takes the new one. */
const DEFAULT_V2 = ['add', 'resume', 'pause', 'cancel', 'remove', 'pauseAll', 'scheduler', 'queues', 'browser', 'insights', 'network', 'options']

const valid = (raw: unknown): ToolbarItem[] | null =>
  Array.isArray(raw) ? [...new Set(raw.filter((x): x is ToolbarItem => TOOLBAR_ITEMS.some((i) => i.id === x)))] : null

/** A saved list, before `valid` drops what the toolbar no longer offers. */
const stored = (storage: Pick<Storage, 'getItem'>, key: string): unknown[] | null => {
  const raw: unknown = JSON.parse(storage.getItem(key) ?? 'null')
  return Array.isArray(raw) ? raw : null
}

/**
 * A v2 toolbar as v3: Cancel is gone (it discards data, so it is not a
 * toolbar button any more), and Clear Completed is added once, after Remove
 * (or before the tool windows), since the user never had the chance to
 * choose it. A toolbar still exactly the old default takes the new one.
 */
function fromV2(raw: unknown[]): ToolbarItem[] {
  if (raw.length === DEFAULT_V2.length && raw.every((x, i) => x === DEFAULT_V2[i])) return DEFAULT_TOOLBAR
  const list = valid(raw) ?? []
  if (list.includes('removeCompleted')) return list
  const at = list.indexOf('remove')
  if (at >= 0) return [...list.slice(0, at + 1), 'removeCompleted', ...list.slice(at + 1)]
  const tools = list.findIndex((x) => ['plan', 'exchange', 'tools', 'settings'].includes(TOOLBAR_ITEMS.find((d) => d.id === x)?.group ?? ''))
  return tools < 0 ? [...list, 'removeCompleted'] : [...list.slice(0, tools), 'removeCompleted', ...list.slice(tools)]
}

/**
 * A v3 toolbar as v4: Cloud is added once, in its place (right after
 * Queues; else before the first of Browser, Insights, Network and Options
 * it has; else after Scheduler; else at the end), since the user never had
 * the chance to choose it. A toolbar still exactly the old default takes
 * the new one.
 */
function fromV3(raw: unknown[]): ToolbarItem[] {
  if (raw.length === DEFAULT_V3.length && raw.every((x, i) => x === DEFAULT_V3[i])) return DEFAULT_TOOLBAR
  const list = valid(raw) ?? []
  if (list.includes('cloud')) return list
  const insert = (at: number): ToolbarItem[] => [...list.slice(0, at), 'cloud', ...list.slice(at)]
  const queues = list.indexOf('queues')
  if (queues >= 0) return insert(queues + 1)
  const before = list.findIndex((x) => ['browser', 'insights', 'network', 'options'].includes(x))
  if (before >= 0) return insert(before)
  const scheduler = list.indexOf('scheduler')
  return insert(scheduler >= 0 ? scheduler + 1 : list.length)
}

/**
 * A v4 toolbar as v5: Torrent Settings is added once, in its place (just
 * before Cloud; else before the first tool window it has; else after
 * Queues; else at the end), since the user never had the chance to choose
 * it. Nothing the user arranged is moved. A toolbar still exactly the old
 * default takes the new one, in the owner's order.
 */
function fromV4(raw: unknown[]): ToolbarItem[] {
  if (raw.length === DEFAULT_V4.length && raw.every((x, i) => x === DEFAULT_V4[i])) return DEFAULT_TOOLBAR
  const list = valid(raw) ?? []
  if (list.includes('torrentSettings')) return list
  const insert = (at: number): ToolbarItem[] => [...list.slice(0, at), 'torrentSettings', ...list.slice(at)]
  const cloud = list.indexOf('cloud')
  if (cloud >= 0) return insert(cloud)
  const before = list.findIndex((x) => ['insights', 'network', 'browser', 'options'].includes(x))
  if (before >= 0) return insert(before)
  const queues = list.indexOf('queues')
  return insert(queues >= 0 ? queues + 1 : list.length)
}

export function loadToolbar(storage: Pick<Storage, 'getItem'>): ToolbarItem[] {
  try {
    const now = valid(JSON.parse(storage.getItem(TOOLBAR_KEY) ?? 'null'))
    if (now) return now
    const v4 = stored(storage, TOOLBAR_KEY_V4)
    if (v4) return fromV4(v4)
    const v3 = stored(storage, TOOLBAR_KEY_V3)
    if (v3) return fromV4(fromV3(v3))
    const v2 = stored(storage, TOOLBAR_KEY_V2)
    if (v2) return fromV4(fromV3(fromV2(v2)))
    // A toolbar customised before Insights and Network were offered: kept
    // as it was, with the two new destinations added once, before Options
    // (or at the end), since the user never had the chance to choose them.
    const v1 = stored(storage, TOOLBAR_KEY_V1)
    if (v1) {
      const add = ['insights', 'network'].filter((x) => !v1.includes(x))
      const at = v1.indexOf('options')
      return fromV4(fromV3(fromV2(at < 0 ? [...v1, ...add] : [...v1.slice(0, at), ...add, ...v1.slice(at)])))
    }
  } catch {
    /* default */
  }
  return DEFAULT_TOOLBAR
}

export function saveToolbar(storage: Pick<Storage, 'setItem'>, items: ToolbarItem[]): void {
  try {
    storage.setItem(TOOLBAR_KEY, JSON.stringify(items))
  } catch {
    /* session only */
  }
}

/**
 * How the toolbar fits its window: every caption in full; then the same
 * captions, whole, with a little less air between the buttons (snug — Add
 * Download in English at the default width); then tighter and cut short with
 * an ellipsis (the whole name is the tooltip); only when even that overflows,
 * icons alone. Decided by measuring, not by a fixed width, so a longer
 * language (German) tightens at a wider window than English, and a wide
 * window never loses its captions.
 */
export type ToolbarFit = 'full' | 'snug' | 'tight' | 'icons'

const FITS: readonly ToolbarFit[] = ['full', 'snug', 'tight', 'icons']

/**
 * The status bar's measuring (`useOverflowLevel`), one level per fit: it
 * steps down on a narrower window and measures again once the web font is
 * in, so the toolbar never stays wider than its window (GUI-020).
 */
function useToolbarFit(ref: RefObject<HTMLElement>, key: string): ToolbarFit {
  return FITS[useOverflowLevel(ref, FITS.length - 1, key)]
}

export function Toolbar({
  items,
  commands,
  onMenu,
  onAddMenu,
  onOverflow,
  onCloud
}: {
  items: ToolbarItem[]
  commands: Commands
  onMenu: (at: { x: number; y: number }) => void
  /** The Add button's arrow: Add URL, Batch Download, Import. */
  onAddMenu: (rect: DOMRect) => void
  /** The commands that did not fit even as icons, behind the last button (GUI-020). */
  onOverflow?: (rect: DOMRect, commands: CommandId[]) => void
  /**
   * Cloud with finished downloads selected and a destination to send them
   * to: its menu (export to each, Cloud Settings) at the button (GUI-097).
   * Absent: Cloud opens its settings.
   */
  onCloud?: (rect: DOMRect) => void
}): JSX.Element {
  const { t } = useI18n()
  const all = items.map((id) => TOOLBAR_ITEMS.find((d) => d.id === id)).filter((d): d is (typeof TOOLBAR_ITEMS)[number] => !!d)
  // One tab stop for the whole toolbar, at the button last used; the arrows
  // move between buttons (WAI-ARIA toolbar). A button that cannot act now is
  // aria-disabled rather than disabled, so the arrows still reach it and a
  // screen reader still says it is there.
  const [stop, setStop] = useState(0)
  const bar = useRef<HTMLDivElement>(null)
  const fit = useToolbarFit(bar, `${t('toolbar.label')}|${items.join(',')}`)
  // Icons alone and still too wide: the last buttons go behind a chevron
  // menu, one at a time until the bar fits, so no command is ever cut off
  // out of reach. A wider window brings them back (the fit starts again).
  const [hidden, setHidden] = useState(0)
  const iconsOnly = fit === 'icons'
  useLayoutEffect(() => {
    setHidden(0)
  }, [iconsOnly, items.join(','), t])
  useLayoutEffect(() => {
    const el = bar.current
    if (!el || el.clientWidth === 0 || !iconsOnly || !onOverflow) return
    if (el.scrollWidth > el.clientWidth + 1 && hidden < all.length - 1) setHidden(hidden + 1)
  })
  const defs = iconsOnly && hidden > 0 ? all.slice(0, all.length - hidden) : all
  const overflow = iconsOnly && hidden > 0 ? all.slice(all.length - hidden).map((d) => d.id as CommandId) : []
  const ids = defs.map((d) => d.id)
  // The tab stop as far as this toolbar reaches: a customisation that removed
  // the button holding it must not leave the toolbar with none (GUI-030).
  const slots = defs.length + (ids.includes('add') ? 1 : 0) + (overflow.length ? 1 : 0)
  const moreSlot = overflow.length ? slots - 1 : -1
  const at = Math.max(0, Math.min(stop, slots - 1))
  let slot = 0
  return (
    <div
      ref={bar}
      className="toolbar"
      data-fit={fit}
      role="toolbar"
      aria-label={t('toolbar.label')}
      onContextMenu={(e) => {
        e.preventDefault()
        onMenu({ x: e.clientX, y: e.clientY })
      }}
      onKeyDown={(e) => {
        const buttons = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>('button'))
        const i = buttons.indexOf(document.activeElement as HTMLButtonElement)
        const j = i < 0 ? null : nextIndex(e.key, i, buttons.length, 'horizontal')
        if (j === null) return
        e.preventDefault()
        setStop(j)
        buttons[j]?.focus()
      }}
    >
      {defs.map((d, i) => {
        const cmd: CommandId = d.id
        const Icon = COMMANDS[cmd].icon
        const on = commands.enabled(cmd)
        const sep = separatorBefore(ids, i)
        const mine = slot++
        const arrow = d.id === 'add' ? slot++ : -1
        // Add Download is the primary command: one outlined button, icon and
        // caption side by side, with its arrow inside the same outline.
        if (d.id === 'add') {
          return (
            <span key={d.id} className="tb-slot">
              {sep && <span className="tb-sep" role="separator" />}
              <span className="tb-add">
                <button
                  className="tb-add-main"
                  aria-disabled={!on || undefined}
                  tabIndex={mine === at ? 0 : -1}
                  onFocus={() => setStop(mine)}
                  title={toolbarTip(cmd, t, commands.reach(cmd))}
                  onClick={() => {
                    if (on) void commands.run(cmd)
                  }}
                >
                  <span className="tb-icon" aria-hidden="true">{Icon && <Glyph icon={Icon} size={ICON.control} />}</span>
                  <span className="tb-label">{t(caption(cmd))}</span>
                </button>
                <button
                  className="tb-add-arrow"
                  aria-haspopup="menu"
                  aria-label={t('toolbar.addMore')}
                  title={t('toolbar.addMore')}
                  tabIndex={arrow === at ? 0 : -1}
                  onFocus={() => setStop(arrow)}
                  onClick={(e) => onAddMenu(e.currentTarget.getBoundingClientRect())}
                >
                  <Glyph icon={ChevronDown} size={ICON.inline} />
                </button>
              </span>
            </span>
          )
        }
        return (
          <span key={d.id} className="tb-slot">
            {sep && <span className="tb-sep" role="separator" />}
            <button
              className={'tb-btn' + (commands.pending(cmd) ? ' is-pending' : '')}
              aria-busy={commands.pending(cmd) || undefined}
              aria-disabled={!on || undefined}
              tabIndex={mine === at ? 0 : -1}
              onFocus={() => setStop(mine)}
              title={toolbarTip(cmd, t, commands.reach(cmd))}
              aria-label={COMMANDS[cmd].name ? t(COMMANDS[cmd].name!) : fit === 'icons' ? t(caption(cmd)) : undefined}
              aria-haspopup={d.id === 'cloud' && onCloud ? 'menu' : undefined}
              onClick={(e) => {
                if (!on) return
                if (d.id === 'cloud' && onCloud) return onCloud(e.currentTarget.getBoundingClientRect())
                void commands.run(cmd)
              }}
            >
              <span className="tb-icon" aria-hidden="true">{Icon && <Glyph icon={Icon} size={ICON.control} />}</span>
              <span className="tb-label">{t(caption(cmd))}</span>
            </button>
          </span>
        )
      })}
      {overflow.length > 0 && (
        <span className="tb-slot">
          <button
            className="tb-btn tb-more"
            aria-haspopup="menu"
            aria-label={t('toolbar.more')}
            title={t('toolbar.more')}
            tabIndex={moreSlot === at ? 0 : -1}
            onFocus={() => setStop(moreSlot)}
            onClick={(e) => onOverflow?.(e.currentTarget.getBoundingClientRect(), overflow)}
          >
            <span className="tb-icon" aria-hidden="true">
              <Glyph icon={ChevronsRight} size={ICON.control} className="flip-rtl" />
            </span>
          </button>
        </span>
      )}
    </div>
  )
}

/** A checkbox list with move up/down: enough customisation, no IDE editor. */
export function CustomizeToolbar({ items, onSave, onClose }: { items: ToolbarItem[]; onSave: (items: ToolbarItem[]) => void; onClose: () => void }): JSX.Element {
  const { t } = useI18n()
  const [list, setList] = useState<ToolbarItem[]>(() => [...items, ...TOOLBAR_ITEMS.map((d) => d.id).filter((id) => !items.includes(id))])
  const [on, setOn] = useState<Set<ToolbarItem>>(() => new Set(items))
  const [focus, setFocus] = useState<ToolbarItem | null>(null)
  const box = useRef<HTMLDivElement>(null)
  useFocusTrap(box)
  const move = (id: ToolbarItem, by: -1 | 1): void => {
    const i = list.indexOf(id)
    const j = i + by
    if (j < 0 || j >= list.length) return
    const next = [...list]
    ;[next[i], next[j]] = [next[j], next[i]]
    setList(next)
  }
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div ref={box} className="dialog" role="dialog" aria-modal="true" aria-label={t('toolbar.customize')} onMouseDown={(e) => e.stopPropagation()} onKeyDown={(e) => e.key === 'Escape' && onClose()}>
        <h2 className="dialog-title">{t('toolbar.customize')}</h2>
        {/* A group of checkboxes: a listbox may not contain them (GUI-046). */}
        <div className="checklist" role="group" aria-label={t('toolbar.customize')}>
          {list.map((id) => {
            const Icon = COMMANDS[id].icon
            return (
              <div key={id} className={'check-row' + (focus === id ? ' focused' : '')} onClick={() => setFocus(id)}>
                <label>
                  <input
                    type="checkbox"
                    checked={on.has(id)}
                    // The keyboard's row is the one Move Up/Down moves.
                    onFocus={() => setFocus(id)}
                    onChange={(e) => {
                      const n = new Set(on)
                      if (e.target.checked) n.add(id)
                      else n.delete(id)
                      setOn(n)
                    }}
                  />
                  <span className="check-icon" aria-hidden="true">{Icon && <Glyph icon={Icon} size={ICON.control} />}</span>
                  <span>{t(caption(id))}</span>
                </label>
              </div>
            )
          })}
        </div>
        <div className="row-actions">
          <button className="btn btn-sm" disabled={!focus} onClick={() => focus && move(focus, -1)}>{t('common.moveUp')}</button>
          <button className="btn btn-sm" disabled={!focus} onClick={() => focus && move(focus, 1)}>{t('common.moveDown')}</button>
          <button className="btn btn-sm btn-ghost" onClick={() => { setList([...DEFAULT_TOOLBAR, ...TOOLBAR_ITEMS.map((d) => d.id).filter((id) => !DEFAULT_TOOLBAR.includes(id))]); setOn(new Set(DEFAULT_TOOLBAR)) }}>
            {t('common.resetDefaults')}
          </button>
        </div>
        <div className="dialog-buttons">
          <button className="btn" onClick={onClose}>{t('common.cancel')}</button>
          <button className="btn btn-primary" onClick={() => { onSave(list.filter((id) => on.has(id))); onClose() }}>{t('common.save')}</button>
        </div>
      </div>
    </div>
  )
}

