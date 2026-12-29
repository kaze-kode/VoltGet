// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options › Media: what the Core says about FFmpeg and yt-dlp, and the
 * folder the user chooses for them. The Core decides what may run.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { MediaPanel } from '../windows/OptionsPanels'
import type { MediaHelpers, SiteReaderStatus } from '../tauri/power'

const base: MediaHelpers = {
  folder: null,
  ffmpeg: { status: 'missing', version: null, detail: null },
  yt_dlp: { status: 'missing', version: null, detail: null },
  accepted: ['FFmpeg 9.0.1-essentials_build-www.gyan.dev', 'yt-dlp 2026.08.19']
}

describe('Options › Media', () => {
  it('says what is missing and which builds are accepted', async () => {
    ipc.handlers.set('media_helpers', () => base)
    await renderWith(<MediaPanel />)
    expect(await screen.findAllByText('Not set up')).toHaveLength(2)
    expect(screen.getByText(/FFmpeg 9\.0\.1-essentials_build-www\.gyan\.dev · yt-dlp 2026\.08\.19/)).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Stop using this folder' }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('choosing a folder sends it and shows the new state, including a refused build', async () => {
    ipc.handlers.set('media_helpers', () => base)
    ipc.handlers.set('choose_folder', () => 'D:\\Tools\\ffmpeg')
    ipc.handlers.set('set_helpers_dir', ({ folder }) => ({
      ...base,
      folder: folder as string,
      ffmpeg: { status: 'not_approved', version: null, detail: 'FFmpeg at the expected location is not an approved build' }
    }))
    await renderWith(<MediaPanel />)
    await screen.findAllByText('Not set up')
    fireEvent.click(screen.getByRole('button', { name: /Browse/ }))
    await waitFor(() => expect(ipc.called('set_helpers_dir')).toEqual([{ folder: 'D:\\Tools\\ffmpeg' }]))
    expect(await screen.findByText('Found, but not a build VoltGet accepts')).toBeTruthy()
    expect(screen.getByText(/not an approved build/)).toBeTruthy()
    expect((screen.getByLabelText('Helpers folder') as HTMLInputElement).value).toBe('D:\\Tools\\ffmpeg')
  })

  it('ready shows the version; Check again and Stop using ask the Core', async () => {
    const ready: MediaHelpers = { ...base, folder: 'D:\\Tools', ffmpeg: { status: 'ready', version: '9.0.1-essentials_build-www.gyan.dev', detail: null } }
    ipc.handlers.set('media_helpers', () => ready)
    ipc.handlers.set('refresh_media_helpers', () => ready)
    ipc.handlers.set('set_helpers_dir', () => base)
    await renderWith(<MediaPanel />)
    expect(await screen.findByText('Ready — 9.0.1-essentials_build-www.gyan.dev')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Check again' }))
    await waitFor(() => expect(ipc.called('refresh_media_helpers')).toHaveLength(1))
    fireEvent.click(screen.getByRole('button', { name: 'Stop using this folder' }))
    await waitFor(() => expect(ipc.called('set_helpers_dir')).toEqual([{ folder: null }]))
  })

  it('the site reader: the installed build, a signed update the Core installs, and going back', async () => {
    let reader: SiteReaderStatus = { installed: '2026.08.19', active: null, previous: null, can_update: true }
    ipc.handlers.set('media_helpers', () => base)
    ipc.handlers.set('site_reader_status', () => reader)
    ipc.handlers.set('site_reader_update', () => {
      reader = { ...reader, active: '2026.10.02', previous: '2026.08.19' }
      return { result: 'installed', version: '2026.10.02' }
    })
    ipc.handlers.set('site_reader_roll_back', () => (reader = { ...reader, active: null, previous: null }))
    await renderWith(<MediaPanel />)
    expect(await screen.findByText('In use: 2026.08.19 (installed with VoltGet)')).toBeTruthy()
    const back = screen.getByRole('button', { name: 'Go back to the previous version' }) as HTMLButtonElement
    expect(back.disabled).toBe(true)
    fireEvent.click(screen.getByRole('button', { name: 'Check for an update' }))
    expect(await screen.findByText('In use: 2026.10.02 (an update)')).toBeTruthy()
    expect(screen.getByText('Version 2026.10.02 is installed and in use.')).toBeTruthy()
    await waitFor(() => expect(back.disabled).toBe(false))
    fireEvent.click(back)
    expect(await screen.findByText('In use: 2026.08.19 (installed with VoltGet)')).toBeTruthy()
    expect(ipc.called('site_reader_roll_back')).toHaveLength(1)
  })

  it('a build without an update channel says so and cannot check', async () => {
    ipc.handlers.set('media_helpers', () => base)
    ipc.handlers.set('site_reader_status', () => ({ installed: '2026.08.19', active: null, previous: null, can_update: false }))
    await renderWith(<MediaPanel />)
    expect(await screen.findByText('This build of VoltGet cannot check for updates.')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Check for an update' }) as HTMLButtonElement).disabled).toBe(true)
  })
})
