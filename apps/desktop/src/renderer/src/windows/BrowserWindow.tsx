// SPDX-License-Identifier: AGPL-3.0-only
import { useEffect, useState } from 'react'
import { useI18n } from '../i18n'
import { closeThisWindow, currentWindow, onWindowArgs } from '../tauri/native'
import type { TargetBrowser } from '../tauri/browser'
import { Frame } from './Frame'
import { BrowserIntegrationPanel } from './OptionsPanels'

const TARGETS: readonly string[] = ['chrome', 'edge', 'brave', 'firefox', 'opera', 'vivaldi']

/** `{ connect: 'chrome' }` from the first-launch card, checked. */
function connectArg(args: unknown): TargetBrowser | null {
  const b = (args as { connect?: unknown } | null)?.connect
  return typeof b === 'string' && TARGETS.includes(b) ? (b as TargetBrowser) : null
}

/** Browser Integration as its own window (Tools menu, tray, status bar, the first-launch card). */
export function BrowserWindow(): JSX.Element {
  const { t } = useI18n()
  const [connect, setConnect] = useState<TargetBrowser | null>(() => connectArg(currentWindow().args))
  // Already open: the card's Connect arrives as new arguments.
  useEffect(() => {
    let off: (() => void) | undefined
    let live = true
    void onWindowArgs((a) => setConnect(connectArg(a))).then((u) => (live ? (off = u) : u()))
    return () => {
      live = false
      off?.()
    }
  }, [])
  return (
    <Frame kind="browser" className="browser" buttons={<><span className="spacer" /><button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button></>}>
      <BrowserIntegrationPanel autoConnect={connect} />
    </Frame>
  )
}
