#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Stage the media helpers VoltGet ships (scripts/media-bundle.json) into
// <out>/media/, beside where VoltGet.exe is staged for the installer.
//
//   node scripts/stage-media.mjs --cache <verified helper cache> --out <stage dir> [--platform windows|linux]
//
// * --platform linux (the default is windows) stages scripts/media-bundle.linux.json
//   instead, for the Linux packages: every file mode 0755 (set here, and
//   recorded in manifest.json for the package to keep), NOTICE.txt with
//   Unix line ends and paths.
// * Copies only from a local cache laid out like the development cache
//   (<cache>/<dev_folder>/<file>); never downloads.
// * Every file must match its pinned SHA-256 before and after the copy; any
//   mismatch or missing file stops the stage with nothing half-written
//   (staged into media.tmp, renamed at the end).
// * Writes media/LICENSES/ (the licence texts), media/NOTICE.txt (versions,
//   licences, where each binary and its corresponding source come from) and
//   media/manifest.json (every file and its SHA-256, for the installer's
//   payload and for audits).
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const args = process.argv.slice(2)
const opt = (n) => (args.includes(n) ? args[args.indexOf(n) + 1] : null)
const cache = opt('--cache')
const out = opt('--out')
const platform = opt('--platform') ?? 'windows'
const linux = platform === 'linux'
if (!cache || !out || !['windows', 'linux'].includes(platform)) {
  console.error('usage: stage-media.mjs --cache <verified helper cache> --out <stage dir> [--platform windows|linux]')
  process.exit(2)
}
const bundle = JSON.parse(fs.readFileSync(path.join(repo, 'scripts', linux ? 'media-bundle.linux.json' : 'media-bundle.json'), 'utf8'))
const sha = (p) => createHash('sha256').update(fs.readFileSync(p)).digest('hex')

const tmp = path.join(out, 'media.tmp')
const final = path.join(out, 'media')
fs.rmSync(tmp, { recursive: true, force: true })
fs.mkdirSync(path.join(tmp, 'LICENSES'), { recursive: true })
const manifest = { generated: new Date().toISOString(), tools: [] }
const problems = []
for (const tool of bundle.tools) {
  const from = path.join(cache, ...tool.dev_folder.split('/'))
  const to = path.join(tmp, tool.id)
  fs.mkdirSync(to, { recursive: true })
  const files = []
  for (const f of tool.files) {
    const src = path.join(from, f.name)
    if (!fs.existsSync(src)) {
      problems.push(`${tool.id}: missing ${f.name} in ${from}`)
      continue
    }
    if (sha(src) !== f.sha256) {
      problems.push(`${tool.id}: ${f.name} is not the pinned build`)
      continue
    }
    const dst = path.join(to, f.name)
    fs.mkdirSync(path.dirname(dst), { recursive: true })
    fs.copyFileSync(src, dst)
    if (sha(dst) !== f.sha256) problems.push(`${tool.id}: ${f.name} changed while copied`)
    if (linux) {
      fs.chmodSync(dst, 0o755)
      files.push({ path: `${tool.id}/${f.name}`, sha256: f.sha256, bytes: fs.statSync(dst).size, mode: '0755' })
    } else {
      files.push({ path: `${tool.id}/${f.name}`, sha256: f.sha256, bytes: fs.statSync(dst).size })
    }
  }
  for (const l of tool.license_files) {
    fs.copyFileSync(path.join(repo, 'assets', 'licenses', 'media', l), path.join(tmp, 'LICENSES', l))
  }
  manifest.tools.push({ id: tool.id, name: tool.name, version: tool.version, license: tool.license, files })
}
if (problems.length) {
  fs.rmSync(tmp, { recursive: true, force: true })
  console.error('stage-media: refused\n  ' + problems.join('\n  '))
  process.exit(1)
}

// Who answers the written offer below: the owner's public contact, given from outside. Never invented here.
const contact = (process.env.VOLTGET_SOURCE_CONTACT ?? '').trim()
if (!contact) console.warn('stage-media: VOLTGET_SOURCE_CONTACT is not set; the source offer names KazeKode without an address. Not for publication.')

// The files beside the executable by name, those in folders of their own (yt-dlp's _internal) by number.
function listed(t) {
  const inside = new Map()
  for (const f of t.files.filter((f) => f.name.includes('/'))) inside.set(f.name.split('/')[0], (inside.get(f.name.split('/')[0]) ?? 0) + 1)
  return [...t.files.filter((f) => !f.name.includes('/')).map((f) => f.name), ...[...inside].map(([d, n]) => `${n} files in ${d}`)].join(', ') + (inside.size ? ' (each in manifest.json)' : '')
}

const notice = [
  'Third-party programs installed with VoltGet in this folder',
  '=========================================================',
  '',
  'VoltGet runs these as separate programs, with fixed arguments, to combine,',
  'convert and check downloaded media and to read video sites. They are not',
  'part of VoltGet and keep their own licences. VoltGet checks each file',
  'against the exact build listed here before every use.',
  '',
  ...bundle.tools.flatMap((t) => [
    `${t.name} ${t.version}`,
    `  Licence: ${t.license}`,
    `  Licence texts: ${t.license_files.map((l) => (linux ? 'LICENSES/' : 'LICENSES\\') + l).join(', ')}`,
    `  This build: ${t.source}`,
    `  Source code: ${t.corresponding_source}`,
    `  Files: ${listed(t)}`,
    ''
  ]),
  'Written offer: for at least three years from the date you received this',
  'copy of VoltGet, the corresponding source code of any program above that is',
  'licensed under the GNU GPL or LGPL is available on request at no charge',
  'beyond the cost of providing it, from KazeKode, the publisher of VoltGet' + (contact ? ':' : '.'),
  ...(contact ? [contact] : []),
  ''
].join(linux ? '\n' : '\r\n')
fs.writeFileSync(path.join(tmp, 'NOTICE.txt'), notice)
fs.writeFileSync(path.join(tmp, 'manifest.json'), JSON.stringify(manifest, null, 2))
fs.rmSync(final, { recursive: true, force: true })
fs.renameSync(tmp, final)
const total = manifest.tools.flatMap((t) => t.files).reduce((a, f) => a + f.bytes, 0)
console.log(`stage-media: ${manifest.tools.length} tools, ${manifest.tools.flatMap((t) => t.files).length} files, ${(total / 1e6).toFixed(1)} MB → ${final}`)
