// SPDX-License-Identifier: AGPL-3.0-only
// The app side of W3 real-browser runs (owner, ENG-081 R2, 2026-10-22): the W3-QA RELEASE build of the real VoltGet,
// with VoltGet's real identity (S3 Q1 (a): no product change), inside the D16 session only. It replaces the retired
// e2e_app stand-in.
//
//   const app = await startW3qa({ exe, sha256, log })   // exe = the W3-QA VoltGet.exe; nm-host and CLI beside it
//
// What it guarantees before anything starts:
//   * the exe has the expected SHA-256;
//   * no VoltGet process runs (the owner's installed copy is closed; a release build's single instance would hand
//     this launch over to it otherwise);
//   * the D16 session is in force (fixtures.d16Host(): a fresh "backup ok" marker, its backup, the W3-QA nm-host
//     beside this exe with its SHA-256);
//   * input provenance works (input-provenance.ps1 sees its own probe).
// Interaction is real input only, tagged with MARK by win/uia-drive.ps1, never CDP into VoltGet's web views (W2-F7).
// Any PHYSICAL input from before the launch to the end voids the run (VoidRun). The app's own synthetic input
// ("foreign") is recorded, not voided on.
// VoltGet's side is judged from its state files after exit (S3 Q4 (b)): stop() exits it through its tray's Exit
// (win/tray-cmd.ps1: the menu's own WM_COMMAND, no input), then readJobs() reads state/voltget-jobs.json. cli() (the
// shipped voltget-cli on the product's local-API pipe) is for the few checks that need live state.
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { d16Host, d16Session, sha256File, sleep } from './fixtures.mjs'

const WIN = path.join(path.dirname(fileURLToPath(import.meta.url)), 'win')
export const IDENTIFIER = 'com.voltget.desktop'

export class VoidRun extends Error {}

/** A long-running PowerShell helper: one JSON command per stdin line, one JSON answer (with its id) per stdout line. */
class Helper {
  constructor(script, log) {
    this.log = log
    this.p = spawn('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(WIN, script)], { stdio: ['pipe', 'pipe', 'pipe'] })
    this.buf = ''
    this.wait = new Map()
    this.seq = 0
    this.p.stdout.setEncoding('utf8')
    this.p.stdout.on('data', (d) => {
      this.buf += d
      let i
      while ((i = this.buf.indexOf('\n')) >= 0) {
        const l = this.buf.slice(0, i).trim()
        this.buf = this.buf.slice(i + 1)
        if (!l) continue
        let r
        try {
          r = JSON.parse(l)
        } catch {
          this.log(`${script} stray`, l.slice(0, 200))
          continue
        }
        const w = this.wait.get(r.id)
        if (w) {
          this.wait.delete(r.id)
          w(r)
        }
      }
    })
    this.p.stderr.setEncoding('utf8')
    this.p.stderr.on('data', (d) => this.log(`${script} stderr`, String(d).slice(0, 300)))
  }
  call(cmd, ms) {
    const id = ++this.seq
    const limit = ms ?? (cmd.wait ?? 0) + 30000
    return new Promise((ok, no) => {
      const t = setTimeout(() => {
        this.wait.delete(id)
        no(new Error('helper timeout ' + JSON.stringify(cmd)))
      }, limit)
      this.wait.set(id, (r) => {
        clearTimeout(t)
        ok(r)
      })
      this.p.stdin.write(JSON.stringify({ id, ...cmd }) + '\n')
    })
  }
  close() {
    try {
      this.p.stdin.end()
    } catch {}
    setTimeout(() => {
      try {
        this.p.kill()
      } catch {}
    }, 2000)
  }
}

const runningVoltGet = () => {
  const out = execFileSync('powershell', ['-NoProfile', '-Command', "@(Get-Process -Name 'VoltGet*' -ErrorAction SilentlyContinue | ForEach-Object { \"$($_.Name) $($_.Id)\" }) -join ';'"], { encoding: 'utf8' }).trim()
  return out ? out.split(';') : []
}

/**
 * Whether the address the local API lists is `wanted`: the API redacts user info and signature-like query values
 * (local_api.rs url_shown), so a value may differ only for a secret-like key; every key must be there.
 */
export function sameUrl(listed, wanted) {
  if (listed === wanted) return true
  let a, b
  try {
    a = new URL(listed)
    b = new URL(wanted)
  } catch {
    return false
  }
  if (a.origin !== b.origin || a.pathname !== b.pathname) return false
  const ka = [...a.searchParams.keys()].sort().join('&')
  const kb = [...b.searchParams.keys()].sort().join('&')
  if (ka !== kb) return false
  const secret = /token|sig|signature|secret|key|auth|expires|policy|credential|session/i
  return [...b.searchParams.entries()].every(([k, v]) => a.searchParams.get(k) === v || secret.test(k))
}

export function appDataDirs() {
  return { roaming: path.join(process.env.APPDATA || '', IDENTIFIER), local: path.join(process.env.LOCALAPPDATA || '', IDENTIFIER) }
}

/**
 * `requireHost` false (S-9 dev half: a debug build registers nothing): only the D16 session itself is required.
 * `env`: extra environment for the app (e.g. VOLTGET_DEV_DATA for a debug build's scratch data).
 */
/**
 * VoltGet's own download folder for this run (W3 fix d, 2026-10-22): W3-QA has VoltGet's real identity, so with fresh
 * settings it downloads into the owner's real Downloads folder (the D16 window left 7 test files there). Before the
 * launch, `settings.download_dir` in the state file (state/voltget-jobs.json, read leniently: a missing part takes its
 * default) is set to `dir`, inside the work folder. The roaming data folder is one of the D16 guard's: the restore
 * puts it back as it was. An existing state file is patched in that one field only.
 */
export function seedDownloadDir(dir, log = () => {}) {
  fs.mkdirSync(dir, { recursive: true })
  const stateDir = path.join(appDataDirs().roaming, 'state')
  const f = path.join(stateDir, 'voltget-jobs.json')
  let s = { contract_version: 3, jobs: [], settings: {} }
  const existed = fs.existsSync(f)
  if (existed) {
    s = JSON.parse(fs.readFileSync(f, 'utf8'))
    s.settings = s.settings && typeof s.settings === 'object' ? s.settings : {}
  }
  const before = s.settings.download_dir ?? null
  s.settings.download_dir = dir
  fs.mkdirSync(stateDir, { recursive: true })
  fs.writeFileSync(f, JSON.stringify(s, null, 2))
  log('VoltGet download folder set for this run', { dir, state_file: f, existed, before })
  return { dir, before, existed }
}

/** The names in the owner's Downloads folder (read-only), to show that a run added nothing there (fix d). */
export function ownerDownloads() {
  const d = path.join(os.homedir(), 'Downloads')
  try {
    return fs.readdirSync(d)
  } catch {
    return []
  }
}

export async function startW3qa({ exe, sha256, log = () => {}, idleMs = 120000, env = {}, requireHost = true, downloadDir = null }) {
  // Preconditions: nothing is launched unless every one holds.
  if (!exe || !path.isAbsolute(exe) || !fs.existsSync(exe)) throw new Error(`W3-QA exe missing or not absolute: ${exe}`)
  const got = sha256File(exe)
  if (!sha256 || got !== sha256.toLowerCase()) throw new Error(`W3-QA exe sha256 ${got} is not the expected ${sha256}`)
  const others = runningVoltGet()
  if (others.length) throw new Error(`a VoltGet process is running (${others.join(', ')}): close it first`)
  if (requireHost) {
    const host = d16Host()
    const besideHost = path.join(path.dirname(exe), 'voltget-nm-host.exe')
    if (path.resolve(host) !== path.resolve(besideHost)) throw new Error(`the registered host ${host} is not the W3-QA build's own (${besideHost})`)
  } else d16Session()
  const cliExe = path.join(path.dirname(exe), 'voltget-cli.exe')

  const uia = new Helper('uia-drive.ps1', log)
  const prov = new Helper('input-provenance.ps1', log)
  const events = []
  let seq = 0
  const pull = async () => {
    const r = await prov.call({ op: 'events', since: seq })
    for (const e of r.events ?? []) {
      events.push(e)
      if (e.seq > seq) seq = e.seq
    }
  }
  const physical = () => events.filter((e) => e.src === 'physical')
  // The owner idle before launch (GetLastInputInfo, read only), read BEFORE the provenance probe: the probe's own two
  // injected moves reset the last-input time, so read after it the idle is always ~0 (D16 B2 2026-10-22: VOID
  // "owner input 188 ms before launch" with no person at the machine).
  const li = await uia.call({ op: 'lastinput' })
  const idle = (li.tick - li.last) >>> 0
  if (idle < idleMs) {
    uia.close()
    prov.close()
    throw new VoidRun(`owner input ${idle} ms before launch (needs ${idleMs} ms idle)`)
  }
  const st = await prov.call({ op: 'start' }).catch((e) => ({ ok: false, why: e.message }))
  const probe = st.ok ? await prov.call({ op: 'probe' }).catch((e) => ({ ok: false, why: e.message })) : null
  if (probe?.ok) await pull()
  if (!st.ok || !probe?.ok || !events.some((e) => e.src === 'own')) {
    uia.close()
    prov.close()
    throw new Error(`input provenance not working (nothing launched): ${JSON.stringify({ start: st, probe })}`)
  }
  // Only now, with every precondition held (the D16 session among them): the run's own download folder.
  if (downloadDir) seedDownloadDir(downloadDir, log)
  const launchTick = (await prov.call({ op: 'tick' })).tick
  const physicalBefore = physical().length
  const child = spawn(exe, [], { stdio: 'ignore', detached: false, env: { ...process.env, ...env } })
  log('W3-QA launched', { pid: child.pid, exe, sha256: got })

  const guard = async () => {
    await pull()
    if (physical().length > physicalBefore) throw new VoidRun('physical input during the run (a person at the machine): void')
  }
  // The instance being driven: our own child first; after a cold start by the native host, the process it launched
  // (retarget). Liveness by process.kill(pid, 0): an existence check, no signal is sent.
  const cur = { pid: child.pid }
  const alive = (pid) => {
    try {
      process.kill(pid, 0)
      return true
    } catch {
      return false
    }
  }
  const windows = async () => (await uia.call({ op: 'windows', pid: cur.pid })).windows ?? []
  const waitWindow = async (pred, ms = 60000, what = 'window') => {
    const end = Date.now() + ms
    while (Date.now() < end) {
      const w = (await windows()).find(pred)
      if (w) return w
      await sleep(300)
    }
    throw new Error(`timed out waiting for ${what}`)
  }
  let main = await waitWindow((w) => /^VoltGet$/.test(w.title), 60000, 'the main window')

  const app = {
    get pid() {
      return cur.pid
    },
    child,
    get main() {
      return main
    },
    launchTick,
    windows,
    waitWindow,
    /** Find a control (UI Automation) without acting on it. */
    find: (hwnd, sel, wait = 5000) => uia.call({ op: 'find', hwnd, ...sel, wait }),
    /** A real, MARK-tagged click on a control of this instance; the run is void if a person used the machine. */
    async click(hwnd, sel, wait = 5000) {
      await guard()
      const r = await uia.call({ op: 'realclick', hwnd, ...sel, wait })
      log('real click', { name: sel.name ?? sel.aid, ok: r.ok, at: r.at, why: r.why })
      await guard()
      return r
    },
    /** A real, MARK-tagged key press to this instance's window (e.g. Escape = 27); void on physical input. */
    async press(hwnd, vk) {
      await guard()
      const r = await uia.call({ op: 'realkey', hwnd, vk })
      log('real key', { vk, ok: r.ok, why: r.why })
      await guard()
      return r
    },
    /** The shipped CLI on the product's own local-API pipe, for checks that need live state. JSON out. */
    cli(...args) {
      try {
        return { rc: 0, json: JSON.parse(execFileSync(cliExe, [...args, '--json'], { encoding: 'utf8', timeout: 20000 })) }
      } catch (e) {
        return { rc: e.status ?? 7, error: String(e.stderr || e.message).slice(0, 300) }
      }
    },
    /** Input seen since launch, by source (own / foreign / physical). */
    async provenance() {
      await pull()
      const after = events.filter((e) => ((e.time - launchTick) | 0) >= 0)
      const n = (s) => after.filter((e) => e.src === s).length
      return { own: n('own'), foreign: n('foreign'), physical: n('physical'), foreign_keys: after.filter((e) => e.src === 'foreign' && e.kind === 'key').map((e) => ({ vk: e.vk, flags: e.flags, after_launch_ms: (e.time - launchTick) | 0 })).slice(0, 20) }
    },
    /** A control's value through UI Automation (ValuePattern; read-only), e.g. the Add window's link field. */
    getValue: (hwnd, sel, wait = 5000) => uia.call({ op: 'getvalue', hwnd, ...sel, wait }),
    /** Close one of this instance's windows as its x does: WM_CLOSE (a window message, no input). */
    closeWindow: (hwnd) => uia.call({ op: 'close', hwnd }),
    /** Visible top-level windows of another process (e.g. the browser under test), for a tagged click on it. */
    windowsOf: async (pid) => (await uia.call({ op: 'windows', pid })).windows ?? [],
    /** The foreground window and UIA focus right now (read-only; GUI-008). */
    foreground: () => uia.call({ op: 'foreground' }),
    /** Main again, once it is visible (a review shows main before its Add window). */
    async refreshMain(ms = 5000) {
      main = await waitWindow((w) => /^VoltGet$/.test(w.title), ms, 'the main window')
      return main
    },
    /** Main to the tray as a user's close does (closeAction 'tray', the default): WM_CLOSE to main, no input. */
    async toTray(ms = 5000) {
      await uia.call({ op: 'close', hwnd: main.hwnd })
      const end = Date.now() + ms
      while (Date.now() < end) {
        const a = await uia.call({ op: 'alive', hwnd: main.hwnd })
        if (!a.visible) return true
        await sleep(150)
      }
      return false
    },
    /**
     * After the native host launched VoltGet (a cold start): drive that process. Exactly one VoltGet must run. A
     * launch from the browser keeps main hidden (lib.rs: "stay in the notification area"), and window listings see
     * visible windows only, so main is not waited for unless `waitMain`.
     */
    async retarget(ms = 30000, { waitMain = false } = {}) {
      const end = Date.now() + ms
      for (;;) {
        const ids = runningVoltGet().map((s) => Number(s.split(' ')[1])).filter((n) => n && n !== cur.pid)
        const live = ids.filter(alive)
        if (live.length === 1) {
          cur.pid = live[0]
          if (waitMain) main = await waitWindow((w) => /^VoltGet$/.test(w.title), Math.max(1000, end - Date.now()), 'the cold-started main window')
          log('retargeted', { pid: cur.pid })
          return cur.pid
        }
        if (live.length > 1) throw new Error('more than one new VoltGet process: ' + live.join(','))
        if (Date.now() > end) throw new Error('no VoltGet process was launched')
        await sleep(200)
      }
    },
    /** Exit the instance through its tray's own Exit (no input), answering an exit question; the helpers stay. */
    async quit(ms = 20000) {
      if (!alive(cur.pid)) return { tray: 'not running', exited_by_tray: true }
      // W3 fix e (2026-10-22): a tray-cmd failure (e.g. a native-host cold start whose tray is not up yet) is
      // recorded with its own output and retried; it never throws past here, so the exit question / taskkill below
      // always run and no instance is left behind (D16 sessions 3-4 left two).
      let t = null
      const trayErrors = []
      for (let k = 1; k <= 3 && alive(cur.pid); k++) {
        try {
          t = execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(WIN, 'tray-cmd.ps1'), '-ProcessId', String(cur.pid), '-Item', 'Exit'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()
          break
        } catch (e) {
          const err = { try: k, pid: cur.pid, rc: e.status ?? null, stdout: String(e.stdout ?? '').trim().slice(0, 400), stderr: String(e.stderr ?? '').trim().slice(0, 600) }
          trayErrors.push(err)
          log('tray Exit failed', err)
          await sleep(2000)
        }
      }
      const end = Date.now() + ms
      while (alive(cur.pid) && Date.now() < end) {
        const q = (await windows()).find((w) => /^VoltGet$/.test(w.title))
        if (q) {
          const b = await uia.call({ op: 'find', hwnd: q.hwnd, type: 'Button', name: '^Exit( VoltGet)?$', wait: 0 }).catch(() => null)
          if (b?.ok) await uia.call({ op: 'invoke', hwnd: q.hwnd, type: 'Button', name: '^Exit( VoltGet)?$', wait: 0 }).catch(() => null)
        }
        await sleep(300)
      }
      const exited = !alive(cur.pid)
      if (!exited) {
        log('instance did not exit by its tray: taskkill', { pid: cur.pid })
        try {
          execFileSync('taskkill', ['/PID', String(cur.pid), '/T', '/F'], { stdio: 'ignore' })
        } catch {}
      }
      return { tray: t, tray_errors: trayErrors, exited_by_tray: exited, killed: !exited && !alive(cur.pid) }
    },
    /** quit(), then the helpers close and the provenance summary is returned. */
    async stop(ms = 20000) {
      const q = await this.quit(ms)
      const t = q.tray
      const exited = q.exited_by_tray
      const p = await this.provenance()
      uia.close()
      prov.close()
      return { tray: t, exited_by_tray: exited, provenance: p }
    },
    // ── VoltGet's side while it runs, through the shipped CLI (what e2e_app's events used to say) ──────────────
    /** Every download (DownloadSummary as the local API shows it: secret-like query values redacted). */
    jobs() {
      const r = app.cli('list')
      if (r.rc !== 0) throw new Error(`voltget list failed (rc ${r.rc}): ${r.error}`)
      return Array.isArray(r.json) ? r.json : (r.json.downloads ?? [])
    },
    /** Wait for a download matching `pred`. */
    async waitJob(pred, ms = 30000, what = 'a download') {
      const end = Date.now() + ms
      for (;;) {
        const hit = app.jobs().find(pred)
        if (hit) return hit
        if (Date.now() > end) throw new Error(`timed out waiting for ${what}`)
        await sleep(400)
      }
    },
    /** The download the browser handed over for `url` (created), as e2e_app's download_created. */
    waitCreated(url, ms = 30000) {
      return app.waitJob((j) => sameUrl(j.url, url), ms, `VoltGet to accept ${url}`)
    },
    /** Completed or failed, with the file's SHA-256 read from disk: e2e_app's download_completed / _failed. */
    async waitResult(id, ms = 60000) {
      const end = Date.now() + ms
      for (;;) {
        const r = app.cli('info', String(id))
        const s = r.json?.summary ?? r.json
        if (s && ['completed', 'failed', 'cancelled'].includes(s.state)) {
          const file = s.destination && fs.existsSync(s.destination) && fs.statSync(s.destination).isDirectory() ? path.join(s.destination, s.file_name) : s.destination
          return { event: s.state === 'completed' ? 'download_completed' : 'download_failed', id, state: s.state, bytes: s.downloaded_bytes, path: file, sha256: s.state === 'completed' && file && fs.existsSync(file) ? sha256File(file) : null, error: s.error ?? null }
        }
        if (Date.now() > end) throw new Error(`timed out waiting for download ${id} to finish (state ${s?.state})`)
        await sleep(500)
      }
    },
    /** Held for "Connection isn't secure" (DownloadHold::InsecureConnection), as e2e_app's download_held. */
    async waitHeld(id, ms = 10000) {
      return app.waitJob((j) => j.id === id && j.hold === 'insecure_connection', ms, `download ${id} to be held for the user`)
    },
    /**
     * The user's answer to "Connection isn't secure" in VoltGet, by real clicks: 'cancel', or 'download' (with
     * `trustHost` set: tick "Don't ask again for <host>" first). UI PATH TO CONFIRM in the first D16 run.
     */
    async answerInsecure(action, trustHost = null, { fileName = null, jobId = null } = {}) {
      // W3 fix b (2026-10-22): VoltGet shows held prompts one at a time, oldest first (BrowserPrompts.tsx), each
      // naming "<file> · <host>". With `fileName`, only the prompt naming it is answered: a prompt naming another
      // download (left by an earlier step) is recorded and cancelled first, at most 3 times. D16 session 4: one
      // unaimed "Download Anyway" released the older .torrent prompt and left x5 held.
      const strays = []
      if (fileName) {
        const own = `^${fileName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')} · `
        for (;;) {
          const f = await app.find(main.hwnd, { name: own }, 8000).catch(() => null)
          if (f?.ok) break
          const shown = await app.find(main.hwnd, { name: ' · ' }, 0).catch(() => null)
          if (!shown?.ok || strays.length >= 3) throw new Error(`the "Connection isn't secure" prompt for ${fileName} is not shown${shown?.ok ? ` (it shows "${shown.el?.name}")` : ''}; strays cancelled before: ${JSON.stringify(strays)}`)
          strays.push(shown.el?.name ?? '')
          log('a stray "Connection isn\'t secure" prompt (another download) is cancelled first', { shown: shown.el?.name, wanted: fileName })
          const c = await app.click(main.hwnd, { type: 'Button', name: '^Cancel$' }, 5000)
          if (!c.ok) throw new Error('could not cancel a stray "Connection isn\'t secure" prompt: ' + c.why)
          await sleep(600)
        }
      }
      const r = await app._answerInsecureUnaimed(action, trustHost)
      // The answer must reach THIS download: it leaves its hold (cancelled or going).
      if (jobId !== null) await app.waitJob((j) => j.id === jobId && j.hold !== 'insecure_connection', 15000, `download ${jobId} to leave its "Connection isn't secure" hold after the click`)
      return { ...r, strays }
    },
    /** The job's held prompt, by its URL (cli), or null. */
    heldFor(pred) {
      return app.jobs().find((j) => j.hold === 'insecure_connection' && pred(j)) ?? null
    },
    /**
     * W3 fix c (2026-10-22): before each scenario, the instance must hold nothing from the last one. Every visible
     * VoltGet window's title and every held download are logged; windows other than main are closed (WM_CLOSE) and
     * held prompts cancelled by their own Cancel. What cannot be cleared makes the scenario VOID-ENV (never a PASS
     * or FAIL on a dirty start). After each scenario, what it left is logged, so a leftover is named by its maker.
     */
    async isolate(when, scenarioName) {
      if (!alive(cur.pid)) return { when, scenario: scenarioName, running: false }
      const list = async () => ({ windows: (await windows()).map((w) => ({ hwnd: w.hwnd, title: w.title })), held: (() => { try { return app.jobs().filter((j) => j.hold === 'insecure_connection').map((j) => ({ id: j.id, file: j.file_name ?? null })) } catch (e) { return [{ error: e.message }] } })() })
      const seen = await list()
      log(`windows ${when} ${scenarioName}`, seen)
      if (when !== 'before') return seen
      const extra = seen.windows.filter((w) => !/^VoltGet$/.test(w.title))
      for (const w of extra) await app.closeWindow(w.hwnd).catch(() => null)
      for (let i = 0; i < Math.min(seen.held.length, 5); i++) {
        const c = await app.click(main.hwnd, { type: 'Button', name: '^Cancel$' }, 3000).catch(() => ({ ok: false }))
        if (!c.ok) break
        await sleep(500)
      }
      const after = extra.length || seen.held.length ? await list() : seen
      const leftWindows = after.windows.filter((w) => !/^VoltGet$/.test(w.title))
      if (leftWindows.length || after.held.length) {
        const e = new Error(`VOID-ENV: left from before ${scenarioName}: ${JSON.stringify({ windows: leftWindows, held: after.held })}`)
        e.voidEnv = true
        throw e
      }
      if (extra.length || seen.held.length) log(`cleared before ${scenarioName}`, { closed: extra, cancelled_held: seen.held })
      return after
    },
    /** The click itself, on whatever prompt is shown (answerInsecure aims it first). */
    async _answerInsecureUnaimed(action, trustHost = null) {
      if (action === 'cancel') {
        const r = await app.click(main.hwnd, { type: 'Button', name: '^Cancel$' }, 15000)
        if (!r.ok) throw new Error('UI PATH TO CONFIRM: "Cancel" of "Connection isn\'t secure" not found: ' + r.why)
        return r
      }
      if (trustHost) {
        const t = await app.click(main.hwnd, { name: `^Don't ask again for ${trustHost.replace(/[.]/g, '\\.')}$` }, 15000)
        if (!t.ok) throw new Error(`UI PATH TO CONFIRM: "Don't ask again for ${trustHost}" not found: ${t.why}`)
      }
      const r = await app.click(main.hwnd, { type: 'Button', name: '^Download Anyway$' }, 15000)
      if (!r.ok) throw new Error('UI PATH TO CONFIRM: "Download Anyway" not found: ' + r.why)
      return r
    },
    /** The job store as the app left it (call after stop()). */
    readJobs() {
      const f = path.join(appDataDirs().roaming, 'state', 'voltget-jobs.json')
      const s = JSON.parse(fs.readFileSync(f, 'utf8'))
      return s.jobs ?? []
    }
  }
  return app
}

/**
 * The retired e2e_app's driver interface ({ events, waitEvent(pred, ms, what), command(cmd), stop() }) over the
 * W3-QA app, so the existing suite's own checks run unchanged against the real release build (ENG-079 protection):
 *   download_created / _completed (sha256 of the file on disk) / _failed  <- `voltget list` / `info` (polled)
 *   download_held  <- DownloadHold::InsecureConnection; `host` only if VoltGet's window shows it (UI Automation), and
 *                     `prompt` = the names in VoltGet's main window that contain the address's path or a secret
 *   decide_insecure <- the user's real clicks (Cancel / [Don't ask again] + Download Anyway) -> insecure_decided
 *   approvePairing(code, browser) <- VoltGet must SHOW `code`, then a real click on Allow -> pairing_requested
 * Not available (scenarios using them are reported NOT PORTED, never passed): confirm/dismiss of media choices,
 * review_requested, trust_http_site without a prompt (the driver answers one prompt with "Don't ask again" instead).
 */
export function eventsShim(app, { log = () => {} } = {}) {
  const events = []
  const waiters = new Set()
  const push = (ev) => {
    events.push({ ...ev, at: Date.now() })
    log('event', ev)
    for (const w of waiters) w()
  }
  const known = new Map()
  let stopped = false
  const hostOf = (u) => {
    try {
      return new URL(u).hostname
    } catch {
      return null
    }
  }
  const named = async (re) => {
    const r = await app.find(app.main.hwnd, { name: re }, 0).catch(() => null)
    return r?.ok ? r.el?.name ?? '' : null
  }
  const poll = (async () => {
    while (!stopped) {
      let list = []
      try {
        list = app.jobs()
      } catch (e) {
        log('shim: list failed', e.message)
      }
      for (const j of list) {
        const k = known.get(j.id)
        if (!k) push({ event: 'download_created', id: j.id, url: j.url })
        if (j.hold === 'insecure_connection' && k?.hold !== 'insecure_connection') {
          const host = hostOf(j.url)
          const shownHost = host ? await named(host.replace(/[.]/g, '\\.')) : null
          const path = (() => {
            try {
              return new URL(j.url).pathname
            } catch {
              return '/'
            }
          })()
          const leak = await named(`query-secret|${path.replace(/[.]/g, '\\.')}`)
          push({ event: 'download_held', id: j.id, host: shownHost !== null ? host : null, file_name: j.file_name, prompt: leak ?? '' })
        }
        if ((!k || k.state !== j.state) && (j.state === 'completed' || j.state === 'failed')) {
          const r = await app.waitResult(j.id, 10000).catch((e) => ({ event: 'download_failed', error: { message: e.message } }))
          if (r.event === 'download_completed') push({ event: 'download_completed', id: j.id, path: r.path, sha256: r.sha256, bytes: r.bytes })
          else push({ event: 'download_failed', id: j.id, kind: r.error?.kind ?? null, message: r.error?.message ?? null })
        }
        known.set(j.id, { state: j.state, hold: j.hold ?? null })
      }
      await sleep(400)
    }
  })()
  return {
    events,
    async waitEvent(pred, timeoutMs = 30000, what = 'app event') {
      const until = Date.now() + timeoutMs
      for (;;) {
        const hit = events.find(pred)
        if (hit) return hit
        if (Date.now() > until) throw new Error(`timed out waiting for ${what}`)
        await new Promise((r) => {
          const done = () => {
            waiters.delete(done)
            r()
          }
          waiters.add(done)
          setTimeout(done, 250)
        })
      }
    },
    command(cmd) {
      if (cmd.cmd === 'decide_insecure') {
        const job = (() => { try { return app.jobs().find((j) => j.id === cmd.id) } catch { return null } })()
        const trust = cmd.decision?.trust_site ? hostOf(job?.url ?? '') : null
        app
          .answerInsecure(cmd.decision?.action === 'cancel' ? 'cancel' : 'download', trust, { fileName: job?.file_name ?? null, jobId: cmd.id })
          .then(() => push({ event: 'insecure_decided', id: cmd.id, ok: true, error: null }), (e) => push({ event: 'insecure_decided', id: cmd.id, ok: false, error: e.message }))
        return
      }
      if (cmd.cmd === 'confirm' || cmd.cmd === 'dismiss') {
        push({ event: cmd.cmd === 'confirm' ? 'confirm_decided' : 'confirm_dismissed', confirm_id: cmd.confirm_id, ok: false, error: 'NOT PORTED to W3-QA (media confirm)' })
        return
      }
      log('shim: command not available on W3-QA', cmd)
    },
    /**
     * A media choice's confirmation (e2e_app's confirm_shown): it opens in VoltGet's Add Download window
     * (BrowserPrompts.tsx: openTool('add', { confirm_id })). Read through UI Automation: whether it shows the host
     * (its "Server" row) and the choice it names. UI PATH TO CONFIRM: the choice's accessible name pattern.
     */
    async awaitMediaConfirm(host, ms = 20000) {
      const w = await app.waitWindow((x) => /^Add Download/.test(x.title), ms, 'the media confirmation (Add Download)')
      const h = await app.find(w.hwnd, { name: host.replace(/[.]/g, '\\.') }, 3000).catch(() => null)
      const c = await app.find(w.hwnd, { name: '^(\\d{3,4}p\\b|Best|Video|Audio|MP4|WebM|MPEG-TS)' }, 3000).catch(() => null)
      const shown = { hwnd: w.hwnd, host_shown: !!h?.ok, choice: c?.ok ? c.el?.name ?? '' : null }
      push({ event: 'confirm_shown_ui', ...shown })
      return shown
    },
    /** The user's answer in that window, by a real click: 'now' = Download Now (start), 'cancel' = Cancel. */
    async confirmMedia(shown, action) {
      const r = await app.click(shown.hwnd, { type: 'Button', name: action === 'now' ? '^Download Now$' : '^Cancel$' }, 10000)
      if (!r.ok) throw new Error(`UI PATH TO CONFIRM: "${action === 'now' ? 'Download Now' : 'Cancel'}" not found in the media confirmation: ${r.why}`)
      push({ event: action === 'now' ? 'confirm_decided' : 'confirm_dismissed', ok: true, via: 'real click' })
      return r
    },
    /** VoltGet must show the same code the extension got, then the user's real click on Allow. */
    async approvePairing(code, browserLabel) {
      // W3 fix f (2026-10-22): the browser VoltGet names is read where the dialog shows it: its "<browser> <major>"
      // line (BrowserPrompts.tsx p-meta), else the title. Unread is `null` and reported as UNREAD by the suite,
      // not as a wrong browser (D16 session 5: "saw browser null" was an unread title).
      const title = await named('^Connect .* to VoltGet\\?$')
      // tauri/browser.ts browserName(): "Google Chrome", "Microsoft Edge", "Brave", ...: the vendor word is optional.
      const meta = await named(`^(\\S+ )?${browserLabel.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')} \\d+$`)
      const shown = await named(`^${String(code).replace(/[^0-9A-Za-z]/g, '.?')}$`)
      const ok = await app.click(app.main.hwnd, { type: 'Button', name: '^Allow$' }, 20000)
      const browser = meta !== null ? browserLabel.toLowerCase() : title ? (new RegExp(browserLabel, 'i').test(title) ? browserLabel.toLowerCase() : title) : null
      push({ event: 'pairing_requested', code: shown !== null ? code : null, browser, browser_read_from: meta !== null ? 'meta' : title ? 'title' : 'unread', title, meta, allowed_by_click: ok.ok })
      return ok
    },
    stop() {
      stopped = true
      return poll
    }
  }
}

/** A folder for the browser's isolated profile and downloads (never the user's profiles). */
export function workDir(label) {
  const d = path.join(os.tmpdir(), `voltget-w3-${label}-${Date.now()}`)
  fs.mkdirSync(d, { recursive: true })
  return d
}
