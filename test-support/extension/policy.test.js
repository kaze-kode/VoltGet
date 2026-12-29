// SPDX-License-Identifier: AGPL-3.0-only
// Which browser downloads the extension hands to VoltGet (lib/policy.js).
//
//   node --test test-support/extension/policy.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')

globalThis.VG = {}
require('../../extensions/browser/lib/policy.js')
const { decide, normTypes, parseTypes, normHost, typeOf, siteRuleFor, clampSnooze, MAX_SNOOZE_MS } = globalThis.VG.policy

const hostOf = (u) => {
  try {
    return new URL(u).hostname
  } catch (_) {
    return ''
  }
}
const base = { capture: true, capturePrivate: false, minBytes: 0, ignoreTypes: [], onlyTypes: [], snoozeUntil: 0 }
const item = (extra = {}) => ({ url: 'https://dl.example.com/files/setup.zip', referrer: 'https://www.example.com/', totalBytes: 0, ...extra })
const NOW = 1_800_000_000_000

test('by default a browser download goes to VoltGet', () => {
  assert.equal(decide(item(), base, {}, NOW, hostOf), null)
})

test('capture off leaves it, unless the site says always', () => {
  const off = { ...base, capture: false }
  assert.equal(decide(item(), off, {}, NOW, hostOf), 'off')
  assert.equal(decide(item(), off, { 'example.com': true }, NOW, hostOf), null)
})

test('a site rule covers its subdomains; the nearest rule wins', () => {
  assert.equal(siteRuleFor({ 'example.com': false }, 'www.example.com'), false)
  assert.equal(siteRuleFor({ 'example.com': false, 'www.example.com': true }, 'www.example.com'), true)
  assert.equal(siteRuleFor({ 'example.com': false }, 'example.org'), undefined)
  assert.equal(siteRuleFor({ 'ample.com': false }, 'example.com'), undefined, 'labels, not text')
  // The page's site decides; without a referrer, the file's.
  assert.equal(decide(item(), base, { 'www.example.com': false }, NOW, hostOf), 'site')
  assert.equal(decide(item({ referrer: '' }), base, { 'dl.example.com': false }, NOW, hostOf), 'site')
})

test('private windows, size and type rules', () => {
  assert.equal(decide(item({ incognito: true }), base, {}, NOW, hostOf), 'private')
  assert.equal(decide(item({ incognito: true }), { ...base, capturePrivate: true }, {}, NOW, hostOf), null)
  const min = { ...base, minBytes: 1024 * 1024 }
  assert.equal(decide(item({ totalBytes: 1000 }), min, {}, NOW, hostOf), 'small')
  assert.equal(decide(item({ totalBytes: 0 }), min, {}, NOW, hostOf), null, 'an unknown size is not small')
  assert.equal(decide(item(), { ...base, ignoreTypes: ['zip'] }, {}, NOW, hostOf), 'type')
  assert.equal(decide(item(), { ...base, onlyTypes: ['iso', 'mp4'] }, {}, NOW, hostOf), 'type')
  assert.equal(decide(item(), { ...base, onlyTypes: ['ZIP'] }, {}, NOW, hostOf), null)
  // The browser's file name wins over the address.
  assert.equal(decide(item({ filename: 'C:\\Users\\me\\Downloads\\report.pdf' }), { ...base, ignoreTypes: ['pdf'] }, {}, NOW, hostOf), 'type')
  // No type at all: "only these" cannot vouch for it.
  assert.equal(decide(item({ url: 'https://example.com/download?id=4' }), { ...base, onlyTypes: ['zip'] }, {}, NOW, hostOf), 'type')
})

test('a snooze leaves everything with the browser until it ends', () => {
  assert.equal(decide(item(), { ...base, snoozeUntil: NOW + 1 }, { 'example.com': true }, NOW, hostOf), 'snoozed')
  assert.equal(decide(item(), { ...base, snoozeUntil: NOW }, {}, NOW, hostOf), null)
  assert.equal(clampSnooze(NOW - 5, NOW), 0)
  assert.equal(clampSnooze('soon', NOW), 0)
  assert.equal(clampSnooze(NOW + 10 * MAX_SNOOZE_MS, NOW), NOW + MAX_SNOOZE_MS, 'never longer than a day')
})

test('types and hosts as users write them', () => {
  assert.deepEqual(normTypes(['.ZIP', '*.iso', 'zip', 'bad type', '', 'x'.repeat(11), 7]), ['zip', 'iso', '7'])
  assert.deepEqual(parseTypes(' .mp4, mkv;webm\nmp4 '), ['mp4', 'mkv', 'webm'])
  assert.equal(normTypes(Array.from({ length: 100 }, (_, i) => 't' + i)).length, 64)
  assert.equal(normHost('https://Files.Example.com/x?y'), 'files.example.com')
  assert.equal(normHost('*.example.com.'), 'example.com')
  assert.equal(normHost('not a host'), '')
  assert.equal(normHost('javascript:alert(1)'), '')
  assert.equal(typeOf('', 'https://h/a/b/Movie.Final.MKV?x=1'), 'mkv')
  assert.equal(typeOf('', 'https://h/a/'), '')
  assert.equal(typeOf('.hidden', ''), '')
})
