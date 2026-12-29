// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Translation validation: `npm run check:locales` (also part of `npm test`).
 *
 * English is the schema. Every locale must have exactly its keys, valid
 * message syntax, the same variables, every plural category its language
 * needs, and real translations — a locale that is mostly English is not a
 * supported language.
 */

import { describe, expect, it } from 'vitest'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { parse, pluralBranches, variables } from '../i18n/message'
import { SUPPORTED_LOCALES } from '../i18n/locales'

const DIR = join(__dirname, '..', 'i18n', 'locales')
const load = (l: string): Record<string, string> => JSON.parse(readFileSync(join(DIR, `${l}.json`), 'utf8'))
const en = load('en')
/**
 * `K@linux` is the native Linux app's wording for `K` (its i18n.rs overlay).
 * English has one for each string that speaks of Windows; another language
 * has one only where it is translated, and its plain `K` is used otherwise.
 * So they are optional outside English, and checked wherever they are.
 */
const isLinux = (k: string): boolean => k.endsWith('@linux')
const keys = Object.keys(en)
  .filter((k) => !isLinux(k))
  .sort()

/** Keys whose English text may legitimately stay as it is (names, units, symbols). */
const SAME_AS_ENGLISH_OK = new Set([
  'window.titleFormat',
  'column.connectionsTip.single',
  'about.tagline',
  // Protocol and adapter names, and keyboard key names Windows leaves in English.
  'protocol.http',
  'protocol.https',
  'protocol.bittorrent',
  // A service's own name.
  'options.debrid.realDebrid',
  // Cloud services' own names.
  'cloud.provider.google_drive',
  'cloud.provider.one_drive',
  'cloud.provider.dropbox',
  'cloud.provider.s3',
  'cloud.provider.telegram',
  'cloud.provider.mega',
  // And a tool's.
  'options.archive.engine',
  'netx.kind.ethernet',
  'netx.kind.wifi',
  'netx.kind.vpn',
  'key.ctrl',
  'key.alt',
  'key.shift',
  'key.delete',
  'key.enter',
  'key.space'
])

function duplicateKeys(raw: string): string[] {
  const seen = new Set<string>()
  const dup: string[] = []
  for (const m of raw.matchAll(/^\s*"((?:[^"\\]|\\.)+)"\s*:/gm)) {
    if (seen.has(m[1])) dup.push(m[1])
    seen.add(m[1])
  }
  return dup
}

describe('locale files', () => {
  it('there is exactly one file per supported locale', () => {
    const files = readdirSync(DIR).filter((f) => f.endsWith('.json')).map((f) => f.slice(0, -5)).sort()
    expect(files).toEqual([...SUPPORTED_LOCALES].sort())
  })

  for (const locale of SUPPORTED_LOCALES) {
    describe(locale, () => {
      const raw = readFileSync(join(DIR, `${locale}.json`), 'utf8')
      const messages = JSON.parse(raw) as Record<string, string>
      const categories = new Set(new Intl.PluralRules(locale).resolvedOptions().pluralCategories)

      it('has every key, and no other', () => {
        const have = Object.keys(messages).sort()
        expect(have.filter((k) => !(k in en)), 'unexpected keys').toEqual([])
        expect(keys.filter((k) => !(k in messages)), 'missing keys').toEqual([])
        expect(duplicateKeys(raw), 'duplicate keys').toEqual([])
      })

      it('every message is valid and uses the same variables as English', () => {
        const problems: string[] = []
        for (const k of [...keys, ...Object.keys(messages).filter(isLinux)]) {
          const v = messages[k]
          if (typeof v !== 'string' || !v.trim()) {
            problems.push(`${k}: empty`)
            continue
          }
          try {
            parse(v)
          } catch (e) {
            problems.push(`${k}: ${(e as Error).message}`)
            continue
          }
          const want = [...variables(en[k])].sort().join(',')
          const got = [...variables(v)].sort().join(',')
          if (want !== got) problems.push(`${k}: variables {${got}} ≠ English {${want}}`)
        }
        expect(problems).toEqual([])
      })

      it('every plural has the categories this language needs', () => {
        const problems: string[] = []
        for (const k of [...keys, ...Object.keys(messages).filter(isLinux)]) {
          for (const p of pluralBranches(messages[k])) {
            const named = p.keys.filter((b) => !b.startsWith('='))
            for (const c of categories) if (!named.includes(c)) problems.push(`${k}: "${p.name}" lacks "${c}"`)
            for (const b of named) if (!categories.has(b as Intl.LDMLPluralRule)) problems.push(`${k}: "${p.name}" has "${b}", not a ${locale} category`)
          }
        }
        expect(problems).toEqual([])
      })

      if (locale !== 'en') {
        it('is actually translated', () => {
          const same = keys.filter((k) => messages[k] === en[k] && !SAME_AS_ENGLISH_OK.has(k) && /[a-z]{3}/i.test(en[k]))
          // A handful of loanwords and technical terms may coincide with
          // English ("Proxy", "Status"); a mostly English file may not.
          expect(same.length, `untranslated: ${same.slice(0, 20).join(', ')}`).toBeLessThanOrEqual(Math.ceil(keys.length * 0.04))
        })

        it('keeps the product names', () => {
          for (const k of keys) {
            if (en[k].includes('VoltGet')) expect(messages[k], k).toContain('VoltGet')
            if (en[k].includes('Volt Boost')) expect(messages[k], k).toContain('Volt Boost')
          }
        })
      }
    })
  }
})
