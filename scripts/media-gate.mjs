#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Bounded, honest gate runner for the media program (owner directive 07).
//
//   node scripts/media-gate.mjs <gate> [--evidence <dir>] [--cap-min 55] [--build-only] [--only <id,id>]
//
// * Every cargo invocation is capped (default 55 min, never more than 60).
//   A timeout kills the whole process tree and is reported as TIMEOUT, not a pass.
// * Per case: PASS / FAIL / SKIPPED (cargo "ignored") / BLOCKED (the binary did not
//   build or run). A skipped mandatory case is never counted as passed.
// * A group that needs real helpers is INVALID unless the run recorded the identity
//   of every helper it used (crates/voltget-helpers/src/evidence.rs).
// * The report names the exact source: commit, tree, and a hash of any uncommitted
//   diff (a dirty tree is allowed for development runs, and flagged).
//
// Gates are defined in scripts/media-gates.json.
import { spawn, execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const args = process.argv.slice(2)
const opt = (name, def) => {
  const i = args.indexOf(name)
  return i >= 0 ? args[i + 1] : def
}
const gateName = args[0]
const defs = JSON.parse(fs.readFileSync(path.join(repo, 'scripts', 'media-gates.json'), 'utf8'))
if (!gateName || !defs[gateName]) {
  console.error(`usage: media-gate.mjs <${Object.keys(defs).join('|')}> [--evidence dir] [--cap-min n] [--build-only] [--only ids]`)
  process.exit(2)
}
const capMin = Math.min(60, Number(opt('--cap-min', '55')))
const only = opt('--only', '') ? new Set(opt('--only', '').split(',')) : null
const buildOnly = args.includes('--build-only')

const git = (...a) => execFileSync('git', a, { cwd: repo, encoding: 'utf8' }).trim()
const commit = git('rev-parse', 'HEAD')
const tree = git('rev-parse', 'HEAD^{tree}')
const porcelain = git('status', '--porcelain', '--untracked-files=normal')
const diff = execFileSync('git', ['diff', 'HEAD', '--binary'], { cwd: repo, maxBuffer: 1 << 30 })
const untracked = git('ls-files', '--others', '--exclude-standard')
  .split('\n')
  .filter(Boolean)
  .sort()
const untrackedHash = createHash('sha256')
for (const f of untracked) {
  untrackedHash.update(f + '\0')
  try {
    untrackedHash.update(fs.readFileSync(path.join(repo, f)))
  } catch (_) {}
}
const fingerprint = {
  commit,
  tree,
  dirty: porcelain.length > 0,
  diff_sha256: createHash('sha256').update(diff).digest('hex'),
  untracked_files: untracked.length,
  untracked_sha256: untrackedHash.digest('hex'),
}

const stamp = new Date().toISOString().replace(/[:.]/g, '-')
const evidenceRoot = opt('--evidence', process.env.VOLTGET_EVIDENCE_ROOT || path.join(repo, '..', 'video-scratch', 'evidence'))
const out = path.join(evidenceRoot, `${gateName}`, `${stamp}-${commit.slice(0, 8)}${fingerprint.dirty ? '-dirty' : ''}`)
fs.mkdirSync(out, { recursive: true })

function killTree(pid) {
  try {
    execFileSync('taskkill', ['/PID', String(pid), '/T', '/F'], { stdio: 'ignore' })
  } catch (_) {}
}

/** Run one cargo invocation under the cap; resolve with its output and outcome. */
function runCargo(cargoArgs, logName, env) {
  return runCapped('cargo', cargoArgs, logName, env, repo)
}

/** Run one command under the cap; resolve with its output and outcome. */
function runCapped(command, commandArgs, logName, env, cwd) {
  return new Promise((resolve) => {
    const log = fs.createWriteStream(path.join(out, logName))
    const started = Date.now()
    const child = spawn(command, commandArgs, { cwd, env: { ...process.env, ...env }, windowsHide: true })
    let text = ''
    const take = (d) => {
      const s = d.toString()
      text += s
      log.write(s)
    }
    child.stdout.on('data', take)
    child.stderr.on('data', take)
    let timedOut = false
    const timer = setTimeout(() => {
      timedOut = true
      killTree(child.pid)
    }, capMin * 60_000)
    child.on('close', (code) => {
      clearTimeout(timer)
      log.end()
      resolve({ code, text, timedOut, seconds: (Date.now() - started) / 1000 })
    })
  })
}

function parseCases(text) {
  const cases = []
  for (const line of text.split(/\r?\n/)) {
    const m = /^test (\S+) \.\.\. (ok|FAILED|ignored)(?:, (.*))?$/.exec(line.trim())
    if (m) cases.push({ name: m[1], status: m[2] === 'ok' ? 'PASS' : m[2] === 'FAILED' ? 'FAIL' : 'SKIPPED', note: m[3] || '' })
  }
  return cases
}

/** Cases from `node --test --test-reporter=junit`: one per leaf test. */
function parseJunit(text) {
  const cases = []
  const re = /<testcase\b([^>]*?)(\/>|>([\s\S]*?)<\/testcase>)/g
  for (const m of text.matchAll(re)) {
    const attr = (n) => (new RegExp(`\\b${n}="([^"]*)"`).exec(m[1]) || [])[1] || ''
    const body = m[3] || ''
    const file = path.basename(attr('file'))
    const status = /<failure\b/.test(body) ? 'FAIL' : /<skipped\b/.test(body) ? 'SKIPPED' : 'PASS'
    cases.push({ name: `${file} :: ${attr('name')}`, status, note: '' })
  }
  return cases
}

/** A group of Node tests (the browser extension): no build step. */
async function runNodeGroup(g, group) {
  const cwd = path.join(repo, g.cwd || '.')
  const files = g.node.map((f) => path.join(repo, f))
  const run = await runCapped(process.execPath, ['--test', '--test-reporter=junit', ...files], `${g.id}.test.log`, baseEnv, cwd)
  group.build_seconds = 0
  group.test_seconds = run.seconds
  group.cases = parseJunit(run.text)
  return run
}

const gate = defs[gateName]
const report = { gate: gateName, title: gate.title, started: new Date().toISOString(), cap_minutes: capMin, fingerprint, groups: [] }
// RUST_MIN_STACK as scripts/check-all.mjs sets it: a #[tokio::test] future
// lives on the test thread's stack, and debug-build media futures outgrow the
// default 2 MiB (the app spawns its jobs, so they live on the heap).
const baseEnv = { VOLTGET_EVIDENCE_DIR: out, CARGO_TERM_COLOR: 'never', RUST_MIN_STACK: '33554432' }

/** The helper records, and how many lines were not whole records. */
function helperRecords() {
  const file = path.join(out, 'helpers.jsonl')
  const lines = fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split('\n').filter(Boolean) : []
  const records = []
  let broken = 0
  for (const l of lines) {
    try {
      records.push(JSON.parse(l))
    } catch (_) {
      broken++
    }
  }
  return { records, broken }
}

for (const g of gate.groups) {
  if (only && !only.has(g.id)) continue
  if (g.node) {
    const group = { id: g.id, package: 'node', target: g.node.map((f) => path.basename(f)).join(' '), needs_helpers: false }
    if (buildOnly) {
      group.outcome = 'BUILT'
      group.cases = []
      report.groups.push(group)
      continue
    }
    const run = await runNodeGroup(g, group)
    const counts = { PASS: 0, FAIL: 0, SKIPPED: 0 }
    for (const c of group.cases) counts[c.status]++
    group.counts = counts
    if (run.timedOut) {
      group.outcome = 'TIMEOUT'
      group.reason = `exceeded ${capMin} min; cases without a result are not passes`
    } else if (group.cases.length === 0) {
      group.outcome = 'BLOCKED'
      group.reason = 'no test results (node did not run the files)'
    } else if (counts.FAIL > 0 || run.code !== 0) {
      group.outcome = 'FAIL'
    } else if (counts.SKIPPED > 0 && g.mandatory !== false) {
      group.outcome = 'INCOMPLETE'
      group.reason = `${counts.SKIPPED} mandatory case(s) skipped`
    } else {
      group.outcome = 'PASS'
    }
    report.groups.push(group)
    continue
  }
  const cargoTarget = ['-p', g.package, ...(g.lib ? ['--lib'] : []), ...(g.test ? ['--test', g.test] : []), ...(g.features ? ['--features', g.features] : []), '-j', '2']
  const group = { id: g.id, package: g.package, target: g.test || (g.lib ? 'lib' : 'all'), needs_helpers: !!g.needsHelpers }
  // Build first, under its own cap: a build failure blocks the group, it is not a test failure.
  const build = await runCargo(['test', ...cargoTarget, '--no-run'], `${g.id}.build.log`, baseEnv)
  group.build_seconds = build.seconds
  if (build.timedOut || build.code !== 0) {
    group.outcome = build.timedOut ? 'TIMEOUT' : 'BLOCKED'
    group.reason = build.timedOut ? `build exceeded ${capMin} min` : 'build failed (see log)'
    group.cases = []
    report.groups.push(group)
    continue
  }
  if (buildOnly) {
    group.outcome = 'BUILT'
    group.cases = []
    report.groups.push(group)
    continue
  }
  const before = helperRecords().records.length
  const testArgs = ['test', ...cargoTarget, '--', ...(g.testArgs || []), ...(g.include_ignored ? ['--include-ignored'] : [])]
  const run = await runCargo(testArgs, `${g.id}.test.log`, { ...baseEnv, ...(g.env || {}) })
  group.test_seconds = run.seconds
  group.cases = parseCases(run.text)
  group.helpers_recorded = helperRecords().records.length - before
  // A test binary that died (stack overflow, access violation) ends without
  // a summary: its unfinished cases have no result, which is not a pass.
  const crashed = /process didn't exit successfully[^\n]*\((exit code: 0x[0-9a-f]+[^)]*)\)/i.exec(run.text)
  const counts = { PASS: 0, FAIL: 0, SKIPPED: 0 }
  for (const c of group.cases) counts[c.status]++
  group.counts = counts
  if (run.timedOut) {
    group.outcome = 'TIMEOUT'
    group.reason = `exceeded ${capMin} min; cases without a result are not passes`
  } else if (group.cases.length === 0) {
    group.outcome = 'BLOCKED'
    group.reason = crashed ? `the test binary ended abnormally before any result (${crashed[1]})` : 'no test results (the binary did not run)'
  } else if (counts.FAIL > 0 || run.code !== 0) {
    group.outcome = 'FAIL'
    if (crashed) group.reason = `the test binary ended abnormally (${crashed[1]})`
  } else if (g.needsHelpers && group.helpers_recorded === 0) {
    group.outcome = 'INVALID'
    group.reason = 'no helper identity recorded: not evidence of real helper execution'
  } else if (counts.SKIPPED > 0 && g.mandatory !== false) {
    group.outcome = 'INCOMPLETE'
    group.reason = `${counts.SKIPPED} mandatory case(s) skipped`
  } else {
    group.outcome = 'PASS'
  }
  report.groups.push(group)
}

report.finished = new Date().toISOString()
const { records: helperLines, broken: brokenRecords } = helperRecords()
report.helper_records_broken = brokenRecords
const uniq = new Map()
for (const h of helperLines) uniq.set(h.sha256, { kind: h.kind, version: h.version, sha256: h.sha256, path: h.path, configuration: h.configuration })
report.helpers = [...uniq.values()]
const totals = { PASS: 0, FAIL: 0, SKIPPED: 0 }
for (const g of report.groups) for (const c of g.cases || []) totals[c.status]++
report.totals = totals
report.outcome = report.groups.every((g) => g.outcome === 'PASS' || g.outcome === 'BUILT') ? (buildOnly ? 'BUILT' : 'PASS') : 'NOT PASSED'
fs.writeFileSync(path.join(out, 'report.json'), JSON.stringify(report, null, 2))

const md = [
  `# Gate ${gateName} — ${gate.title}`,
  '',
  `Outcome: **${report.outcome}** · cases ${totals.PASS} pass / ${totals.FAIL} fail / ${totals.SKIPPED} skipped · cap ${capMin} min per invocation`,
  '',
  `Source: commit \`${commit}\`, tree \`${tree}\`${fingerprint.dirty ? `, **dirty** (diff sha256 \`${fingerprint.diff_sha256.slice(0, 16)}…\`, ${untracked.length} untracked)` : ', clean'}`,
  `Run: ${report.started} → ${report.finished}`,
  '',
  '| Group | Target | Outcome | Pass | Fail | Skipped | Build s | Test s | Helpers recorded | Note |',
  '|---|---|---|---|---|---|---|---|---|---|',
  ...report.groups.map((g) => `| ${g.id} | ${g.package}/${g.target} | ${g.outcome} | ${g.counts?.PASS ?? 0} | ${g.counts?.FAIL ?? 0} | ${g.counts?.SKIPPED ?? 0} | ${Math.round(g.build_seconds ?? 0)} | ${Math.round(g.test_seconds ?? 0)} | ${g.helpers_recorded ?? '—'} | ${g.reason ?? ''} |`),
  '',
  '## Helpers used',
  '',
  ...(report.helpers.length ? report.helpers.map((h) => `- ${h.kind} \`${h.version}\` sha256 \`${h.sha256}\` (${h.path})`) : ['- none recorded']),
  ...(brokenRecords ? [`- **${brokenRecords} helper record line(s) were not whole records** (not counted)`] : []),
  '',
  '## Cases',
  '',
  ...report.groups.flatMap((g) => (g.cases || []).map((c) => `- [${c.status}] ${g.id} :: ${c.name}${c.note ? ` (${c.note})` : ''}`)),
  '',
].join('\n')
fs.writeFileSync(path.join(out, 'report.md'), md)
console.log(md)
console.log(`evidence: ${out}`)
process.exit(report.outcome === 'PASS' || report.outcome === 'BUILT' ? 0 : 1)
