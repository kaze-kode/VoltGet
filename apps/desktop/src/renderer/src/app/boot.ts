// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What every window does before its first render: read the presentation
 * preferences, settle the language, load its messages, and apply theme and
 * direction to the document.
 *
 * Language on a first launch (no stored choice):
 *
 *   explicit VoltGet choice  >  deliberate installer choice  >  Windows  >  English
 *
 * The result is stored as `system` unless the installer's choice differs
 * from what Windows would give, in which case that choice is stored as the
 * user's. An upgrade never touches a stored choice.
 */

import { applyDocumentLocale, effectiveLocale, firstRunLocale, loadMessages, makeI18n, readPref, type I18n, type LanguagePref } from '../i18n'
import { getPrefs, installerLanguage, readPrefs, refreshNativeTheme, setPrefs, systemLanguages, type Density, type Theme, type UiPrefs } from '../tauri/native'

export interface Booted {
  prefs: UiPrefs
  i18n: I18n
  systemTags: string[]
}

export async function resolveLanguage(stored: unknown, systemTags: string[], installer: () => Promise<string | null>): Promise<{ pref: LanguagePref; persist: LanguagePref | null }> {
  const pref = readPref(stored)
  if (pref) return { pref, persist: null }
  const first = firstRunLocale(systemTags, await installer())
  const chosen: LanguagePref = first.explicit ? first.locale : 'system'
  return { pref: chosen, persist: chosen }
}

export async function boot(): Promise<Booted> {
  const [raw, systemTags] = await Promise.all([getPrefs(), systemLanguages()])
  const tags = systemTags.length ? systemTags : [...navigator.languages]
  const prefs = readPrefs(raw)
  const { pref, persist } = await resolveLanguage(raw.language, tags, installerLanguage)
  prefs.language = pref
  if (persist) void setPrefs({ language: persist }).catch(() => undefined)
  const i18n = await localeFor(prefs, tags)
  applyTheme(prefs.theme)
  applyDensity(prefs.density)
  watchHighContrast()
  return { prefs, i18n, systemTags: tags }
}

let watchingContrast = false

/** High Contrast on or off: the shell re-decides every title bar. */
function watchHighContrast(): void {
  if (watchingContrast || typeof window.matchMedia !== 'function') return
  watchingContrast = true
  window.matchMedia('(forced-colors: active)').addEventListener('change', () => void refreshNativeTheme().catch(() => undefined))
}

export async function localeFor(prefs: UiPrefs, systemTags: readonly string[]): Promise<I18n> {
  const locale = effectiveLocale(prefs.language, systemTags)
  const messages = await loadMessages(locale)
  applyDocumentLocale(locale)
  return makeI18n(locale, messages)
}

let systemTheme: MediaQueryList | null = null
let systemListener: (() => void) | null = null

export function applyTheme(theme: Theme): void {
  const root = document.documentElement
  const apply = (): void => {
    const dark = theme === 'dark' || (theme === 'system' && !!systemTheme?.matches)
    root.dataset.theme = dark ? 'dark' : 'light'
  }
  if (typeof window.matchMedia === 'function') {
    systemTheme ??= window.matchMedia('(prefers-color-scheme: dark)')
    if (systemListener) systemTheme.removeEventListener('change', systemListener)
    systemListener = theme === 'system' ? apply : null
    if (systemListener) systemTheme.addEventListener('change', systemListener)
  }
  apply()
}

export function applyDensity(density: Density): void {
  document.documentElement.dataset.density = density
}
