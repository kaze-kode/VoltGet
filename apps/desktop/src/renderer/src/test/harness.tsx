// SPDX-License-Identifier: AGPL-3.0-only
/** Render a window against a fake Core view, the way the app does. */
import type { ReactNode } from 'react'
import { fireEvent, render, screen, within, type RenderResult } from '@testing-library/react'
import { AppRoot } from '../app/context'
import { makeI18n, loadMessages, type Locale } from '../i18n'
import { DEFAULT_PREFS, type UiPrefs } from '../tauri/native'
import { EMPTY_VIEW, type CoreStore, type CoreView, type DownloadItem, type LifecycleEvent } from '../tauri/store'
import type { CoreQueue } from '../tauri/power'
import type { QuotaWarning } from '../tauri/quota'

export function item(p: Partial<DownloadItem> & { id: number }): DownloadItem {
  return {
    protocol: 'https',
    url: `https://example.com/file-${p.id}.zip`,
    name: `file-${p.id}.zip`,
    destination: `C:\dl\file-${p.id}.zip`,
    state: 'queued',
    total: 1000,
    done: 0,
    speed: 0,
    eta: null,
    addedAt: 1_700_000_000_000 + p.id * 1000,
    error: null,
    held: false,
    retrying: false,
    restartsOnResume: false,
    queueId: 1,
    waiting: null,
    waitingUntil: null,
    previewable: false,
    tags: [],
    retry: null,
    categoryId: 'archives',
    priority: 'normal',
    limitBps: null,
    meteredAvailable: false,
    archive: null,
    scan: null,
    exports: [],
    boost: null,
    sources: [],
    torrent: null,
    debrid: null,
    remotePercent: null,
    route: 'native',
    sourceView: { label: 'example.com', origin: 'site', health: 'pending' },
    rangeMap: null,
    ...p
  }
}

/**
 * Open the sidebar's Organize › Queues group, as a person would, so each
 * queue is a button there. The group starts closed, as the design shows it.
 */
export function openSidebarQueues(): void {
  const nav = screen.getByRole('navigation', { name: /./ })
  const row = within(nav).getByRole('button', { name: 'Queues' })
  if (row.getAttribute('aria-expanded') !== 'true') fireEvent.click(row)
}

/** Open Add Download's full form (Show Details), as a person would (Smart Quick Add, GUI-018). */
export function showAddDetails(): void {
  const b = screen.queryByRole('button', { name: 'Show Details' })
  if (b) fireEvent.click(b)
}

export const MAIN_QUEUE: CoreQueue = { id: 1, name: 'Main', max_active: 3, limit_bps: null, running: true, order: [] }

export function view(downloads: DownloadItem[], extra: Partial<CoreView> = {}): CoreView {
  const queues = extra.queues ?? [{ ...MAIN_QUEUE, order: downloads.filter((d) => d.queueId === 1).map((d) => d.id) }]
  return {
    ...EMPTY_VIEW,
    ready: true,
    downloads,
    byId: new Map(downloads.map((d) => [d.id, d])),
    queues,
    categories: [
      { id: 'documents', name: 'Documents', extensions: ['pdf'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'Documents' },
      { id: 'video', name: 'Video', extensions: ['mkv'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'Video' },
      { id: 'archives', name: 'Archives', extensions: ['zip'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'Archives' },
      { id: 'other', name: 'Other', extensions: [], mime_prefixes: [], folder: null, builtin: true, default_folder: null }
    ],
    defaultDir: 'C:\dl',
    ...extra
  }
}

/** A store that serves a fixed view and can be changed by the test. */
export class FakeStore {
  private v: CoreView
  private ls = new Set<() => void>()
  completed = new Set<(id: number) => void>()
  constructor(v: CoreView) {
    this.v = v
  }
  subscribe = (l: () => void): (() => void) => {
    this.ls.add(l)
    return () => this.ls.delete(l)
  }
  getSnapshot = (): CoreView => this.v
  set(v: CoreView): void {
    this.v = v
    this.ls.forEach((l) => l())
  }
  onCompleted(cb: (id: number) => void): () => void {
    this.completed.add(cb)
    return () => this.completed.delete(cb)
  }
  quotaWarnings = new Set<(w: QuotaWarning) => void>()
  onQuotaWarning(cb: (w: QuotaWarning) => void): () => void {
    this.quotaWarnings.add(cb)
    return () => this.quotaWarnings.delete(cb)
  }
  lifecycle = new Set<(e: LifecycleEvent) => void>()
  onLifecycle(cb: (e: LifecycleEvent) => void): () => void {
    this.lifecycle.add(cb)
    return () => this.lifecycle.delete(cb)
  }
  /** Deliver a lifecycle event, as the Core's would arrive. */
  emit(e: LifecycleEvent): void {
    this.lifecycle.forEach((cb) => cb(e))
  }
  async resync(): Promise<void> {}
  /** How often a view asked for transfer numbers after it started (GUI-018). */
  progressAsked = 0
  async enableProgress(): Promise<void> {
    this.progressAsked++
  }
}

export async function renderWith(
  ui: ReactNode,
  opts: { view?: CoreView; prefs?: Partial<UiPrefs>; locale?: Locale; store?: CoreStore } = {}
): Promise<RenderResult & { store: FakeStore }> {
  // A real CoreStore when the test is about how windows stay in step.
  const store = (opts.store as unknown as FakeStore | undefined) ?? new FakeStore(opts.view ?? view([]))
  const locale = opts.locale ?? 'en'
  const i18n = makeI18n(locale, await loadMessages(locale))
  const r = render(
    <AppRoot store={store as unknown as CoreStore} initialPrefs={{ ...DEFAULT_PREFS, language: locale, ...opts.prefs }} initialI18n={i18n} systemTags={['en-US']}>
      {ui}
    </AppRoot>
  )
  return { ...r, store }
}
