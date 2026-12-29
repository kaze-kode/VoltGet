// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The toolbar's global destinations, in the owner's order: Scheduler ·
 * Queues · Torrent · Cloud · Insights · Network · Browser · Options. Insights and Network open their existing
 * windows (one of each), Cloud opens Options › Cloud; all work with nothing
 * selected, and reach a toolbar a user customised before they existed.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { DEFAULT_TOOLBAR, loadToolbar, TOOLBAR_KEY, TOOLBAR_KEY_V1, TOOLBAR_KEY_V2, TOOLBAR_KEY_V3, TOOLBAR_KEY_V4 } from '../main/Toolbar'

const toolbar = (): HTMLElement => screen.getByRole('toolbar')
const labels = (): string[] => within(toolbar()).getAllByRole('button').map((b) => b.textContent?.trim() ?? '')
const opened = (): unknown[] => ipc.called('open_window').map((c) => (c.request as { kind: string }).kind)

describe('the toolbar’s destinations', () => {
  it('end with Scheduler, Queues, Torrent, Cloud, Insights, Network, Browser, Options', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    expect(labels().slice(-8)).toEqual(['Scheduler', 'Queues', 'Torrent', 'Cloud', 'Insights', 'Network', 'Browser', 'Options'])
    expect(DEFAULT_TOOLBAR.slice(-8)).toEqual(['scheduler', 'queues', 'torrentSettings', 'cloud', 'insights', 'network', 'browser', 'options'])
  })

  it('Cloud opens Options on the Cloud page with nothing selected, and says what it is', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'downloading' })]) })
    const cloud = within(toolbar()).getByRole('button', { name: /^Cloud$/ })
    expect(cloud.getAttribute('aria-disabled')).toBeNull()
    // It opens settings, and says so (GUI-097): sending is the row's Export.
    expect(cloud.title).toBe('Choose the cloud services finished downloads can be sent to')
    // A Lucide glyph, as every other toolbar button has.
    expect(cloud.querySelector('svg')).toBeTruthy()
    fireEvent.click(cloud)
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud' } } }))
  })

  it('Insights and Network open their windows with nothing selected, and say what they are', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'downloading' })]) })
    const insights = within(toolbar()).getByRole('button', { name: /^Insights$/ })
    const network = within(toolbar()).getByRole('button', { name: /^Network$/ })
    expect(insights.getAttribute('aria-disabled')).toBeNull()
    expect(network.getAttribute('aria-disabled')).toBeNull()
    expect(insights.title).toBe('View download activity, performance and recent issues')
    expect(network.title).toBe('View Volt Boost, adapters and Multi-WAN status')
    fireEvent.click(insights)
    await waitFor(() => expect(opened()).toEqual(['insights']))
    // A second click asks for the same one window: the shell focuses it.
    fireEvent.click(insights)
    fireEvent.click(network)
    await waitFor(() => expect(opened()).toEqual(['insights', 'insights', 'network']))
  })

  it('are reached with the arrows and opened with Enter', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    const buttons = within(toolbar()).getAllByRole('button')
    buttons[0].focus()
    fireEvent.keyDown(buttons[0], { key: 'End' })
    fireEvent.keyDown(document.activeElement as Element, { key: 'ArrowLeft' })
    fireEvent.keyDown(document.activeElement as Element, { key: 'ArrowLeft' })
    fireEvent.keyDown(document.activeElement as Element, { key: 'ArrowLeft' })
    expect(document.activeElement?.textContent?.trim()).toBe('Insights')
    // Enter on a native button is a click.
    fireEvent.click(document.activeElement as Element)
    await waitFor(() => expect(opened()).toEqual(['insights']))
  })

  it('are in Arabic, in the same order', async () => {
    await renderWith(<MainWindow />, { view: view([]), locale: 'ar' })
    expect(labels().slice(-4)).toEqual(['الرؤى', 'الشبكة', 'المتصفح', 'الخيارات'])
  })
})

describe('a toolbar saved before Insights and Network existed', () => {
  const store = (v: Record<string, unknown>): Pick<Storage, 'getItem'> => ({ getItem: (k) => (k in v ? JSON.stringify(v[k]) : null) })

  it('keeps its choice and gains the two destinations once, before Options', () => {
    // And Clear Completed and Cloud, which came later still, in their places.
    // And Torrent, just before Cloud.
    expect(loadToolbar(store({ [TOOLBAR_KEY_V1]: ['add', 'pauseAll', 'options'] }))).toEqual(['add', 'pauseAll', 'removeCompleted', 'torrentSettings', 'cloud', 'insights', 'network', 'options'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V1]: ['add', 'queues'] }))).toEqual(['add', 'removeCompleted', 'queues', 'torrentSettings', 'cloud', 'insights', 'network'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V1]: ['network', 'options'] }))).toEqual(['removeCompleted', 'torrentSettings', 'cloud', 'network', 'insights', 'options'])
  })

  it('once saved again, is the user’s: a toolbar without them stays without them', () => {
    expect(loadToolbar(store({ [TOOLBAR_KEY]: ['add', 'options'], [TOOLBAR_KEY_V1]: ['add'] }))).toEqual(['add', 'options'])
    expect(loadToolbar(store({}))).toEqual(DEFAULT_TOOLBAR)
  })
})

describe('a toolbar saved before Cloud existed (v3)', () => {
  const store = (v: Record<string, unknown>): Pick<Storage, 'getItem'> => ({ getItem: (k) => (k in v ? JSON.stringify(v[k]) : null) })
  const V3_DEFAULT = ['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'browser', 'insights', 'network', 'options']

  it('still exactly the old default, takes the new default', () => {
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: V3_DEFAULT }))).toEqual(DEFAULT_TOOLBAR)
  })

  it('customised, keeps its choice and gains Cloud once, right after Queues', () => {
    // (Torrent then joins just before Cloud: see v4 below.)
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: ['add', 'queues', 'options'] }))).toEqual(['add', 'queues', 'torrentSettings', 'cloud', 'options'])
    // After Queues even when Queues is not next to the tool windows.
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: ['scheduler', 'queues', 'pause', 'browser'] }))).toEqual(['scheduler', 'queues', 'torrentSettings', 'cloud', 'pause', 'browser'])
    // Without Queues: before the first tool window, else after Scheduler, else at the end.
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: ['add', 'insights', 'options'] }))).toEqual(['add', 'torrentSettings', 'cloud', 'insights', 'options'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: ['scheduler', 'add'] }))).toEqual(['scheduler', 'torrentSettings', 'cloud', 'add'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: ['add'] }))).toEqual(['add', 'torrentSettings', 'cloud'])
    // Exactly once: never a second Cloud.
    const migrated = loadToolbar(store({ [TOOLBAR_KEY_V3]: ['add', 'cloud', 'queues'] }))
    expect(migrated).toEqual(['add', 'torrentSettings', 'cloud', 'queues'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V3]: V3_DEFAULT })).filter((x) => x === 'cloud')).toHaveLength(1)
  })

  it('an older v2 default goes through to the new default too', () => {
    const v2 = ['add', 'resume', 'pause', 'cancel', 'remove', 'pauseAll', 'scheduler', 'queues', 'browser', 'insights', 'network', 'options']
    expect(loadToolbar(store({ [TOOLBAR_KEY_V2]: v2 }))).toEqual(DEFAULT_TOOLBAR)
  })

  it('once saved as v5, is the user’s: a toolbar without Cloud stays without it', () => {
    expect(loadToolbar(store({ [TOOLBAR_KEY]: ['add', 'queues'], [TOOLBAR_KEY_V3]: V3_DEFAULT }))).toEqual(['add', 'queues'])
  })
})

describe('a toolbar saved before Torrent existed (v4)', () => {
  const store = (v: Record<string, unknown>): Pick<Storage, 'getItem'> => ({ getItem: (k) => (k in v ? JSON.stringify(v[k]) : null) })
  const V4_DEFAULT = ['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'cloud', 'browser', 'insights', 'network', 'options']

  it('still exactly the old default, takes the new one in the owner’s order', () => {
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: V4_DEFAULT }))).toEqual(DEFAULT_TOOLBAR)
    expect(DEFAULT_TOOLBAR).toEqual(['add', 'resume', 'pause', 'pauseAll', 'remove', 'removeCompleted', 'scheduler', 'queues', 'torrentSettings', 'cloud', 'insights', 'network', 'browser', 'options'])
  })

  it('customised, keeps the user’s order and gains Torrent once, just before Cloud', () => {
    // Browser stays where the user put it: only the default is reordered.
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: ['add', 'browser', 'cloud', 'options'] }))).toEqual(['add', 'browser', 'torrentSettings', 'cloud', 'options'])
    // Without Cloud: before the first tool window, else after Queues, else at the end.
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: ['add', 'network'] }))).toEqual(['add', 'torrentSettings', 'network'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: ['queues', 'pause'] }))).toEqual(['queues', 'torrentSettings', 'pause'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: ['add'] }))).toEqual(['add', 'torrentSettings'])
    expect(loadToolbar(store({ [TOOLBAR_KEY_V4]: ['torrentSettings', 'add'] }))).toEqual(['torrentSettings', 'add'])
  })
})
