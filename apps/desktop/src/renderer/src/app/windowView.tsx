// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The window's view.
 *
 * A window is one kind for life but one: Add Download, which becomes its
 * download's Progress window after Download Now (the Unified Smart Download
 * Window, GUI-018) and later its completion window. The new view is switched
 * to in a transition, so the form stays on screen until the Progress view is
 * ready to draw: never an empty frame between them.
 */

import { startTransition, useEffect, useState } from 'react'
import { currentWindow, subscribeWindowKind } from '../tauri/native'
import { useStore } from './context'
import { preloadView, WINDOWS } from './windows'

export function WindowView(): JSX.Element {
  const store = useStore()
  const [kind, setKind] = useState(() => currentWindow().kind)
  useEffect(
    () =>
      subscribeWindowKind(() => {
        const next = currentWindow().kind
        // Transfer numbers, for a view that shows them.
        if (WINDOWS[next].progress) void store?.enableProgress().catch(() => undefined)
        void preloadView(next)
        startTransition(() => setKind(next))
      }),
    [store]
  )
  const View = WINDOWS[kind].view
  return <View />
}
