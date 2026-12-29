// SPDX-License-Identifier: AGPL-3.0-only
/**
 * About › Check for Updates (V1.0 final polish): every answer the updater
 * can give, said in About's words, and none it did not give.
 *
 * These are controlled fixtures of the updater's status (the Core's
 * `update_check`/`update_status`, played back): they prove what About says
 * for each answer, never that a release exists. Discovery, the manifest,
 * version comparison and signatures are tested where they live
 * (`voltget-update`, `voltget-app-api/tests/update.rs`).
 */

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { AboutWindow } from '../windows/AboutWindow'
import { aboutUpdateView } from '../windows/AboutUpdate'
import { EV_UPDATE, EV_UPDATE_OPEN, type UpdateStatus } from '../tauri/update'

let seq = 1
function status(s: Partial<UpdateStatus> = {}): UpdateStatus {
  return {
    state: 'idle',
    configured: true,
    current_version: '1.0.0',
    release: null,
    received: 0,
    total: null,
    fault: null,
    security: false,
    last_checked_unix: null,
    auto_check: true,
    dismissed: false,
    waiting_for_idle: false,
    just_updated: false,
    manual: false,
    notice: null,
    seq: seq++,
    ...s
  }
}
const newer = { version: '1.1.0', published: '2026-10-01T12:00:00Z', notes: 'Faster.', size: 12 * 1024 * 1024 }

/** The Core before the click, and its answer to the click. */
function core(before: UpdateStatus, answer: () => UpdateStatus | Promise<UpdateStatus>): void {
  ipc.handlers.set('update_status', () => before)
  ipc.handlers.set('update_check', answer)
}

const check = (): HTMLButtonElement => screen.getByRole('button', { name: 'Check for Updates' }) as HTMLButtonElement
const card = (): HTMLElement | null => document.querySelector('.about-update')

describe('About › Check for Updates', () => {
  it('sits beside Tell a Friend, looks like it, and says nothing before it is asked', async () => {
    // An earlier automatic check found nothing newer: not presented as an answer to a click that never happened.
    core(status({ state: 'up_to_date' }), () => status())
    const { container } = await renderWith(<AboutWindow />)
    const row = container.querySelector('.about-actions')!
    expect([...row.querySelectorAll('button')].map((b) => b.textContent)).toEqual(['Tell a Friend', 'Check for Updates'])
    expect(check().className).toBe('btn btn-invite')
    expect(check().querySelector('svg')).toBeTruthy()
    expect(check().disabled).toBe(false)
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    expect(card()).toBeNull()
    expect(ipc.called('update_check')).toEqual([])
  })

  it('the latest version: a checking state, then "You’re up to date!" with the installed version', async () => {
    let finish!: (s: UpdateStatus) => void
    ipc.handlers.set('update_status', () => status())
    ipc.handlers.set('update_check', () => new Promise<UpdateStatus>((r) => (finish = r)))
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    expect(await screen.findByText('Checking for updates…')).toBeTruthy()
    expect(check().disabled).toBe(true)
    expect(document.body.textContent).not.toContain('up to date')
    await act(async () => finish(status({ state: 'up_to_date', manual: true })))
    expect(await screen.findByText('You’re up to date!')).toBeTruthy()
    expect(card()!.textContent).toContain('You’re running the latest version of VoltGet (⁦V1.0⁩).')
    expect(card()!.dataset.tone).toBe('ok')
    expect(check().disabled).toBe(false)
  })

  it('a newer version: both versions, and View Update opens the update dialog — nothing downloaded or installed', async () => {
    core(status(), () => status({ state: 'available', release: newer, total: newer.size, manual: true }))
    ipc.handlers.set('show_main_window', () => null)
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    expect(await screen.findByText('A new version of VoltGet is available!')).toBeTruthy()
    expect(card()!.textContent).toContain('Current version: ⁦V1.0⁩')
    expect(card()!.textContent).toContain('Latest version: ⁦V1.1⁩')
    fireEvent.click(screen.getByRole('button', { name: 'View Update' }))
    await waitFor(() => expect(ipc.called(`emitTo:${EV_UPDATE_OPEN}`)).toEqual([{ target: 'main' }]))
    expect(ipc.called('update_download')).toEqual([])
    expect(ipc.called('update_install')).toEqual([])
  })

  it('an update already found by the automatic check is shown without a click', async () => {
    core(status({ state: 'available', release: newer }), () => status())
    await renderWith(<AboutWindow />)
    expect(await screen.findByText('A new version of VoltGet is available!')).toBeTruthy()
    expect(ipc.called('update_check')).toEqual([])
  })

  for (const fault of ['offline', 'timeout'] as const) {
    it(`${fault}: "Couldn’t check for updates right now.", the connection advice, Retry — never "up to date"`, async () => {
      let answers = 0
      core(status(), () => (answers++ === 0 ? status({ state: 'failed', fault, manual: true }) : status({ state: 'up_to_date', manual: true })))
      await renderWith(<AboutWindow />)
      fireEvent.click(check())
      expect(await screen.findByText('Couldn’t check for updates right now.')).toBeTruthy()
      expect(card()!.textContent).toContain('Please check your internet connection and try again.')
      expect(card()!.textContent).not.toMatch(/up to date/i)
      fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
      expect(await screen.findByText('You’re up to date!')).toBeTruthy()
      expect(ipc.called('update_check')).toHaveLength(2)
    })
  }

  it('a malformed answer from the update server is a failed check, said as such', async () => {
    core(status(), () => status({ state: 'failed', fault: 'malformed_manifest', manual: true }))
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    expect(await screen.findByText('Couldn’t check for updates right now.')).toBeTruthy()
    expect(card()!.textContent).toContain("The update information from the server wasn't valid.")
    expect(card()!.textContent).not.toMatch(/up to date|available/i)
  })

  it('an untrusted release address is refused: "Update rejected", never offered, never "up to date"', async () => {
    core(status(), () => status({ state: 'failed', fault: 'untrusted_host', security: true, manual: true }))
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    expect(await screen.findByText('Update rejected')).toBeTruthy()
    expect(card()!.textContent).not.toMatch(/up to date|is available|View Update/i)
    expect(card()!.dataset.tone).toBe('warn')
  })

  it('a check that could not even be asked (the command failed) is a failed check', async () => {
    core(status(), () => {
      throw { kind: 'update', message: 'this build has no updater' }
    })
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    expect(await screen.findByText('Couldn’t check for updates right now.')).toBeTruthy()
  })

  it('repeated clicks make one request: the button waits for the answer', async () => {
    let finish!: (s: UpdateStatus) => void
    core(status(), () => new Promise<UpdateStatus>((r) => (finish = r)))
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    fireEvent.click(check())
    fireEvent.click(check())
    await waitFor(() => expect(check().disabled).toBe(true))
    fireEvent.click(check())
    expect(ipc.called('update_check')).toHaveLength(1)
    await act(async () => finish(status({ state: 'up_to_date' })))
    expect(check().disabled).toBe(false)
  })

  it('while the updater is busy with a release, About offers no second check', async () => {
    core(status({ state: 'downloading', release: newer, total: newer.size, received: 1024 }), () => status())
    await renderWith(<AboutWindow />)
    await waitFor(() => expect(check().disabled).toBe(true))
    expect(await screen.findByText('Downloading the update…')).toBeTruthy()
  })

  it('a build with no update source says so at once and offers no check, as Options does (GUI-068) — no fake answer', async () => {
    core(status({ configured: false }), () => status({ configured: false, state: 'failed', fault: 'not_configured', manual: true }))
    await renderWith(<AboutWindow />)
    expect(await screen.findByText('Update checking isn’t available yet.')).toBeTruthy()
    // The same explanation as Options' Updates page (GUI-068).
    expect(screen.getByText("Updates aren't set up in this build.")).toBeTruthy()
    expect(check().disabled).toBe(true)
    expect(ipc.called('update_check')).toEqual([])
    expect(card()!.textContent).toContain("Updates aren't set up in this build.")
    expect(document.body.textContent).not.toMatch(/up to date|is available/i)
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull()
  })

  it('a later event from the updater wins over an older answer', async () => {
    core(status(), () => status({ state: 'up_to_date' }))
    await renderWith(<AboutWindow />)
    fireEvent.click(check())
    await screen.findByText('You’re up to date!')
    act(() => ipc.emit(EV_UPDATE, status({ state: 'available', release: newer })))
    expect(await screen.findByText('A new version of VoltGet is available!')).toBeTruthy()
  })

  it('in Arabic: the answers in Arabic, right to left, the versions left to right', async () => {
    core(status(), () => status({ state: 'available', release: newer, manual: true }))
    await renderWith(<AboutWindow />, { locale: 'ar' })
    fireEvent.click(screen.getByRole('button', { name: 'البحث عن تحديثات' }))
    expect(await screen.findByText('يتوفر إصدار جديد من VoltGet!')).toBeTruthy()
    expect(card()!.textContent).toContain('الإصدار الحالي: ⁦V1.0⁩')
    expect(card()!.textContent).toContain('أحدث إصدار: ⁦V1.1⁩')
    expect(screen.getByRole('button', { name: 'عرض التحديث' })).toBeTruthy()
  })

  it('the view never answers what was not asked, and never "up to date" from a failure', () => {
    expect(aboutUpdateView(status({ state: 'up_to_date' }), false, false, false)).toBeNull()
    expect(aboutUpdateView(status({ state: 'idle' }), true, false, false)).toBeNull()
    for (const fault of ['offline', 'timeout', 'server_error', 'rate_limited', 'not_found', 'malformed_manifest', 'manifest_too_large', 'no_windows_asset'] as const) {
      expect(aboutUpdateView(status({ state: 'failed', fault }), true, false, false)?.kind, fault).toBe('failed')
    }
    expect(aboutUpdateView(status({ state: 'failed', fault: 'signature_invalid', security: true }), true, false, false)?.kind).toBe('progress')
    expect(aboutUpdateView(null, true, false, true)?.kind).toBe('failed')
  })

  it('its styles: one quiet card on the theme’s tokens (Dark, Light, High Contrast), the success glyph in the success colour', () => {
    const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8').replace(/\r\n/g, '\n')
    const rule = (sel: string): string => {
      const i = css.indexOf(`\n${sel} {`)
      expect(i, sel).toBeGreaterThan(-1)
      return css.slice(i, css.indexOf('\n}', i))
    }
    const box = rule('.about-update')
    expect(box).toMatch(/border: 1px solid var\(--border\);/)
    expect(box).toMatch(/background: var\(--input\);/)
    // Tokens only: each theme (and Windows' High Contrast, through them) colours it.
    expect(box).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(/i)
    expect(rule(".about-update[data-tone='ok'] > svg")).toMatch(/color: var\(--ok\);/)
    expect(rule('.about-actions')).toMatch(/flex-wrap: wrap;/)
  })
})
