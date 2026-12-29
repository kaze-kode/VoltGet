// SPDX-License-Identifier: AGPL-3.0-only
/**
 * `npm run tauri:build`: the production build, with source paths remapped
 * (release-flags.mjs) for every cargo build it runs — the sidecars Tauri
 * builds through beforeBuildCommand as well as VoltGet.exe itself.
 *
 *   node scripts/tauri-build.mjs --media-cache <verified helper cache> [tauri build options…]
 *   node scripts/tauri-build.mjs --no-media [tauri build options…]   (not a release)
 *
 * This makes the LEGACY WebView2 app and its NSIS bundle. It is not VoltGet's
 * release path: the release is VoltGet Setup, made by
 * apps/installer/scripts/build-setup.mjs. So that an NSIS installer is never
 * made (and mistaken for a release) by habit, this script refuses to run
 * without --legacy-nsis.
 *
 * The installer carries the media helpers (FFmpeg, yt-dlp, QuickJS) in
 * media\ beside VoltGet.exe. They are staged first from a verified local
 * cache by ../../scripts/stage-media.mjs, which checks every pinned SHA-256
 * and writes the notices, then added to the bundle through
 * src-tauri/tauri.media.conf.json (merged over tauri.conf.json, so a debug
 * build never needs them). Without --media-cache (or VOLTGET_MEDIA_CACHE)
 * the build stops: a release without its helpers cannot do what it offers.
 *
 * Then `python ../../scripts/check-release-binaries.py` proves the result.
 */

import { spawnSync } from 'node:child_process'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { releaseEnv } from './release-flags.mjs'

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const REPO = resolve(DESKTOP, '..', '..')
const rest = process.argv.slice(2)
const take = (name) => {
  const i = rest.indexOf(name)
  if (i < 0) return null
  const v = rest[i + 1]
  rest.splice(i, 2)
  return v
}
const legacy = rest.includes('--legacy-nsis')
if (legacy) rest.splice(rest.indexOf('--legacy-nsis'), 1)
if (!legacy) {
  console.error(
    '  tauri-build: this builds the legacy WebView2 app with its NSIS bundle, which is not a VoltGet release.\n' +
      '  The release installer is VoltGet Setup: node apps/installer/scripts/build-setup.mjs\n' +
      '  To build the legacy bundle on purpose (reference only, never distributed), add --legacy-nsis.',
  )
  process.exit(2)
}
const noMedia = rest.includes('--no-media')
if (noMedia) rest.splice(rest.indexOf('--no-media'), 1)
const cache = take('--media-cache') ?? process.env.VOLTGET_MEDIA_CACHE ?? null

const args = ['tauri', 'build']
if (noMedia) {
  console.warn('  tauri-build: --no-media — this installer has NO media helpers and is not a release')
} else {
  if (!cache) {
    console.error('  tauri-build: give --media-cache <verified helper cache> (or VOLTGET_MEDIA_CACHE), or --no-media for a non-release build')
    process.exit(2)
  }
  const stage = spawnSync('node', [join(REPO, 'scripts', 'stage-media.mjs'), '--cache', cache, '--out', join(DESKTOP, 'media-stage')], { stdio: 'inherit' })
  if (stage.status !== 0) {
    console.error('  tauri-build: the media helpers could not be staged; nothing was built')
    process.exit(stage.status ?? 1)
  }
  args.push('--config', join('src-tauri', 'tauri.media.conf.json'))
}
args.push(...rest)
console.log(`  tauri-build: npx ${args.join(' ')} (source paths remapped)`)
const r = spawnSync('npx', args, { cwd: DESKTOP, env: releaseEnv(), stdio: 'inherit', shell: true })
process.exit(r.status ?? 1)
