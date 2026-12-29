// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What every window's components read: the Core view, presentation
 * preferences, and the language — each from one provider, so a change in
 * any window (a language switch in Options, say) reaches all of them.
 */

import { createContext, useCallback, useContext, useEffect, useMemo, useState, useSyncExternalStore, type ReactNode } from 'react'
import { I18nProvider, type I18n } from '../i18n'
import { getPrefs, onPrefsChanged, readPrefs, setPrefs, type UiPrefs } from '../tauri/native'
import { CoreStore, EMPTY_VIEW, type CoreView } from '../tauri/store'
import { applyDensity, applyTheme, localeFor } from './boot'
import { ConfirmProvider } from '../ui/ConfirmDialog'
import { ToastProvider, useToast } from '../ui/Toasts'
import { useI18n } from '../i18n'

const StoreCtx = createContext<CoreStore | null>(null)

/** The Core's view, re-rendering at most once per frame. */
export function useCore(): CoreView {
  const store = useContext(StoreCtx)
  return useSyncExternalStore(store ? store.subscribe : noSubscribe, store ? store.getSnapshot : emptyView)
}

export function useStore(): CoreStore | null {
  return useContext(StoreCtx)
}

const noSubscribe = (): (() => void) => () => undefined
const emptyView = (): CoreView => EMPTY_VIEW

interface PrefsApi {
  prefs: UiPrefs
  setPref: <K extends keyof UiPrefs>(key: K, value: UiPrefs[K]) => void
}

/** The toast for a preference the shell did not save, once per failure. */
function PrefFailure({ count }: { count: number }): null {
  const { t } = useI18n()
  const toast = useToast()
  useEffect(() => {
    if (count > 0) toast(t('prefs.saveFailed'), 'warn')
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [count])
  return null
}

const PrefsCtx = createContext<PrefsApi>({ prefs: {} as UiPrefs, setPref: () => undefined })
export const usePrefs = (): PrefsApi => useContext(PrefsCtx)

export function AppRoot({
  store,
  initialPrefs,
  initialI18n,
  systemTags,
  children
}: {
  store: CoreStore | null
  initialPrefs: UiPrefs
  initialI18n: I18n
  systemTags: string[]
  children: ReactNode
}): JSX.Element {
  const [prefs, setPrefsState] = useState(initialPrefs)
  const [i18n, setI18n] = useState(initialI18n)

  // A preference changed in any window — this one included — arrives here.
  useEffect(() => {
    let off: (() => void) | undefined
    void onPrefsChanged((raw) => {
      const next = readPrefs(raw)
      next.language = next.language ?? prefs.language
      setPrefsState(next)
      applyTheme(next.theme)
      applyDensity(next.density)
      void localeFor(next, systemTags).then((n) => setI18n((cur) => (cur.locale === n.locale ? cur : n)))
    }).then((u) => (off = u))
    return () => off?.()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const [failed, setFailed] = useState(0)
  const setPref = useCallback(<K extends keyof UiPrefs>(key: K, value: UiPrefs[K]) => {
    // Optimistic for this window; the broadcast confirms it everywhere.
    setPrefsState((p) => ({ ...p, [key]: value }))
    if (key === 'theme') applyTheme(value as UiPrefs['theme'])
    if (key === 'density') applyDensity(value as UiPrefs['density'])
    // A write the shell refused is said, and the window shows what is stored
    // again rather than a value that was never saved (GUI-077).
    void setPrefs({ [key]: value } as Partial<UiPrefs>).catch(async () => {
      setFailed((n) => n + 1)
      try {
        const stored = readPrefs(await getPrefs())
        setPrefsState((p) => ({ ...stored, language: stored.language ?? p.language }))
        applyTheme(stored.theme)
        applyDensity(stored.density)
      } catch {
        /* the store is unreachable: keep what is shown */
      }
    })
  }, [])

  const prefsApi = useMemo(() => ({ prefs, setPref }), [prefs, setPref])

  return (
    <StoreCtx.Provider value={store}>
      <PrefsCtx.Provider value={prefsApi}>
        <I18nProvider value={i18n}>
          <ToastProvider>
            <PrefFailure count={failed} />
            <ConfirmProvider>{children}</ConfirmProvider>
          </ToastProvider>
        </I18nProvider>
      </PrefsCtx.Provider>
    </StoreCtx.Provider>
  )
}
