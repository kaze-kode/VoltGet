// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Starting with Windows, as Options shows it.
 *
 * The registry work and the launch rules are the shell's and are tested
 * there (`autostart.rs`). What the page owns is the honesty of the switch:
 * off by default, the state Windows reports rather than a remembered one, a
 * copy that cannot register saying so, and the quiet-start preference
 * applying only when there is a sign-in launch to apply it to.
 */

import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { ipc } from './setup'
import { renderWith } from './harness'
import { GeneralPanel } from '../windows/OptionsPanels'
import { DEFAULT_PREFS, readPrefs } from '../tauri/native'
import type { AutostartStatus } from '../tauri/autostart'

const shell = (rel: string): string => readFileSync(join(__dirname, '..', '..', '..', '..', rel), 'utf8')

const OFF: AutostartStatus = { enabled: false, available: true, refusal: null, blocked: false, stale: false }

/** A shell whose registry answers like Windows would. */
function windows(initial: AutostartStatus = OFF): { state: AutostartStatus } {
  const reg = { state: initial }
  ipc.handlers.set('autostart_get', () => reg.state)
  ipc.handlers.set('autostart_set', (a) => {
    reg.state = { ...reg.state, enabled: a.enabled as boolean, blocked: false }
    return reg.state
  })
  return reg
}

const main = (): HTMLInputElement => screen.getByRole('checkbox', { name: /Start VoltGet when I sign in to Windows/ }) as HTMLInputElement
const quiet = (): HTMLInputElement => screen.getByRole('checkbox', { name: /Start minimized to the notification area/ }) as HTMLInputElement

async function open(): Promise<void> {
  await renderWith(<GeneralPanel />)
  await waitFor(() => expect(ipc.called('autostart_get')).toHaveLength(1))
  await waitFor(() => expect(main().disabled).toBe(false))
}

describe('Start VoltGet when I sign in to Windows', () => {
  it('is off by default, and the quiet-start option waits for it', async () => {
    windows()
    await open()
    expect(main().checked).toBe(false)
    expect(quiet().disabled).toBe(true)
    // Opening Options registers nothing.
    expect(ipc.called('autostart_set')).toHaveLength(0)
  })

  it('on, off and on again go to Windows each time, and the page shows what Windows says', async () => {
    const reg = windows()
    await open()
    fireEvent.click(main())
    await waitFor(() => expect(main().checked).toBe(true))
    expect(ipc.called('autostart_set')).toEqual([{ enabled: true }])
    expect(reg.state.enabled).toBe(true)
    // Quiet start is on unless the user turned it off.
    expect(quiet().disabled).toBe(false)
    expect(quiet().checked).toBe(true)

    fireEvent.click(main())
    await waitFor(() => expect(main().checked).toBe(false))
    expect(reg.state.enabled).toBe(false)

    fireEvent.click(main())
    await waitFor(() => expect(main().checked).toBe(true))
    expect(ipc.called('autostart_set')).toEqual([{ enabled: true }, { enabled: false }, { enabled: true }])
  })

  it('shows the state Windows has, not a remembered one', async () => {
    windows({ ...OFF, enabled: true })
    await open()
    expect(main().checked).toBe(true)
  })

  it('an entry Windows turned off shows as off, says where, and can be turned back on', async () => {
    const reg = windows({ ...OFF, enabled: true, blocked: true })
    await open()
    expect(main().checked).toBe(false)
    expect(screen.getByText(/turned off in Startup apps/)).toBeTruthy()
    fireEvent.click(main())
    await waitFor(() => expect(main().checked).toBe(true))
    expect(reg.state.blocked).toBe(false)
  })

  it('a copy that may not register says so instead of failing when pressed', async () => {
    windows({ ...OFF, available: false, refusal: 'development_build' })
    await renderWith(<GeneralPanel />)
    await screen.findByText('Available in the installed copy of VoltGet.')
    expect(main().disabled).toBe(true)
    expect(ipc.called('autostart_set')).toHaveLength(0)
  })

  it('a refusal from the shell is shown, and the switch stays where Windows has it', async () => {
    windows()
    ipc.handlers.set('autostart_set', () => {
      throw { kind: 'autostart', message: 'access denied' }
    })
    await open()
    fireEvent.click(main())
    await screen.findByText('Something went wrong.')
    expect(main().checked).toBe(false)
  })

  it('quiet start is the stored preference', async () => {
    windows({ ...OFF, enabled: true })
    await open()
    fireEvent.click(quiet())
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toEqual([{ patch: { startMinimized: false } }]))
  })

  it('quiet start defaults to on, and a stored off is kept', () => {
    expect(DEFAULT_PREFS.startMinimized).toBe(true)
    expect(readPrefs({}).startMinimized).toBe(true)
    expect(readPrefs({ startMinimized: false }).startMinimized).toBe(false)
  })
})

describe('the shell side of the switch', () => {
  it('knows the preference, and registers the two commands', () => {
    expect(shell('src-tauri/src/prefs.rs')).toContain('("startMinimized", Shape::Bool)')
    const bridge = shell('src-tauri/src/bridge.rs')
    expect(bridge).toContain('crate::autostart::autostart_get')
    expect(bridge).toContain('crate::autostart::autostart_set')
  })

  /**
   * A sign-in launch installs the tray and the clipboard listener before it
   * decides whether to show the window, so starting quietly never means
   * starting without them.
   */
  it('installs the tray and the clipboard listener before choosing whether to show the window', () => {
    const lib = shell('src-tauri/src/lib.rs')
    const tray = lib.indexOf('tray::install(app.handle())')
    const clip = lib.indexOf('clipboard::install(app.handle())')
    const show = lib.indexOf('autostart::start_mode(')
    expect(tray).toBeGreaterThan(0)
    expect(clip).toBeGreaterThan(0)
    expect(show).toBeGreaterThan(Math.max(tray, clip))
  })
})
