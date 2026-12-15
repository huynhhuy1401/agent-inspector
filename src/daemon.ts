// Client for the remora daemon: one JSON request per line over a local endpoint, the named pipe
// \\.\pipe\remora on Windows or the Unix socket <data dir>/remora.sock on Linux and macOS.
import { connect } from 'node:net'
import { spawn } from 'node:child_process'
import { defaultEndpoint } from './platform'

/** Tests point this at a fake daemon. */
export function pipePath(): string {
  return process.env.REMORA_PIPE || defaultEndpoint()
}

export class DaemonError extends Error {
  code: string
  constructor(message: string, code = 'unavailable') {
    super(message)
    this.code = code
  }
}

/** Sends one request and resolves with the daemon's JSON answer. */
export function ask<T = any>(req: Record<string, unknown>, timeoutMs = 4000): Promise<T> {
  return new Promise((resolve, reject) => {
    const sock = connect(pipePath())
    let buf = ''
    let done = false
    const finish = (fn: () => void) => {
      if (done) return
      done = true
      clearTimeout(timer)
      sock.destroy()
      fn()
    }
    const timer = setTimeout(() => finish(() => reject(new DaemonError('remora daemon timed out', 'timeout'))), timeoutMs)
    sock.setEncoding('utf8')
    sock.on('connect', () => sock.write(JSON.stringify(req) + '\n'))
    sock.on('data', (chunk: string) => {
      buf += chunk
      const nl = buf.indexOf('\n')
      if (nl < 0) return
      finish(() => {
        try {
          resolve(JSON.parse(buf.slice(0, nl)))
        } catch (e) {
          reject(new DaemonError(`bad answer from daemon: ${String(e)}`, 'action_failed'))
        }
      })
    })
    sock.on('error', (e: NodeJS.ErrnoException) =>
      // No pipe or socket file (ENOENT), or a socket left by a daemon that died (ECONNREFUSED).
      finish(() => reject(new DaemonError(e.code === 'ENOENT' || e.code === 'ECONNREFUSED' ? 'remora daemon is not running' : e.message)))
    )
    // A daemon that hangs up without answering (it died mid-request) fails the request now, not
    // when the timeout runs out. After an answer or an error this does nothing.
    sock.on('close', () => finish(() => reject(new DaemonError('remora closed the connection without answering'))))
  })
}

/** Like `ask`, but turns `{ ok: false, error }` answers into thrown errors. */
export async function askOk<T = any>(req: Record<string, unknown>, timeoutMs?: number): Promise<T> {
  const v = await ask<any>(req, timeoutMs)
  if (!v || v.ok === false) throw new DaemonError(v?.error ?? 'daemon refused the request', 'action_failed')
  return v as T
}

/** Asks the running daemon to quit and waits until its endpoint is free; false if it never was. */
export async function stopDaemon(timeoutMs = 5000): Promise<boolean> {
  await ask({ cmd: 'shutdown' }, 1500).catch(() => {})
  const until = Date.now() + timeoutMs
  while (Date.now() < until) {
    if (!(await ask({ cmd: 'ping' }, 500).then(() => true, () => false))) return true
    await new Promise((r) => setTimeout(r, 150))
  }
  return false
}

/** Runs `<exe> start [args]`, which launches the daemon detached and waits until it answers. */
export function startDaemon(exe: string, args: string[] = []): Promise<{ ok: boolean; output: string }> {
  return new Promise((resolve) => {
    let output = ''
    let child
    try {
      child = spawn(exe, ['start', ...args], { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] })
    } catch (e) {
      resolve({ ok: false, output: String(e) })
      return
    }
    child.stdout?.on('data', (d) => (output += d))
    child.stderr?.on('data', (d) => (output += d))
    child.on('error', (e) => resolve({ ok: false, output: `${exe}: ${e.message}` }))
    child.on('exit', (code) => resolve({ ok: code === 0, output: output.trim() }))
  })
}
