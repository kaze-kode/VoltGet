// SPDX-License-Identifier: AGPL-3.0-only
// Rotated-pair benchmarking for the protected regression program (MP3 Phase P).
//
// Two builds of the same `#[ignore]`d benchmark test executable are alternated
// trial by trial, the order flipped every trial, so both arms share the
// machine's conditions. Every completed pair counts: there is no best-of-N.
// See the development records.
//
//   node test-support/bench/rotated-pairs.mjs run --bench <kind> \
//        --base <test.exe> --cand <test.exe> --scen a,b,c --trials N --out file.jsonl \
//        [--arms h1,h2]           (advanced, http3: the benchmark's own arms)
//
//   node test-support/bench/rotated-pairs.mjs summarize file.jsonl \
//        [--keys wait,first5] [--lower-is-better wait,completion] [--higher-is-better first5,util_overall]
//
// <kind>: consolidated | saturation | concurrency | preview | advanced | http3 | stage1 | multiwan
//
// The test executables are the ones cargo builds for the test target, e.g.
// `target/release/deps/consolidated_benchmark-<hash>.exe`, copied aside per
// build so the two arms cannot overwrite each other.
//
// Status: `summarize` was checked against the integration lane's own
// summariser on recorded pairs (same medians, deltas and 95 % intervals) and on
// synthetic regressions; `run` has not yet been exercised against built test
// executables (the machine was locked for timing runs when it was written).
//
// The machine must be idle (no cargo, rustc, node test runner or VoltGet
// running). This script does not check that; the operator does, and discards
// contaminated runs whole rather than selectively.
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'

const BENCHES = {
  // One download per invocation; arm and trial are labels on the RUN line.
  consolidated: { test: 'consolidated', env: (sc, t, arm) => ({ CB_SCEN: sc, CB_TRIAL: String(t), CB_ARM: arm }) },
  saturation: { test: 'saturation_benchmark', env: (sc) => ({ SB_SCEN: sc, SB_TRIALS: '1' }) },
  concurrency: { test: 'concurrency_benchmark', env: (sc) => ({ CB2_SCEN: sc, CB2_TRIALS: '1' }) },
  preview: { test: 'preview_first_benchmark', env: (sc) => ({ PF_SCEN: sc, PF_TRIALS: '1' }) },
  advanced: { test: 'advanced_benchmark', env: (sc, t, _arm, a) => ({ AB_SCEN: sc, AB_TRIALS: '1', AB_FIRST_TRIAL: String(t), AB_ARMS: a.arms ?? 'h2' }) },
  http3: { test: 'http3_benchmark', env: (sc, _t, _arm, a) => ({ H3B_SCEN: sc, H3B_TRIALS: '1', H3B_ARMS: a.arms ?? 'h2,h3' }) },
  stage1: { test: 'stage1_benchmark', env: (sc, t, _arm, a) => ({ S1_SCEN: sc, S1_TRIALS: '1', S1_FIRST_TRIAL: String(t), S1_ARMS: a.arms ?? 'stream' }) },
  multiwan: { test: 'multiwan_benchmark', env: (sc) => ({ MW_SCEN: sc, MW_TRIALS: '1' }) },
}

// One invocation is one download (or one scenario's arms); a hung one is ended
// and recorded as a failure rather than holding the run past its time cap.
const INVOCATION_TIMEOUT_MS = 15 * 60 * 1000

// Two-sided 95 % t quantiles by degrees of freedom.
const T95 = [NaN, 12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.16, 2.145, 2.131, 2.12, 2.11, 2.101, 2.093, 2.086, 2.08, 2.074, 2.069, 2.064, 2.06, 2.056, 2.052, 2.048, 2.045, 2.042]
const t95 = (df) => (df < T95.length ? T95[df] : 1.96)

function parseArgs(argv) {
  const out = { _: [] }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a.startsWith('--')) {
      out[a.slice(2)] = argv[i + 1]
      i++
    } else out._.push(a)
  }
  return out
}

// A RUN line is either `RUN {json}` or `RUN key=value key=value …`.
export function parseRunLine(line) {
  const at = line.indexOf('RUN')
  if (at < 0) return null
  const body = line.slice(at + 3).trim()
  if (body.startsWith('{')) return JSON.parse(body)
  return Object.fromEntries(
    body
      .split(/\s+/)
      .map((kv) => {
        const eq = kv.indexOf('=')
        return eq > 0 ? [kv.slice(0, eq), kv.slice(eq + 1)] : null
      })
      .filter(Boolean),
  )
}

function run(a) {
  const bench = BENCHES[a.bench]
  if (!bench) throw new Error(`--bench must be one of ${Object.keys(BENCHES).join(', ')}`)
  for (const k of ['base', 'cand', 'scen', 'out']) if (!a[k]) throw new Error(`--${k} is required`)
  const arms = [
    ['base', a.base],
    ['cand', a.cand],
  ]
  const trials = Number(a.trials ?? 5)
  for (const sc of a.scen.split(',')) {
    for (let t = 0; t < trials; t++) {
      const order = t % 2 === 0 ? arms : [...arms].reverse()
      for (const [arm, exe] of order) {
        const env = { ...process.env, ...bench.env(sc, t, arm, a) }
        const r = spawnSync(exe, ['--ignored', '--nocapture', '--test-threads=1', '--exact', bench.test], {
          env,
          encoding: 'utf8',
          maxBuffer: 64 << 20,
          timeout: Number(a['timeout-min'] ?? 0) * 60 * 1000 || INVOCATION_TIMEOUT_MS,
        })
        if (r.error && r.error.code !== 'ETIMEDOUT') throw r.error
        const text = (r.stdout ?? '') + (r.stderr ?? '')
        // With --nocapture the first line a test prints follows libtest's own
        // `test <name> ... ` on the same line.
        const rows = text
          .split(/\r?\n/)
          .map((l) => l.trim().replace(/^test \S+ \.\.\. /, ''))
          .filter((l) => /^RUN\b/.test(l))
          .map(parseRunLine)
        if (r.status !== 0 || rows.length === 0) {
          // A failure is a result, not a discarded trial.
          fs.appendFileSync(a.out, JSON.stringify({ scenario: sc, trial: t, arm, error: text.slice(-800) }) + '\n')
          console.log(`${sc} t${t} ${arm}: FAILED (status ${r.status})`)
          continue
        }
        for (const row of rows) {
          // The benchmark's own arm (h2, h3, stream…) is kept as `bench_arm`.
          const benchArm = row.arm != null ? { bench_arm: row.arm } : {}
          fs.appendFileSync(a.out, JSON.stringify({ ...row, ...benchArm, scenario: sc, trial: t, arm }) + '\n')
        }
        console.log(`${sc} t${t} ${arm}: ok (${rows.length} row${rows.length === 1 ? '' : 's'})`)
      }
    }
  }
}

const num = (v) => {
  const x = Number(v)
  return Number.isFinite(x) ? x : null
}

export function pairedStats(base, cand) {
  const d = []
  for (let i = 0; i < Math.min(base.length, cand.length); i++) {
    if (base[i] != null && cand[i] != null) d.push(cand[i] - base[i])
  }
  const n = d.length
  if (n === 0) return null
  const mean = d.reduce((s, x) => s + x, 0) / n
  if (n < 3) return { n, mean, lo: NaN, hi: NaN }
  const sd = Math.sqrt(d.reduce((s, x) => s + (x - mean) ** 2, 0) / (n - 1))
  const h = (t95(n - 1) * sd) / Math.sqrt(n)
  return { n, mean, lo: mean - h, hi: mean + h }
}

const median = (xs) => {
  const v = xs.filter((x) => x != null).sort((p, q) => p - q)
  if (!v.length) return NaN
  const m = v.length >> 1
  return v.length % 2 ? v[m] : (v[m - 1] + v[m]) / 2
}

// Thresholds from the P manifest (P0) table: relative to the base median, except
// time to 90 % (+0.5 s) and utilisation/fill (−0.02), which the manifest states
// as absolute differences.
export function limitFor(key) {
  if (key === 't90') return { abs: 0.5 }
  if (['util_overall', 'fill_all', 'fill', 'p5'].includes(key)) return { abs: 0.02 }
  if (key.startsWith('first')) return { rel: 0.05 }
  if (key === 'start_s') return { rel: 0.1 }
  return { rel: 0.03 }
}

// `worse` is +1 when larger is worse. `limit` is a number (relative) or {rel}/{abs}.
export function verdict(s, baseMedian, worse, limit) {
  if (!s || s.n < 3 || !Number.isFinite(s.lo)) return 'TOO FEW PAIRS'
  const lim = typeof limit === 'number' ? { rel: limit } : limit
  const harm = worse * s.mean
  const significant = worse > 0 ? s.lo > 0 : s.hi < 0
  const material =
    lim.abs != null ? harm > lim.abs : Math.abs(baseMedian) > 0 ? harm / Math.abs(baseMedian) > lim.rel : harm > 0
  if (significant && material) return 'REGRESSION'
  if (significant || (harm > 0 && material)) return 'WATCH'
  return 'PASS'
}

function summarize(file, a) {
  const rows = fs
    .readFileSync(file, 'utf8')
    .split(/\r?\n/)
    .filter((l) => l.trim())
    .map((l) => JSON.parse(l))
  const lowerBetter = new Set((a['lower-is-better'] ?? 'wait,completion,t90,tail90,tail95,below90_s,longest_dip_s,elapsed_s,start_s').split(','))
  const higherBetter = new Set((a['higher-is-better'] ?? 'first5,first10,util_overall,p5,fill_all,jain').split(','))
  const keys = a.keys ? a.keys.split(',') : [...lowerBetter, ...higherBetter, 'requests', 'sockets', 'cpu_s']
  const errors = rows.filter((r) => r.error)
  for (const e of errors) console.log(`FAILED ${e.scenario} t${e.trial} ${e.arm}: ${String(e.error).slice(-200).replace(/\s+/g, ' ')}`)
  const by = new Map()
  for (const r of rows) {
    if (r.error) continue
    // Benchmarks with their own arms (advanced, http3, stage1) carry `arm` in
    // the RUN line too; the driver's arm label wins, the benchmark's is kept as `bench_arm`.
    // The consolidated benchmark only echoes the driver's label (CB_ARM): not an arm of its own.
    const own = r.bench_arm && r.bench_arm !== r.arm ? r.bench_arm : null
    const key = `${r.scenario}${own ? ` [${own}]` : ''}`
    if (!by.has(key)) by.set(key, new Map())
    const trials = by.get(key)
    if (!trials.has(r.trial)) trials.set(r.trial, {})
    trials.get(r.trial)[r.arm] = r
  }
  for (const [sc, trials] of by) {
    console.log(`\n== ${sc}`)
    const pairs = [...trials.values()].filter((t) => t.base && t.cand)
    for (const k of keys) {
      const b = pairs.map((t) => num(t.base[k]))
      const c = pairs.map((t) => num(t.cand[k]))
      if (b.every((x) => x == null) && c.every((x) => x == null)) continue
      const s = pairedStats(b, c)
      const bm = median(b)
      const worse = lowerBetter.has(k) ? 1 : higherBetter.has(k) ? -1 : 0
      const v = worse === 0 ? (s && Number.isFinite(s.lo) && (s.lo > 0 || s.hi < 0) ? 'COST: significant change' : 'cost') : verdict(s, bm, worse, limitFor(k))
      const ci = s && Number.isFinite(s.lo) ? ` [${s.lo.toFixed(3)}, ${s.hi.toFixed(3)}]` : ''
      console.log(
        `  ${k.padEnd(14)} base ${bm.toFixed(3).padStart(9)}  cand ${median(c).toFixed(3).padStart(9)}  Δ ${s ? (s.mean >= 0 ? '+' : '') + s.mean.toFixed(3) : 'n/a'}${ci}  n=${s ? s.n : 0}  ${v}`,
      )
    }
  }
}

function main() {
  const [cmd, ...rest] = process.argv.slice(2)
  const a = parseArgs(rest)
  if (cmd === 'run') run(a)
  else if (cmd === 'summarize') summarize(a._[0], a)
  else {
    console.error('usage: rotated-pairs.mjs run|summarize … (see the header)')
    process.exit(2)
  }
}

if (process.argv[1]?.endsWith('rotated-pairs.mjs')) main()
