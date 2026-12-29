// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet's release version: one number, written in six places.
//
//   node scripts/version.js            check that every place agrees (exit 1 if not)
//   node scripts/version.js set 1.2.3  write 1.2.3 everywhere
//
// The authority is `[workspace.package] version` in the root Cargo.toml. It
// is mirrored, never edited by hand, into:
//
//   apps/slint-native/Cargo.toml        the native app (v1.0.0's VoltGet.exe):
//                                       About, its version resource (build.rs),
//                                       the updater's current version, the
//                                       installer's version check
//   apps/desktop/src-tauri/Cargo.toml   the WebView2 app (the rollback build)
//   apps/desktop/package.json           npm metadata
//   apps/desktop/package-lock.json      its lockfile's copy
//   extensions/browser/manifest.json    the browser extension shipped with
//                                       this release (and its store zips)
//
// tauri.conf.json deliberately has no version: Tauri then takes the app
// crate's, so the installer, the About window and the updater cannot
// disagree. A shell test fails the build on any drift.
//
// The native messaging host takes the workspace version like every crate.
// The browser <-> app wire protocol has its own number (PROTOCOL_VERSION in
// voltget-browser) and `features`; that is compatibility, not a release.
// See docs/VERSIONING.md.
'use strict'
const fs = require('node:fs')
const path = require('node:path')

const ROOT = path.resolve(__dirname, '..')
const SEMVER = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/

const files = {
  workspace: path.join(ROOT, 'Cargo.toml'),
  native: path.join(ROOT, 'apps', 'slint-native', 'Cargo.toml'),
  app: path.join(ROOT, 'apps', 'desktop', 'src-tauri', 'Cargo.toml'),
  pkg: path.join(ROOT, 'apps', 'desktop', 'package.json'),
  lock: path.join(ROOT, 'apps', 'desktop', 'package-lock.json'),
  conf: path.join(ROOT, 'apps', 'desktop', 'src-tauri', 'tauri.conf.json'),
  ext: path.join(ROOT, 'extensions', 'browser', 'manifest.json'),
}

const read = (f) => fs.readFileSync(f, 'utf8')

// `version = "x"` inside the named TOML table, and nowhere else.
function tomlVersion(text, table) {
  const start = text.indexOf(`[${table}]`)
  if (start < 0) return null
  const rest = text.slice(start + table.length + 2)
  const end = rest.search(/^\[/m)
  const body = end < 0 ? rest : rest.slice(0, end)
  const m = body.match(/^version\s*=\s*"([^"]*)"/m)
  return m ? { value: m[1], index: start + table.length + 2 + m.index, match: m[0] } : null
}

function current() {
  const lock = JSON.parse(read(files.lock))
  return {
    'Cargo.toml [workspace.package]': tomlVersion(read(files.workspace), 'workspace.package')?.value,
    'slint-native/Cargo.toml [package]': tomlVersion(read(files.native), 'package')?.value,
    'src-tauri/Cargo.toml [package]': tomlVersion(read(files.app), 'package')?.value,
    'package.json': JSON.parse(read(files.pkg)).version,
    'package-lock.json': lock.version,
    'package-lock.json packages[""]': lock.packages?.['']?.version,
    'extensions/browser/manifest.json': JSON.parse(read(files.ext)).version,
  }
}

function check() {
  const found = current()
  const authority = found['Cargo.toml [workspace.package]']
  let ok = SEMVER.test(authority || '')
  if (!ok) console.error(`the release version "${authority}" is not MAJOR.MINOR.PATCH`)
  for (const [where, v] of Object.entries(found)) {
    if (v !== authority) {
      console.error(`${where} is ${v}, expected ${authority}`)
      ok = false
    }
  }
  if ('version' in JSON.parse(read(files.conf))) {
    console.error('tauri.conf.json must not carry a version: the app crate is its source')
    ok = false
  }
  if (ok) console.log(`VoltGet ${authority}`)
  return ok
}

function setToml(file, table, v) {
  const text = read(file)
  const at = tomlVersion(text, table)
  if (!at) throw new Error(`no version in [${table}] of ${file}`)
  fs.writeFileSync(file, text.slice(0, at.index) + `version = "${v}"` + text.slice(at.index + at.match.length))
}

function setJson(file, edit) {
  const text = read(file)
  const data = JSON.parse(text)
  edit(data)
  const eol = text.includes('\r\n') ? '\r\n' : '\n'
  fs.writeFileSync(file, JSON.stringify(data, null, 2).replace(/\n/g, eol) + eol)
}

const [cmd, value] = process.argv.slice(2)
if (cmd === 'set') {
  if (!SEMVER.test(value || '')) {
    console.error('usage: node scripts/version.js set MAJOR.MINOR.PATCH')
    process.exit(2)
  }
  setToml(files.workspace, 'workspace.package', value)
  setToml(files.native, 'package', value)
  setToml(files.app, 'package', value)
  setJson(files.pkg, (p) => { p.version = value })
  setJson(files.lock, (l) => {
    l.version = value
    if (l.packages && l.packages['']) l.packages[''].version = value
  })
  setJson(files.ext, (m) => { m.version = value })
  process.exit(check() ? 0 : 1)
} else if (cmd === undefined || cmd === 'check') {
  process.exit(check() ? 0 : 1)
} else {
  console.error('usage: node scripts/version.js [check | set MAJOR.MINOR.PATCH]')
  process.exit(2)
}
