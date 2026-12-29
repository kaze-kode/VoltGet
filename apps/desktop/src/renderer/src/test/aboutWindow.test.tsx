// SPDX-License-Identifier: AGPL-3.0-only
/**
 * About (Owner Override 04): VoltGet as a product — "Version 1.0", what it
 * is for, Tell a Friend — with no machinery on show, the licence one click
 * away, and VoltGet's own title bar without a maximize button.
 */

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { AboutWindow } from '../windows/AboutWindow'
import { productVersion } from '../app/version'

const here = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8')

describe('the product version as people read it', () => {
  it('1.0.0 is "1.0"; any other patch or a pre-release is shown whole', () => {
    expect(productVersion('1.0.0')).toBe('1.0')
    expect(productVersion('1.2.0')).toBe('1.2')
    expect(productVersion('1.0.1')).toBe('1.0.1')
    expect(productVersion('1.1.0-beta.2')).toBe('1.1.0-beta.2')
    expect(productVersion(' 2.0.0 ')).toBe('2.0')
    expect(productVersion('')).toBe('')
  })

  it('the build is 1.0.0 in every place the release number lives', () => {
    const root = '../../../../../../'
    expect(here(root + 'Cargo.toml')).toMatch(/\[workspace\.package\][^[]*?\nversion = "1\.0\.0"/)
    expect(here('../../../../src-tauri/Cargo.toml')).toMatch(/\[package\][^[]*?\nversion = "1\.0\.0"/)
    expect(JSON.parse(here('../../../../package.json')).version).toBe('1.0.0')
    expect(JSON.parse(here(root + 'extensions/browser/manifest.json')).version).toBe('1.0.0')
    // tauri.conf.json takes the app crate's: one source, no copy to drift.
    expect(JSON.parse(here('../../../../src-tauri/tauri.conf.json')).version).toBeUndefined()
  })
})

describe('About', () => {
  it('shows the product: the icon, VoltGet, Version 1.0, its line, Tell a Friend, Check for Updates', async () => {
    const { container } = await renderWith(<AboutWindow />)
    const body = container.querySelector('.about-body') as HTMLElement
    expect(body.querySelector('img.about-icon')).toBeTruthy()
    expect(within(body).getByRole('heading', { level: 1 }).textContent).toBe('VoltGet')
    expect(await within(body).findByText('Version 1.0')).toBeTruthy()
    expect(within(body).getByText('Download smarter. Stay in control.')).toBeTruthy()
    expect(within(body).getByRole('button', { name: 'Tell a Friend' }).querySelector('svg')).toBeTruthy()
    expect(within(body).getByRole('button', { name: 'Check for Updates' })).toBeTruthy()
  })

  it('shows none of its machinery, and keeps the legal notices one click away, the licence first', async () => {
    const { container } = await renderWith(<AboutWindow />)
    await screen.findByText('Version 1.0')
    const text = container.textContent!
    for (const word of ['0.1.0', 'contract', 'Core', 'Engine', 'Tauri', 'Rust', 'React', 'x64', 'Development build', 'Release', 'MIT']) expect(text, word).not.toContain(word)
    const legal = screen.getByRole('button', { name: 'Legal notices' })
    expect(legal.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(legal)
    expect(legal.getAttribute('aria-expanded')).toBe('true')
    const notice = container.querySelector('#about-legal-text')!
    // The copyright line is the product's own (tauri.conf.json), the licence the owner's decision of 2026-12-28.
    expect(notice.textContent).toContain('AGPL-3.0-only')
    expect(notice.textContent).toContain('© 2026 KazeKode.')
    expect(here('../../../../src-tauri/tauri.conf.json')).toContain('"copyright": "Copyright (c) 2026 KazeKode"')
    expect(notice.textContent).not.toMatch(/MIT|Released under/)
    expect(notice.textContent).toContain('VoltGet is free software under the AGPL-3.0-only license and comes without any warranty. VoltGet includes open-source software. Each component is used under its own license.')
    fireEvent.click(within(notice as HTMLElement).getByRole('button', { name: 'Third-party notices' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'help', args: { article: 'legal' } } }))
  })

  it('has VoltGet’s title bar, and no maximize: it keeps its size', async () => {
    const { container } = await renderWith(<AboutWindow />)
    const bar = container.querySelector('.titlebar') as HTMLElement
    expect(bar.querySelector('.titlebar-title')!.textContent).toBe('About — VoltGet')
    expect(within(bar).getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Minimize', 'Close'])
    // No Snap Layouts hit window over a button that is not there.
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('caption_max_rect').filter((a) => a.rect)).toEqual([])
  })

  it('Tell a Friend opens a new message in the user’s mail app: nothing sent, nothing passed from the window', async () => {
    ipc.handlers.set('invite_compose', () => undefined)
    await renderWith(<AboutWindow />)
    fireEvent.click(screen.getByRole('button', { name: 'Tell a Friend' }))
    await waitFor(() => expect(ipc.called('invite_compose')).toEqual([{}]))
    // The words are the shell's: the window sends no text, no address.
    await new Promise((r) => setTimeout(r, 30))
    expect(document.querySelector('.about-invite-note')).toBeNull()
  })

  it('with no mail app, it says so and offers the invitation to copy, through VoltGet’s own copy', async () => {
    ipc.handlers.set('invite_compose', () => {
      throw { kind: 'no_mail_app', message: 'no app is set up for email' }
    })
    ipc.handlers.set('invite_text', () => 'Check out VoltGet — a smarter way to download!\n\nHey!')
    await renderWith(<AboutWindow />)
    fireEvent.click(screen.getByRole('button', { name: 'Tell a Friend' }))
    const note = await waitFor(() => {
      const n = document.querySelector<HTMLElement>('.about-invite-note[role="status"]')
      expect(n).toBeTruthy()
      return n!
    })
    expect(note.textContent).toContain('No email app is set up on this PC.')
    fireEvent.click(within(note).getByRole('button', { name: 'Copy invitation' }))
    await waitFor(() => expect(document.querySelector('.about-invite-note')!.textContent).toBe('Invitation copied.'))
    // The clipboard monitor is told first, so the copy never comes back as an offer.
    expect(ipc.called('clipboard_self_copy')).toEqual([{ text: 'Check out VoltGet — a smarter way to download!\n\nHey!' }])
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('Check out VoltGet — a smarter way to download!\n\nHey!')
  })

  it('when the mail app does not open, it says that, with the same offer', async () => {
    ipc.handlers.set('invite_compose', () => {
      throw { kind: 'open', message: 'failed' }
    })
    await renderWith(<AboutWindow />)
    fireEvent.click(screen.getByRole('button', { name: 'Tell a Friend' }))
    const note = await waitFor(() => {
      const n = document.querySelector<HTMLElement>('.about-invite-note[role="status"]')
      expect(n).toBeTruthy()
      return n!
    })
    expect(note.textContent).toContain('Your email app didn’t open.')
    expect(within(note).getByRole('button', { name: 'Copy invitation' })).toBeTruthy()
  })

  it('reads in Arabic, right to left, the version kept left to right', async () => {
    const { container } = await renderWith(<AboutWindow />, { locale: 'ar' })
    expect(await screen.findByText('الإصدار 1.0')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'أخبر صديقًا' })).toBeTruthy()
    expect(container.querySelector('.about-version')!.textContent).toContain('1.0')
    expect(container.textContent).not.toContain('Tell a Friend')
  })

  it('its styles: the mail glyph in Volt yellow, the copy link readable in Light, the legal text quiet', () => {
    const css = here('../styles/desktop.css').replace(/\r\n/g, '\n')
    expect(css).toMatch(/\n\.btn-invite svg \{\n  color: var\(--accent-text\);/)
    expect(css).toMatch(/\n\.about-invite-note \.link-btn \{\n  color: var\(--accent-text\);/)
    expect(css).toMatch(/\n\.about-legal-text \{[^}]*color: var\(--text-3\);/)
  })
})
