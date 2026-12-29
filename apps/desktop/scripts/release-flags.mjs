// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Source-path remapping for release builds.
 *
 * A panic location, `file!()` or a dependency's own path string in a release
 * binary would otherwise carry the build machine's absolute paths: the
 * checkout (the developer's user name and folders) and cargo's registry under
 * their profile. Remapped, the same strings read `crates\voltget-core\src\…`,
 * `apps\desktop\src-tauri\src\…` and `cargo\registry\src\…`: repository- or
 * tool-relative, the same on every machine. scripts/check-release-binaries.py
 * proves the result on the built files.
 *
 * Passed through CARGO_ENCODED_RUSTFLAGS, whose separator is 0x1f, so the
 * spaces in a checkout path survive (plain RUSTFLAGS would split them). A
 * developer's own RUSTFLAGS are kept, ours are added after them, and adding
 * twice changes nothing — tauri-build.mjs sets them and stage-sidecars.mjs,
 * which Tauri runs as beforeBuildCommand, would otherwise set them again.
 *
 * C and C++ compiled by build scripts (aws-lc's asserts, for one) embed
 * `__FILE__` too, narrow and wide, which rustc's remapping cannot reach. With
 * MSVC, `/d1trimfile:<prefix>` strips the same prefixes from it; the flags go
 * in CFLAGS and CXXFLAGS, single-quoted and read shell-style by the `cc`
 * crate (CC_SHELL_ESCAPED_FLAGS), so a prefix with spaces survives. Each
 * prefix is given in its long and its 8.3 spelling (aws-lc-sys uses the latter).
 *
 * Debug builds are not remapped: a debugger and an editor want real paths.
 */

import { spawnSync } from 'node:child_process'
import { homedir } from 'node:os'
import { dirname, join, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
/** The repository root (apps/desktop/scripts → ../../..). */
export const REPO = resolve(HERE, '..', '..', '..')

const SEP = '\x1f'
/** The static C runtime (.cargo/config.toml), restated when flags are replaced. */
const CRT_STATIC = '-Ctarget-feature=+crt-static'
/**
 * Control Flow Guard (round 105): an indirect call in a release program lands
 * on a function that is meant to be called that way, or the program ends. The
 * `cc` crate passes it on to the C and C++ it compiles (/guard:cf), and the
 * linker to the executable. scripts/check-release-binaries.py reads it back.
 */
const GUARD_CF = '-Ccontrol-flow-guard=checks'

/** `dir` with exactly one trailing separator, in both drive-letter cases. */
function prefixes(dir) {
  const d = resolve(dir)
  const withSep = d.endsWith(sep) ? d : d + sep
  const out = new Set([withSep])
  if (/^[a-zA-Z]:/.test(withSep)) {
    out.add(withSep[0].toUpperCase() + withSep.slice(1))
    out.add(withSep[0].toLowerCase() + withSep.slice(1))
  }
  return [...out]
}

/**
 * The remapping flags for this machine: the checkout to nothing (so paths are
 * repository-relative), cargo's home to `cargo\`, rustup's to `rustup\`.
 */
export function remapFlags({ repo = REPO, cargoHome, rustupHome } = {}) {
  const cargo = cargoHome ?? process.env.CARGO_HOME ?? join(homedir(), '.cargo')
  const rustup = rustupHome ?? process.env.RUSTUP_HOME ?? join(homedir(), '.rustup')
  const flags = []
  for (const p of prefixes(cargo)) flags.push(`--remap-path-prefix=${p}=cargo${sep}`)
  for (const p of prefixes(rustup)) flags.push(`--remap-path-prefix=${p}=rustup${sep}`)
  // Last: when several prefixes match, rustc applies the last one given.
  for (const p of prefixes(repo)) flags.push(`--remap-path-prefix=${p}=`)
  return flags
}

/**
 * `dir` in its 8.3 form (`C:\Users\me\CARGO~1`), or `dir` itself when it has
 * none (8.3 names disabled, not Windows, not there).
 */
export function shortPath(dir) {
  if (process.platform !== 'win32') return dir
  const r = spawnSync('cmd.exe', ['/d', '/s', '/c', `"for %I in ("${dir}") do @echo %~sI"`], {
    encoding: 'utf8',
    windowsVerbatimArguments: true,
  })
  return (r.status === 0 && r.stdout.trim()) || dir
}

/**
 * MSVC flags that strip the same prefixes from C and C++ `__FILE__`, in both
 * spellings: aws-lc-sys compiles from the 8.3 form of its folder (to stay
 * under MAX_PATH), and `/d1trimfile` compares text, not files.
 */
export function trimFlags({ repo = REPO, cargoHome, rustupHome, libtorrent, short = shortPath } = {}) {
  const cargo = cargoHome ?? process.env.CARGO_HOME ?? join(homedir(), '.cargo')
  const rustup = rustupHome ?? process.env.RUSTUP_HOME ?? join(homedir(), '.rustup')
  const dirs = [cargo, rustup, repo].flatMap((d) => [d, short(resolve(d))])
  const out = dirs.flatMap(prefixes)
  // The static libtorrent tree lives outside the checkout. The torrent shim
  // includes its headers (Boost's among them) from VOLTGET_LIBTORRENT_ROOT as
  // written, so their `__FILE__` reads `C:/…/x64-windows-static-rel\include\…`:
  // that spelling (as given, with either separator after it) is trimmed too.
  const lt = libtorrent ?? process.env.VOLTGET_LIBTORRENT_ROOT
  if (lt) {
    const bare = lt.replace(/[\\/]+$/, '')
    for (const d of [bare, bare.replace(/\\/g, '/'), resolve(bare), short(resolve(bare))]) out.push(`${d}\\`, `${d}/`)
  }
  return [...new Set(out)].map((p) => `'/d1trimfile:${p}'`)
}

/** `env` with the remapping added to whatever flags it already has. */
export function releaseEnv(env = process.env, opts = {}) {
  const existing = env.CARGO_ENCODED_RUSTFLAGS
    ? env.CARGO_ENCODED_RUSTFLAGS.split(SEP)
    : (env.RUSTFLAGS ?? '').split(/\s+/)
  const flags = existing.filter(Boolean)
  for (const f of remapFlags(opts)) if (!flags.includes(f)) flags.push(f)
  // These flags replace .cargo/config.toml's, so its static C runtime is
  // restated here: VoltGet.exe must not need a Visual C++ Redistributable.
  if (process.platform === 'win32' && !flags.includes(CRT_STATIC)) flags.push(CRT_STATIC)
  if (process.platform === 'win32' && !flags.some((f) => f.includes('control-flow-guard'))) flags.push(GUARD_CF)
  const next = { ...env, CARGO_ENCODED_RUSTFLAGS: flags.join(SEP) }
  delete next.RUSTFLAGS
  if (process.platform === 'win32') {
    next.CC_SHELL_ESCAPED_FLAGS = '1'
    for (const name of ['CFLAGS', 'CXXFLAGS']) {
      const have = (env[name] ?? '').trim()
      const add = trimFlags(opts).filter((f) => !have.includes(f))
      next[name] = [have, ...add].filter(Boolean).join(' ')
    }
  }
  return next
}
