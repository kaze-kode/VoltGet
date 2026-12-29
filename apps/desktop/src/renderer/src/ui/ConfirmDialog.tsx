// SPDX-License-Identifier: AGPL-3.0-only
import { createContext, useEffect, useId, useCallback, useContext, useMemo, useRef, useState, type ReactNode } from 'react'
import { currentWindow, mainPrompt } from '../tauri/native'
import { AlertTriangle, Info, Trash2 } from 'lucide-react'
import { useFocusTrap } from './focusTrap'

export interface ConfirmButton {
  label: string
  kind?: 'primary' | 'danger' | 'secondary' | 'ghost'
}
export interface ConfirmOptions {
  title: string
  body?: string
  /** monospace line under the body, e.g. a file name */
  detail?: string
  tone?: 'info' | 'warn' | 'danger'
  buttons: ConfirmButton[]
  /** index returned when Esc / backdrop closes it */
  cancelIndex?: number
}

type Ask = (o: ConfirmOptions) => Promise<number>
const Ctx = createContext<Ask>(() => Promise.resolve(-1))
export const useConfirm = (): Ask => useContext(Ctx)

interface Pending {
  id: number
  o: ConfirmOptions
  resolve: (i: number) => void
}

/**
 * In-app replacement for the native message box: same card, buttons and motion as every other
 * dialog in VoltGet. Resolves with the index of the pressed button.
 *
 * Questions queue: one asked while another is open (the tray's Exit during a
 * Remove prompt, say) waits its turn and is shown when the first is answered.
 * Every promise settles; none is dropped because another question came along.
 */
export function ConfirmProvider({ children }: { children: ReactNode }): JSX.Element {
  const [queue, setQueue] = useState<Pending[]>([])
  const next = useRef(0)
  const ask = useCallback<Ask>((o) => {
    return new Promise<number>((resolve) => {
      const id = ++next.current
      setQueue((q) => [...q, { id, o, resolve }])
    })
  }, [])
  const head = queue[0]
  // In the main window, a question comes in front of the tool windows it
  // owns, which would otherwise cover it, and of the tray if it was hidden
  // there (GUI-064, GUI-052).
  const asking = !!head
  useEffect(() => {
    if (currentWindow().kind !== 'main') return
    void mainPrompt(asking).catch(() => undefined)
  }, [asking])
  const close = useCallback(
    (i: number) => {
      head?.resolve(i)
      setQueue((q) => q.slice(1))
    },
    [head]
  )
  const value = useMemo(() => ask, [ask])
  return (
    <Ctx.Provider value={value}>
      {children}
      {head && <ConfirmDialog key={head.id} o={head.o} onClose={close} />}
    </Ctx.Provider>
  )
}

function ConfirmDialog({ o, onClose }: { o: ConfirmOptions; onClose: (i: number) => void }): JSX.Element {
  const cancel = o.cancelIndex ?? o.buttons.length - 1
  const box = useRef<HTMLDivElement>(null)
  // The choice that changes nothing gets focus, so Enter is never destructive.
  const first = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, first)
  const Icon = o.tone === 'danger' ? Trash2 : o.tone === 'warn' ? AlertTriangle : Info
  // A screen reader announces the question and what it means, not "dialog".
  const titleId = useId()
  const bodyId = useId()
  return (
    <div className="backdrop" onClick={() => onClose(cancel)}>
      <div
        ref={box}
        className={'dialog confirm ' + (o.tone || 'info')}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={o.body ? bodyId : undefined}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key !== 'Escape') return
          // Its own Escape: nothing behind the dialog also answers it.
          e.stopPropagation()
          onClose(cancel)
        }}
      >
        <div className="c-head">
          <span className="c-icon" aria-hidden="true"><Icon size={18} /></span>
          <h2 id={titleId}>{o.title}</h2>
        </div>
        {o.body && <p className="c-body" id={bodyId}>{o.body}</p>}
        {o.detail && <div className="c-detail ltr">{o.detail}</div>}
        <div className="actions">
          {o.buttons.map((b, i) => (
            <button
              key={i}
              ref={i === cancel ? first : undefined}
              className={'btn ' + (b.kind === 'primary' ? 'btn-primary' : b.kind === 'danger' ? 'btn-secondary btn-danger' : b.kind === 'ghost' ? 'btn-ghost' : 'btn-secondary')}
              onClick={() => onClose(i)}
            >
              {b.label}
            </button>
          ))}
        </div>
      </div>
    </div>
  )
}
