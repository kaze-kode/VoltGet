// SPDX-License-Identifier: AGPL-3.0-only
// Packs the browser extension for each store, without publishing or signing:
//
//   node scripts/pack-extension.js
//
// writes, into dist/:
//
//   voltget-extension-<version>-chromium.zip  Chrome Web Store, Edge Add-ons,
//                                             Opera Add-ons (Brave and Vivaldi
//                                             install from the Chrome Web Store)
//   voltget-extension-<version>-firefox.zip   Firefox AMO
//   voltget-extension-<version>.sha256        checksums of both
//   voltget-extension-<version>-stores.json   the release manifest: for each
//                                             store in extensions/store-ids.json,
//                                             its package, SHA-256, size,
//                                             version, store id and the
//                                             browsers it serves
//
//   node scripts/pack-extension.js --release
//
// also refuses to pack while any store's id is unassigned or malformed: an
// extension the native host would not allow is a broken release. Without
// --release (development) they are reported and packing goes on.
//
// Each zip carries its store's manifest: Chromium's has the service worker
// and no Firefox settings; Firefox's has the background scripts and its
// add-on id. Neither carries `key`: a store assigns the id of what it
// publishes. Those ids go in extensions/store-ids.json, which the native
// host's `Allowlist::builtin` reads at build time
// (docs/BROWSER-INTEGRATION.md). The unpacked folder shipped with the app
// keeps `key`, so a hand-loaded extension has the id the host allows.
//
// The zips are deterministic (fixed dates, sorted entries): the same source
// gives the same bytes, so a checksum identifies a build. The extension
// carries the release version; see scripts/version.js and
// docs/VERSIONING.md.
'use strict'
const { execFileSync } = require('node:child_process')
const crypto = require('node:crypto')
const fs = require('node:fs')
const path = require('node:path')
const zlib = require('node:zlib')

const root = path.resolve(__dirname, '..')
const src = path.join(root, 'extensions', 'browser')

/** The manifest a store gets, from the one the unpacked extension uses. */
function manifestFor(target, base) {
  const m = JSON.parse(JSON.stringify(base))
  delete m.key
  if (target === 'chromium') {
    delete m.browser_specific_settings
    m.background = { service_worker: base.background.service_worker }
  } else {
    delete m.minimum_chrome_version
    m.background = { scripts: base.background.scripts }
  }
  return m
}

/** Every file of the extension, relative, forward slashes, sorted. */
function files(dir, prefix = '') {
  const out = []
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const rel = prefix + e.name
    if (e.isDirectory()) out.push(...files(path.join(dir, e.name), rel + '/'))
    else out.push(rel)
  }
  return out.sort()
}

// A minimal zip writer: UTF-8 names, deflated data, one fixed timestamp.
const DOS_TIME = 0 // 00:00:00
const DOS_DATE = ((2026 - 1980) << 9) | (1 << 5) | 1 // 2026-01-01

function zip(entries) {
  const locals = []
  const central = []
  let offset = 0
  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, 'utf8')
    const deflated = zlib.deflateRawSync(data, { level: 9 })
    const crc = zlib.crc32(data)
    const local = Buffer.alloc(30)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4) // version needed
    local.writeUInt16LE(0x0800, 6) // UTF-8 names
    local.writeUInt16LE(8, 8) // deflate
    local.writeUInt16LE(DOS_TIME, 10)
    local.writeUInt16LE(DOS_DATE, 12)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(deflated.length, 18)
    local.writeUInt32LE(data.length, 22)
    local.writeUInt16LE(nameBuf.length, 26)
    local.writeUInt16LE(0, 28)
    locals.push(local, nameBuf, deflated)

    const cd = Buffer.alloc(46)
    cd.writeUInt32LE(0x02014b50, 0)
    cd.writeUInt16LE(20, 4) // made by
    cd.writeUInt16LE(20, 6)
    cd.writeUInt16LE(0x0800, 8)
    cd.writeUInt16LE(8, 10)
    cd.writeUInt16LE(DOS_TIME, 12)
    cd.writeUInt16LE(DOS_DATE, 14)
    cd.writeUInt32LE(crc, 16)
    cd.writeUInt32LE(deflated.length, 20)
    cd.writeUInt32LE(data.length, 24)
    cd.writeUInt16LE(nameBuf.length, 28)
    cd.writeUInt32LE(offset, 42)
    central.push(cd, nameBuf)
    offset += local.length + nameBuf.length + deflated.length
  }
  const cdBuf = Buffer.concat(central)
  const end = Buffer.alloc(22)
  end.writeUInt32LE(0x06054b50, 0)
  end.writeUInt16LE(entries.length, 8)
  end.writeUInt16LE(entries.length, 10)
  end.writeUInt32LE(cdBuf.length, 12)
  end.writeUInt32LE(offset, 16)
  return Buffer.concat([...locals, cdBuf, end])
}

/** The entries of one store's package. */
function entriesFor(target, dir = src) {
  const base = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
  return files(dir).map((name) => ({
    name,
    data: name === 'manifest.json' ? Buffer.from(JSON.stringify(manifestFor(target, base), null, 2) + '\n') : fs.readFileSync(path.join(dir, name))
  }))
}

/** A Chromium extension id: 32 letters from a to p. */
const chromiumId = (id) => typeof id === 'string' && /^[a-p]{32}$/.test(id)
/** A Firefox add-on id: user@domain, or a braced GUID. */
const firefoxId = (id) => typeof id === 'string' && (/^[A-Za-z0-9._-]+@[A-Za-z0-9.-]+$/.test(id) || /^[{][0-9a-fA-F-]{36}[}]$/.test(id))

/**
 * The release manifest for `packages` ({ chromium, firefox } of { file,
 * sha256, size }) and a store-ids document, and what a release would refuse.
 */
function storesManifest(version, packages, storeIds) {
  const problems = []
  const stores = {}
  for (const [store, entry] of Object.entries(storeIds)) {
    if (store.startsWith('_')) continue
    const pkg = packages[entry.package]
    if (!pkg) {
      problems.push(`${store}: no ${entry.package} package`)
      continue
    }
    const valid = entry.package === 'firefox' ? firefoxId(entry.id) : chromiumId(entry.id)
    if (entry.id == null) problems.push(`${store}: the store has not assigned an id yet`)
    else if (!valid) problems.push(`${store}: ${entry.id} is not a well-formed id`)
    stores[store] = { package: pkg.file, sha256: pkg.sha256, size: pkg.size, version, id: entry.id ?? null, serves: entry.serves ?? [] }
  }
  return { manifest: { version, stores }, problems }
}

function pack({ release = false } = {}) {
  // Refuse to pack an extension that fails its checks.
  execFileSync(process.execPath, [path.join(__dirname, 'check-extension.js')], { stdio: 'inherit' })
  if (!fs.existsSync(path.join(src, 'icons', 'icon-128.png'))) {
    execFileSync(process.execPath, [path.join(__dirname, 'make-icons.js')], { stdio: 'inherit' })
  }
  const version = JSON.parse(fs.readFileSync(path.join(src, 'manifest.json'), 'utf8')).version
  const storeIds = JSON.parse(fs.readFileSync(path.join(root, 'extensions', 'store-ids.json'), 'utf8'))
  const packages = {}
  const bytesOf = {}
  const sums = []
  for (const target of ['chromium', 'firefox']) {
    const bytes = zip(entriesFor(target))
    const file = `voltget-extension-${version}-${target}.zip`
    const sha256 = crypto.createHash('sha256').update(bytes).digest('hex')
    packages[target] = { file, sha256, size: bytes.length }
    bytesOf[target] = bytes
    sums.push(`${sha256}  ${file}`)
  }
  const { manifest, problems } = storesManifest(version, packages, storeIds)
  if (release && problems.length) {
    for (const p of problems) console.error('release refused:', p)
    process.exit(1)
  }
  for (const p of problems) console.warn('not ready for release:', p)
  const dist = path.join(root, 'dist')
  fs.mkdirSync(dist, { recursive: true })
  for (const target of ['chromium', 'firefox']) {
    fs.writeFileSync(path.join(dist, packages[target].file), bytesOf[target])
    console.log('wrote', path.join(dist, packages[target].file), packages[target].size, 'bytes')
  }
  fs.writeFileSync(path.join(dist, `voltget-extension-${version}.sha256`), sums.join('\n') + '\n')
  fs.writeFileSync(path.join(dist, `voltget-extension-${version}-stores.json`), JSON.stringify(manifest, null, 2) + '\n')
}

if (require.main === module) pack({ release: process.argv.includes('--release') })
module.exports = { manifestFor, zip, files, entriesFor, storesManifest, chromiumId, firefoxId }
