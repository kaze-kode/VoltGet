// SPDX-License-Identifier: AGPL-3.0-only
/**
 * GUI-094: a tool window boots without the main window's module graph.
 *
 * The main window's code is loaded like every other view: only when the
 * main window asks for it (its boot preloads it). Options, Add and the rest
 * never evaluate `MainWindow` and what it imports.
 */

import { describe, expect, it, vi } from 'vitest'
import type { WindowKind } from '../tauri/native'

const seen = vi.hoisted(() => ({ main: 0 }))
vi.mock('../main/MainWindow', () => {
  seen.main++
  return { MainWindow: () => null }
})

describe('GUI-094: tool windows and the main window code', () => {
  it('every tool window loads without evaluating MainWindow; the main window loads it', async () => {
    const { WINDOWS, preloadView } = await import('../app/windows')
    const tools = (Object.keys(WINDOWS) as WindowKind[]).filter((k) => k !== 'main')
    expect(tools.length).toBeGreaterThan(10)
    for (const kind of tools) await preloadView(kind)
    expect(seen.main).toBe(0)

    await preloadView('main')
    expect(seen.main).toBe(1)
  })
})
