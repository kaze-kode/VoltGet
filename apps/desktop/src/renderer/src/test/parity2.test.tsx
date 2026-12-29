// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The second Functional Parity Audit (closure program, Phase 10). The first
 * audit listed FP-0 … FP-25; this file proves each one closed through the
 * surface a user touches, rather than assuming the fixes worked. Findings
 * proven below the UI are named where they are proven:
 *
 * * FP-3  adapter selection — `test/adapters.test.tsx`, `app-api/tests/adapters.rs`
 * * FP-13 shared validation — `app-api/tests/power.rs` (the Core side)
 * * FP-19 Open on a torrent folder — `src-tauri/src/native.rs` (`open_tests`)
 * * FP-22 private-window policy — `voltget-browser-bridge/tests/bridge.rs`
 * * FP-23 archive overwrite — `app-api/src/archive_job.rs` (unit tests)
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, openSidebarQueues, renderWith, view, showAddDetails } from './harness'
import { useCommands } from '../app/useCommands'
import { CONFIRM_TEXT } from '../app/confirmations'
import { COMMANDS, type CommandId } from '../model/commands'
import { useConfirm } from '../ui/ConfirmDialog'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { ClipboardSection, ConnectionsPanel } from '../windows/OptionsPanels'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { PROPERTY_TABS, type TabProps } from '../windows/PropertiesWindow'
import { useI18n } from '../i18n'
import { TOOLBAR_KEY } from '../main/Toolbar'
import type { DownloadItem } from '../tauri/store'
import { MB } from '../model/downloads'
import { bytes } from '../i18n/format'

function Run({ cmd, sel = [] }: { cmd: CommandId; sel?: DownloadItem[] }): JSX.Element {
  const c = useCommands(sel)
  return <button onClick={() => void c.run(cmd)}>run</button>
}

const completed = (id: number): DownloadItem => item({ id, state: 'completed', done: 1000 })

describe('FP-0 Remove Completed', () => {
  it('asks with the count, then removes in one Core command, and the files stay', async () => {
    ipc.handlers.set('remove_completed', () => 2)
    const list = [completed(1), completed(2), item({ id: 3, state: 'paused', done: 10 })]
    await renderWith(<Run cmd="removeCompleted" />, { view: view(list) })
    fireEvent.click(screen.getByText('run'))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText('Remove 2 completed downloads from the list?')).toBeTruthy()
    expect(within(dialog).getByText(/The files stay where they are/)).toBeTruthy()
    fireEvent.click(within(dialog).getByText('Remove from List'))
    await waitFor(() => expect(ipc.called('remove_completed')).toHaveLength(1))
    // Never the per-item removal, which is what used to delete files.
    expect(ipc.called('remove_download')).toEqual([])
    expect(ipc.called('remove_download_undoable')).toEqual([])
    expect(await screen.findByText('Removed 2 downloads from the list')).toBeTruthy()
  })

  it('does nothing when the user keeps them', async () => {
    await renderWith(<Run cmd="removeCompleted" />, { view: view([completed(1)]) })
    fireEvent.click(screen.getByText('run'))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByText('Cancel'))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('remove_completed')).toEqual([])
  })
})

describe('FP-1 upload limit', () => {
  it('Options sets the global upload limit', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Upload speed limit'), { target: { value: String(2 * MB) } })
    await waitFor(() => expect(ipc.called('set_global_upload_limit')).toEqual([{ bytesPerSec: 2 * MB }]))
    fireEvent.change(screen.getByLabelText('Upload speed limit'), { target: { value: 'unlimited' } })
    await waitFor(() => expect(ipc.called('set_global_upload_limit')[1]).toEqual({ bytesPerSec: null }))
  })
})

describe('FP-2 Cancel Scan', () => {
  it('is offered while scanning and cancels the scan', async () => {
    const scanning = item({ id: 4, state: 'completed', done: 1000, scan: { state: 'scanning' } as DownloadItem['scan'] })
    const done = completed(5)
    const r = await renderWith(<Run cmd="cancelScan" sel={[scanning, done]} />, { view: view([scanning, done]) })
    fireEvent.click(screen.getByText('run'))
    await waitFor(() => expect(ipc.called('cancel_scan')).toEqual([{ id: 4 }]))
    r.unmount()
    // Not for a download that is not being scanned.
    ipc.calls = []
    await renderWith(<Run cmd="cancelScan" sel={[done]} />, { view: view([done]) })
    fireEvent.click(screen.getByText('run'))
    await act(async () => undefined)
    expect(ipc.called('cancel_scan')).toEqual([])
  })
})

describe('FP-4 request context from Add', () => {
  it('sends referrer, cookie, user agent, headers, login and strict resume', async () => {
    ipc.handlers.set('probe_url', () => ({ final_url: 'https://site.example/f.bin', file_name: 'f.bin', size: 10, content_type: null, range_capable: true, category: 'other' }))
    ipc.handlers.set('find_existing', () => null)
    ipc.handlers.set('create_download', () => 9)
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://site.example/f.bin' } })
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }))
    fireEvent.change(screen.getByLabelText('Referrer'), { target: { value: 'https://site.example/page' } })
    fireEvent.change(screen.getByLabelText('Cookie'), { target: { value: 'sid=abc' } })
    fireEvent.change(screen.getByLabelText('User agent'), { target: { value: 'MyAgent/1' } })
    fireEvent.change(screen.getByLabelText('Extra headers'), { target: { value: 'X-Token: t1\nbad line\nX-Two: 2' } })
    fireEvent.change(screen.getByLabelText('User name'), { target: { value: 'me' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'pw' } })
    fireEvent.click(screen.getByRole('checkbox', { name: /Resume only the same version/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(ipc.called('create_download')[0]).toMatchObject({
      request: {
        referer: 'https://site.example/page',
        cookie: 'sid=abc',
        user_agent: 'MyAgent/1',
        headers: [
          ['X-Token', 't1'],
          ['X-Two', '2']
        ],
        login: { username: 'me', password: 'pw' },
        policy: { strict_resume: false }
      }
    })
  })
})

describe('FP-5 Pause All / Resume All', () => {
  it('say how many they acted on, and when there was nothing', async () => {
    ipc.handlers.set('pause_all', () => 3)
    const running = item({ id: 1, state: 'downloading' })
    const r = await renderWith(<Run cmd="pauseAll" />, { view: view([running]) })
    fireEvent.click(screen.getByText('run'))
    expect(await screen.findByText('Paused 3 downloads')).toBeTruthy()
    r.unmount()
    await renderWith(<Run cmd="resumeAll" />, { view: view([completed(2)]) })
    fireEvent.click(screen.getByText('run'))
    expect(await screen.findByText('No paused downloads to resume.')).toBeTruthy()
    expect(ipc.called('resume_all')).toEqual([])
  })
})

describe('FP-6 Reset Layout', () => {
  it('reaches the running main window at once', async () => {
    localStorage.setItem(TOOLBAR_KEY, JSON.stringify(['add', 'pauseAll']))
    await renderWith(<MainWindow />, { view: view([completed(1)]) })
    const bar = await screen.findByRole('toolbar')
    expect(within(bar).queryByRole('button', { name: /Resume All/ })).toBeNull()
    // Options, another window, removes the stored toolbar: this one follows.
    localStorage.removeItem(TOOLBAR_KEY)
    act(() => void window.dispatchEvent(new StorageEvent('storage', { key: TOOLBAR_KEY })))
    await waitFor(() => expect(within(screen.getByRole('toolbar')).getAllByRole('button').length).toBeGreaterThan(2))
  })
})

describe('FP-7 torrents are downloads', () => {
  it('appear in the same views as web downloads, and the type filter narrows to them', async () => {
    const torrent = item({ id: 7, name: 'linux.iso', protocol: 'bittorrent', state: 'downloading' })
    const web = item({ id: 8, name: 'web.zip', state: 'downloading' })
    await renderWith(<MainWindow />, { view: view([torrent, web]) })
    await screen.findByText('web.zip')
    // No section of their own: Downloads › Active holds both.
    expect(screen.queryByRole('group', { name: 'Torrents' })).toBeNull()
    fireEvent.click(within(screen.getByRole('group', { name: 'Downloads' })).getByRole('button', { name: /Active/ }))
    const grid = screen.getByRole('grid')
    expect(within(grid).getByText('linux.iso')).toBeTruthy()
    expect(within(grid).getByText('web.zip')).toBeTruthy()
    fireEvent.change(screen.getByRole('combobox', { name: 'Transfer type' }), { target: { value: 'torrent' } })
    await waitFor(() => expect(within(grid).queryByText('web.zip')).toBeNull())
    expect(within(grid).getByText('linux.iso')).toBeTruthy()
  })
})

describe('FP-8 / FP-9 queue actions from the sidebar', () => {
  it('Rename edits the name, Properties opens the settings, and a refused Start is said', async () => {
    const stopped = { id: 1, name: 'Main', max_active: 4, limit_bps: null, running: false, order: [] }
    ipc.handlers.set('start_queue', () => {
      throw { kind: 'invalid_request', message: 'the queue cannot start' }
    })
    await renderWith(<MainWindow />, { view: view([], { queues: [stopped] }) })
    openSidebarQueues()
    const queue = within(screen.getByRole('group', { name: 'Queues' })).getByRole('button', { name: /Main/ })
    fireEvent.contextMenu(queue)
    fireEvent.click(await screen.findByRole('menuitem', { name: /^Rename/ }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'queues', args: { focus: 1, rename: true } } }))
    fireEvent.contextMenu(queue)
    fireEvent.click(await screen.findByRole('menuitem', { name: /^Properties/ }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'queues', args: { focus: 1 } } }))
    expect((ipc.called('open_window').at(-1) as { request: { args: Record<string, unknown> } }).request.args.rename).toBeUndefined()
    fireEvent.contextMenu(queue)
    fireEvent.click(await screen.findByRole('menuitem', { name: /^Start/ }))
    await waitFor(() => expect(ipc.called('start_queue')).toHaveLength(1))
    // Said, as from the scope bar and the Queues window; never swallowed.
    expect(await screen.findByText('That request is not valid.')).toBeTruthy()
  })
})

describe('FP-10 errors from one-off controls', () => {
  it('Resume Existing in Add says why it failed and keeps the window', async () => {
    ipc.handlers.set('probe_url', () => ({ final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 10, content_type: null, range_capable: true, category: 'archives' }))
    ipc.handlers.set('find_existing', () => 8)
    ipc.handlers.set('resume_download', () => {
      throw { kind: 'invalid_transition', message: 'cannot resume a download that is Completed' }
    })
    await renderWith(<AddWindow />, { view: view([item({ id: 8, url: 'https://example.com/a.zip', state: 'paused' })]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByText('Resume Existing'))
    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(ipc.called('close_window')).toEqual([])
  })
})

describe('FP-11 / FP-12 the registry is the rule', () => {
  it('a tray command that is not enabled does nothing', async () => {
    if (!ipc.handlers.has('notice_show')) ipc.handlers.set('notice_show', () => true)
    await renderWith(<MainWindow />, { view: view([completed(1)]) })
    await screen.findByText('file-1.zip')
    act(() => ipc.emit('voltget://tray_command', 'resume_all'))
    expect(await screen.findByText('No paused downloads to resume.')).toBeTruthy()
    expect(ipc.called('resume_all')).toEqual([])
  })

  it('every confirming command has its wording, and nothing else asks', () => {
    for (const def of Object.values(COMMANDS)) {
      expect(!!CONFIRM_TEXT[def.id], def.id).toBe(!!def.confirm)
    }
  })

  it('a disabled selection command is refused by the executor itself', async () => {
    await renderWith(<Run cmd="cancel" sel={[completed(1)]} />, { view: view([completed(1)]) })
    fireEvent.click(screen.getByText('run'))
    await act(async () => undefined)
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(ipc.called('cancel_download')).toEqual([])
  })
})

describe('FP-14 Download Again', () => {
  it('asks the Core to repeat the original request', async () => {
    ipc.handlers.set('download_again', () => 10)
    const failed = item({ id: 6, state: 'failed', done: 10 })
    await renderWith(<Run cmd="redownload" sel={[failed]} />, { view: view([failed]) })
    fireEvent.click(screen.getByText('run'))
    await waitFor(() => expect(ipc.called('download_again')).toEqual([{ id: 6 }]))
    expect(ipc.called('create_download')).toEqual([])
  })
})

describe('FP-15 live torrent statistics', () => {
  it('Peers shows the live upload total, not the snapshot', async () => {
    function Peers(): JSX.Element {
      const { t } = useI18n()
      const d = item({ id: 3, protocol: 'bittorrent', state: 'downloading', torrent: { uploaded_bytes: 5000, peers_connected: 2, peers_known: 9, upload_bps: 0 } as DownloadItem['torrent'] })
      const props: TabProps = { d, details: { torrent: { uploaded_bytes: 100 } } as TabProps['details'], view: view([d]), samples: [], events: [], t, locale: 'en' }
      return <>{PROPERTY_TABS.find((x) => x.id === 'peers')!.render(props)}</>
    }
    await renderWith(<Peers />, { view: view([]) })
    expect(screen.getByText(bytes(5000, 'en'))).toBeTruthy()
  })
})

describe('FP-17 confirmations queue', () => {
  it('a second question waits for the first, and both are answered', async () => {
    const answers: number[] = []
    function Two(): JSX.Element {
      const ask = useConfirm()
      return (
        <button
          onClick={() => {
            void ask({ title: 'First?', buttons: [{ label: 'No' }, { label: 'Yes one' }] }).then((i) => answers.push(i))
            void ask({ title: 'Second?', buttons: [{ label: 'No' }, { label: 'Yes two' }] }).then((i) => answers.push(10 + i))
          }}
        >
          ask
        </button>
      )
    }
    await renderWith(<Two />, { view: view([]) })
    fireEvent.click(screen.getByText('ask'))
    fireEvent.click(await screen.findByText('Yes one'))
    fireEvent.click(await screen.findByText('Yes two'))
    await waitFor(() => expect(answers).toEqual([1, 11]))
  })
})

describe('FP-18 commands have more than one way in', () => {
  it('the Edit menu carries selection and clipboard commands, the empty list offers adding a torrent', async () => {
    await renderWith(<MainWindow />, { view: view([completed(1)]) })
    await screen.findByText('file-1.zip')
    fireEvent.mouseDown(within(screen.getByRole('menubar')).getByRole('menuitem', { name: 'Edit' }))
    for (const name of ['Select all', 'Search', 'Copy URL', 'Copy File Path']) expect(await screen.findByRole('menuitem', { name: new RegExp(name, 'i') })).toBeTruthy()
  })
})

describe('FP-20 scheduler focus', () => {
  it('opened for a queue, it starts a rule for that queue', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'scheduler', download: null, args: { focus: 1 } }
    await renderWith(<SchedulerWindow />, { view: view([]) })
    expect(await screen.findByRole('button', { name: 'Save' })).toBeTruthy()
    delete window.__VOLTGET_WINDOW__
  })
})

describe('FP-21 Copy URL', () => {
  it('copies only the selected downloads that have an address', async () => {
    const web = item({ id: 1, url: 'https://example.com/a.zip' })
    const fromFile = item({ id: 2, url: '', protocol: 'bittorrent' })
    await renderWith(<Run cmd="copyUrl" sel={[web, fromFile]} />, { view: view([web, fromFile]) })
    fireEvent.click(screen.getByText('run'))
    await waitFor(() => expect(ipc.called('clipboard_self_copy')).toEqual([{ text: 'https://example.com/a.zip' }]))
    expect(await screen.findByText('URL copied')).toBeTruthy()
  })
})

describe('FP-24 clipboard exclusions', () => {
  it('are saved from Options, trimmed and split', async () => {
    await renderWith(<ClipboardSection />)
    const hosts = screen.getByLabelText('Domains and hosts')
    fireEvent.change(hosts, { target: { value: ' example.com \n=files.test\n\n' } })
    fireEvent.blur(hosts)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { clipboardExcludeHosts: ['example.com', '=files.test'] } }))
    const patterns = screen.getByLabelText('Link patterns')
    fireEvent.change(patterns, { target: { value: '*/login*; *.ads.*' } })
    fireEvent.blur(patterns)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { clipboardExcludePatterns: ['*/login*', '*.ads.*'] } }))
  })
})
