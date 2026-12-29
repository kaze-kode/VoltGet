// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Functional Parity Audit: Options, the Queue Manager and the Scheduler reach
 * the Core with the right command and payload. These surfaces had no UI-level
 * tests; the Core behind them is tested in Rust, so these check the path in
 * between — the control, the command, the arguments.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { ConnectionsPanel, DownloadsPanel, NetworksPanel, ProxyPanel, parseServerLimits } from '../windows/OptionsPanels'
import { QueuesWindow } from '../windows/QueuesWindow'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { EMPTY_VIEW } from '../tauri/store'
import { MB } from '../model/downloads'

const settings = (extra: Partial<typeof EMPTY_VIEW.settings>) => ({ ...EMPTY_VIEW.settings, ...extra })
const savedProxy = { kind: 'http' as const, host: 'proxy.lan', port: 3128, username: 'me', has_password: true }

describe('Options › Proxy', () => {
  it('Save without typing a password keeps the saved one (sends none)', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Port'), { target: { value: '8080' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toHaveLength(1))
    expect(ipc.called('set_proxy')[0]).toEqual({ proxy: { kind: 'http', host: 'proxy.lan', port: 8080, username: 'me', password: null, windows_sign_in: false, plain_http_via_get: false } })
  })

  it('Remove Saved Password clears it for the same account, and only then is offered', async () => {
    const r = await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.click(screen.getByRole('button', { name: 'Remove Saved Password' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toHaveLength(1))
    // The saved account unchanged, with an empty password: the Core clears it.
    expect(ipc.called('set_proxy')[0]).toEqual({ proxy: { kind: 'http', host: 'proxy.lan', port: 3128, username: 'me', password: '', windows_sign_in: false, plain_http_via_get: false } })
    expect(await screen.findByText('Saved password removed')).toBeTruthy()
    r.unmount()

    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: { ...savedProxy, has_password: false } }) }) })
    expect(screen.queryByRole('button', { name: 'Remove Saved Password' })).toBeNull()
  })

  it('No proxy turns it off', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.click(screen.getByLabelText('No proxy (direct connection)'))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toEqual([{ proxy: null }]))
  })

  it('No proxy says the bypass list is kept, not removed, and shows it (GUI-078)', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: { ...savedProxy, bypass: ['*.intranet.example', '<local>'] } }) }) })
    fireEvent.click(screen.getByLabelText('No proxy (direct connection)'))
    expect(screen.getByText(/list is kept, unused, and comes back when you use a proxy again/)).toBeTruthy()
    expect(screen.getByText('*.intranet.example')).toBeTruthy()
    expect(screen.queryByText(/removes the/)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toEqual([{ proxy: null }]))
    // Nothing is sent to delete the list: the Core keeps it.
    expect(ipc.called('set_proxy_bypass')).toEqual([])
  })

  it('with no proxy, the kept list is shown and a proxy chosen again starts from it (GUI-078)', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: null, proxy_bypass_kept: ['*.intranet.example', '10.0.0.0/8'] }) }) })
    expect((screen.getByLabelText('No proxy (direct connection)') as HTMLInputElement).checked).toBe(true)
    expect(screen.getByText('10.0.0.0/8')).toBeTruthy()
    fireEvent.click(screen.getByLabelText('Use a proxy'))
    expect((screen.getByLabelText('Connect directly to') as HTMLTextAreaElement).value).toBe('*.intranet.example\n10.0.0.0/8')
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: 'proxy.lan' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toHaveLength(1))
    // The Core gives the kept list back to the proxy: it is not sent again.
    expect(ipc.called('set_proxy_bypass')).toEqual([])
  })

  it('Use Windows proxy settings saves the system kind and a changed bypass list', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.click(screen.getByLabelText('Use Windows proxy settings'))
    expect(screen.queryByLabelText('Host')).toBeNull()
    fireEvent.change(screen.getByLabelText('Connect directly to'), { target: { value: '*.intranet.example\n\n<local>; 10.0.0.0/8' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy_bypass')).toHaveLength(1))
    expect(ipc.called('set_proxy')[0]).toEqual({ proxy: { kind: 'system', host: '', port: 0, username: null, password: null } })
    expect(ipc.called('set_proxy_bypass')[0]).toEqual({ entries: ['*.intranet.example', '<local>', '10.0.0.0/8'] })
  })

  it('an unchanged bypass list is not sent again, and SOCKS4 never sends a password', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: { ...savedProxy, bypass: ['<local>'] } }) }) })
    fireEvent.change(screen.getByLabelText('Type'), { target: { value: 'socks4' } })
    expect(screen.queryByLabelText('Password')).toBeNull()
    expect(screen.getByText('SOCKS4 sends only a user name, never a password.')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toHaveLength(1))
    expect(ipc.called('set_proxy')[0]).toEqual({ proxy: { kind: 'socks4', host: 'proxy.lan', port: 3128, username: 'me', password: null } })
    expect(ipc.called('set_proxy_bypass')).toEqual([])
  })

  it('Import from Windows fills the form and saves nothing', async () => {
    ipc.handlers.set('windows_proxy', () => ({ auto_detect: false, auto_config_url: null, kind: 'http', host: 'corp-proxy', port: 8080, bypass: ['<local>'] }))
    await renderWith(<ProxyPanel />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Import from Windows' }))
    expect(await screen.findByDisplayValue('corp-proxy')).toBeTruthy()
    expect((screen.getByLabelText('Port') as HTMLInputElement).value).toBe('8080')
    expect((screen.getByLabelText('Connect directly to') as HTMLTextAreaElement).value).toBe('<local>')
    expect(ipc.called('set_proxy')).toEqual([])

    // Automatic configuration selects "follow Windows".
    ipc.handlers.set('windows_proxy', () => ({ auto_detect: true, auto_config_url: null, kind: null, host: null, port: null, bypass: [] }))
    fireEvent.click(screen.getByRole('button', { name: 'Import from Windows' }))
    await waitFor(() => expect((screen.getByLabelText('Use Windows proxy settings') as HTMLInputElement).checked).toBe(true))
  })

  it('Test Connection reports the route and the failure reason', async () => {
    ipc.handlers.set('test_proxy_draft', () => ({ ok: true, via: 'proxy.lan:3128', millis: 42, message: null }))
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }))
    expect(await screen.findByText('Connected through proxy.lan:3128 in 42 ms')).toBeTruthy()
    // The saved proxy, unchanged in the form: the saved password is kept (none sent).
    expect(ipc.called('test_proxy_draft')[0]).toEqual({
      draft: { kind: 'http', host: 'proxy.lan', port: 3128, username: 'me', password: null, windows_sign_in: false, plain_http_via_get: false },
      bypass: [],
      target: null
    })
    ipc.handlers.set('test_proxy_draft', () => ({ ok: false, via: 'proxy.lan:3128', millis: 5, message: 'the proxy refused the connection' }))
    fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }))
    expect(await screen.findByText('Could not connect: the proxy refused the connection')).toBeTruthy()
    expect(ipc.called('test_proxy')).toEqual([])
  })
})

describe('Options › Connections › Learned starting points', () => {
  it('shows a count, never sites, and Forget clears it', async () => {
    let remembered = 3
    ipc.handlers.set('volt_boost_memory', () => ({ remembered }))
    ipc.handlers.set('forget_volt_boost_memory', () => {
      remembered = 0
      return null
    })
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    expect(await screen.findByText('Remembered starting points: 3')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Forget' }))
    await waitFor(() => expect(ipc.called('forget_volt_boost_memory')).toHaveLength(1))
    expect(await screen.findByText('Remembered starting points: 0')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Forget' }) as HTMLButtonElement).disabled).toBe(true)
  })
})

describe('Options › Connections and Downloads', () => {
  it('a site connection limit is read line by line and saved together (IDM-REA feature 5)', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    const box = screen.getByLabelText('Connection limits for particular sites')
    fireEvent.change(box, { target: { value: ['example.com 2', ' *.cdn.example = 4 ', '', '[2001:db8::1] 1'].join('\n') } })
    fireEvent.click(screen.getByRole('button', { name: 'Save limits' }))
    await waitFor(() =>
      expect(ipc.called('set_server_limits')).toEqual([
        {
          limits: [
            { site: 'example.com', max_connections: 2 },
            { site: '*.cdn.example', max_connections: 4 },
            { site: '[2001:db8::1]', max_connections: 1 }
          ]
        }
      ])
    )
  })

  it('a line without a number goes to the Core with none, for it to say what is wrong', () => {
    expect(parseServerLimits('example.com')).toEqual([{ site: 'example.com', max_connections: 0 }])
    expect(parseServerLimits('  ')).toEqual([])
    expect(parseServerLimits('host.example 12' + String.fromCharCode(13))).toEqual([{ site: 'host.example', max_connections: 12 }])
  })

  it('the bandwidth, connection and metered controls send their Core commands', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Download speed limit'), { target: { value: String(5 * MB) } })
    await waitFor(() => expect(ipc.called('set_global_limit')).toEqual([{ bytesPerSec: 5 * MB }]))
    fireEvent.change(screen.getByLabelText('Download speed limit'), { target: { value: 'unlimited' } })
    await waitFor(() => expect(ipc.called('set_global_limit')[1]).toEqual({ bytesPerSec: null }))
    fireEvent.change(screen.getByLabelText('Maximum connections per download'), { target: { value: '8' } })
    await waitFor(() => expect(ipc.called('set_connection_ceiling')).toEqual([{ ceiling: 8 }]))
    // Metered networks are on the Networks page now (audit §19.3).
    await renderWith(<NetworksPanel />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Metered networks'), { target: { value: 'never' } })
    await waitFor(() => expect(ipc.called('set_metered_networks')).toEqual([{ policy: 'never' }]))
  })

  it('HTTP/3 is off until turned on, and the toggle sends its Core command', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    const box = screen.getByLabelText('Use HTTP/3 when a server offers it') as HTMLInputElement
    expect(box.checked).toBe(false)
    fireEvent.click(box)
    await waitFor(() => expect(ipc.called('set_http3')).toEqual([{ on: true }]))
  })

  it('the download folder is committed on leaving the field, and Simultaneous downloads sets the main queue', async () => {
    await renderWith(<DownloadsPanel />, { view: view([]) })
    const folder = screen.getByLabelText('Download folder')
    fireEvent.change(folder, { target: { value: 'D:\\Downloads ' } })
    fireEvent.blur(folder)
    await waitFor(() => expect(ipc.called('set_download_dir')).toEqual([{ dir: 'D:\\Downloads' }]))
    // Both "at once" numbers live together on Speed & Connections (GUI-083).
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Simultaneous downloads'), { target: { value: '5' } })
    await waitFor(() => expect(ipc.called('set_queue_max_active')).toEqual([{ id: 1, maxActive: 5 }]))
  })
})

describe('Queue Manager', () => {
  it('creates a queue from its name, and sets a queue’s speed limit and concurrency', async () => {
    ipc.handlers.set('create_queue', () => 2)
    await renderWith(<QueuesWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: /New Queue/ }))
    const name = screen.getByLabelText('Queue name')
    fireEvent.change(name, { target: { value: 'Night' } })
    fireEvent.keyDown(name, { key: 'Enter' })
    // The Core's own default for a new queue, not one the window invents.
    await waitFor(() => expect(ipc.called('create_queue')).toEqual([{ name: 'Night', maxActive: 4 }]))

    fireEvent.change(screen.getByLabelText('Queue speed limit'), { target: { value: String(2 * MB) } })
    await waitFor(() => expect(ipc.called('set_queue_limit')).toEqual([{ id: 1, bytesPerSec: 2 * MB }]))
    fireEvent.change(screen.getByLabelText('Simultaneous downloads'), { target: { value: '4' } })
    await waitFor(() => expect(ipc.called('set_queue_max_active')).toEqual([{ id: 1, maxActive: 4 }]))
  })

  it('the main queue cannot be deleted', async () => {
    await renderWith(<QueuesWindow />, { view: view([]) })
    expect(screen.queryByRole('button', { name: /Delete/ })).toBeNull()
  })
})

describe('Scheduler', () => {
  it('a new rule reaches the Core with Monday-first days and minutes since midnight', async () => {
    ipc.handlers.set('add_schedule_rule', () => 1)
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: /Add Schedule/ }))
    const form = screen.getByRole('group', { name: 'Add Schedule' })
    fireEvent.change(within(form).getByLabelText('Time'), { target: { value: '07:30' } })
    fireEvent.click(within(form).getByLabelText('Sun'))
    fireEvent.click(within(form).getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('add_schedule_rule')).toHaveLength(1))
    expect(ipc.called('add_schedule_rule')[0]).toEqual({
      rule: { queue: 1, action: 'start_queue', days: [true, true, true, true, true, true, false], minute: 7 * 60 + 30, enabled: true }
    })
  })
})
