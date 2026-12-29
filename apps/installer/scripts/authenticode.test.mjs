// SPDX-License-Identifier: AGPL-3.0-only
// node --test apps/installer/scripts/authenticode.test.mjs
import assert from 'node:assert/strict'
import { test } from 'node:test'
import { signArgs, signingFrom, wrongWith } from './authenticode.mjs'

const store = { VOLTGET_SIGN_PUBLISHER: 'Example', VOLTGET_SIGN_TIMESTAMP: 'http://stamp.example', VOLTGET_SIGN_THUMBPRINT: 'ab'.repeat(20) }

test('nothing configured signs nothing', () => {
  assert.equal(signingFrom({}), null)
  assert.equal(signingFrom({ VOLTGET_SIGN_PUBLISHER: ' ', VOLTGET_SIGN_THUMBPRINT: '' }), null)
})

test('half a configuration is refused, never skipped', () => {
  for (const k of Object.keys(store)) assert.throws(() => signingFrom({ ...store, [k]: '' }), /Authenticode/, k)
  assert.throws(() => signingFrom({ ...store, VOLTGET_SIGN_THUMBPRINT: 'abc' }), /40 hex/)
  assert.throws(() => signingFrom({ ...store, VOLTGET_SIGN_DLIB: 'x.dll' }), /either/)
  assert.throws(() => signingFrom({ ...store, VOLTGET_SIGN_THUMBPRINT: '', VOLTGET_SIGN_DLIB: import.meta.filename }), /missing/)
})

test('a certificate from the store, SHA-256 and a time stamp', () => {
  const a = signArgs(signingFrom(store), ['a b.exe'])
  assert.deepEqual(a, ['sign', '/v', '/fd', 'SHA256', '/tr', 'http://stamp.example', '/td', 'SHA256', '/sha1', 'ab'.repeat(20), '/d', 'VoltGet', 'a b.exe'])
})

test('only a valid, stamped signature of the named publisher passes', () => {
  const s = signingFrom(store)
  const ok = { status: 'Valid', publisher: 'Example', stamped: true }
  assert.equal(wrongWith(s, ok), null)
  for (const bad of [{ status: 'NotSigned' }, { status: 'UnknownError' }, { publisher: 'Example Ltd' }, { publisher: null }, { stamped: false }]) assert.ok(wrongWith(s, { ...ok, ...bad }), JSON.stringify(bad))
})
