// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Entry point for every VoltGet window.
 *
 * One bundle serves the main window and each tool window; the shell tells a
 * window what it is before the page loads (`window.__VOLTGET_WINDOW__`).
 * Before the first render each window settles its language and theme and
 * connects its own view of the Core — the Core itself exists once, in the
 * shell process.
 */

import React, { Suspense } from 'react'
import { createRoot } from 'react-dom/client'
import '@fontsource-variable/inter'
import './styles/tokens.css'
import './styles/desktop.css'
import { boot } from './app/boot'
import { AppRoot } from './app/context'
import { currentWindow, listenForTarget, spareReady } from './tauri/native'
import { CoreStore } from './tauri/store'
import { preloadView, WINDOWS } from './app/windows'
import { WindowView } from './app/windowView'
import { installBrowserGuard, installImeGuard } from './app/browserGuard'
import { mark } from './app/trace'

mark('script')

/**
 * The UI font, in before the first frame, so the toolbar and the status bar
 * are not first measured in the fallback font and drawn too wide (GUI-020).
 * A local file, fetched while the rest boots; it never holds a window up for
 * more than 250 ms.
 */
function uiFontReady(): Promise<unknown> {
  const load = document.fonts?.load('600 13px "Inter Variable"') ?? Promise.resolve()
  // A test hook for the layout-stability checks (GUI-114), never in a
  // release build: the web font is in, so what is measured now is final.
  if (import.meta.env.DEV) void document.fonts?.ready.then(() => document.documentElement.setAttribute('data-fonts-ready', ''))
  return Promise.race([load, new Promise((r) => setTimeout(r, 250))]).catch(() => undefined)
}

function Failure({ title, message }: { title: string; message: string }): JSX.Element {
  return (
    <div className="failure" role="alert">
      <h1>{title}</h1>
      <pre>{message}</pre>
    </div>
  )
}

class Boundary extends React.Component<{ children: React.ReactNode }, { error: string | null }> {
  state = { error: null as string | null }
  static getDerivedStateFromError(e: unknown): { error: string } {
    return { error: e instanceof Error ? e.message : String(e) }
  }
  render(): React.ReactNode {
    return this.state.error ? <Failure title="VoltGet could not show this window" message={this.state.error} /> : this.props.children
  }
}

async function start(): Promise<void> {
  const root = createRoot(document.getElementById('root')!)
  const { kind, spare } = currentWindow()
  document.documentElement.dataset.window = kind
  try {
    const [booted, store] = await Promise.all([
      boot(),
      (async () => {
        const s = new CoreStore()
        await s.start({ progress: WINDOWS[kind].progress })
        return s
      })(),
      // The window's own code, fetched while the rest boots rather than
      // after the first render asks for it.
      preloadView(kind),
      // A spare hears its download from the moment it is ready to take one.
      listenForTarget(),
      uiFontReady()
    ])
    mark('booted')
    root.render(
      <React.StrictMode>
        <Boundary>
          <AppRoot store={store} initialPrefs={booted.prefs} initialI18n={booted.i18n} systemTags={booted.systemTags}>
            <Suspense fallback={null}>
              <WindowView />
            </Suspense>
          </AppRoot>
        </Boundary>
      </React.StrictMode>
    )
    // Rendered, subscribed, listening: the shell may give it a download.
    if (spare) requestAnimationFrame(() => void spareReady().catch(() => undefined))
  } catch (err) {
    // A window that cannot reach the Core says so rather than showing an
    // empty list that reads as "no downloads".
    root.render(<Failure title="VoltGet could not start its engine" message={err instanceof Error ? err.message : String(err)} />)
  }
}

// Before anything renders: no key or gesture reaches the web view's browser
// behaviour, in any window (see browserGuard).
installBrowserGuard()
installImeGuard()
void start()
