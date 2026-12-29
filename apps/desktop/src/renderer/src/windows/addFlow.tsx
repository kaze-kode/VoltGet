// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What the Add Download window has waiting (GUI-010). The browser can send a
 * second video choice, or a link to review, while one is on screen; each
 * waits its turn rather than replacing — and silently cancelling — the one
 * shown. Finishing the one on screen (Download Now, Later, Cancel, Escape)
 * shows the next; the window closes after the last.
 */

import { createContext, useContext } from 'react'
import { useI18n } from '../i18n'
import { closeThisWindow } from '../tauri/native'

export interface AddFlow {
  /** Done with what is shown: the next one, or close the window. */
  finish: () => Promise<void>
  /** How many more wait after this one. */
  waiting: number
}

export const AddFlowContext = createContext<AddFlow>({ finish: closeThisWindow, waiting: 0 })

export const useAddFlow = (): AddFlow => useContext(AddFlowContext)

/** "More from the browser after this one", while some wait. */
export function WaitingNote(): JSX.Element | null {
  const { t } = useI18n()
  const { waiting } = useAddFlow()
  if (waiting < 1) return null
  return (
    <p className="add-waiting small muted" role="status">
      {t('add.waiting', { count: waiting })}
    </p>
  )
}
