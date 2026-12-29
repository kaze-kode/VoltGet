// SPDX-License-Identifier: AGPL-3.0-only
// The store packages (scripts/pack-extension.js): one manifest per store,
// no `key`, a valid and deterministic zip.
//
//   node --test test-support/extension/pack.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const zlib = require('node:zlib')

const { manifestFor, zip, entriesFor } = require('../../scripts/pack-extension.js')

/** Read a zip back: name → bytes, checking every CRC. */
function unzip(buf) {
  const out = new Map()
  const end = buf.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]))
  const count = buf.readUInt16LE(end + 10)
  let p = buf.readUInt32LE(end + 16)
  for (let i = 0; i < count; i++) {
    assert.equal(buf.readUInt32LE(p), 0x02014b50)
    const size = buf.readUInt32LE(p + 20)
    const nameLen = buf.readUInt16LE(p + 28)
    const local = buf.readUInt32LE(p + 42)
    const name = buf.subarray(p + 46, p + 46 + nameLen).toString('utf8')
    const dataAt = local + 30 + buf.readUInt16LE(local + 26) + buf.readUInt16LE(local + 28)
    const data = zlib.inflateRawSync(buf.subarray(dataAt, dataAt + size))
    assert.equal(zlib.crc32(data), buf.readUInt32LE(p + 16), name)
    out.set(name, data)
    p += 46 + nameLen
  }
  return out
}

const base = {
  manifest_version: 3,
  version: '3.1.0',
  key: 'MIIB',
  background: { service_worker: 'background.js', scripts: ['lib/a.js', 'background.js'] },
  minimum_chrome_version: '116',
  browser_specific_settings: { gecko: { id: 'voltget@voltget.app' } }
}

test('each store gets its own manifest, and neither carries key', () => {
  const c = manifestFor('chromium', base)
  assert.deepEqual(c.background, { service_worker: 'background.js' })
  assert.equal(c.browser_specific_settings, undefined)
  assert.equal(c.key, undefined)
  const f = manifestFor('firefox', base)
  assert.deepEqual(f.background, { scripts: ['lib/a.js', 'background.js'] })
  assert.equal(f.browser_specific_settings.gecko.id, 'voltget@voltget.app')
  assert.equal(f.minimum_chrome_version, undefined)
  assert.equal(f.key, undefined)
  assert.equal(base.key, 'MIIB', 'the unpacked manifest is not changed')
})

test('the real extension packs into a readable, deterministic zip per store', () => {
  for (const target of ['chromium', 'firefox']) {
    const entries = entriesFor(target)
    const a = zip(entries)
    assert.ok(a.equals(zip(entriesFor(target))), 'same source, same bytes')
    const back = unzip(a)
    assert.deepEqual([...back.keys()], entries.map((e) => e.name))
    const manifest = JSON.parse(back.get('manifest.json'))
    assert.equal(manifest.key, undefined)
    assert.ok(back.has('background.js') && back.has('lib/policy.js') && back.has('options.html'))
    assert.ok(back.get('popup.html').equals(entries.find((e) => e.name === 'popup.html').data))
  }
})

const { storesManifest, chromiumId, firefoxId } = require('../../scripts/pack-extension.js')

test('the release manifest names every store, its package, checksum and id', () => {
  const packages = {
    chromium: { file: 'voltget-extension-3.1.0-chromium.zip', sha256: 'a'.repeat(64), size: 10 },
    firefox: { file: 'voltget-extension-3.1.0-firefox.zip', sha256: 'b'.repeat(64), size: 11 }
  }
  const ids = {
    _about: 'x',
    chrome_web_store: { id: 'abcdefghijklmnopabcdefghijklmnop', serves: ['chrome', 'brave', 'vivaldi'], package: 'chromium' },
    edge_add_ons: { id: null, serves: ['edge'], package: 'chromium' },
    opera_add_ons: { id: 'NOT-AN-ID', serves: ['opera'], package: 'chromium' },
    firefox_amo: { id: 'voltget@voltget.app', serves: ['firefox'], package: 'firefox' }
  }
  const { manifest, problems } = storesManifest('3.1.0', packages, ids)
  assert.deepEqual(Object.keys(manifest.stores), ['chrome_web_store', 'edge_add_ons', 'opera_add_ons', 'firefox_amo'])
  assert.equal(manifest.stores.opera_add_ons.package, packages.chromium.file, 'Opera takes the Chromium package')
  assert.equal(manifest.stores.firefox_amo.sha256, 'b'.repeat(64))
  assert.deepEqual(manifest.stores.chrome_web_store.serves, ['chrome', 'brave', 'vivaldi'])
  assert.equal(manifest.stores.edge_add_ons.id, null)
  // A release refuses an unassigned and a malformed id, and only those.
  assert.equal(problems.length, 2)
  assert.ok(problems.some((p) => p.startsWith('edge_add_ons')) && problems.some((p) => p.startsWith('opera_add_ons')))
})

test('the shipped store ids are either unassigned or well formed', () => {
  const ids = require('../../extensions/store-ids.json')
  for (const [store, e] of Object.entries(ids)) {
    if (store.startsWith('_')) continue
    assert.ok(['chromium', 'firefox'].includes(e.package), store)
    if (e.id != null) assert.ok(e.package === 'firefox' ? firefoxId(e.id) : chromiumId(e.id), `${store}: ${e.id}`)
  }
  assert.ok(ids.opera_add_ons && ids.chrome_web_store.serves.includes('vivaldi'), 'Opera has a listing; Vivaldi uses the Chrome Web Store')
  assert.ok(!chromiumId('abcdefghijklmnopabcdefghijklmnoz') && firefoxId('{12345678-1234-1234-1234-123456789abc}'))
})
