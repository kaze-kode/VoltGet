// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Which languages VoltGet speaks, how a Windows language maps onto one, and
 * which language a first launch starts in.
 *
 * Adding a locale: add its code here (and to `LANGUAGES` in
 * `src-tauri/src/prefs.rs`), add `locales/<code>.json`, run
 * `npm run check:locales`. See docs/LOCALIZATION.md.
 */

export const SUPPORTED_LOCALES = [
  'en',
  'ar-EG',
  'ar',
  'fr',
  'de',
  'es',
  'pt-BR',
  'it',
  'tr',
  'ru',
  'uk',
  'pl',
  'nl',
  'cs',
  'ro',
  'el',
  'fa',
  'hi',
  'id',
  'vi',
  'th',
  'ja',
  'ko',
  'zh-CN',
  'zh-TW'
] as const

export type Locale = (typeof SUPPORTED_LOCALES)[number]
/** What the user chose: follow Windows, or one language. */
export type LanguagePref = 'system' | Locale

export const DEFAULT_LOCALE: Locale = 'en'

/** Each language in its own script, as the selector shows it. */
export const NATIVE_NAMES: Record<Locale, string> = {
  en: 'English',
  'ar-EG': 'العربية (مصر)',
  ar: 'العربية',
  fr: 'Français',
  de: 'Deutsch',
  es: 'Español',
  'pt-BR': 'Português (Brasil)',
  it: 'Italiano',
  tr: 'Türkçe',
  ru: 'Русский',
  uk: 'Українська',
  pl: 'Polski',
  nl: 'Nederlands',
  cs: 'Čeština',
  ro: 'Română',
  el: 'Ελληνικά',
  fa: 'فارسی',
  hi: 'हिन्दी',
  id: 'Bahasa Indonesia',
  vi: 'Tiếng Việt',
  th: 'ไทย',
  ja: '日本語',
  ko: '한국어',
  'zh-CN': '简体中文',
  'zh-TW': '繁體中文'
}

const RTL: ReadonlySet<string> = new Set(['ar', 'ar-EG', 'fa'])

export const isRtl = (l: Locale): boolean => RTL.has(l)

export const isLocale = (v: unknown): v is Locale => typeof v === 'string' && (SUPPORTED_LOCALES as readonly string[]).includes(v)

/** Chinese spoken where Traditional characters are the norm. */
const TRADITIONAL_REGIONS = new Set(['TW', 'HK', 'MO'])

/**
 * The closest VoltGet locale for one BCP 47 tag, or `null`.
 *
 * `ar-EG` → `ar-EG`; every other Arabic → `ar`. `zh-Hant`, `zh-TW`, `zh-HK`,
 * `zh-MO` → `zh-TW`; other Chinese → `zh-CN`. Any Portuguese → `pt-BR` (the
 * only Portuguese there is). Otherwise the base language.
 */
export function matchTag(tag: string): Locale | null {
  const parts = tag.trim().replace(/_/g, '-').split('-').filter(Boolean)
  if (!parts.length) return null
  const lang = parts[0].toLowerCase()
  const sub = parts.slice(1)
  const region = sub.find((p) => /^[A-Za-z]{2}$|^\d{3}$/.test(p))?.toUpperCase()
  const script = sub.find((p) => /^[A-Za-z]{4}$/.test(p))?.toLowerCase()
  switch (lang) {
    case 'ar':
      return region === 'EG' ? 'ar-EG' : 'ar'
    case 'zh':
      if (script === 'hant') return 'zh-TW'
      if (script === 'hans') return 'zh-CN'
      return region && TRADITIONAL_REGIONS.has(region) ? 'zh-TW' : 'zh-CN'
    case 'pt':
      return 'pt-BR'
    // Old codes some systems still report.
    case 'in':
      return 'id'
    default:
      return isLocale(lang) ? lang : null
  }
}

/** The first of `tags` VoltGet speaks. */
export function matchTags(tags: readonly string[]): Locale | null {
  for (const t of tags) {
    const m = matchTag(t)
    if (m) return m
  }
  return null
}

/**
 * App locales the installer can display (Tauri 2.11's NSIS languages that
 * overlap VoltGet's). Where the installer cannot show Windows' language it
 * falls back to English — and that English is a fallback, not a choice.
 * Persian is not here: NSIS calls it Farsi and Tauri's installer strings
 * call it Persian, so the two cannot be combined without a custom file.
 */
export const INSTALLER_LOCALES: ReadonlySet<Locale> = new Set<Locale>([
  'en', 'ar', 'fr', 'de', 'es', 'pt-BR', 'it', 'tr', 'ru', 'uk', 'nl', 'vi', 'ja', 'ko', 'zh-CN', 'zh-TW'
])

const base = (l: Locale): string => l.split('-')[0]

/**
 * The language a first launch starts in, when the user has never chosen one.
 *
 * 1. The installer's language, when it was a real choice:
 *    - the same language as Windows → Windows' more specific form wins
 *      (generic Arabic installer on `ar-EG` Windows → `ar-EG`);
 *    - English on a Windows language the installer could not offer
 *      (Polish, Hindi…) was the installer's fallback → Windows wins;
 *    - anything else was picked in the installer's selector → it wins.
 * 2. Windows' preferred UI languages.
 * 3. English.
 *
 * `explicit` says whether to store the result as the user's choice (true) or
 * keep following Windows (false).
 */
export function firstRunLocale(systemTags: readonly string[], installerTag: string | null): { locale: Locale; explicit: boolean } {
  const system = matchTags(systemTags)
  const installer = installerTag ? matchTag(installerTag) : null
  if (!installer) return { locale: system ?? DEFAULT_LOCALE, explicit: false }
  if (!system) return { locale: installer, explicit: installer !== DEFAULT_LOCALE }
  if (base(installer) === base(system)) return { locale: system, explicit: false }
  if (installer === 'en' && !INSTALLER_LOCALES.has(system)) return { locale: system, explicit: false }
  return { locale: installer, explicit: true }
}

/** The locale in effect for a stored preference. */
export function effectiveLocale(pref: LanguagePref | undefined, systemTags: readonly string[]): Locale {
  if (pref && pref !== 'system') return pref
  return matchTags(systemTags) ?? DEFAULT_LOCALE
}

/** A stored `language` value from any earlier build. */
export function readPref(v: unknown): LanguagePref | undefined {
  if (v === 'system') return 'system'
  return isLocale(v) ? v : undefined
}
