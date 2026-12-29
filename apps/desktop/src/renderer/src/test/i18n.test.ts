// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest'
import { format, pluralBranches, variables } from '../i18n/message'
import { effectiveLocale, firstRunLocale, isRtl, matchTag, readPref } from '../i18n/locales'
import { readPrefs } from '../tauri/native'
import { resolveLanguage } from '../app/boot'

describe('messages', () => {
  it('interpolates and formats numbers for the locale', () => {
    expect(format('Hello {name}', { name: 'Ana' }, 'en')).toBe('Hello Ana')
    expect(format('{n} files', { n: 1234 }, 'de')).toBe('1.234 files')
  })

  it('uses the plural rules of the language', () => {
    const en = '{count, plural, one {# download} other {# downloads}}'
    expect(format(en, { count: 1 }, 'en')).toBe('1 download')
    expect(format(en, { count: 2 }, 'en')).toBe('2 downloads')
    const ru = '{count, plural, one {# файл} few {# файла} many {# файлов} other {# файла}}'
    expect(format(ru, { count: 1 }, 'ru')).toBe('1 файл')
    expect(format(ru, { count: 3 }, 'ru')).toBe('3 файла')
    expect(format(ru, { count: 5 }, 'ru')).toBe('5 файлов')
    const pl = '{count, plural, one {# plik} few {# pliki} many {# plików} other {# pliku}}'
    expect(format(pl, { count: 22 }, 'pl')).toBe('22 pliki')
    expect(format(pl, { count: 25 }, 'pl')).toBe('25 plików')
    const ar = '{count, plural, zero {لا ملفات} one {ملف واحد} two {ملفان} few {# ملفات} many {# ملفًا} other {# ملف}}'
    expect(format(ar, { count: 0 }, 'ar')).toBe('لا ملفات')
    expect(format(ar, { count: 2 }, 'ar')).toBe('ملفان')
    expect(format('{count, plural, =0 {none} other {#}}', { count: 0 }, 'en')).toBe('none')
  })

  it('select and nesting', () => {
    const m = '{kind, select, http {HTTP proxy} other {{count, plural, one {# proxy} other {# proxies}}}}'
    expect(format(m, { kind: 'http' }, 'en')).toBe('HTTP proxy')
    expect(format(m, { kind: 'x', count: 2 }, 'en')).toBe('2 proxies')
  })

  it('reports variables and plural branches for validation', () => {
    expect([...variables('{a} and {count, plural, one {# {b}} other {#}}')].sort()).toEqual(['a', 'b', 'count'])
    expect(pluralBranches('{count, plural, one {x} other {y}}')).toEqual([{ name: 'count', keys: ['one', 'other'] }])
  })

  it('rejects broken syntax', () => {
    expect(() => format('{count, plural, one {x}}', {}, 'en')).toThrow()
    expect(() => format('unbalanced }', {}, 'en')).toThrow()
    expect(() => format('{bad name}', {}, 'en')).toThrow()
  })
})

describe('locale detection', () => {
  it('maps Windows languages to the closest VoltGet locale', () => {
    expect(matchTag('ar-EG')).toBe('ar-EG')
    for (const t of ['ar-SA', 'ar-AE', 'ar-MA', 'ar']) expect(matchTag(t)).toBe('ar')
    expect(matchTag('es-MX')).toBe('es')
    expect(matchTag('pt-BR')).toBe('pt-BR')
    expect(matchTag('pt-PT')).toBe('pt-BR')
    expect(matchTag('zh-SG')).toBe('zh-CN')
    expect(matchTag('zh-HK')).toBe('zh-TW')
    expect(matchTag('zh-Hant-HK')).toBe('zh-TW')
    expect(matchTag('zh-Hans')).toBe('zh-CN')
    expect(matchTag('de_AT')).toBe('de')
    expect(matchTag('he-IL')).toBeNull()
    expect(matchTag('sv-SE')).toBeNull()
  })

  it('RTL is Arabic (both variants) and Persian', () => {
    expect(isRtl('ar')).toBe(true)
    expect(isRtl('ar-EG')).toBe(true)
    expect(isRtl('fa')).toBe(true)
    expect(isRtl('de')).toBe(false)
  })

  it('first launch: installer choice, Windows, English — in that order', () => {
    // Generic Arabic installer on Egyptian Windows: the Egyptian app.
    expect(firstRunLocale(['ar-EG'], 'ar-SA')).toEqual({ locale: 'ar-EG', explicit: false })
    // English installer because Polish was not on offer: Polish app.
    expect(firstRunLocale(['pl-PL'], 'en-US')).toEqual({ locale: 'pl', explicit: false })
    // No Persian installer: English there is the fallback too.
    expect(firstRunLocale(['fa-IR'], 'en-US')).toEqual({ locale: 'fa', explicit: false })
    // A different language picked in the installer's selector wins.
    expect(firstRunLocale(['de-DE'], 'fr-FR')).toEqual({ locale: 'fr', explicit: true })
    // English picked although German was offered: that was a choice.
    expect(firstRunLocale(['de-DE'], 'en-US')).toEqual({ locale: 'en', explicit: true })
    expect(firstRunLocale(['sv-SE'], null)).toEqual({ locale: 'en', explicit: false })
    expect(firstRunLocale(['sv-SE', 'ja-JP'], null)).toEqual({ locale: 'ja', explicit: false })
  })

  it('an explicit choice beats Windows; "system" follows it', () => {
    expect(effectiveLocale('ko', ['ar-EG'])).toBe('ko')
    expect(effectiveLocale('system', ['ar-EG'])).toBe('ar-EG')
    expect(effectiveLocale(undefined, [])).toBe('en')
    expect(readPref('fr')).toBe('fr')
    expect(readPref('klingon')).toBeUndefined()
  })

  it('an upgrade never resets a stored language, and a first launch stores its choice', async () => {
    const none = async (): Promise<string | null> => null
    expect(await resolveLanguage('de', ['ar-EG'], none)).toEqual({ pref: 'de', persist: null })
    expect(await resolveLanguage(undefined, ['ar-EG'], none)).toEqual({ pref: 'system', persist: 'system' })
    expect(await resolveLanguage(undefined, ['de-DE'], async () => 'fr-FR')).toEqual({ pref: 'fr', persist: 'fr' })
  })

  it('stored preferences from earlier builds are repaired', () => {
    expect(readPrefs({ theme: 'green' }).theme).toBe('dark')
    expect(readPrefs({ theme: 'purple', density: 'huge' })).toMatchObject({ theme: 'system', density: 'normal' })
    expect(readPrefs({ sidebarCollapsed: true, closeAction: 'exit' })).toMatchObject({ sidebarCollapsed: true, closeAction: 'exit' })
  })
})
