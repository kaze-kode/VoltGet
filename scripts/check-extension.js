// SPDX-License-Identifier: AGPL-3.0-only
// Checks the VoltGet browser extension before it is packed or loaded.
//
//   node scripts/check-extension.js
//
// Fails (exit 1) on anything that would ship a broken or over-privileged
// extension: invalid manifest, missing files, syntax errors, permissions
// beyond the reviewed set, web-accessible resources, loopback hosts, or
// HTML-string / eval-style code paths.
'use strict'
const fs = require('node:fs')
const path = require('node:path')
const { execFileSync } = require('node:child_process')

const ROOT = path.resolve(__dirname, '..', 'extensions', 'browser')
const problems = []
const fail = (msg) => problems.push(msg)

// Permissions reviewed in the development records (Review 6). Changing
// this list is a security decision and must update that review.
const ALLOWED_PERMISSIONS = ['nativeMessaging', 'downloads', 'storage', 'cookies', 'webRequest', 'contextMenus', 'scripting', 'activeTab']
const ALLOWED_HOSTS = ['http://*/*', 'https://*/*']

const manifestPath = path.join(ROOT, 'manifest.json')
let manifest
try {
  manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'))
} catch (e) {
  console.error('manifest.json is not valid JSON:', e.message)
  process.exit(1)
}

if (manifest.manifest_version !== 3) fail('manifest_version must be 3')
if (!/^\d+\.\d+\.\d+$/.test(manifest.version || '')) fail('version must be x.y.z')
for (const p of manifest.permissions || []) if (!ALLOWED_PERMISSIONS.includes(p)) fail(`permission not reviewed: ${p}`)
for (const h of manifest.host_permissions || []) if (!ALLOWED_HOSTS.includes(h)) fail(`host permission not reviewed: ${h}`)
if (manifest.optional_permissions || manifest.optional_host_permissions) fail('optional permissions need a review first')
if (manifest.web_accessible_resources) fail('web_accessible_resources lets sites detect the extension; not allowed')
if (manifest.externally_connectable) fail('externally_connectable would let web pages message the extension; not allowed')
if (JSON.stringify(manifest).match(/127\.0\.0\.1|localhost/)) fail('manifest references a loopback host')
if (!manifest.key) fail('manifest key is required: the native host allowlists the id it fixes')
const gecko = manifest.browser_specific_settings && manifest.browser_specific_settings.gecko
if (!gecko || gecko.id !== 'voltget@voltget.app') fail('Firefox add-on id must stay voltget@voltget.app (it is in the host allow-list)')

// Every file the manifest and pages reference must exist.
const referenced = new Set()
const add = (f) => f && referenced.add(f)
Object.values(manifest.icons || {}).forEach(add)
Object.values((manifest.action && manifest.action.default_icon) || {}).forEach(add)
add(manifest.action && manifest.action.default_popup)
add(manifest.background && manifest.background.service_worker)
;((manifest.background && manifest.background.scripts) || []).forEach(add)
for (const cs of manifest.content_scripts || []) (cs.js || []).forEach(add)
const bg = fs.readFileSync(path.join(ROOT, 'background.js'), 'utf8')
for (const m of bg.matchAll(/importScripts\(([^)]*)\)/g)) for (const f of m[1].match(/'([^']+)'/g) || []) add(f.slice(1, -1))
// Every extension page: the popup and the settings page.
const PAGES = ['popup.html', manifest.options_ui && manifest.options_ui.page].filter(Boolean)
add(manifest.options_ui && manifest.options_ui.page)
const pages = PAGES.filter((p) => fs.existsSync(path.join(ROOT, p))).map((p) => [p, fs.readFileSync(path.join(ROOT, p), 'utf8')])
for (const [, html] of pages) for (const m of html.matchAll(/(?:src|href)="([^"]+)"/g)) add(m[1])
for (const f of referenced) if (!fs.existsSync(path.join(ROOT, f))) fail(`missing file: ${f}`)

// The service worker's importScripts list and Firefox's scripts list must agree.
const imported = [...bg.matchAll(/'(lib\/[^']+)'/g)].map((m) => m[1])
const firefoxScripts = ((manifest.background && manifest.background.scripts) || []).filter((s) => s.startsWith('lib/'))
if (JSON.stringify(imported) !== JSON.stringify(firefoxScripts)) fail('background.scripts (Firefox) and importScripts (Chromium) load different libraries')

// Syntax and unsafe patterns in every script.
const scripts = []
const walk = (dir) => {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name)
    if (e.isDirectory()) walk(p)
    else if (e.name.endsWith('.js')) scripts.push(p)
  }
}
walk(ROOT)
const UNSAFE = [
  [/\.innerHTML\s*=|\.outerHTML\s*=|insertAdjacentHTML\s*\(/, 'HTML string assignment'],
  [/\beval\s*\(|new\s+Function\s*\(/, 'eval / new Function'],
  [/document\.write\s*\(/, 'document.write'],
  [/fetch\s*\(\s*['"`]http:\/\/(127\.0\.0\.1|localhost)/, 'loopback fetch'],
  [/console\.(log|info|debug)\s*\([^)]*\b(token|cookie)/i, 'logging a secret']
]
for (const file of scripts) {
  const rel = path.relative(ROOT, file)
  try {
    execFileSync(process.execPath, ['--check', file], { stdio: 'pipe' })
  } catch (e) {
    fail(`syntax error in ${rel}: ${String(e.stderr).split('\n')[0]}`)
  }
  const src = fs.readFileSync(file, 'utf8')
  for (const [re, what] of UNSAFE) if (re.test(src)) fail(`${what} in ${rel}`)
}
for (const [name, html] of pages) {
  if (/\son[a-z]+\s*=\s*"/i.test(html)) fail(`inline event handler in ${name} (blocked by extension CSP)`)
  if (/<script>[^<]/i.test(html)) fail(`inline script in ${name} (blocked by extension CSP)`)
}

if (problems.length) {
  console.error('Extension check failed:')
  for (const p of problems) console.error('  - ' + p)
  process.exit(1)
}
console.log(`extension ok: ${scripts.length} scripts, ${referenced.size} referenced files, permissions [${manifest.permissions.join(', ')}]`)
