// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The native app's production build: `cargo build --release` with source
 * paths remapped, as `apps/desktop/scripts/tauri-build.mjs` does for the
 * WebView2 build, then `scripts/check-release-binaries.py --files` on the
 * result.
 *
 *   node apps/slint-native/scripts/release-build.mjs [cargo build options…]
 *
 * Without the remapping, a panic location, `file!()` or a dependency's own
 * path string carries this machine's checkout, its cargo registry under the
 * user's profile (the user name) and the target folder. The flags are
 * release-flags.mjs's (checkout, cargo and rustup homes, the static C
 * runtime, `/d1trimfile` for C and C++). A CARGO_TARGET_DIR outside the
 * checkout is remapped and trimmed too, to `target\`: the windows Slint
 * compiles into OUT_DIR are included from there. The checker is told the
 * target folder, so a path of it left behind fails the build.
 *
 * The output folder is decided here alone: `--target-dir`, `--target`,
 * `--config`, `--manifest-path` and the CARGO_BUILD_* variables are refused,
 * and the file checked is the one cargo reports it built, which must lie in
 * that folder (a `build.target` in a user's cargo config moves it).
 */

import { spawnSync } from 'node:child_process'
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { releaseEnv, REPO, shortPath } from '../../desktop/scripts/release-flags.mjs'

const APP = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const fail = (why) => {
  console.error(`  release-build: ${why}`)
  process.exit(2)
}
const rest = process.argv.slice(2)
if (rest.some((a) => /^--(target(-dir)?|config|manifest-path|message-format)(=|$)/.test(a))) {
  fail('--target, --target-dir, --config, --manifest-path and --message-format are not taken: set CARGO_TARGET_DIR')
}
if (process.env.CARGO_BUILD_TARGET_DIR || process.env.CARGO_BUILD_TARGET) fail('unset CARGO_BUILD_TARGET_DIR / CARGO_BUILD_TARGET: set CARGO_TARGET_DIR')

const env = releaseEnv()
const target = env.CARGO_TARGET_DIR ? resolve(APP, env.CARGO_TARGET_DIR) : join(APP, 'target')
// rustc splits a remap at its last `=`; a quote would end the CFLAGS entry.
if (/[='"]/.test(target)) fail(`the target folder ${target} has = or a quote in its name`)
// On another drive `relative` gives an absolute path, not `..\…`.
const outside = (from, to) => {
  const r = relative(from, to)
  return r.startsWith('..') || isAbsolute(r)
}
// A target folder holding the checkout would remap the sources under
// `target\` (rustc applies the last prefix that matches).
if (!outside(target, REPO)) fail(`the target folder ${target} holds the checkout: choose one beside or inside it`)
if (outside(REPO, target)) {
  const cased = (p) => [p[0].toUpperCase() + p.slice(1), p[0].toLowerCase() + p.slice(1)]
  const flags = env.CARGO_ENCODED_RUSTFLAGS.split('\x1f')
  for (const p of new Set(cased(target + sep))) flags.push(`--remap-path-prefix=${p}=target${sep}`)
  env.CARGO_ENCODED_RUSTFLAGS = flags.join('\x1f')
  if (process.platform === 'win32') {
    // As release-flags.mjs trims libtorrent: long and 8.3, either separator.
    const trims = new Set([target, target.replace(/\\/g, '/'), shortPath(target)].flatMap(cased).flatMap((d) => [`${d}\\`, `${d}/`]))
    for (const name of ['CFLAGS', 'CXXFLAGS']) env[name] = [env[name], ...[...trims].map((p) => `'/d1trimfile:${p}'`)].filter(Boolean).join(' ')
  }
}
const run = (cmd, args, opts) => {
  const r = spawnSync(cmd, args, { stdio: 'inherit', ...opts })
  if (r.error) console.error(`  release-build: ${cmd} could not run: ${r.error.message}`)
  return r
}
// JSON on stdout names every artifact; the diagnostics still go to stderr.
const args = ['build', '--release', '--message-format=json-render-diagnostics', ...rest]
console.log(`  release-build: cargo ${args.join(' ')} (source paths remapped; target ${target})`)
const built = run('cargo', args, { cwd: APP, env, stdio: ['inherit', 'pipe', 'inherit'], maxBuffer: 1 << 30, encoding: 'utf8' })
if (built.status !== 0) process.exit(built.status ?? 1)
const exes = (built.stdout ?? '').split('\n').flatMap((line) => {
  try {
    const m = JSON.parse(line)
    return m.reason === 'compiler-artifact' && m.target?.name === 'VoltGet' && m.executable ? [m.executable] : []
  } catch {
    return []
  }
})
if (exes.length !== 1) fail(`cargo reported ${exes.length} VoltGet executables, not one`)
const exe = resolve(exes[0])
if (outside(target, exe)) fail(`cargo built ${exe}, outside the remapped target folder ${target}`)
console.log(`  release-build: built ${exe}`)
const checked = run('python', [join(REPO, 'scripts', 'check-release-binaries.py'), '--files', exe], {
  cwd: REPO,
  env: { ...process.env, VOLTGET_RELEASE_TARGET_DIR: target },
})
process.exit(checked.status ?? 1)
