#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Fetch the media helpers the tests that prove real FFmpeg / yt-dlp behaviour
// need, at exactly their pinned builds, into a cache laid out as
// VOLTGET_DEV_HELPERS expects (<cache>/<dev_folder>/<file>; docs/MEDIA-HELPERS.md).
//
//   node scripts/fetch-helpers.mjs --out <cache dir> [--verify-only] [--platform windows|linux]
//
// * What is fetched: every tool in scripts/media-bundle.json (what VoltGet
//   ships) and scripts/media-dev-helpers.json (approved for development and
//   tests only), from the `source` each names. With --platform linux (the
//   default is windows): every tool in scripts/media-bundle.linux.json.
// * A source is a .zip, a .tar.xz (.tar.gz, .tar.bz2, .tar) or the single
//   file itself. When a tool pins its `source_sha256`, the download must
//   match it before anything is unpacked.
// * On Linux every cached file is made executable (mode 0755).
// * --from <dir> takes each source from a folder of files already downloaded
//   from those same addresses (found by the source's file name, anywhere
//   under it) instead of the network; every check is the same.
// * Every file must match its pinned SHA-256; anything else (a missing file,
//   another build, an archive that changed upstream) stops the fetch with an
//   error and nothing of that tool written. A tool already in the cache with
//   every file matching is left as it is and not fetched again.
// * --verify-only fetches nothing: it checks the cache and fails on anything
//   missing or different.
// * Prints every file's identity (tool, version, file, SHA-256) at the end.
import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const args = process.argv.slice(2)
const opt = (n) => (args.includes(n) ? args[args.indexOf(n) + 1] : null)
const out = opt('--out')
const verifyOnly = args.includes('--verify-only')
const platform = opt('--platform') ?? 'windows'
const from = opt('--from')
if (!out || !path.isAbsolute(out) || !['windows', 'linux'].includes(platform) || (from !== null && !path.isAbsolute(from))) {
  console.error('usage: fetch-helpers.mjs --out <absolute cache dir> [--verify-only] [--platform windows|linux] [--from <absolute download dir>]')
  process.exit(2)
}
const read = (f) => JSON.parse(fs.readFileSync(path.join(repo, 'scripts', f), 'utf8')).tools
const tools = platform === 'linux' ? read('media-bundle.linux.json') : [...read('media-bundle.json'), ...read('media-dev-helpers.json')]
const sha = (p) => createHash('sha256').update(fs.readFileSync(p)).digest('hex')
const matches = (dir, tool) => tool.files.every((f) => fs.existsSync(path.join(dir, f.name)) && sha(path.join(dir, f.name)) === f.sha256)

// Every file under `dir`, by name; a name found twice is ambiguous and refused.
function byName(dir) {
  const found = new Map()
  const walk = (d) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name)
      if (e.isDirectory()) walk(p)
      else found.set(e.name, found.has(e.name) ? null : p)
    }
  }
  walk(dir)
  return found
}

async function download(url, to) {
  const r = await fetch(url, { redirect: 'follow' })
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`)
  fs.writeFileSync(to, Buffer.from(await r.arrayBuffer()))
}

const problems = []
const identities = []
const work = path.join(out, '.fetch')
for (const tool of tools) {
  const dir = path.join(out, ...tool.dev_folder.split('/'))
  if (fs.existsSync(dir) && matches(dir, tool)) {
    tool.files.forEach((f) => identities.push(`${tool.id} ${tool.version} ${f.name} ${f.sha256} (cached)`))
    continue
  }
  if (verifyOnly) {
    problems.push(`${tool.id} ${tool.version}: not in the cache with its pinned files (${dir})`)
    continue
  }
  try {
    fs.rmSync(work, { recursive: true, force: true })
    fs.mkdirSync(work, { recursive: true })
    const name = decodeURIComponent(new URL(tool.source).pathname.split('/').pop())
    const fetched = path.join(work, name)
    if (from) {
      const local = byName(from).get(name)
      if (!local) throw new Error(`${name} is ${byName(from).has(name) ? 'in ' + from + ' twice' : 'not in ' + from}`)
      console.log(`taking ${tool.id} ${tool.version} from ${local} (downloaded from ${tool.source})`)
      fs.copyFileSync(local, fetched)
    } else {
      console.log(`fetching ${tool.id} ${tool.version} from ${tool.source}`)
      await download(tool.source, fetched)
    }
    if (tool.source_sha256) {
      const got = sha(fetched)
      if (got !== tool.source_sha256) throw new Error(`${name} is not the pinned download (${got})`)
    }
    let files
    if (name.toLowerCase().endsWith('.zip') || /\.tar(\.(xz|gz|bz2))?$/.test(name.toLowerCase())) {
      const unpacked = path.join(work, 'unpacked')
      fs.mkdirSync(unpacked)
      // Windows' own tar (bsdtar, Windows 10 and later) reads zip. Named by
      // its full path: a GNU tar earlier on PATH (Git's) reads neither zip
      // nor a path with a drive letter.
      const tar = process.platform === 'win32' ? path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe') : 'tar'
      const t = spawnSync(tar, ['-xf', fetched, '-C', unpacked], { stdio: 'inherit' })
      if (t.status !== 0) throw new Error(`${name} could not be unpacked`)
      files = byName(unpacked)
      // A file pinned with its folder (yt-dlp's _internal/...) is taken from exactly there.
      for (const f of tool.files) {
        const at = path.join(unpacked, ...f.name.split('/'))
        if (fs.existsSync(at)) files.set(f.name, at)
      }
    } else {
      if (tool.files.length !== 1) throw new Error(`${name} is one file; ${tool.id} pins ${tool.files.length}`)
      files = new Map([[tool.files[0].name, fetched]])
    }
    const staged = `${dir}.tmp`
    fs.rmSync(staged, { recursive: true, force: true })
    fs.mkdirSync(staged, { recursive: true })
    for (const f of tool.files) {
      const src = files.get(f.name)
      if (!src) throw new Error(`${f.name} is ${files.has(f.name) ? 'in it twice' : 'not in it'}`)
      const got = sha(src)
      if (got !== f.sha256) throw new Error(`${f.name} is not the pinned build (${got})`)
      fs.mkdirSync(path.dirname(path.join(staged, f.name)), { recursive: true })
      fs.copyFileSync(src, path.join(staged, f.name))
      if (platform === 'linux') fs.chmodSync(path.join(staged, f.name), 0o755)
    }
    if (!matches(staged, tool)) throw new Error('a file changed while it was copied')
    fs.rmSync(dir, { recursive: true, force: true })
    fs.mkdirSync(path.dirname(dir), { recursive: true })
    fs.renameSync(staged, dir)
    tool.files.forEach((f) => identities.push(`${tool.id} ${tool.version} ${f.name} ${f.sha256}`))
  } catch (e) {
    fs.rmSync(`${dir}.tmp`, { recursive: true, force: true })
    problems.push(`${tool.id} ${tool.version}: ${e.message}`)
  }
}
fs.rmSync(work, { recursive: true, force: true })
console.log(identities.join('\n'))
if (problems.length) {
  console.error('fetch-helpers: refused\n  ' + problems.join('\n  '))
  process.exit(1)
}
console.log(`fetch-helpers: ${identities.length} files, every one the pinned build, in ${out}`)
