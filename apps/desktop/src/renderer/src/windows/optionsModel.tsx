// SPDX-License-Identifier: AGPL-3.0-only
/**
 * How the Options window saves (audit §19.3, S-1…S-5): one rule, kept by
 * every page.
 *
 * * A single control (a switch, a choice) applies at once.
 * * A form of several fields (a proxy, a login, a category) keeps what was
 *   typed until its own Save, says so beside that button, and tells the
 *   window it holds a draft — so Escape, Close and a page switch ask first
 *   (GUI-073), and a snapshot arriving from a running download never wipes it
 *   (GUI-074).
 * * A setting stored as one record (scanning, retry, Windows sign-in) is
 *   changed a field at a time on top of the last change asked for, never on
 *   a snapshot that has not caught up yet, so two quick changes both stay
 *   (GUI-076).
 * * A value the Core refuses is said next to its field, tied to it for a
 *   screen reader, and the field shows the stored value again (GUI-080).
 */

import { createContext, useCallback, useContext, useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react'
import { useI18n } from '../i18n'
import { commandError } from '../app/errors'

interface DraftRegistry {
  report: (id: string, dirty: boolean) => void
}

/** Provided by the Options and Scheduler windows: which of their forms hold unsaved input. */
export const DraftContext = createContext<DraftRegistry | null>(null)

/** A window's side of it: the registry to provide, and whether any form holds a draft. */
export function useDraftRegistry(): [DraftRegistry, boolean] {
  const [drafts, setDrafts] = useState<ReadonlySet<string>>(new Set())
  const registry = useMemo(
    () => ({
      report: (id: string, dirty: boolean) =>
        setDrafts((cur) => {
          if (cur.has(id) === dirty) return cur
          const next = new Set(cur)
          if (dirty) next.add(id)
          else next.delete(id)
          return next
        })
    }),
    []
  )
  return [registry, drafts.size > 0]
}

/** Tell the window this form holds input that is not saved yet. */
export function useOptionsDraft(dirty: boolean): void {
  const reg = useContext(DraftContext)
  const id = useId()
  useEffect(() => {
    reg?.report(id, dirty)
  }, [reg, id, dirty])
  useEffect(() => () => reg?.report(id, false), [reg, id])
}

const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b)

/**
 * A form's copy of a saved value. It follows the saved value when that
 * really changes (compared by content, not by the snapshot's new object) and
 * only while the form is untouched; a draft the user is typing survives any
 * number of resyncs. Returns the draft, its setter, whether it differs from
 * the saved value, and a reset to the saved value.
 */
export function useSavedDraft<T>(saved: T): [T, (v: T) => void, boolean, () => void] {
  const key = JSON.stringify(saved)
  const [draft, setDraft] = useState<T>(saved)
  const base = useRef(key)
  const draftKey = JSON.stringify(draft)
  const latest = useRef(saved)
  latest.current = saved
  useEffect(() => {
    if (key === base.current) return
    if (draftKey === base.current) setDraft(latest.current)
    base.current = key
    // Only a change of the saved value moves the draft.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key])
  const reset = useCallback(() => setDraft(latest.current), [])
  return [draft, setDraft, draftKey !== key, reset]
}

/**
 * A setting the Core keeps as one record, changed a field at a time. Each
 * change is merged into the last value asked for and the sends go one after
 * another, so a second change made before the snapshot shows the first does
 * not undo it. A refused change puts the stored value back.
 */
export function useStructSetting<T extends object>(
  saved: T,
  send: (next: T) => Promise<unknown>,
  run: (work: () => Promise<unknown>) => Promise<boolean>
): [T, (change: Partial<T>) => void] {
  const local = useRef<T | null>(null)
  const pending = useRef(0)
  const chain = useRef<Promise<void>>(Promise.resolve())
  const [, force] = useState(0)
  const savedKey = JSON.stringify(saved)
  const latest = useRef(saved)
  latest.current = saved
  useEffect(() => {
    if (local.current && (pending.current === 0 || same(local.current, saved))) {
      local.current = null
      force((n) => n + 1)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [savedKey])
  const update = useCallback(
    (change: Partial<T>) => {
      const next = { ...(local.current ?? latest.current), ...change } as T
      local.current = next
      pending.current += 1
      force((n) => n + 1)
      chain.current = chain.current.then(async () => {
        const ok = await run(() => send(next))
        pending.current -= 1
        if (!ok) {
          local.current = null
          force((n) => n + 1)
        } else if (pending.current === 0 && local.current && same(local.current, latest.current)) {
          local.current = null
          force((n) => n + 1)
        }
      })
    },
    [run, send]
  )
  return [local.current ?? saved, update]
}

/**
 * Run a Core command whose refusal belongs next to a field rather than in a
 * toast: the reason stays on screen until the field changes again.
 */
export function useFieldRun(): { busy: boolean; error: string; run: (work: () => Promise<unknown>) => Promise<boolean>; clear: () => void } {
  const { t } = useI18n()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const run = useCallback(
    async (work: () => Promise<unknown>): Promise<boolean> => {
      setBusy(true)
      setError('')
      try {
        await work()
        return true
      } catch (e) {
        setError(commandError(e, t).text)
        return false
      } finally {
        setBusy(false)
      }
    },
    [t]
  )
  const clear = useCallback(() => setError(''), [])
  return { busy, error, run, clear }
}

/** "Unsaved changes", beside a form's Save button while its draft differs. */
export function DirtyNote({ dirty }: { dirty: boolean }): JSX.Element | null {
  const { t } = useI18n()
  if (!dirty) return null
  return (
    <span className="dirty-note small" role="status">
      {t('options.unsaved')}
    </span>
  )
}

/**
 * Why a Save button is disabled, said under it and tied to it, rather than a
 * grey button that gives no reason (GUI-080).
 */
export function SaveHint({ id, reason }: { id: string; reason: string | null }): JSX.Element | null {
  if (!reason) return null
  return (
    <p id={id} className="field-help save-hint">
      {reason}
    </p>
  )
}

/**
 * Settings shown at a detail level above the one chosen, folded away rather
 * than gone: the page says they are there, and a search opens them.
 */
export function MoreSettings({ shown, children }: { shown: boolean; children: ReactNode }): JSX.Element {
  const { t } = useI18n()
  if (shown) return <>{children}</>
  return (
    <details className="opt-more">
      <summary>{t('options.moreSettings')}</summary>
      <div className="opt-more-body">{children}</div>
    </details>
  )
}
