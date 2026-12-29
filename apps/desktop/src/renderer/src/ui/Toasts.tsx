// SPDX-License-Identifier: AGPL-3.0-only
import { AlertTriangle, Check, Info } from 'lucide-react'
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { useI18n } from '../i18n'

export interface ToastAction {
  label: string
  onClick: () => void
}

export interface ToastSpec {
  text: string
  kind?: 'ok' | 'info' | 'warn'
  /** Technical detail, shown as the tooltip. */
  detail?: string
  actions?: ToastAction[]
  /** A toast with the same key replaces the previous one instead of stacking. */
  key?: string
  /** Milliseconds; 0 keeps it until dismissed. */
  duration?: number
  dismissLabel?: string
}

type Push = (text: string, kind?: ToastSpec['kind'], action?: ToastAction, detail?: string) => void
type PushSpec = (spec: ToastSpec) => void

const Ctx = createContext<{ push: Push; show: PushSpec }>({ push: () => undefined, show: () => undefined })

export const useToast = (): Push => useContext(Ctx).push
export const useToastSpec = (): PushSpec => useContext(Ctx).show

interface Live extends ToastSpec {
  id: number
}

/**
 * Small, non-blocking notices in the corner of the window. At most four at a
 * time; keyed toasts replace each other, so ten downloads finishing at once
 * read as one summary, not ten popups.
 */
export function ToastProvider({ children }: { children: ReactNode }): JSX.Element {
  const { t } = useI18n()
  const [items, setItems] = useState<Live[]>([])
  const seq = useRef(0)
  const timers = useRef(new Map<number, number>())
  // Each toast's time on screen, so a pause (pointer or focus on it) can
  // start it again in full when the pointer or focus leaves (GUI-038).
  const durations = useRef(new Map<number, number>())

  // Pending dismissals die with the provider: none may fire on a torn-down tree.
  useEffect(() => {
    const pending = timers.current
    return () => {
      for (const h of pending.values()) window.clearTimeout(h)
      pending.clear()
    }
  }, [])

  const dismiss = useCallback((id: number) => {
    setItems((l) => l.filter((x) => x.id !== id))
    const h = timers.current.get(id)
    if (h) window.clearTimeout(h)
    timers.current.delete(id)
    durations.current.delete(id)
  }, [])

  const pause = useCallback((id: number) => {
    const h = timers.current.get(id)
    if (h) window.clearTimeout(h)
    timers.current.delete(id)
  }, [])

  const arm = useCallback(
    (id: number) => {
      const d = durations.current.get(id) ?? 0
      if (d <= 0 || timers.current.has(id)) return
      timers.current.set(id, window.setTimeout(() => dismiss(id), d))
    },
    [dismiss]
  )

  const show = useCallback<PushSpec>(
    (spec) => {
      const id = ++seq.current
      setItems((l) => {
        const kept = spec.key ? l.filter((x) => x.key !== spec.key) : l
        return [...kept.slice(-3), { ...spec, id }]
      })
      // Something went wrong: long enough to read and act on, not 2.6 s.
      const duration = spec.duration ?? (spec.actions?.length || spec.kind === 'warn' ? 8000 : 2600)
      durations.current.set(id, duration)
      if (duration > 0) timers.current.set(id, window.setTimeout(() => dismiss(id), duration))
    },
    [dismiss]
  )

  const push = useCallback<Push>((text, kind = 'ok', action, detail) => show({ text, kind, detail, actions: action ? [action] : undefined }), [show])

  const value = useMemo(() => ({ push, show }), [push, show])
  return (
    <Ctx.Provider value={value}>
      {children}
      <div className="toasts" aria-live="polite">
        {items.map((it) => (
          <div
            key={it.id}
            className={'toast ' + (it.kind || 'ok')}
            title={it.detail}
            onMouseEnter={() => pause(it.id)}
            onMouseLeave={() => arm(it.id)}
            onFocus={() => pause(it.id)}
            onBlur={() => arm(it.id)}
          >
            <span className="toast-icon" aria-hidden="true">
              {it.kind === 'warn' ? <AlertTriangle size={16} /> : it.kind === 'info' ? <Info size={16} /> : <Check size={16} />}
            </span>
            <span className="toast-text">{it.text}</span>
            {/* The technical reason, reachable by keyboard, not only a tooltip. */}
            {it.kind === 'warn' && it.detail && it.detail !== it.text && (
              <details className="toast-details">
                <summary>{t('toast.details')}</summary>
                <span className="mono small">{it.detail}</span>
              </details>
            )}
            {it.actions?.map((a) => (
              <button
                key={a.label}
                className="btn btn-sm"
                onClick={() => {
                  dismiss(it.id)
                  a.onClick()
                }}
              >
                {a.label}
              </button>
            ))}
            {/* One dismissal affordance, in words: it closes this notice only. */}
            {it.dismissLabel && (
              <button className="btn btn-sm btn-ghost" onClick={() => dismiss(it.id)}>
                {it.dismissLabel}
              </button>
            )}
          </div>
        ))}
      </div>
    </Ctx.Provider>
  )
}
