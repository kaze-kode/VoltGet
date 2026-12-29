#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Every check CI runs, in the same order, locally. Stops at nothing: each
// step runs, and the summary at the end says which failed.
//
//   node scripts/check-all.mjs            everything
//   node scripts/check-all.mjs --quick    skip the Rust test suites
//
// Sets the same environment as .github/workflows/ci.yml. Honours an
// existing VOLTGET_DEV_HELPERS: the real FFmpeg/yt-dlp tests need it to point
// at approved helpers (scripts/fetch-helpers.mjs builds such a folder) and
// fail without it.

import { spawnSync } from 'node:child_process'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const DESKTOP = join(ROOT, 'apps', 'desktop')
const SHELL = join(DESKTOP, 'src-tauri')
const quick = process.argv.includes('--quick')

const env = {
  ...process.env,
  RUST_MIN_STACK: '33554432',
  CARGO_PROFILE_DEV_DEBUG: '0',
  VOLTGET_REQUIRE_SEVENZIP: process.env.VOLTGET_REQUIRE_SEVENZIP ?? '1',
}

const steps = [
  ['one release version everywhere', ROOT, 'node', ['scripts/version.js']],
  ['browser extension checks', ROOT, 'node', ['scripts/check-extension.js']],
  ['browser extension tests', ROOT, 'node', ['--test', 'test-support/extension/policy.test.js', 'test-support/extension/pack.test.js', 'test-support/extension/compat.test.js']],
  ['extension behaviour tests', ROOT, 'node', ['--test', 'extensions/tests/background.test.js', 'extensions/tests/evidence.test.js', 'extensions/tests/native.test.js', 'extensions/tests/panel.test.js', 'extensions/tests/sources.test.js', 'extensions/tests/menus.test.js', 'extensions/tests/videos.test.js', 'extensions/tests/grabber.test.js']],
  ['renderer types', DESKTOP, 'npx', ['tsc', '-p', 'tsconfig.web.json', '--noEmit']],
  ['renderer tests', DESKTOP, 'npx', ['vitest', 'run']],
  ...(quick
    ? []
    : [
        ['workspace tests', ROOT, 'cargo', ['test', '--workspace', '--no-fail-fast']],
        ['stage the native messaging host', DESKTOP, 'node', ['scripts/stage-sidecars.mjs', '--debug']],
        ['renderer build', DESKTOP, 'npm', ['run', 'tauri:build-renderer']],
        ['desktop shell tests', SHELL, 'cargo', ['test', '--no-fail-fast']],
      ]),
]

const results = []
for (const [name, cwd, cmd, args] of steps) {
  console.log(`\n── ${name} ──`)
  const started = Date.now()
  const r = spawnSync(cmd, args, { cwd, env, stdio: 'inherit', shell: process.platform === 'win32' })
  results.push({ name, ok: r.status === 0, secs: Math.round((Date.now() - started) / 1000) })
}

console.log('\n── summary ──')
for (const r of results) console.log(`${r.ok ? 'PASS' : 'FAIL'}  ${r.name}  (${r.secs}s)`)
process.exit(results.every((r) => r.ok) ? 0 : 1)
