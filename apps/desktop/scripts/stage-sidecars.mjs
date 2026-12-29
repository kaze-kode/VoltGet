// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Build and stage the binaries the Tauri bundle ships beside VoltGet.exe.
 *
 * The Native Messaging host and the voltget-cli command line (which talks to a
 * running VoltGet over the local API). The desktop app looks for
 * `voltget-nm-host.exe` next to its own executable and a release build refuses
 * to serve any browser without it (fail closed), so a package without the host
 * is a package whose browser integration cannot work. Tauri copies an
 * `externalBin` entry named `<name>-<target-triple>.exe` into the install
 * directory as `<name>.exe`, which is exactly the layout the app expects.
 *
 * A release build remaps source paths (release-flags.mjs), so no build-machine
 * path reaches a shipped binary.
 *
 * The host is **built here**, every time, and the staged copy is verified
 * afterwards. A developer's months-old binary must never be packaged silently,
 * and a missing one must stop the build rather than produce an installer that
 * looks complete.
 *
 *   node scripts/stage-sidecars.mjs [--debug]
 */

import { execFileSync } from 'node:child_process'
import { copyFileSync, mkdirSync, rmSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { releaseEnv } from './release-flags.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const DESKTOP = resolve(HERE, '..')
const REPO = resolve(DESKTOP, '..', '..')
const HOST = 'voltget-nm-host'
const OUT_DIR = join(DESKTOP, 'src-tauri', 'binaries')
// Where cargo puts what it builds: CARGO_TARGET_DIR when set (one per
// checkout, as the build rule asks), the repository's target otherwise.
const TARGET = process.env.CARGO_TARGET_DIR ? resolve(process.env.CARGO_TARGET_DIR) : join(REPO, 'target')

const debug = process.argv.includes('--debug')
const profile = debug ? 'debug' : 'release'

function fail(message) {
  console.error(`\n  stage-sidecars: ${message}\n`)
  process.exit(1)
}

/** The triple Tauri appends to a sidecar's file name. */
function hostTriple() {
  const out = execFileSync('rustc', ['-vV'], { encoding: 'utf8' })
  const line = out.split('\n').find((l) => l.startsWith('host:'))
  if (!line) fail('could not read the target triple from `rustc -vV`')
  return line.slice('host:'.length).trim()
}

const triple = hostTriple()

/**
 * What ships, and under which name. The command line is `voltget-cli.exe`,
 * built under that name too: Windows file names ignore case, and a
 * `voltget.exe` in the target folder was `VoltGet.exe`, the app itself.
 */
const SIDECARS = [
  { pkg: HOST, bin: HOST, name: HOST, why: 'a native messaging host' },
  { pkg: 'voltget-cli', bin: 'voltget-cli', name: 'voltget-cli', why: 'the voltget-cli command line' }
]

console.log(`  stage-sidecars: building ${SIDECARS.map((s) => s.pkg).join(', ')} (${profile}) for ${triple}`)
try {
  execFileSync('cargo', ['build', ...SIDECARS.flatMap((s) => ['-p', s.pkg]), ...(debug ? [] : ['--release'])], {
    cwd: REPO,
    env: debug ? process.env : releaseEnv(),
    stdio: 'inherit'
  })
} catch {
  fail(`could not build the sidecars. The package would have shipped without ${SIDECARS.map((s) => s.why).join(' or ')}.`)
}

mkdirSync(OUT_DIR, { recursive: true })
for (const s of SIDECARS) {
  const built = join(TARGET, profile, `${s.bin}.exe`)
  const staged = join(OUT_DIR, `${s.name}-${triple}.exe`)
  let fresh
  try {
    fresh = statSync(built)
  } catch {
    fail(`${s.pkg} was not produced at ${built}`)
  }
  // Replace rather than overwrite: a running copy would otherwise leave a
  // half-copied file that still looks staged.
  rmSync(staged, { force: true })
  copyFileSync(built, staged)
  const after = statSync(staged)
  if (after.size !== fresh.size) fail(`the staged ${s.name} does not match the one just built`)
  const age = (Date.now() - fresh.mtimeMs) / 1000
  console.log(`  stage-sidecars: staged ${staged} (${(after.size / 1024).toFixed(0)} KiB, built ${age.toFixed(0)}s ago)`)
}
