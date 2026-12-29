// SPDX-License-Identifier: AGPL-3.0-only
// ENG-081 S-9 and GUI-071, the development half, in the D16 session (D16-RUNBOOK.md §3):
//   ENG-081: "Debug build status read leaves HKCU and manifest dir byte-identical ... W3 (D16): real S-9 reg export +
//            manifest hashes before/after".
//   GUI-071: "Dev build with VOLTGET_DEV_DATA: opening Options > Browser and focusing it 10x leaves HKCU and manifests
//            byte-identical".
// The app is a DEBUG build of the integration HEAD after the W3 merge (S3 2026-10-22; build 11.2 predates prepare()),
// on scratch data (VOLTGET_DEV_DATA). It registers nothing, so only the D16 session itself is required
// (fixtures.d16Session). The run lasts at least --min-seconds (default 75 s), so the status bar's own status read
// (StatusBar.tsx: every 30 s) happens at least twice besides the Options page.
//
//   node test-support/e2e/s9-dev.mjs --exe <debug VoltGet.exe> --sha256 <sha> --evidence <dir> [--focus 10]
//        [--min-seconds 75]
// Run OUTSIDE the Claude package (d16-step.ps1 through v2-wmi-run.ps1): the snapshots must be the owner's real HKCU and
// %LOCALAPPDATA%. Exit 0 = byte-identical; 1 = changed or failed; 4 = VOID (physical input).
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { sleep } from './fixtures.mjs'
import { VoidRun, startW3qa, workDir } from './w3qa-app.mjs'

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const NM_STATE = path.join(REPO, 'test-support', 'layout', 'nm-state.ps1')
const KEYS = [
  'Software\\Google\\Chrome\\NativeMessagingHosts\\com.voltget.native',
  'Software\\Microsoft\\Edge\\NativeMessagingHosts\\com.voltget.native',
  'Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\com.voltget.native',
  'Software\\Chromium\\NativeMessagingHosts\\com.voltget.native',
  'Software\\Vivaldi\\NativeMessagingHosts\\com.voltget.native',
  'Software\\Opera Software\\NativeMessagingHosts\\com.voltget.native',
  'Software\\Mozilla\\NativeMessagingHosts\\com.voltget.native'
]
const argv = process.argv.slice(2)
const opt = (n, d) => (argv.indexOf(n) >= 0 ? argv[argv.indexOf(n) + 1] : d)
const exe = opt('--exe')
const sha256 = opt('--sha256')
const evidence = opt('--evidence')
const focusN = Number(opt('--focus', '10'))
const minSeconds = Number(opt('--min-seconds', '75'))
if (!exe || !sha256 || !evidence) {
  console.error('usage: s9-dev.mjs --exe <debug VoltGet.exe> --sha256 <sha> --evidence <dir> [--focus 10] [--min-seconds 75]')
  process.exit(2)
}
fs.mkdirSync(evidence, { recursive: true })
fs.writeFileSync(
  path.join(evidence, 'README.txt'),
  [
    'CONTAINS OWNER REGISTRY VALUES - LOCAL ONLY.',
    "The before-/after-key*.reg files are reg export of the owner's real VoltGet native-messaging keys (as the D16",
    'guard backup). Keep them on this machine; never copy, publish or attach them.',
    ''
  ].join('\r\n')
)
const log = (...a) => {
  const line = `${new Date().toISOString()} ${a.map((x) => (typeof x === 'string' ? x : JSON.stringify(x))).join(' ')}`
  console.log(line)
  fs.appendFileSync(path.join(evidence, 's9-dev.log'), line + '\n')
}

/** The 7 keys as `reg export` writes them (or "absent"), and the manifest folder by nm-state.ps1 (read-only). */
function snapshot(tag) {
  const keys = KEYS.map((k, i) => {
    const out = path.join(evidence, `${tag}-key${i + 1}.reg`)
    try {
      execFileSync('reg', ['export', `HKCU\\${k}`, out, '/y'], { stdio: 'ignore' })
      return { key: k, file: path.basename(out), bytes: fs.readFileSync(out) }
    } catch {
      return { key: k, file: null, bytes: null } // absent
    }
  })
  const nm = path.join(evidence, `${tag}-nm-state.txt`)
  execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', NM_STATE, '-Out', nm], { stdio: 'ignore' })
  // Everything but the time of the reading must be the same (gate-step.sh does the same; BOM first).
  const reading = fs.readFileSync(nm, 'utf8').replace(/^﻿/, '').split(/\r?\n/).filter((l) => !l.startsWith('utc ')).join('\n')
  return { keys, reading }
}

function compare(a, b) {
  const diffs = []
  a.keys.forEach((k, i) => {
    const o = b.keys[i]
    if ((k.bytes === null) !== (o.bytes === null) || (k.bytes && !k.bytes.equals(o.bytes))) diffs.push(`key ${k.key}: ${k.bytes ? 'present' : 'absent'} -> ${o.bytes ? 'present' : 'absent'}${k.bytes && o.bytes ? ' (contents differ)' : ''}`)
  })
  if (a.reading !== b.reading) diffs.push('nm-state.ps1 reading differs (manifest folder or keys)')
  return diffs
}

async function main() {
  const work = workDir('s9')
  const data = path.join(work, 'data')
  fs.mkdirSync(data, { recursive: true })
  const before = snapshot('before')
  log('before', { keys_present: before.keys.filter((k) => k.bytes).length })
  const t0 = Date.now()
  const app = await startW3qa({ exe, sha256, log, env: { VOLTGET_DEV_DATA: data }, requireHost: false })
  const steps = []
  let verdict = { ok: false }
  try {
    // Options › Browser & Clipboard (options.page.browserClipboard; "Browser Integration" was a stale label, D16 B2
    // 2026-10-22), by real clicks: "Tools", "Options…", "Browser & Clipboard".
    const tools = await app.click(app.main.hwnd, { name: '^Tools$' }, 15000)
    if (!tools.ok) throw new Error('UI PATH TO CONFIRM: menu bar "Tools" not found: ' + tools.why)
    const opts = await app.click(app.main.hwnd, { name: '^Options' }, 5000)
    if (!opts.ok) throw new Error('UI PATH TO CONFIRM: "Options…" not found in Tools: ' + opts.why)
    const ow = await app.waitWindow((w) => /^Options/.test(w.title), 20000, 'the Options window')
    const page = await app.click(ow.hwnd, { name: '^Browser & Clipboard$' }, 10000)
    if (!page.ok) throw new Error('UI PATH TO CONFIRM: Options page "Browser & Clipboard" not found: ' + page.why)
    steps.push('Options > Browser & Clipboard opened')
    // Focus it N times: main forward (its Help menu opened and closed by Escape), then Options again.
    for (let i = 1; i <= focusN; i++) {
      const m = await app.click(app.main.hwnd, { name: '^Help$' }, 5000)
      await app.press(app.main.hwnd, 27)
      const o = await app.click(ow.hwnd, { name: '^Browser & Clipboard$' }, 5000)
      steps.push(`focus ${i}: main ${m.ok}, Options ${o.ok}`)
      if (!m.ok || !o.ok) throw new Error(`focus ${i} failed: main ${m.why ?? 'ok'}, Options ${o.why ?? 'ok'}`)
      await sleep(1500)
    }
    // Long enough for the status bar's own status reads (every 30 s) as well.
    while (Date.now() - t0 < minSeconds * 1000) await sleep(1000)
    steps.push(`ran ${Math.round((Date.now() - t0) / 1000)} s`)
  } catch (e) {
    verdict.error = e.message
    if (e instanceof VoidRun) verdict.void = true
  } finally {
    const stop = await app.stop().catch((e) => ({ error: e.message }))
    const after = snapshot('after')
    const diffs = compare(before, after)
    verdict = { ...verdict, ok: !verdict.error && diffs.length === 0, byte_identical: diffs.length === 0, diffs, steps, stop, exe, sha256, dev_data: data, seconds: Math.round((Date.now() - t0) / 1000) }
    fs.writeFileSync(path.join(evidence, 's9-dev.verdict.json'), JSON.stringify(verdict, null, 2))
    log('verdict', { ok: verdict.ok, byte_identical: verdict.byte_identical, diffs, error: verdict.error ?? null })
  }
  process.exit(verdict.void ? 4 : verdict.ok ? 0 : 1)
}

main().catch((e) => {
  log('ERROR', e.message)
  process.exit(e instanceof VoidRun ? 4 : 1)
})
