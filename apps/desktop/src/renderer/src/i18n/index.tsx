// SPDX-License-Identifier: AGPL-3.0-only
/**
 * VoltGet localisation.
 *
 * * One JSON file per locale in `locales/`, flat semantic keys
 *   (`menu.file`, `downloads.status.paused`). English is the schema: a key
 *   exists when `en.json` has it, and `npm run check:locales` fails while any
 *   other locale lacks it or uses different variables.
 * * English is bundled; every other locale is its own chunk, loaded before a
 *   window first renders, so 25 languages cost one small file at startup.
 * * Messages use the ICU subset in `message.ts`: `{name}`, plurals, selects.
 * * Serialised Core values (`queue_full`, `single_connection`) are never
 *   translated; they are looked up as keys.
 *
 * In development a missing key renders as `[missing:key]` and warns once, so
 * it cannot hide. A production build falls back to English as a last resort.
 */

import { createContext, useContext, type ReactNode } from 'react'
import en from './locales/en.json'
import { format, type Vars } from './message'
import { DEFAULT_LOCALE, isRtl, type Locale } from './locales'

export type MessageKey = keyof typeof en
export type Messages = Record<MessageKey, string>
export type T = (key: MessageKey, vars?: Vars) => string

export * from './locales'
export type { Vars } from './message'

const loaders = import.meta.glob<{ default: Messages }>(['./locales/*.json', '!./locales/en.json'])

const loaded = new Map<Locale, Messages>([['en', en as Messages]])

/** Load a locale's messages. English never needs loading. */
export async function loadMessages(locale: Locale): Promise<Messages> {
  const hit = loaded.get(locale)
  if (hit) return hit
  const load = loaders[`./locales/${locale}.json`]
  if (!load) return en as Messages
  const m = (await load()).default
  loaded.set(locale, m)
  return m
}

const DEV = import.meta.env.DEV
const warned = new Set<string>()

export function createT(messages: Partial<Messages>, locale: Locale): T {
  return (key, vars) => {
    let src = messages[key]
    let lang: string = locale
    if (src === undefined) {
      if (DEV || import.meta.env.MODE === 'test') {
        if (!warned.has(key)) {
          warned.add(key)
          console.warn(`[i18n] missing "${key}" in ${locale}`)
        }
        return `[missing:${key}]`
      }
      src = (en as Messages)[key]
      lang = DEFAULT_LOCALE
      if (src === undefined) return key
    }
    try {
      return format(src, vars, lang)
    } catch {
      return src
    }
  }
}

export interface I18n {
  t: T
  locale: Locale
  dir: 'ltr' | 'rtl'
}

export function makeI18n(locale: Locale, messages: Partial<Messages>): I18n {
  return { t: createT(messages, locale), locale, dir: isRtl(locale) ? 'rtl' : 'ltr' }
}

const Ctx = createContext<I18n>(makeI18n('en', en as Messages))

export function I18nProvider({ value, children }: { value: I18n; children: ReactNode }): JSX.Element {
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>
}

export const useI18n = (): I18n => useContext(Ctx)
export const useT = (): T => useContext(Ctx).t

/** Apply a locale to the document: language, direction, script font stack. */
export function applyDocumentLocale(locale: Locale): void {
  const el = document.documentElement
  el.lang = locale
  el.dir = isRtl(locale) ? 'rtl' : 'ltr'
}
