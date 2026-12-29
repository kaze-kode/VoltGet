// SPDX-License-Identifier: AGPL-3.0-only
// Minimal WebDriver BiDi client for Firefox.
//
// Firefox has no Chrome DevTools Protocol, so its real-browser tests drive it
// over WebDriver BiDi (the W3C protocol Firefox ships). The browser is started
// with a throwaway profile and `--remote-debugging-port`; this client connects
// to the `/session` WebSocket and speaks JSON commands.
import { spawn } from 'node:child_process'
import readline from 'node:readline'

export class Firefox {
  constructor(proc, ws) {
    this.proc = proc
    this.ws = ws
    this.nextId = 1
    this.pending = new Map()
    this.listeners = new Set()
    ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(ev.data)
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id)
        this.pending.delete(msg.id)
        if (msg.type === 'error') reject(new Error(`${msg.error}: ${msg.message}`))
        else resolve(msg.result)
      } else if (msg.type === 'event') {
        for (const fn of this.listeners) fn(msg)
      }
    })
  }

  /**
   * Start Firefox on `profileDir` and open a BiDi session.
   * `systemAccess` lets the harness evaluate in the browser's own (chrome)
   * scope, which it uses only for what a user does in about:addons.
   */
  static async launch(exe, profileDir, { headless = false, systemAccess = true } = {}) {
    const args = ['-profile', profileDir, '-no-remote', '-new-instance', '--remote-debugging-port', '0']
    if (systemAccess) args.push('--remote-allow-system-access')
    if (headless) args.push('-headless')
    args.push('about:blank')
    const proc = spawn(exe, args, { stdio: ['ignore', 'ignore', 'pipe'] })
    const url = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('Firefox did not start its BiDi server')), 60000)
      const rl = readline.createInterface({ input: proc.stderr })
      rl.on('line', (line) => {
        const m = /WebDriver BiDi listening on (ws:\/\/\S+)/.exec(line)
        if (m) {
          clearTimeout(timer)
          resolve(m[1])
        }
      })
      proc.on('exit', (code) => reject(new Error('Firefox exited early: ' + code)))
    })
    const ws = new WebSocket(url.replace(/\/?$/, '') + '/session')
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true })
      ws.addEventListener('error', () => reject(new Error('BiDi WebSocket failed')), { once: true })
    })
    const ff = new Firefox(proc, ws)
    await ff.send('session.new', { capabilities: {} })
    return ff
  }

  send(method, params = {}) {
    const id = this.nextId++
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject })
      this.ws.send(JSON.stringify({ id, method, params }))
    })
  }

  onEvent(fn) {
    this.listeners.add(fn)
    return () => this.listeners.delete(fn)
  }

  /** Evaluate `expression` in a browsing context and return its JSON value. */
  async evalIn(context, expression, { awaitPromise = true } = {}) {
    const r = await this.send('script.evaluate', {
      expression: `(async () => JSON.stringify(await (${expression})))()`,
      target: { context },
      awaitPromise,
      resultOwnership: 'none'
    })
    if (r.type === 'exception') {
      throw new Error('page exception: ' + (r.exceptionDetails && r.exceptionDetails.text))
    }
    const v = r.result && r.result.value
    return v === undefined ? undefined : JSON.parse(v)
  }

  async waitFor(fn, timeoutMs, what) {
    const until = Date.now() + timeoutMs
    let last
    for (;;) {
      try {
        const v = await fn()
        if (v) return v
      } catch (e) {
        last = e
      }
      if (Date.now() > until) throw new Error(`timed out waiting for ${what}${last ? ' (' + last.message + ')' : ''}`)
      await new Promise((r) => setTimeout(r, 250))
    }
  }

  async close() {
    try {
      await Promise.race([this.send('browser.close'), new Promise((r) => setTimeout(r, 5000))])
    } catch {}
    try {
      this.ws.close()
    } catch {}
    await new Promise((resolve) => {
      if (this.proc.exitCode !== null) return resolve()
      const t = setTimeout(() => {
        try {
          this.proc.kill()
        } catch {}
        resolve()
      }, 10000)
      this.proc.on('exit', () => {
        clearTimeout(t)
        resolve()
      })
    })
  }
}
