// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The installer's languages and catalogs, checked without a build.
 *
 *   node apps/installer/qa/i18n-check.mjs
 *
 * * The list is the NSIS installer's, in its order, none dropped
 *   (tauri.conf.json), then Persian (which the native setup adds), with the
 *   Windows ids the NSIS installer recorded (installer_tests.rs; Persian 1065),
 *   VoltGet's own names for them (the renderer's locales.ts) and the engine's
 *   table (engine/src/lang.rs).
 * * Every catalog has exactly the English keys, no empty text, the same
 *   placeholders, no bidi control characters, and nothing left in English
 *   that should not be (a short allow-list of words that are the same).
 * * Every code the Rust side sends has its words: each folder problem, each
 *   warning.
 */

import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const ROOT = resolve(HERE, '..', '..', '..')
const LOC = join(HERE, '..', 'setup', 'ui', 'locales')
const read = (...p) => readFileSync(join(ROOT, ...p), 'utf8')
const problems = []
const fail = (m) => problems.push(m)

const langs = JSON.parse(readFileSync(join(LOC, 'languages.json'), 'utf8'))

// The NSIS installer's list, then Persian.
const ADDED = ['Farsi']
const nsis = [...JSON.parse(read('apps/desktop/src-tauri/tauri.conf.json')).bundle.windows.nsis.languages, ...ADDED]
if (JSON.stringify(langs.map((l) => l.nsis)) !== JSON.stringify(nsis)) fail(`languages.json is not the NSIS list and Persian: ${langs.map((l) => l.nsis)} vs ${nsis}`)
// Its Windows ids, and Persian's (LANG_PERSIAN, Iran: 0x0429).
const ids = { ...Object.fromEntries([...read('apps/desktop/src-tauri/src/installer_tests.rs').matchAll(/\("(\w+)", (\d+)\)/g)].map((m) => [m[1], +m[2]])), Farsi: 1065 }
for (const l of langs) if (ids[l.nsis] !== l.lcid) fail(`${l.tag}: LCID ${l.lcid}, NSIS recorded ${ids[l.nsis]}`)
// VoltGet's own names.
const locales = read('apps/desktop/src/renderer/src/i18n/locales.ts')
const names = Object.fromEntries([...locales.matchAll(/^\s+'?([\w-]+)'?: '([^']+)',?$/gm)].map((m) => [m[1], m[2]]))
for (const l of langs) if (names[l.tag] !== l.name) fail(`${l.tag}: named ${l.name}, VoltGet calls it ${names[l.tag]}`)
for (const l of langs) if ((l.dir === 'rtl') !== ['ar', 'ar-EG', 'fa'].includes(l.tag)) fail(`${l.tag}: direction ${l.dir}`)
// The engine's table.
const engine = [...read('apps/installer/engine/src/lang.rs').matchAll(/Language \{ tag: "([\w-]+)", lcid: (\d+) \}/g)].map((m) => `${m[1]}=${m[2]}`)
if (JSON.stringify(engine) !== JSON.stringify(langs.map((l) => `${l.tag}=${l.lcid}`))) fail(`engine/src/lang.rs differs: ${engine}`)

// The catalogs.
const cat = Object.fromEntries(langs.map((l) => [l.tag, JSON.parse(readFileSync(join(LOC, `${l.tag}.json`), 'utf8'))]))
const en = cat.en
const holes = (s) => [...s.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort().join(',')
const BIDI = /[‎‏‪-‮⁦-⁩]/
// Values that may equal English: the product's names and words that are
// spelled the same.
const SAME = {
  'detail.technical': ['de', 'nl'],
  'option.autostart': [],
  'welcome.advanced': []
}
const report = []
for (const l of langs) {
  const c = cat[l.tag]
  const keys = Object.keys(c)
  const missingKeys = Object.keys(en).filter((k) => !(k in c))
  const extra = keys.filter((k) => !(k in en))
  if (missingKeys.length) fail(`${l.tag}: missing ${missingKeys.join(', ')}`)
  if (extra.length) fail(`${l.tag}: not in English ${extra.join(', ')}`)
  let same = 0
  for (const [k, v] of Object.entries(c)) {
    if (typeof v !== 'string' || !v.trim()) fail(`${l.tag} ${k}: empty`)
    if (k in en && holes(v) !== holes(en[k])) fail(`${l.tag} ${k}: placeholders {${holes(v)}} vs {${holes(en[k])}}`)
    if (BIDI.test(v)) fail(`${l.tag} ${k}: a bidi control character`)
    if (l.tag !== 'en' && v === en[k] && !/^[^a-z]*VoltGet[^a-z]*$/i.test(v)) {
      if (!(SAME[k] || []).includes(l.tag)) fail(`${l.tag} ${k}: still English (${v})`)
      same++
    }
  }
  report.push(`${l.tag.padEnd(5)} ${keys.length - missingKeys.length}/${Object.keys(en).length} keys${same ? `, ${same} the same as English by design` : ''}`)
}

// Every code Rust sends has its words.
const scope = read('apps/installer/engine/src/scope.rs')
const enumBody = scope.slice(scope.indexOf('pub enum FolderProblem'), scope.indexOf('impl FolderProblem'))
// serde's rename_all = "snake_case": an underscore before every capital.
const snake = (s) => s.replace(/(?<!^)([A-Z])/g, '_$1').toLowerCase()
for (const m of enumBody.matchAll(/^\s{4}([A-Z]\w+)/gm)) {
  const key = `folder.${snake(m[1])}`
  if (!(key in en)) fail(`no words for FolderProblem::${m[1]} (${key})`)
}
const flow = read('apps/installer/setup/src/flow.rs')
const notice = flow.slice(flow.indexOf('pub enum Notice'), flow.indexOf('}', flow.indexOf('pub enum Notice')))
for (const m of notice.matchAll(/^\s{4}([A-Z]\w+),/gm)) if (!(`warning.${snake(m[1])}` in en)) fail(`no words for Notice::${m[1]}`)
for (const m of flow.matchAll(/not_started\("(\w+)"/g)) if (m[1] !== 'channel' && !(`fail.${m[1]}.text` in en)) fail(`no words for not_started("${m[1]}")`)

console.log(report.map((r) => '  ' + r).join('\n'))
if (problems.length) {
  console.error('\n' + problems.join('\n'))
  process.exit(1)
}
console.log(`\n  i18n: ${langs.length} languages = the NSIS installer's; ${Object.keys(en).length} keys in every catalog; every Rust code worded`)
