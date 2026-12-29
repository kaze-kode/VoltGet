// SPDX-License-Identifier: AGPL-3.0-only
// Black-box comparison of download managers on the same machine, the same
// files, the same origin and the same network, measured from outside.
//
//   node test-support/bench/competitive.mjs [--tools voltget,idm,fdm] [--scenarios large,latency,capped,cuts,single]
//                                           [--runs 3] [--run-competitors]
//
// Needs, built in release:
//   cargo build --release -p voltget-cli
//   cargo build --release -p voltget-testserver --example bench_origin
//
// What it measures, for every tool, scenario and run: wall time from start to
// a complete file, average useful speed, the origin's own count of requests
// and of responses at once (peak connections) and of bytes it sent (overhead
// against the file), the tool's peak working set and CPU time, and whether
// the file's SHA-256 is right.
//
// Rules this follows:
// * Black box only: the tools are started with their documented command
//   lines, and nothing of theirs is inspected, copied or changed.
// * Another manager runs only with --run-competitors. Starting one changes
//   its own state (settings, browser integration), which is not VoltGet's to
//   change without the user's say-so.
// * Everything is served from this machine on its LAN address; nothing is
//   downloaded from outside.
import { execFile, spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const argv = process.argv.slice(2)
const opt = (k, d) => {
  const i = argv.indexOf(k)
  return i >= 0 ? argv[i + 1] : d
}
const TOOLS = opt('--tools', 'voltget').split(',')
// VoltGet uses every usable adapter, as the app does; --voltget-interface
// pins it to one (the other managers use the system's route).
const VOLTGET_IFACE = opt('--voltget-interface', null)
const SCENARIOS = opt('--scenarios', 'large,latency,capped,cuts,single').split(',')
const RUNS = Number(opt('--runs', '3'))
const competitors = argv.includes('--run-competitors')
const WORK = path.join(os.tmpdir(), 'voltget-competitive')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a)

const EXE = {
  voltget: path.join(REPO, 'target', 'release', 'voltget-cli.exe'),
  origin: path.join(REPO, 'target', 'release', 'examples', 'bench_origin.exe'),
  idm: 'C:\\Program Files (x86)\\Internet Download Manager\\IDMan.exe',
  fdm: 'C:\\Program Files\\Softdeluxe\\Free Download Manager\\fdm.exe'
}

for (const t of TOOLS) {
  if (!['voltget', 'idm', 'fdm'].includes(t)) throw new Error(`unknown tool ${t}`)
  if (t !== 'voltget' && !competitors) throw new Error(`${t} is another program: run it only with --run-competitors (see the file's header)`)
}
for (const k of ['voltget', 'origin']) if (!fs.existsSync(EXE[k])) throw new Error(`build first: ${EXE[k]}`)

function lanAddress() {
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) return a.address
  throw new Error('no LAN address')
}

// ── the origin ──────────────────────────────────────────────────────────────
const origin = spawn(EXE.origin, ['--host', lanAddress()], { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true })
const answers = []
let wake = null
readline.createInterface({ input: origin.stdout }).on('line', (l) => {
  answers.push(JSON.parse(l))
  if (wake) wake()
})
async function ask(cmd) {
  const before = answers.length
  if (cmd) origin.stdin.write(cmd + '\n')
  while (answers.length === before) await new Promise((r) => (wake = r))
  return answers[answers.length - 1]
}
process.on('exit', () => origin.kill())

// ── a process from outside ──────────────────────────────────────────────────
/** Working set (bytes) and CPU seconds of the processes named `image`, summed.
 *  Asynchronous: a synchronous sampler blocks this loop, and with it the
 *  moment the harness notices a tool has finished. */
function sample(image) {
  return new Promise((resolve) => {
    execFile('powershell', ['-NoProfile', '-Command', `Get-Process -Name '${image}' -ErrorAction SilentlyContinue | ForEach-Object { \"$($_.WorkingSet64) $($_.TotalProcessorTime.TotalSeconds)\" }`], { encoding: 'utf8', windowsHide: true }, (_e, stdout) => resolve(parse(stdout)))
  })
}
function parse(stdout) {
  let ws = 0
  let cpu = 0
  for (const line of (stdout || '').trim().split(/\r?\n/).filter(Boolean)) {
    const [w, c] = line.split(' ').map(Number)
    ws += w || 0
    cpu += c || 0
  }
  return { ws, cpu }
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')
}

async function complete(file, size, deadline) {
  while (Date.now() < deadline) {
    try {
      if (fs.statSync(file).size === size) {
        // Written and closed: a second look at the same size a moment later.
        await sleep(300)
        if (fs.statSync(file).size === size) return true
      }
    } catch {}
    await sleep(100)
  }
  return false
}

// ── the tools, by their documented command lines ────────────────────────────
const RUNNERS = {
  async voltget(url, dir, name) {
    const file = path.join(dir, name)
    const extra = VOLTGET_IFACE ? ['-i', VOLTGET_IFACE] : []
    const p = spawn(EXE.voltget, ['get', url, '-o', file, '--json', ...extra], { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true })
    p.stdout.on('data', () => {})
    p.stderr.on('data', () => {})
    return { file, image: 'voltget-cli', done: new Promise((r) => p.on('exit', (code) => r(code === 0))) }
  },
  // IDM's command line: /d URL, /p folder, /f file name, /n no questions,
  // /q exit when finished.
  async idm(url, dir, name) {
    const file = path.join(dir, name)
    spawn(EXE.idm, ['/d', url, '/p', dir, '/f', name, '/n', '/q'], { stdio: 'ignore', windowsHide: false, detached: true }).unref()
    return { file, image: 'IDMan', done: null }
  },
  // FDM takes a URL on its command line and asks where to save it; the run
  // is timed by the file. Its save folder must be set to the one printed.
  async fdm(url, dir, name) {
    log(`FDM: save ${url} into ${dir} as ${name}`)
    spawn(EXE.fdm, [url], { stdio: 'ignore', detached: true }).unref()
    return { file: path.join(dir, name), image: 'fdm', done: null }
  }
}

// ── the runs ────────────────────────────────────────────────────────────────
async function main() {
  fs.rmSync(WORK, { recursive: true, force: true })
  fs.mkdirSync(WORK, { recursive: true })
  await ask(null)
  const rows = []
  for (const scenario of SCENARIOS) {
    for (const tool of TOOLS) {
      for (let run = 1; run <= RUNS; run++) {
        const o = await ask(`start ${scenario}`)
        if (o.error) throw new Error(o.error)
        const dir = path.join(WORK, `${scenario}-${tool}-${run}`)
        fs.mkdirSync(dir, { recursive: true })
        const name = `${scenario}.bin`
        const t0 = Date.now()
        const base = await sample(tool === 'voltget' ? 'voltget-cli' : tool === 'idm' ? 'IDMan' : 'fdm')
        const r = await RUNNERS[tool](o.url, dir, name)
        let peakWs = 0
        let cpu = base.cpu
        let sampling = true
        const sampler = (async () => {
          while (sampling) {
            const s = await sample(r.image)
            peakWs = Math.max(peakWs, s.ws)
            cpu = Math.max(cpu, s.cpu)
            await sleep(500)
          }
        })()
        const ok = r.done ? (await r.done) && (await complete(r.file, o.size, Date.now() + 10_000)) : await complete(r.file, o.size, Date.now() + 30 * 60_000)
        const secs = (Date.now() - t0) / 1000
        sampling = false
        await sampler
        const st = await ask(`stats ${o.id}`)
        const good = ok && sha256(r.file) === o.sha256
        const row = {
          scenario,
          tool,
          run,
          seconds: +secs.toFixed(2),
          mib_s: +(o.size / 1048576 / secs).toFixed(2),
          requests: st.requests,
          peak_connections: st.peak,
          overhead: +(st.sent / o.size).toFixed(2),
          peak_ws_mib: +(peakWs / 1048576).toFixed(0),
          cpu_s: +(cpu - base.cpu).toFixed(2),
          sha256_ok: good
        }
        rows.push(row)
        log(JSON.stringify(row))
        await ask(`stop ${o.id}`)
        fs.rmSync(dir, { recursive: true, force: true })
      }
    }
  }
  const md = ['| Scenario | Tool | Run | Time (s) | MiB/s | Requests | Peak connections | Sent / size | Peak working set (MiB) | CPU (s) | SHA-256 |', '|---|---|---|---|---|---|---|---|---|---|---|']
  for (const r of rows) md.push(`| ${r.scenario} | ${r.tool} | ${r.run} | ${r.seconds} | ${r.mib_s} | ${r.requests} | ${r.peak_connections} | ${r.overhead} | ${r.peak_ws_mib} | ${r.cpu_s} | ${r.sha256_ok ? 'ok' : 'WRONG'} |`)
  fs.writeFileSync(path.join(WORK, 'results.json'), JSON.stringify(rows, null, 2))
  fs.writeFileSync(path.join(WORK, 'results.md'), md.join('\n') + '\n')
  console.log('\n' + md.join('\n') + `\n\nwritten to ${WORK}`)
  process.exit(rows.every((r) => r.sha256_ok) ? 0 : 1)
}
main().catch((e) => {
  console.error('ABORT', e)
  process.exit(2)
})
