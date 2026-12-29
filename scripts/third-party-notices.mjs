#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Third-party notices: every open-source component that ships inside
 * VoltGet, its version, its license, and the license text it was published
 * with. Shown in Help › Legal › Third-party notices (opened from About) and
 * written as THIRD-PARTY-NOTICES.txt for the installer.
 *
 * What ships, and only that:
 *   - Rust: the normal (not dev, not build, not proc-macro) dependency graph
 *     of the three binaries in the package — VoltGet.exe (voltget-desktop),
 *     voltget-nm-host.exe and voltget-cli.exe — for x86_64-pc-windows-msvc,
 *     read from `cargo metadata --locked --offline` (no build, no network).
 *   - The renderer: the packages its code imports at run time (React,
 *     lucide-react, @tauri-apps/api, the Inter font) and what they depend on.
 *   - Native: libtorrent, OpenSSL and Boost, linked statically into the
 *     torrent engine, from the vcpkg tree the build links
 *     (VOLTGET_LIBTORRENT_ROOT, or --native <dir>).
 *
 * Each text is the component's own license file, copied as published. A
 * package published without one is listed with its declared license and
 * authors and reported here, never given a text it did not ship.
 *
 *   node scripts/third-party-notices.mjs [--app desktop|native] [--target linux] [--native <vcpkg installed dir>] [--check]
 *
 * --check writes nothing and fails if the committed notices differ from what
 * the dependency graph says now (run it in the release checklist).
 *
 * --app native: the native Slint build instead (apps/slint-native), written
 * to apps/slint-native/legal/ (the JSON help.rs embeds for Help › Legal, and
 * the THIRD-PARTY-NOTICES.txt its installer ships). What it ships:
 *   - Rust: the normal dependency graph of voltget-slint-native (VoltGet.exe),
 *     of the installer (VoltGet-Setup.exe, its own Slint window, and
 *     uninstall.exe: apps/installer),
 *     the vendored, patched i-slint-core and i-slint-backend-winit included
 *     (marked "+voltget-patch"), and of voltget-nm-host.exe and
 *     voltget-cli.exe, which sit beside it in the install folder. The Slint
 *     crates are listed under the licence VoltGet takes them under:
 *     GPL-3.0-only, with that text. VoltGet itself (AGPL-3.0-only) stands first.
 *   - The fonts its windows import (ui/*.slint `import "fonts/….ttf"`), from
 *     each file's own name table: Inter Variable and the two families
 *     tools/woff2ttf derives from it, with ui/fonts/OFL.txt.
 *   - The Lucide icons under ui/icons, with lucide-react's own licence text
 *     (ui/icons/LICENSE-lucide.txt).
 *   - Native: the same libtorrent, OpenSSL and Boost as the WebView2 build.
 *
 * --app native --target linux: the Linux package instead (packaging/linux),
 * written to apps/slint-native/legal/linux/. The same, for
 * x86_64-unknown-linux-gnu, with these differences: there is no installer;
 * OpenSSL is the system's at run time and is not in the package, so it is not
 * listed; libtorrent and Boost are the same sources as the Windows build's
 * (libtorrent 2.1.2 with VoltGet's port patches, Boost from the same vcpkg
 * tree), so their texts come from that tree; a text recorded under
 * legal/upstream for a crate the Linux build does not link is simply unused;
 * and an entry there marked "target": "linux" is for a crate only the Linux
 * build links, which the Windows run leaves alone.
 *
 * Bundled tools added later (FFmpeg for Media, extraction tools) must be
 * added to NATIVE below with their own license files before they ship.
 */

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs'
import { dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const DESKTOP = join(REPO, 'apps', 'desktop')
const SLINT = join(REPO, 'apps', 'slint-native')
const args = process.argv.slice(2)
const check = args.includes('--check')
const appArg = args.indexOf('--app')
const APP = appArg >= 0 ? args[appArg + 1] : 'desktop'
if (APP !== 'desktop' && APP !== 'native') {
  console.error(`third-party-notices: --app is desktop or native, not ${APP}`)
  process.exit(2)
}
const targetArg = args.indexOf('--target')
if (targetArg >= 0 && (args[targetArg + 1] !== 'linux' || APP !== 'native')) {
  console.error('third-party-notices: --target is linux, and only with --app native')
  process.exit(2)
}
const LINUX = targetArg >= 0
const TARGET = LINUX ? 'x86_64-unknown-linux-gnu' : 'x86_64-pc-windows-msvc'
const nativeArg = args.indexOf('--native')
// As voltget-torrent-lt's build script: the named tree, else the pinned one native/build-native.ps1 builds.
const PINNED_ROOT = join(REPO, 'native', 'vcpkg_installed', 'x64-windows-static-rel')
const NATIVE_ROOT = nativeArg >= 0 ? args[nativeArg + 1] : process.env.VOLTGET_LIBTORRENT_ROOT ?? (existsSync(join(PINNED_ROOT, 'share')) ? PINNED_ROOT : undefined)
const LEGAL = LINUX ? join(SLINT, 'legal', 'linux') : join(SLINT, 'legal')
const OUT_JSON = APP === 'native' ? join(LEGAL, 'third-party-notices.json') : join(DESKTOP, 'src', 'renderer', 'public', 'legal', 'third-party-notices.json')
const OUT_TXT = APP === 'native' ? join(LEGAL, 'THIRD-PARTY-NOTICES.txt') : join(REPO, 'THIRD-PARTY-NOTICES.txt')

/** The renderer's run-time imports (see the check in test/legalNotices.test.ts). */
const RENDERER_ROOTS = ['react', 'react-dom', 'lucide-react', '@tauri-apps/api', '@fontsource-variable/inter']

/** Native libraries linked into the torrent engine: vcpkg port → shown name. */
const NATIVE = [
  { port: 'libtorrent', name: 'libtorrent (Rasterbar)', url: 'https://libtorrent.org', license: 'BSD-3-Clause' },
  { port: 'openssl', name: 'OpenSSL', url: 'https://www.openssl.org', license: 'Apache-2.0' },
  { port: 'boost-asio', name: 'Boost C++ Libraries', url: 'https://www.boost.org', license: 'BSL-1.0', version: 'boost' }
]

const LICENSE_FILE = /^(licen[cs]e|copying|notice|copyright|unlicense)([-_.].*)?$/i

function licenseFiles(dir) {
  const found = []
  const scan = (d, depth) => {
    let entries = []
    try {
      entries = readdirSync(d, { withFileTypes: true })
    } catch {
      return
    }
    for (const e of entries.sort((a, b) => a.name.localeCompare(b.name))) {
      const p = join(d, e.name)
      // In a LICENSES folder (REUSE: LICENSES/<SPDX id>.txt) every text file is a licence (native build only:
      // the WebView2 list stays as it was published).
      const reuse = depth === 1 && APP === 'native'
      if (e.isFile() && (reuse || LICENSE_FILE.test(e.name)) && !/\.(rs|toml|json|js|ts|html|png|svg)$/i.test(e.name)) found.push(p)
      else if (e.isDirectory() && depth === 0 && /^licen[cs]es?$/i.test(e.name)) scan(p, 1)
    }
  }
  scan(dir, 0)
  return found
}

const read = (p) => readFileSync(p, 'utf8').replace(/\r\n?/g, '\n').replace(/^﻿/, '').trimEnd()

function cargoMetadata(manifest) {
  const out = execFileSync('cargo', ['metadata', '--format-version', '1', '--locked', '--offline', '--filter-platform', TARGET, '--manifest-path', manifest], {
    cwd: REPO,
    maxBuffer: 256 * 1024 * 1024,
    encoding: 'utf8'
  })
  return JSON.parse(out)
}

/**
 * The native build's packages as cargo's feature resolver (v2) builds them
 * for TARGET: `name@version` of every package `cargo tree` reaches through
 * normal edges, proc-macros excluded. `cargo metadata`'s resolve unifies
 * features across dev-dependencies and every optional path, which for Slint
 * brings in renderers this build does not link (Skia, wgpu): metadata
 * supplies each package's details, this decides which ship.
 */
function builtPackages(manifest, roots) {
  const out = execFileSync(
    'cargo',
    ['tree', '--locked', '--offline', '--manifest-path', manifest, ...roots.flatMap((r) => ['-p', r]), '-e', 'normal,no-proc-macro', '--target', TARGET, '--prefix', 'none', '--format', '{p}'],
    { cwd: REPO, maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' }
  )
  const built = new Set()
  for (const line of out.split('\n')) {
    const m = line.trim().match(/^(\S+) v(\S+)/)
    if (m) built.add(`${m[1]}@${m[2]}`)
  }
  for (const r of roots) if (![...built].some((k) => k.startsWith(`${r}@`))) throw new Error(`cargo tree did not reach ${r}`)
  return built
}

/**
 * Packages reachable from `roots` through normal dependencies, proc-macros
 * excluded (and, given `built`, only those it names). VoltGet's own path
 * crates are left out; a path crate under `vendor` (a [patch] of a published
 * crate) is someone else's and stays in.
 */
function shipped(meta, roots, vendor, built) {
  const pkgs = new Map(meta.packages.map((p) => [p.id, p]))
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]))
  const seen = new Set()
  const queue = meta.packages.filter((p) => roots.includes(p.name) && p.source === null).map((p) => p.id)
  if (queue.length !== roots.length) throw new Error(`roots not found in ${meta.workspace_root}: ${roots.join(', ')}`)
  while (queue.length) {
    const id = queue.shift()
    if (seen.has(id)) continue
    const p = pkgs.get(id)
    if (p.targets.some((t) => t.kind.includes('proc-macro'))) continue
    seen.add(id)
    for (const d of nodes.get(id)?.deps ?? []) {
      if (d.dep_kinds.some((k) => k.kind === null)) queue.push(d.pkg)
    }
  }
  const vendored = (p) => {
    if (!vendor || p.source !== null) return false
    const r = relative(vendor, p.manifest_path)
    return !r.startsWith('..') && !isAbsolute(r)
  }
  return [...seen]
    .map((id) => pkgs.get(id))
    .filter((p) => (p.source !== null || vendored(p)) && (!built || built.has(`${p.name}@${p.version}`)))
    .map((p) => (vendored(p) ? { ...p, version: `${p.version}+voltget-patch` } : p))
}

/**
 * A Slint crate, offered under the GPL or one of Slint's own licences.
 * VoltGet is under the AGPL, which Slint's own licences do not go with, so it
 * takes them under the GPL, which section 13 of both lets it combine with its
 * own: that licence and its text are what the notices show.
 */
const SLINT_RF = 'LicenseRef-Slint-Royalty-free-2.0'
const SLINT_AS = 'GPL-3.0-only'
function chosen(p, files) {
  if (APP !== 'native' || !(p.license ?? '').split(/\s+OR\s+/).includes(SLINT_RF)) return { license: p.license, files }
  // Slint publishes its texts REUSE-style, LICENSES/<SPDX id>.<ext>, which LICENSE_FILE does not match.
  const dir = join(dirname(p.manifest_path), 'LICENSES')
  const rf = files
    .concat(existsSync(dir) ? readdirSync(dir).map((f) => join(dir, f)) : [])
    .filter((f) => f.split(/[\\/]/).pop().startsWith(`${SLINT_AS}.`))
  if (!rf.length) throw new Error(`${p.name} ${p.version} is offered under ${SLINT_AS} but ships no ${SLINT_AS} text`)
  return { license: `${SLINT_AS} (offered as ${p.license})`, files: [...new Set(rf.map((f) => resolve(f)))] }
}

/** A TrueType/OpenType file's Windows English names: { nameID: text }. */
function fontNames(file) {
  const b = readFileSync(file)
  let table = null
  for (let i = 0; i < b.readUInt16BE(4); i++) if (b.toString('latin1', 12 + 16 * i, 16 + 16 * i) === 'name') table = b.readUInt32BE(20 + 16 * i)
  if (table === null) throw new Error(`${file} has no name table`)
  const strings = table + b.readUInt16BE(table + 4)
  const names = {}
  for (let i = 0; i < b.readUInt16BE(table + 2); i++) {
    const r = table + 6 + 12 * i
    if (b.readUInt16BE(r) !== 3 || b.readUInt16BE(r + 4) !== 0x409) continue
    const s = b.subarray(strings + b.readUInt16BE(r + 10), strings + b.readUInt16BE(r + 10) + b.readUInt16BE(r + 8))
    let t = ''
    for (let k = 0; k + 1 < s.length; k += 2) t += String.fromCharCode(s.readUInt16BE(k))
    names[b.readUInt16BE(r + 6)] = t
  }
  return names
}

/** ui/fonts/OFL.txt: VoltGet's note on where the fonts came from, then (after a rule) the licence as published. */
const oflText = (t) => {
  const rule = t.indexOf(`\n${'-'.repeat(78)}\n`)
  return rule < 0 ? t : t.slice(rule + 80)
}

const components = new Map()
const missing = []

function add(c, files, transform = (t) => t) {
  const key = `${c.origin}:${c.name}@${c.version}`
  if (components.has(key)) return
  const texts = files.map((f) => ({ file: f.split(/[\\/]/).pop(), text: transform(read(f)) })).filter((x) => x.text.trim())
  if (!texts.length) missing.push(`${c.name} ${c.version} (${c.license})`)
  components.set(key, { ...c, texts })
}

// Rust
const rust = [
  ...(APP === 'native'
    ? shipped(cargoMetadata(join(SLINT, 'Cargo.toml')), ['voltget-slint-native'], join(SLINT, 'vendor'), builtPackages(join(SLINT, 'Cargo.toml'), ['voltget-slint-native']))
    : shipped(cargoMetadata(join(DESKTOP, 'src-tauri', 'Cargo.toml')), ['voltget-desktop'])),
  // The WebView2 build's list stays as it was published (metadata's graph); the native one is the resolver's.
  ...shipped(cargoMetadata(join(REPO, 'Cargo.toml')), ['voltget-nm-host', 'voltget-cli'], undefined, APP === 'native' ? builtPackages(join(REPO, 'Cargo.toml'), ['voltget-nm-host', 'voltget-cli']) : undefined),
  // The native release's installer: VoltGet-Setup.exe (its own Slint window) and uninstall.exe.
  ...(APP === 'native' && !LINUX
    ? shipped(cargoMetadata(join(REPO, 'apps', 'installer', 'Cargo.toml')), ['voltget-setup', 'voltget-uninstall'], undefined, builtPackages(join(REPO, 'apps', 'installer', 'Cargo.toml'), ['voltget-setup', 'voltget-uninstall']))
    : [])
]
/**
 * Native build: licence texts a crate's published archive does not carry,
 * taken from its upstream repository at the exact commit the crate was
 * published from (`.cargo_vcs_info.json`), committed under
 * apps/slint-native/legal/upstream/<crate>-<version>/ with their source and
 * SHA-256 in upstream.json. Used only for a crate that ships no text itself;
 * a changed file, or an entry for a crate version that is not shipped any
 * more, fails the run. An entry with "target": "linux" belongs to the Linux
 * package alone: the Linux run judges it, the Windows run does not.
 */
const UPSTREAM_DIR = join(SLINT, 'legal', 'upstream')
const UPSTREAM = APP === 'native' && existsSync(join(UPSTREAM_DIR, 'upstream.json')) ? JSON.parse(readFileSync(join(UPSTREAM_DIR, 'upstream.json'), 'utf8')) : {}
const upstreamUsed = new Set()
function upstream(p) {
  const key = `${p.name}@${p.version}`
  const e = UPSTREAM[key]
  if (!e || (e.target === 'linux' && !LINUX)) return null
  upstreamUsed.add(key)
  const dir = join(UPSTREAM_DIR, `${p.name}-${p.version}`)
  const files = Object.entries(e.files).map(([f, sha]) => {
    const path = join(dir, f)
    const got = createHash('sha256').update(`${read(path)}\n`).digest('hex')
    if (got !== sha) throw new Error(`${key}: ${f} is not the recorded upstream text (sha256 ${got}, recorded ${sha})`)
    return path
  })
  return { license: e.license, note: e.note, source: `${e.repository} at ${e.commit.slice(0, 12)}`, files }
}

for (const p of rust) {
  let found = chosen(p, licenseFiles(dirname(p.manifest_path)).concat(p.license_file ? [join(dirname(p.manifest_path), p.license_file)].filter((f) => existsSync(f)) : []))
  const up = !found.files.length ? upstream(p) : null
  if (up) found = { license: up.license ?? found.license, files: up.files }
  add(
    {
      origin: 'rust',
      name: p.name,
      version: p.version,
      ...(up ? { textSource: `${up.source}${up.note ? `; ${up.note}` : ''}` } : {}),
      license: found.license ?? (p.license_file ? 'see license file' : 'unspecified'),
      url: p.repository ?? p.homepage ?? `https://crates.io/crates/${p.name}`,
      authors: p.authors ?? []
    },
    found.files
  )
}

for (const [key, e] of Object.entries(UPSTREAM)) {
  // Each run judges its own entries: the Linux build does not link every crate the Windows build records a text for.
  if ((e.target === 'linux') !== LINUX) continue
  if (!upstreamUsed.has(key)) throw new Error(`apps/slint-native/legal/upstream/upstream.json has ${key}, which is not shipped or ships its own text: remove it`)
}

// The native build's embedded assets: the fonts its windows import and the Lucide icons.
if (APP === 'native') {
  const UI = join(SLINT, 'ui')
  const slintSources = readdirSync(UI).filter((f) => f.endsWith('.slint')).map((f) => readFileSync(join(UI, f), 'utf8'))
  const fonts = [...new Set(slintSources.flatMap((s) => [...s.matchAll(/^\s*import\s+"(fonts\/[^"]+\.(?:ttf|otf))"\s*;/gm)].map((m) => m[1])))].sort()
  if (!fonts.length) throw new Error('no font is imported by apps/slint-native/ui')
  // A Modified Version of the font (OFL 1.1 §1): what tools/woff2ttf changed.
  const DERIVED = {
    'Inter Options': 'Inter Variable (latin), its lines made 2834/2048 em tall and the family renamed by tools/woff2ttf',
    'Inter Article': 'Inter Variable (latin), its lines made 1.55 em tall and the family renamed by tools/woff2ttf'
  }
  const families = new Map()
  for (const rel of fonts) {
    const file = join(UI, ...rel.split('/'))
    const n = fontNames(file)
    // Inter Variable's unicode-range subsets ("Inter Variable Cyrillic Ext", …) are one font.
    const family = (n[16] ?? n[1]).replace(/ (Latin|Cyrillic|Greek|Vietnamese)( Ext)?$/, '')
    const version = (n[5] ?? '').match(/^Version ([\d.]+)/)?.[1] ?? 'unknown'
    if (!/openfontlicense\.org|scripts\.sil\.org\/OFL/i.test(`${n[13] ?? ''} ${n[14] ?? ''}`)) throw new Error(`${rel} does not name the SIL Open Font License in its name table`)
    const ofl = join(dirname(file), 'OFL.txt')
    if (!existsSync(ofl)) throw new Error(`${rel} has no OFL.txt beside it`)
    const f = families.get(family) ?? { family, version, copyright: n[0] ?? '', files: [], ofl }
    f.files.push(rel.split('/').pop())
    families.set(family, f)
  }
  for (const f of families.values()) {
    add(
      {
        origin: 'font',
        name: f.family,
        version: DERIVED[f.family] ? `${f.version}+voltget-modified` : f.version,
        license: 'OFL-1.1',
        url: 'https://github.com/rsms/inter',
        authors: [f.copyright.replace(/^Copyright \d{4} /, '').replace(/ \(https?:[^)]*\)$/, '')].filter(Boolean),
        ...(DERIVED[f.family] ? { modified: DERIVED[f.family] } : {})
      },
      [f.ofl],
      oflText
    )
  }
  // The icons: Lucide's, except the glyphs ui/icons/LICENSE.txt names as VoltGet's own.
  const icons = join(UI, 'icons')
  const own = readFileSync(join(icons, 'LICENSE.txt'), 'utf8').match(/^(\S+\.svg) is VoltGet's own/gm)?.map((l) => l.split(' ')[0]) ?? []
  const lucide = readdirSync(icons).filter((f) => f.endsWith('.svg') && !own.includes(f))
  if (lucide.length && slintSources.some((s) => /@image-url\("icons\//.test(s))) {
    const version = readFileSync(join(icons, 'LICENSE.txt'), 'utf8').match(/lucide-react ([\d.]+)/)?.[1] ?? 'unknown'
    add({ origin: 'icons', name: 'Lucide icons', version, license: 'ISC', url: 'https://lucide.dev', authors: ['Lucide Contributors', 'Cole Bemis (Feather)'] }, [join(icons, 'LICENSE-lucide.txt')])
  }
}

// Renderer (the WebView2 build only)
const NM = join(DESKTOP, 'node_modules')
const npmSeen = new Set()
const npmQueue = APP === 'native' ? [] : [...RENDERER_ROOTS]
while (npmQueue.length) {
  const name = npmQueue.shift()
  if (npmSeen.has(name)) continue
  npmSeen.add(name)
  const dir = join(NM, ...name.split('/'))
  const pj = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'))
  const repo = typeof pj.repository === 'string' ? pj.repository : pj.repository?.url
  add(
    {
      origin: 'npm',
      name,
      version: pj.version,
      license: typeof pj.license === 'string' ? pj.license : pj.license?.type ?? 'unspecified',
      url: pj.homepage ?? (repo ? repo.replace(/^git\+/, '').replace(/\.git$/, '') : `https://www.npmjs.com/package/${name}`),
      authors: [typeof pj.author === 'string' ? pj.author : pj.author?.name].filter(Boolean)
    },
    licenseFiles(dir)
  )
  for (const dep of Object.keys(pj.dependencies ?? {})) npmQueue.push(dep)
}

// Native
if (!NATIVE_ROOT || !existsSync(join(NATIVE_ROOT, 'share'))) {
  console.error('third-party-notices: the native tree was not found; pass --native <vcpkg installed dir> or set VOLTGET_LIBTORRENT_ROOT')
  process.exit(2)
}
// The Linux package links the system's OpenSSL at run time: it is not in the package.
for (const n of NATIVE.filter((n) => !(LINUX && n.port === 'openssl'))) {
  const share = join(NATIVE_ROOT, 'share', n.port)
  const spdx = JSON.parse(readFileSync(join(share, 'vcpkg.spdx.json'), 'utf8'))
  const version = spdx.packages?.find((p) => p.name === n.port)?.versionInfo ?? spdx.packages?.[0]?.versionInfo ?? 'unknown'
  add({ origin: 'native', name: n.name, version, license: n.license, url: n.url, authors: [] }, [join(share, 'copyright')].filter((f) => existsSync(f)))
}

// One copy of each distinct text.
const list = [...components.values()].sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version, undefined, { numeric: true }))
const texts = []
const index = new Map()
// VoltGet itself first: its licence is read where the others are (Help › Legal).
if (APP === 'native') {
  const version = readFileSync(join(SLINT, 'Cargo.toml'), 'utf8').match(/^version = "(.+)"/m)[1]
  const text = readFileSync(join(REPO, 'LICENSE'), 'utf8').replace(/\r\n/g, '\n').trim()
  list.unshift({ name: 'VoltGet', version, license: 'AGPL-3.0-only', origin: 'own', url: 'https://github.com/Kaze-Kode/VoltGet', authors: ['KazeKode'], texts: [{ text }] })
}
const out = list.map((c) => ({
  name: c.name,
  version: c.version,
  license: c.license,
  origin: c.origin,
  url: c.url,
  authors: c.authors,
  ...(c.modified ? { modified: c.modified } : {}),
  ...(c.textSource ? { textSource: c.textSource } : {}),
  texts: c.texts.map((x) => {
    if (!index.has(x.text)) {
      index.set(x.text, texts.length)
      texts.push(x.text)
    }
    return index.get(x.text)
  })
}))

const json = JSON.stringify({ format: 1, components: out, texts }, null, 1) + '\n'

const txt = [
  'VoltGet — third-party notices',
  '',
  ...(APP === 'native'
    ? [
        'VoltGet itself is free software under the GNU Affero General Public License, version 3',
        'only (AGPL-3.0-only; the text is below). Source code: https://github.com/Kaze-Kode/VoltGet',
        ''
      ]
    : []),
  'VoltGet includes the open-source components listed below. Each is used under',
  'its own license, reproduced after the list as published with the component.',
  ...(APP === 'native'
    ? [
        'A version ending in "+voltget-patch" is the published crate with VoltGet\'s',
        'change (apps/slint-native/vendor/<crate>/VOLTGET-PATCH.md); one ending in',
        '"+voltget-modified" is a font VoltGet modified, as described beside it.'
      ]
    : []),
  '',
  ...out.map((c) => `${c.name} ${c.version} — ${c.license} — ${c.url}${c.modified ? ` (modified: ${c.modified})` : ''}${c.textSource ? ` (licence text from ${c.textSource})` : ''}${c.texts.length ? '' : ' (no license file was published with it; authors: ' + (c.authors.join(', ') || 'not stated') + ')'}`),
  '',
  ...texts.flatMap((text, i) => [
    '='.repeat(78),
    `License text ${i + 1}, as published with: ${out.filter((c) => c.texts.includes(i)).map((c) => `${c.name} ${c.version}`).join(', ')}`,
    '-'.repeat(78),
    text,
    ''
  ])
].join('\n')

if (check) {
  // Line endings as git checks them out (autocrlf) are not a difference.
  const lf = (p) => readFileSync(p, 'utf8').replace(/\r\n/g, '\n')
  const same = existsSync(OUT_JSON) && lf(OUT_JSON) === json && existsSync(OUT_TXT) && lf(OUT_TXT) === txt
  const how = `node scripts/third-party-notices.mjs${APP === 'native' ? ' --app native' : ''}${LINUX ? ' --target linux' : ''}`
  console.log(same ? `third-party notices (${APP}${LINUX ? ', linux' : ''}) are current` : `third-party notices (${APP}${LINUX ? ', linux' : ''}) are OUT OF DATE: run ${how}`)
  process.exit(same ? 0 : 1)
}
mkdirSync(dirname(OUT_JSON), { recursive: true })
writeFileSync(OUT_JSON, json)
writeFileSync(OUT_TXT, txt)
const by = (o) => list.filter((c) => c.origin === o).length
console.log(
  APP === 'native'
    ? `components: ${list.length} (rust ${by('rust')}, font ${by('font')}, icons ${by('icons')}, native ${by('native')}); distinct texts: ${texts.length}`
    : `components: ${list.length} (rust ${by('rust')}, npm ${by('npm')}, native ${by('native')}); distinct texts: ${texts.length}`
)
console.log(`json ${statSync(OUT_JSON).size} bytes, txt ${statSync(OUT_TXT).size} bytes`)
if (missing.length) console.log(`published without a license file (${missing.length}):\n  ${missing.join('\n  ')}`)
