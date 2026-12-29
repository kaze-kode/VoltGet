// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Navigation: where in the library the table is looking. Three sections:
 *
 * * **Downloads** — All and the status views, for every kind of transfer:
 *   a torrent is a download like any other and is found in the same views.
 *   Its own refinement (Seeding) is offered above the table when the type
 *   filter says Torrents, so there is no second hierarchy for one protocol.
 * * **Library** — the categories, with counts.
 * * **Organize** — queues (right-click for Start, Stop, Schedule, Rename,
 *   Properties, Delete; drop selected downloads on one to move them), then
 *   tags and saved filters once there are any.
 *
 * One tab stop for the whole sidebar, on the place the table shows (or the
 * item last used); Up and Down, Home and End move between items, and on an
 * Organize group Right opens it and Left closes it (GUI-045).
 */

import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { AlertCircle, AppWindow, CheckCircle2, ChevronDown, ChevronRight, CircleArrowDown, CirclePause, Download, File, FileArchive, FileAudio, FileText, FileVideo, Filter, Folder, Hash, Layers, ListOrdered, Tag } from 'lucide-react'
import { useI18n, type MessageKey } from '../i18n'
import { integer } from '../i18n/format'
import { categoryLabel, NAV_STATUSES, queueLabel, type Counts, type Scope, type StatusFilter } from '../model/downloads'
import type { CoreCategory, CoreQueue } from '../tauri/power'
import type { SavedFilter, TagInfo } from '../tauri/platform'
import { DRAG_MIME } from './DownloadTable'

export interface SidebarProps {
  scope: Scope
  status: StatusFilter
  counts: Counts
  queues: CoreQueue[]
  categories: CoreCategory[]
  collapsed: boolean
  onNavigate: (scope: Scope, status: StatusFilter) => void
  onQueueMenu: (at: { x: number; y: number }, queue: CoreQueue) => void
  onCategoryMenu: (at: { x: number; y: number }, category: CoreCategory) => void
  onDropOnQueue: (queue: number, ids: number[]) => void
  /** Tags in use, with how many downloads carry each (Stage B). */
  tags?: { tag: string; count: number }[]
  /** The tag list's looks, for a tag's colour. */
  tagInfo?: TagInfo[]
  /** The saved filters, with how many downloads each shows now. */
  filters?: { filter: SavedFilter; count: number }[]
}

const ICON = 16

/** Which Organize groups are open, remembered in this window's storage. */
const EXPANDED_KEY = 'voltget.sidebar.expanded.v1'
type Group = 'queues' | 'tags' | 'filters'

function loadExpanded(): Set<Group> {
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(EXPANDED_KEY) ?? '[]')
    return new Set(Array.isArray(raw) ? raw.filter((x): x is Group => x === 'queues' || x === 'tags' || x === 'filters') : [])
  } catch {
    return new Set()
  }
}

function saveExpanded(s: Set<Group>): void {
  try {
    localStorage.setItem(EXPANDED_KEY, JSON.stringify([...s]))
  } catch {
    /* this session only */
  }
}

const STATUS_ITEM: Record<string, { label: MessageKey; icon: ReactNode }> = {
  all: { label: 'nav.all', icon: <Download size={ICON} /> },
  active: { label: 'nav.active', icon: <CircleArrowDown size={ICON} /> },
  queued: { label: 'nav.queued', icon: <ListOrdered size={ICON} /> },
  paused: { label: 'nav.paused', icon: <CirclePause size={ICON} /> },
  completed: { label: 'nav.completed', icon: <CheckCircle2 size={ICON} /> },
  failed: { label: 'nav.failed', icon: <AlertCircle size={ICON} /> }
}

function categoryIcon(id: string): ReactNode {
  switch (id) {
    case 'video':
      return <FileVideo size={ICON} />
    case 'audio':
      return <FileAudio size={ICON} />
    case 'documents':
      return <FileText size={ICON} />
    case 'archives':
      return <FileArchive size={ICON} />
    case 'applications':
      return <AppWindow size={ICON} />
    case 'other':
      return <File size={ICON} />
    default:
      return <Tag size={ICON} />
  }
}

/** The sidebar item a status lights: Seeding is part of Completed. */
export const navStatus = (s: StatusFilter): StatusFilter => (s === 'seeding' ? 'completed' : s)

interface NavItemProps {
  collapsed: boolean
  active: boolean
  icon: ReactNode
  label: string
  count: string | null
  onClick: () => void
  extra?: Partial<React.HTMLAttributes<HTMLButtonElement>> & { className?: string }
}

/** The rail the stylesheet draws at 900 px and below: icons only, so the name is also the tooltip. */
const narrow = (): boolean => typeof window !== 'undefined' && !!window.matchMedia?.('(max-width: 900px)').matches

function NavItem({ collapsed, active, icon, label, count, onClick, extra }: NavItemProps): JSX.Element {
  const { className, ...rest } = extra ?? {}
  return (
    <button
      className={'nav-item' + (active ? ' active' : '') + (className ? ' ' + className : '')}
      aria-current={active ? 'page' : undefined}
      title={collapsed || narrow() ? label : undefined}
      onClick={onClick}
      {...rest}
    >
      <span className="nav-icon" aria-hidden="true">{icon}</span>
      <span className="nav-label truncate">{label}</span>
      {count && <span className="nav-count num">{count}</span>}
    </button>
  )
}

/**
 * An Organize group — Queues, Tags, Saved Filters — as one row that opens to
 * show its items, so the section reads as the approved design's three rows
 * and every queue, tag and filter is still one click away. While closed, the
 * row itself is lit when what the table shows is one of its items.
 */
function GroupRow({ collapsed, open, lit, icon, label, onToggle }: { collapsed: boolean; open: boolean; lit: boolean; icon: ReactNode; label: string; onToggle: () => void }): JSX.Element {
  const Chevron = open ? ChevronDown : ChevronRight
  return (
    <button className={'nav-item nav-group-row' + (lit ? ' active' : '')} aria-expanded={open} title={collapsed || narrow() ? label : undefined} onClick={onToggle}>
      <span className="nav-icon" aria-hidden="true">{icon}</span>
      <span className="nav-label truncate">{label}</span>
      <span className="nav-chevron flip-rtl" aria-hidden="true"><Chevron size={16} /></span>
    </button>
  )
}

export function Sidebar(p: SidebarProps): JSX.Element {
  const { t, locale } = useI18n()
  const [dropTarget, setDropTarget] = useState<number | null>(null)
  const [expanded, setExpanded] = useState<Set<Group>>(loadExpanded)
  const toggle = (g: Group): void =>
    setExpanded((cur) => {
      const next = new Set(cur)
      if (next.has(g)) next.delete(g)
      else next.add(g)
      saveExpanded(next)
      return next
    })
  const n = (v: number | undefined): string | null => (v ? integer(v, locale) : null)

  const allScope = p.scope.kind === 'all'
  const lit = navStatus(p.status)
  const hasTags = (p.tags?.length ?? 0) > 0
  const hasFilters = (p.filters?.length ?? 0) > 0
  // The roving stop: the item last focused while it is still there, else the
  // item for what the table shows, else the first.
  const navRef = useRef<HTMLElement>(null)
  const last = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => {
    const items = Array.from(navRef.current?.querySelectorAll<HTMLElement>('.nav-item') ?? [])
    if (!items.length) return
    const stop = (last.current && items.includes(last.current) ? last.current : null) ?? items.find((b) => b.getAttribute('aria-current') === 'page') ?? items[0]
    for (const b of items) b.tabIndex = b === stop ? 0 : -1
  })
  const onKeyDown = (e: React.KeyboardEvent<HTMLElement>): void => {
    const items = Array.from(navRef.current?.querySelectorAll<HTMLElement>('.nav-item') ?? [])
    const i = items.indexOf(document.activeElement as HTMLElement)
    if (i < 0) return
    const el = items[i]
    let j: number | null = null
    if (e.key === 'ArrowDown') j = Math.min(items.length - 1, i + 1)
    else if (e.key === 'ArrowUp') j = Math.max(0, i - 1)
    else if (e.key === 'Home') j = 0
    else if (e.key === 'End') j = items.length - 1
    else if (el.hasAttribute('aria-expanded') && (e.key === 'ArrowRight' || e.key === 'ArrowLeft')) {
      const open = el.getAttribute('aria-expanded') === 'true'
      const rtl = getComputedStyle(el).direction === 'rtl'
      const opening = (e.key === 'ArrowRight') !== rtl
      if (opening !== open) {
        e.preventDefault()
        el.click()
      }
      return
    }
    if (j === null) return
    e.preventDefault()
    last.current = items[j]
    for (const b of items) b.tabIndex = b === items[j] ? 0 : -1
    items[j].focus()
  }
  return (
    <nav
      ref={navRef}
      className={'sidebar' + (p.collapsed ? ' collapsed' : '')}
      aria-label={t('nav.label')}
      onKeyDown={onKeyDown}
      onFocus={(e) => {
        if ((e.target as HTMLElement).classList?.contains('nav-item')) last.current = e.target as HTMLElement
      }}
    >
      <div className="nav-section" role="group" aria-label={t('nav.downloads')}>
        <div className="nav-heading">{t('nav.downloads')}</div>
        {NAV_STATUSES.map((f) => (
          <NavItem
            collapsed={p.collapsed}
            key={f}
            active={allScope && lit === f}
            icon={STATUS_ITEM[f].icon}
            label={t(STATUS_ITEM[f].label)}
            // Every status says how many, nought included: "Failed 0" is an
            // answer, a blank is a question.
            count={integer(p.counts.status[f] ?? 0, locale)}
            onClick={() => p.onNavigate({ kind: 'all' }, f)}
          />
        ))}
      </div>

      {p.categories.length > 0 && (
        <div className="nav-section" role="group" aria-label={t('nav.library')}>
          <div className="nav-heading">{t('nav.library')}</div>
          {p.categories.map((c) => (
            <NavItem
              collapsed={p.collapsed}
              key={c.id}
              active={p.scope.kind === 'category' && p.scope.id === c.id}
              icon={categoryIcon(c.id)}
              label={categoryLabel(c, t)}
              // The library is a place to go, not a tally: its counts are in
              // the tooltip and read to a screen reader, not on the row.
              count={null}
              onClick={() => p.onNavigate({ kind: 'category', id: c.id }, 'all')}
              extra={{
                title: `${categoryLabel(c, t)} — ${integer(p.counts.category.get(c.id) ?? 0, locale)}`,
                'aria-description': t('filter.count', { count: p.counts.category.get(c.id) ?? 0 }),
                onContextMenu: (e) => {
                  e.preventDefault()
                  p.onCategoryMenu({ x: e.clientX, y: e.clientY }, c)
                }
              }}
            />
          ))}
        </div>
      )}

      <div className="nav-section" role="group" aria-label={t('nav.organize')}>
        <div className="nav-heading">{t('nav.organize')}</div>
        <GroupRow collapsed={p.collapsed} open={expanded.has('queues')} lit={!expanded.has('queues') && p.scope.kind === 'queue'} icon={<Layers size={ICON} />} label={t('nav.queues')} onToggle={() => toggle('queues')} />
        {expanded.has('queues') && (
        <div className="nav-group nav-children" role="group" aria-label={t('nav.queues')}>
          {p.queues.map((q) => (
            <NavItem
              collapsed={p.collapsed}
              key={q.id}
              active={p.scope.kind === 'queue' && p.scope.id === q.id}
              icon={q.running ? <Layers size={ICON} /> : <Folder size={ICON} />}
              label={queueLabel(q, t)}
              count={n(p.counts.queue.get(q.id))}
              onClick={() => p.onNavigate({ kind: 'queue', id: q.id }, 'all')}
              extra={{
                className: dropTarget === q.id ? 'drop' : undefined,
                'aria-description': (q.running ? t('queue.running') : t('queue.stopped')) + ' · ' + t('nav.queues'),
                onContextMenu: (e) => {
                  e.preventDefault()
                  p.onQueueMenu({ x: e.clientX, y: e.clientY }, q)
                },
                onDragOver: (e) => {
                  if (e.dataTransfer.types.includes(DRAG_MIME)) {
                    e.preventDefault()
                    e.dataTransfer.dropEffect = 'move'
                    setDropTarget(q.id)
                  }
                },
                onDragLeave: () => setDropTarget(null),
                onDrop: (e) => {
                  setDropTarget(null)
                  const raw = e.dataTransfer.getData(DRAG_MIME)
                  if (!raw) return
                  e.preventDefault()
                  try {
                    const ids = (JSON.parse(raw) as unknown[]).filter((x): x is number => typeof x === 'number')
                    if (ids.length) p.onDropOnQueue(q.id, ids)
                  } catch {
                    /* not ours */
                  }
                }
              } as Partial<React.HTMLAttributes<HTMLButtonElement>>}
            />
          ))}
        </div>
        )}
        <GroupRow collapsed={p.collapsed} open={expanded.has('tags')} lit={!expanded.has('tags') && p.scope.kind === 'tag'} icon={<Tag size={ICON} />} label={t('nav.tags')} onToggle={() => toggle('tags')} />
        {expanded.has('tags') && !hasTags && <div className="nav-none muted">{t('nav.noTags')}</div>}
        {expanded.has('tags') && hasTags && (
          <div className="nav-group nav-children" role="group" aria-label={t('nav.tags')}>
            {p.tags!.map(({ tag, count }) => {
              const color = p.tagInfo?.find((i) => i.name.toLocaleLowerCase() === tag.toLocaleLowerCase())?.color ?? undefined
              return (
                <NavItem
                  collapsed={p.collapsed}
                  key={tag}
                  active={p.scope.kind === 'tag' && p.scope.tag.toLocaleLowerCase() === tag.toLocaleLowerCase()}
                  icon={<Hash size={ICON} style={color ? { color } : undefined} />}
                  label={tag}
                  count={n(count)}
                  onClick={() => p.onNavigate({ kind: 'tag', tag }, 'all')}
                  extra={{ 'aria-description': t('nav.tags') } as Partial<React.HTMLAttributes<HTMLButtonElement>>}
                />
              )
            })}
          </div>
        )}
        <GroupRow collapsed={p.collapsed} open={expanded.has('filters')} lit={!expanded.has('filters') && p.scope.kind === 'filter'} icon={<Filter size={ICON} />} label={t('nav.savedFilters')} onToggle={() => toggle('filters')} />
        {expanded.has('filters') && !hasFilters && <div className="nav-none muted">{t('nav.noFilters')}</div>}
        {expanded.has('filters') && hasFilters && (
          <div className="nav-group nav-children" role="group" aria-label={t('nav.savedFilters')}>
            {p.filters!.map(({ filter, count }) => (
              <NavItem
                collapsed={p.collapsed}
                key={filter.id}
                active={p.scope.kind === 'filter' && p.scope.id === filter.id}
                icon={<Filter size={ICON} />}
                label={filter.name}
                count={n(count)}
                onClick={() => p.onNavigate({ kind: 'filter', id: filter.id, query: filter.query }, 'all')}
                extra={{ 'aria-description': t('nav.savedFilters') } as Partial<React.HTMLAttributes<HTMLButtonElement>>}
              />
            ))}
          </div>
        )}
      </div>
    </nav>
  )
}
