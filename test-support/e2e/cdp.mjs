// SPDX-License-Identifier: AGPL-3.0-only
// Minimal Chrome DevTools Protocol client. No dependencies.
//
// Default transport is --remote-debugging-pipe: the browser reads commands on
// fd 3 and writes on fd 4, NUL-terminated JSON. Edge's msedge.exe became a
// launcher stub that starts the real browser and exits, which closes the pipe,
// so launchOverPort() instead asks for a random local port and reads it from
// DevToolsActivePort in the throwaway profile (only this process can know the
// browser-generated path).
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'

export class Browser {
  static launch(exe, args) {
    const proc = spawn(exe, args, { stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'] })
    return new Browser(proc)
  }

  static async launchOverPort(exe, args, userDataDir, timeoutMs = 30000) {
    const portFile = path.join(userDataDir, 'DevToolsActivePort')
    fs.rmSync(portFile, { force: true })
    const proc = spawn(exe, args.map((a) => (a === '--remote-debugging-pipe' ? '--remote-debugging-port=0' : a)), { stdio: 'ignore' })
    const until = Date.now() + timeoutMs
    let port, wsPath
    while (!port) {
      if (Date.now() > until) throw new Error('the browser did not open a DevTools port within ' + timeoutMs / 1000 + ' s')
      try {
        ;[port, wsPath] = fs.readFileSync(portFile, 'utf8').split(/\r?\n/)
      } catch {
        await new Promise((r) => setTimeout(r, 200))
      }
    }
    const ws = new WebSocket(`ws://127.0.0.1:${port.trim()}${wsPath.trim()}`)
    await new Promise((resolve, reject) => {
      ws.onopen = resolve
      ws.onerror = () => reject(new Error('could not connect to the DevTools port'))
    })
    return new Browser(proc, ws)
  }

  constructor(proc, ws) {
    this.proc = proc
    this.seq = 0
    this.pending = new Map()
    this.listeners = new Set()
    this.buf = Buffer.alloc(0)
    this.stderr = ''
    const failPending = (why) => {
      // A browser that dies must fail what is waiting on it, not hang it.
      for (const [, p] of this.pending) p.reject(new Error(`${p.method}: ${why}. stderr: ${this.stderr.slice(-800)}`))
      this.pending.clear()
    }
    if (ws) {
      this.write = (text) => ws.send(text)
      ws.onmessage = (e) => {
        let msg
        try {
          msg = JSON.parse(e.data)
        } catch {
          return
        }
        this.dispatch(msg)
      }
      // The launcher exits at once; the browser is gone when the socket closes.
      this.exited = new Promise((res) => {
        ws.onclose = () => {
          failPending('the browser closed the DevTools connection')
          res(0)
        }
      })
      return
    }
    this.w = proc.stdio[3]
    this.r = proc.stdio[4]
    this.write = (text) => this.w.write(text + '\0')
    proc.stderr.on('data', (d) => {
      this.stderr = (this.stderr + d.toString()).slice(-20000)
    })
    this.r.on('data', (chunk) => {
      this.buf = Buffer.concat([this.buf, chunk])
      let i
      while ((i = this.buf.indexOf(0)) >= 0) {
        const text = this.buf.subarray(0, i).toString('utf8')
        this.buf = this.buf.subarray(i + 1)
        let msg
        try {
          msg = JSON.parse(text)
        } catch {
          continue
        }
        this.dispatch(msg)
      }
    })
    this.exited = new Promise((res) =>
      proc.on('exit', (code) => {
        failPending(`the browser exited (code ${code})`)
        res(code)
      })
    )
  }

  dispatch(msg) {
    if (msg.id !== undefined) {
      const p = this.pending.get(msg.id)
      if (!p) return
      this.pending.delete(msg.id)
      if (msg.error) p.reject(new Error(`${p.method}: ${msg.error.message}`))
      else p.resolve(msg.result)
    } else {
      for (const fn of this.listeners) fn(msg)
    }
  }

  send(method, params = {}, sessionId) {
    const id = ++this.seq
    const m = { id, method, params }
    if (sessionId) m.sessionId = sessionId
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method })
      this.write(JSON.stringify(m))
    })
  }

  on(fn) {
    this.listeners.add(fn)
    return () => this.listeners.delete(fn)
  }

  async waitFor(pred, timeoutMs = 15000, what = 'condition') {
    const until = Date.now() + timeoutMs
    for (;;) {
      const v = await pred()
      if (v) return v
      if (Date.now() > until) throw new Error(`timed out waiting for ${what}`)
      await new Promise((r) => setTimeout(r, 150))
    }
  }

  /** Attach to a target and return a session helper. */
  async attach(targetId) {
    const { sessionId } = await this.send('Target.attachToTarget', { targetId, flatten: true })
    const self = this
    return {
      sessionId,
      send: (method, params) => self.send(method, params, sessionId),
      // Not JavaScript eval(): sends CDP Runtime.evaluate to a target in a
      // throwaway test browser. Expressions are written by this harness only;
      // nothing from a web page or the network is ever passed here.
      async eval(expression, { timeoutMs = 60000 } = {}) {
        const r = await Promise.race([
          self.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId),
          new Promise((_, rej) => setTimeout(() => rej(new Error('eval timeout: ' + expression.slice(0, 80))), timeoutMs))
        ])
        if (r.exceptionDetails) {
          const d = r.exceptionDetails
          throw new Error('page exception: ' + ((d.exception && d.exception.description) || d.text))
        }
        return r.result.value
      }
    }
  }

  async close() {
    try {
      await Promise.race([this.send('Browser.close'), new Promise((r) => setTimeout(r, 3000))])
    } catch {}
    await Promise.race([this.exited, new Promise((r) => setTimeout(r, 5000))])
    try {
      this.proc.kill()
    } catch {}
  }
}
