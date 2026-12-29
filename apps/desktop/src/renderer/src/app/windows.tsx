// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The window registry: every kind of VoltGet window, in one table.
 *
 * The shell's window manager (`src-tauri/src/windows.rs`) owns lifecycle —
 * one window per label, focus instead of duplicates, ownership, placement.
 * This table is the frontend half: what each kind renders, what its title is,
 * how many can exist, and whether it needs live progress. Opening any window
 * goes through `openTool`, so no component builds a window request itself.
 *
 * A protocol's own window is a row here and a `WindowKind` in the shell, and
 * nothing else: the torrent file picker was exactly that.
 */

import { lazy, type ComponentType, type LazyExoticComponent } from 'react'
import type { MessageKey, T } from '../i18n'
import { openWindow, type ToolWindow, type WindowKind } from '../tauri/native'

/** `singleton`: one of it, focused when asked again. `perDownload`: one per download. */
export type Instances = 'main' | 'singleton' | 'perDownload'

export interface WindowDef {
  kind: WindowKind
  /** Localised title, or null for per-download windows titled by the download. */
  title: MessageKey | null
  instances: Instances
  /** Subscribes to progress events (shows live transfer numbers). */
  progress: boolean
  view: ComponentType | LazyExoticComponent<ComponentType>
}

const loaders = new WeakMap<object, () => Promise<unknown>>()
const view = (load: () => Promise<{ default: ComponentType }>): LazyExoticComponent<ComponentType> => {
  const c = lazy(load)
  loaders.set(c, load)
  return c
}

/** Fetch a window's code ahead of its first render (the module is cached, so the render then has it). */
export function preloadView(kind: WindowKind): Promise<unknown> {
  const v = WINDOWS[kind].view
  return (loaders.get(v as object)?.() ?? Promise.resolve()).catch(() => undefined)
}

export const WINDOWS: Readonly<Record<WindowKind, WindowDef>> = {
  // Loaded like every other view (GUI-094): a tool window never evaluates the
  // main window's module graph, and the main window's own code is fetched
  // while it boots (`preloadView`).
  main: { kind: 'main', title: null, instances: 'main', progress: true, view: view(() => import('../main/MainWindow').then((m) => ({ default: m.MainWindow }))) },
  add: { kind: 'add', title: 'window.add', instances: 'singleton', progress: false, view: view(() => import('../windows/AddWindow').then((m) => ({ default: m.AddWindow }))) },
  batch: { kind: 'batch', title: 'window.batch', instances: 'singleton', progress: false, view: view(() => import('../windows/BatchWindow').then((m) => ({ default: m.BatchWindow }))) },
  options: { kind: 'options', title: 'window.options', instances: 'singleton', progress: false, view: view(() => import('../windows/OptionsWindow').then((m) => ({ default: m.OptionsWindow }))) },
  scheduler: { kind: 'scheduler', title: 'window.scheduler', instances: 'singleton', progress: false, view: view(() => import('../windows/SchedulerWindow').then((m) => ({ default: m.SchedulerWindow }))) },
  queues: { kind: 'queues', title: 'window.queues', instances: 'singleton', progress: true, view: view(() => import('../windows/QueuesWindow').then((m) => ({ default: m.QueuesWindow }))) },
  browser: { kind: 'browser', title: 'window.browser', instances: 'singleton', progress: false, view: view(() => import('../windows/BrowserWindow').then((m) => ({ default: m.BrowserWindow }))) },
  network: { kind: 'network', title: 'window.network', instances: 'singleton', progress: true, view: view(() => import('../windows/NetworkWindow').then((m) => ({ default: m.NetworkWindow }))) },
  watch: { kind: 'watch', title: 'window.watch', instances: 'singleton', progress: false, view: view(() => import('../windows/WatchWindow').then((m) => ({ default: m.WatchWindow }))) },
  insights: { kind: 'insights', title: 'window.insights', instances: 'singleton', progress: true, view: view(() => import('../windows/InsightsWindow').then((m) => ({ default: m.InsightsWindow }))) },
  help: { kind: 'help', title: 'window.help', instances: 'singleton', progress: false, view: view(() => import('../windows/HelpWindow').then((m) => ({ default: m.HelpWindow }))) },
  about: { kind: 'about', title: 'window.about', instances: 'singleton', progress: false, view: view(() => import('../windows/AboutWindow').then((m) => ({ default: m.AboutWindow }))) },
  rss: { kind: 'rss', title: 'window.rss', instances: 'singleton', progress: false, view: view(() => import('../windows/RssWindow').then((m) => ({ default: m.RssWindow }))) },
  creator: { kind: 'creator', title: 'window.creator', instances: 'singleton', progress: false, view: view(() => import('../windows/CreatorWindow').then((m) => ({ default: m.CreatorWindow }))) },
  // A connected Nextcloud or WebDAV account's files; its transfers are live.
  cloud_explorer: { kind: 'cloud_explorer', title: 'window.cloudExplorer', instances: 'singleton', progress: true, view: view(() => import('../windows/CloudExplorerWindow').then((m) => ({ default: m.CloudExplorerWindow }))) },
  torrent: { kind: 'torrent', title: 'window.torrent', instances: 'singleton', progress: false, view: view(() => import('../windows/TorrentWindow').then((m) => ({ default: m.TorrentWindow }))) },
  properties: { kind: 'properties', title: null, instances: 'perDownload', progress: true, view: view(() => import('../windows/PropertiesWindow').then((m) => ({ default: m.PropertiesWindow }))) },
  // Created by the shell, never by `openTool`: a notice is what VoltGet says
  // when there is no main window on screen to say it in.
  notice: { kind: 'notice', title: null, instances: 'singleton', progress: false, view: view(() => import('../windows/NoticeWindow').then((m) => ({ default: m.NoticeWindow }))) },
  progress: { kind: 'progress', title: null, instances: 'perDownload', progress: true, view: view(() => import('../windows/ProgressWindow').then((m) => ({ default: m.ProgressWindow }))) }
}

/** "Options — VoltGet": the function name localised, the product name kept. */
export function windowTitle(kind: WindowKind, t: T, name?: string): string {
  const key = WINDOWS[kind].title
  return t('window.titleFormat', { name: key ? t(key) : name ?? '' })
}

/** Open (or focus) a window. Per-download kinds need `download`. */
export function openTool(kind: ToolWindow, t: T, opts: { download?: number; args?: unknown; name?: string } = {}): Promise<void> {
  if (WINDOWS[kind].instances === 'perDownload' && opts.download === undefined) return Promise.reject(new Error(`${kind} needs a download`))
  return openWindow(kind, windowTitle(kind, t, opts.name), { download: opts.download, args: opts.args })
}
