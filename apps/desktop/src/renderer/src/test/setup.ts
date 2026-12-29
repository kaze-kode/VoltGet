// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Test environment: the Tauri API is replaced at the IPC boundary. Every
 * `invoke` is recorded and answered by `ipc.handlers`; every `listen`
 * registers with `ipc.emit`, so a test can play the Core's events.
 */
import { vi, afterEach } from 'vitest'
import { cleanup } from '@testing-library/react'
import { resetCloudConnections } from '../app/cloudConnections'

type Handler = (args: Record<string, unknown>) => unknown

export const ipc = {
  calls: [] as { cmd: string; args: Record<string, unknown> }[],
  handlers: new Map<string, Handler>(),
  listeners: new Map<string, Set<(e: { payload: unknown }) => void>>(),
  emit(event: string, payload: unknown): void {
    for (const l of this.listeners.get(event) ?? []) l({ payload })
  },
  called(cmd: string): Record<string, unknown>[] {
    return this.calls.filter((c) => c.cmd === cmd).map((c) => c.args)
  },
  reset(): void {
    this.calls = []
    this.handlers.clear()
    this.listeners.clear()
  }
}

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async (cmd: string, args: Record<string, unknown> = {}) => {
    ipc.calls.push({ cmd, args })
    const h = ipc.handlers.get(cmd)
    return h ? h(args) : null
  })
}))

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (event: string, cb: (e: { payload: unknown }) => void) => {
    let set = ipc.listeners.get(event)
    if (!set) ipc.listeners.set(event, (set = new Set()))
    set.add(cb)
    return () => set!.delete(cb)
  }),
  // One document plays every window, so an event sent to another window is
  // heard here.
  emitTo: vi.fn(async (_target: string, event: string, payload?: unknown) => {
    ipc.calls.push({ cmd: `emitTo:${event}`, args: { target: _target } })
    ipc.emit(event, payload)
  })
}))

/** Who hears this window becoming active or not (the main window's title bar). */
export const focusListeners = new Set<(e: { payload: boolean }) => void>()
type CloseEvent = { preventDefault: () => void; isPreventDefault: () => boolean }
/** The page's close-request listeners (`onCloseRequested`). */
export const closeListeners = new Set<(e: CloseEvent) => Promise<void>>()
/**
 * A close request reaching this window, as Tauri delivers one: Alt+F4, the
 * system menu's Close, or the page's own `close()`. With no page listener
 * the shell closes the window; with one, the window waits for the page,
 * which lets it go (`destroy`) unless it prevents that.
 */
export async function osClose(): Promise<void> {
  if (closeListeners.size === 0) return void (await windowApi.destroy())
  for (const l of [...closeListeners]) {
    let prevented = false
    await l({ preventDefault: () => void (prevented = true), isPreventDefault: () => prevented })
  }
}
export const windowApi = {
  // An event sent to this window alone. One document plays every window
  // here, so it registers with `ipc.emit` like any listener; which listen a
  // per-window event uses is checked in `fidelityPass.test.tsx`.
  listen: vi.fn(async (event: string, cb: (e: { payload: unknown }) => void) => {
    let set = ipc.listeners.get(event)
    if (!set) ipc.listeners.set(event, (set = new Set()))
    set.add(cb)
    return () => set!.delete(cb)
  }),
  close: vi.fn(async () => osClose()),
  destroy: vi.fn(async () => undefined),
  onCloseRequested: vi.fn(async (handler: (e: CloseEvent) => void | Promise<void>) => {
    // Tauri's own wrapper: the window goes unless the handler prevents it.
    const l = async (e: CloseEvent): Promise<void> => {
      await handler(e)
      if (!e.isPreventDefault()) await windowApi.destroy()
    }
    closeListeners.add(l)
    return () => void closeListeners.delete(l)
  }),
  setTitle: vi.fn(async () => undefined),
  // Whether the window is on screen decides where a notice goes, so a test
  // can put it in the notification area.
  isVisible: vi.fn(async () => true),
  isMinimized: vi.fn(async () => false),
  isFocused: vi.fn(async () => true),
  // The Progress window's own title bar.
  minimize: vi.fn(async () => undefined),
  toggleMaximize: vi.fn(async () => undefined),
  isMaximized: vi.fn(async () => false),
  onResized: vi.fn(async () => () => undefined),
  // The main window's own title bar: whether this window is the active one.
  onFocusChanged: vi.fn(async (cb: (e: { payload: boolean }) => void) => {
    focusListeners.add(cb)
    return () => void focusListeners.delete(cb)
  })
}
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => windowApi }))
vi.mock('@tauri-apps/api/app', () => ({ getVersion: async () => '1.0.0' }))

// jsdom has no layout; give the table a viewport so rows render.
Object.defineProperty(HTMLElement.prototype, 'clientHeight', { configurable: true, get: () => 600 })
Object.defineProperty(HTMLElement.prototype, 'clientWidth', { configurable: true, get: () => 1000 })
HTMLCanvasElement.prototype.getContext = (() => null) as unknown as HTMLCanvasElement['getContext']
window.focus = () => undefined
Object.assign(navigator, { clipboard: { writeText: vi.fn(async () => undefined) } })

afterEach(() => {
  cleanup()
  ipc.reset()
  resetCloudConnections()
  localStorage.clear()
  windowApi.close.mockClear()
  windowApi.destroy.mockClear()
  closeListeners.clear()
  windowApi.isVisible.mockClear().mockResolvedValue(true)
  windowApi.isMinimized.mockClear().mockResolvedValue(false)
  windowApi.isFocused.mockClear().mockResolvedValue(true)
})
