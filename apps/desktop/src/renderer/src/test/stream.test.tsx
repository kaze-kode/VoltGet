// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Functional Parity Audit: a stream manifest pasted into Add Download used to
 * be saved as a playlist text file; only the browser extension could start a
 * stream download. Add now sends it as a stream, as the extension does.
 *
 * Audit close-out: Batch does the same, per line. It recognises manifests
 * with the one shared detector and tells the Core which lines they are.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view, showAddDetails } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { BatchWindow } from '../windows/BatchWindow'
import { isStreamManifest } from '../model/transfer'
import { PROPERTY_TABS, type TabProps } from '../windows/PropertiesWindow'
import { useI18n } from '../i18n'
import type { MediaOutput } from '../tauri/contract'

describe('stream manifests', () => {
  it('are recognised by their path or by what the server says they are', () => {
    expect(isStreamManifest('https://cdn.example/v/master.m3u8')).toBe(true)
    expect(isStreamManifest('https://cdn.example/v/master.M3U8?token=abc')).toBe(true)
    expect(isStreamManifest('https://cdn.example/v/manifest.mpd')).toBe(true)
    expect(isStreamManifest('https://cdn.example/play?id=4', 'application/vnd.apple.mpegurl; charset=utf-8')).toBe(true)
    expect(isStreamManifest('https://cdn.example/play?id=4', 'application/dash+xml')).toBe(true)
    // A plain file, a page, or a query that merely mentions one, is not.
    expect(isStreamManifest('https://cdn.example/a.zip', 'application/zip')).toBe(false)
    expect(isStreamManifest('https://video.example/watch?v=1', 'text/html')).toBe(false)
    expect(isStreamManifest('https://cdn.example/get?file=a.m3u8')).toBe(false)
    expect(isStreamManifest('not a url')).toBe(false)
  })

  it('Add Download sends a manifest as a stream, and a plain file as a file', async () => {
    const probe = (name: string, type: string) => ({ final_url: `https://cdn.example/v/${name}`, file_name: name, size: 900, content_type: type, range_capable: false, category: 'other' })
    ipc.handlers.set('create_download', () => 7)
    ipc.handlers.set('probe_url', ({ url }) => (String(url).endsWith('.m3u8') ? probe('master.m3u8', 'application/vnd.apple.mpegurl') : probe('a.zip', 'application/zip')))
    const media = (i: number): unknown => (ipc.called('create_download')[i].request as { media?: unknown }).media

    const r = await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://cdn.example/v/master.m3u8' } })
    expect(await screen.findByText(/This link is a video stream/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(media(0)).toEqual({ kind: 'stream', quality: 'best', container: 'auto' })
    r.unmount()

    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://cdn.example/v/a.zip' } })
    await screen.findByText('900 B', {}, { timeout: 3000 })
    expect(screen.queryByText(/This link is a video stream/)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(2))
    expect(media(1)).toBeNull()
  })
})

describe('the file a stream becomes', () => {
  const probe = { final_url: 'https://cdn.example/v/master.m3u8', file_name: 'master.m3u8', size: 900, content_type: 'application/vnd.apple.mpegurl', range_capable: false, category: 'other' }
  const helpers = (ffmpeg: string) => ({ folder: null, ffmpeg: { status: ffmpeg, version: null, detail: null }, yt_dlp: { status: 'missing', version: null, detail: null }, accepted: [] })
  const open = async (): Promise<HTMLSelectElement> => {
    ipc.handlers.set('create_download', () => 7)
    ipc.handlers.set('probe_url', () => probe)
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://cdn.example/v/master.m3u8' } })
    showAddDetails()
    return (await screen.findByLabelText('File type')) as HTMLSelectElement
  }

  it('is chosen in Add Download and sent with the stream', async () => {
    ipc.handlers.set('media_helpers', () => helpers('ready'))
    const select = await open()
    expect(select.value).toBe('auto')
    await waitFor(() => expect(ipc.called('media_helpers')).toHaveLength(1))
    expect([...select.options].map((o) => [o.value, o.disabled])).toEqual([['auto', false], ['original', false], ['mp4', false], ['mkv', false]])
    fireEvent.change(select, { target: { value: 'mkv' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect((ipc.called('create_download')[0].request as { media?: unknown }).media).toEqual({ kind: 'stream', quality: 'best', container: 'mkv' })
  })

  it('offers MP4 and MKV only when FFmpeg is ready, and says why', async () => {
    ipc.handlers.set('media_helpers', () => helpers('missing'))
    const select = await open()
    await screen.findByText(/MP4 and MKV need FFmpeg/)
    expect([...select.options].filter((o) => o.disabled).map((o) => o.value)).toEqual(['mp4', 'mkv'])
    expect(select.getAttribute('aria-describedby')).toBe('add-container-hint')
  })

  it('is not asked about for a plain file', async () => {
    ipc.handlers.set('probe_url', () => ({ ...probe, final_url: 'https://cdn.example/a.zip', file_name: 'a.zip', content_type: 'application/zip' }))
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://cdn.example/a.zip' } })
    await screen.findByText('900 B', {}, { timeout: 3000 })
    showAddDetails()
    expect(screen.queryByLabelText('File type')).toBeNull()
    expect(ipc.called('media_helpers')).toHaveLength(0)
  })

  it('Properties says how the finished file was made', async () => {
    function SourceTab({ output }: { output: MediaOutput }): JSX.Element {
      const { t } = useI18n()
      const d = item({ id: 4, state: 'completed' })
      const props: TabProps = { d, details: { media_output: output } as TabProps['details'], view: view([d]), samples: [], events: [], t, locale: 'en' }
      return <>{PROPERTY_TABS.find((x) => x.id === 'source')!.render(props)}</>
    }
    const r = await renderWith(<SourceTab output={{ source: 'ts', container: 'mp4', operation: 'remuxed' }} />, { view: view([]) })
    expect(screen.getByText('Media file')).toBeTruthy()
    expect(screen.getByText('MP4, copied from TS without re-encoding')).toBeTruthy()
    r.unmount()
    await renderWith(<SourceTab output={{ source: 'mp4+m4a', container: 'mkv', operation: 'muxed' }} />, { view: view([]) })
    expect(screen.getByText('MKV, video and audio (MP4 + M4A) combined without re-encoding')).toBeTruthy()
  })
})

describe('Batch Download and stream manifests', () => {
  const type = (text: string): void => {
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: text } })
  }
  const sent = (): Record<string, unknown> => (ipc.called('create_batch')[0].request as Record<string, unknown>)

  /** Paste the text, then press Download; the preview is on screen in between. */
  const add = async (text: string, checkPreview: () => void = () => {}): Promise<void> => {
    ipc.handlers.set('create_batch', () => ({ items: [] }))
    await renderWith(<BatchWindow />, { view: view([]) })
    type(text)
    checkPreview()
    fireEvent.click(screen.getByRole('button', { name: /^Download \d+$/ }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
  }

  it('a plain link is a plain download: no line is marked as a stream', async () => {
    await add('https://cdn.example/a.zip\nhttps://cdn.example/b.iso')
    expect(sent()).toMatchObject({ stream_lines: [] })
  })

  it('an .m3u8 line is sent as a stream line', async () => {
    await add('https://cdn.example/v/master.m3u8')
    expect(sent()).toMatchObject({ stream_lines: [1] })
  })

  it('an .mpd line is sent as a stream line', async () => {
    await add('https://cdn.example/v/manifest.mpd?token=abc')
    expect(sent()).toMatchObject({ stream_lines: [1] })
  })

  it('mixed input marks only the manifest lines, by their own line numbers', async () => {
    // Line 2 is blank and line 5 repeats line 3: neither is created, and the
    // numbering still follows the text, as the Core counts it.
    await add(
      ['https://cdn.example/a.zip', '', 'https://cdn.example/v/one.m3u8', 'https://cdn.example/v/two.mpd', 'https://cdn.example/v/one.m3u8', 'not a url'].join('\n'),
      () => {
        expect(screen.getAllByText('Video stream')).toHaveLength(2)
        expect(screen.getByText('Ready')).toBeTruthy()
        expect(screen.getByRole('button', { name: 'Download 3' })).toBeTruthy()
      }
    )
    // What is sent is the chosen links, one per line; the manifests are
    // marked by their lines in that text, and nothing else is.
    const s = sent() as unknown as { text: string; stream_lines: number[] }
    const lines = s.text.split('\n')
    expect(lines).toEqual(['https://cdn.example/a.zip', 'https://cdn.example/v/one.m3u8', 'https://cdn.example/v/two.mpd'])
    expect(s.stream_lines.map((n) => lines[n - 1])).toEqual(['https://cdn.example/v/one.m3u8', 'https://cdn.example/v/two.mpd'])
  })
})

describe('what a stream is, in Add Download (MP3 Phase J)', () => {
  const url = 'https://cdn.example/v/master.m3u8'
  const open = async (answer: unknown) => {
    ipc.handlers.set('probe_url', () => ({ final_url: url, file_name: 'master.m3u8', size: 900, content_type: 'application/vnd.apple.mpegurl', range_capable: false, category: 'other' }))
    ipc.handlers.set('probe_stream', () => answer)
    const r = await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: url } })
    return r
  }

  it('shows whether it is live, its protection, qualities and audio languages, and asks nothing', async () => {
    const r = await open({ format: 'hls_master', presentation: 'vod', protection: 'clear', heights: [1080, 720], audio_languages: ['en', 'de'], downloadable: true })
    expect(await screen.findByText('Complete video · Qualities: 1080p, 720p · Audio: English, German', {}, { timeout: 3000 })).toBeTruthy()
    expect(ipc.called('probe_stream')).toEqual([{ url }])
    // Shown, not chosen: no new control, and the download still takes the best.
    expect(screen.queryByRole('combobox', { name: /quality|audio/i })).toBeNull()
    r.unmount()
  })

  it('says a live stream is live and why a protected one would be refused', async () => {
    const r = await open({
      format: 'dash',
      presentation: 'live',
      protection: 'drm',
      key_systems: ['widevine'],
      downloadable: false,
      refused: { kind: 'unsupported', code: 'media_drm_protected', message: 'This stream is protected (DRM-protected), so only a licensed player can play it', retryable: false }
    })
    expect(await screen.findByText('Live stream · Protected (DRM)', {}, { timeout: 3000 })).toBeTruthy()
    expect(await screen.findByText(/only a licensed player can play it\. VoltGet does not get around that protection/)).toBeTruthy()
    r.unmount()
  })

  it('does not describe a signed link it was not allowed to fetch', async () => {
    const r = await open(null)
    expect(await screen.findByText('Signed link: VoltGet reads it when the download starts', {}, { timeout: 3000 })).toBeTruthy()
    r.unmount()
  })
})
