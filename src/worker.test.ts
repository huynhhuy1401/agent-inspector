// Runs src/worker.ts against a fake remora daemon on a private named pipe.
import { assert, mockHost, mountWorker, test } from 'orca/testing'
import { createServer, type Server } from 'node:net'
import * as main from './worker'
import { runAgent } from './explain'
import { defaultEndpoint, resolveExe } from './platform'

const PIPE = `\\\\.\\pipe\\remora-test-${process.pid}`

function fakeDaemon(answer: (req: any) => unknown): Promise<{ server: Server; seen: any[] }> {
  const seen: any[] = []
  const server = createServer((sock) => {
    let buf = ''
    sock.setEncoding('utf8')
    sock.on('data', (d: string) => {
      buf += d
      let nl
      while ((nl = buf.indexOf('\n')) >= 0) {
        const req = JSON.parse(buf.slice(0, nl))
        buf = buf.slice(nl + 1)
        seen.push(req)
        sock.write(JSON.stringify(answer(req)) + '\n')
      }
    })
  })
  return new Promise((resolve) => server.listen(PIPE, () => resolve({ server, seen })))
}

test('relays status, traces and kills to the daemon', async () => {
  process.env.REMORA_PIPE = PIPE
  const { server, seen } = await fakeDaemon((req) => {
    switch (req.cmd) {
      case 'status':
        return { ok: true, version: '0.1.0', pid: 1, agents: [{ pid: 6048 }], tracked_procs: 3, watched_folders: 1 }
      case 'trace':
        return req.since === 7 ? { ok: true, unchanged: true, version: 7 } : { ok: true, version: 7, spans: [], stats: {}, session: {} }
      case 'kill':
        return req.pid === 1 ? { ok: true, killed: [1], errors: [] } : { ok: false, error: 'remora only kills processes it saw an agent start' }
      default:
        return { ok: false, error: 'unknown' }
    }
  })
  const worker = await mountWorker(main, { host: mockHost() })
  try {
    assert.deepEqual(await worker.request('remora.status'), { running: true, version: '0.1.0', pid: 1, agents: 1, trackedProcs: 3, watched: 1 })
    const first: any = await worker.request('remora.trace', { session: 's1' })
    assert.equal(first.unchanged, false)
    assert.deepEqual(await worker.request('remora.trace', { session: 's1', since: 7 }), { unchanged: true, version: 7 })
    assert.deepEqual(await worker.request('remora.kill', { pid: 1, createMs: 5 }), { killed: [1], errors: [] })
    await assert.rejects(worker.request('remora.kill', { pid: 2, createMs: 5 }), /only kills processes it saw/)
    assert.deepEqual(seen.find((r) => r.cmd === 'kill'), { cmd: 'kill', pid: 1, create_ms: 5 })
  } finally {
    await worker.deactivate()
    server.close()
    delete process.env.REMORA_PIPE
  }
})

test('reports a missing daemon without starting one when autoStart is off', async () => {
  process.env.REMORA_PIPE = `${PIPE}-absent`
  const worker = await mountWorker(main, { host: mockHost({ settings: { autoStart: false, daemonPath: 'remora' } }) })
  try {
    const s: any = await worker.request('remora.status')
    assert.equal(s.running, false)
    assert.match(s.error, /not running/)
  } finally {
    await worker.deactivate()
    delete process.env.REMORA_PIPE
  }
})

test('names the agent that explains, defaulting to Claude Code', async () => {
  const worker = await mountWorker(main, { host: mockHost({ settings: { explainAgent: 'codex' } }) })
  const fallback = await mountWorker(main, { host: mockHost({ settings: { explainAgent: 'nonsense' } }) })
  try {
    assert.deepEqual(await worker.request('remora.explain.info'), { agent: 'codex', label: 'Codex' })
    assert.deepEqual(await fallback.request('remora.explain.info'), { agent: 'claude', label: 'Claude Code' })
  } finally {
    await worker.deactivate()
    await fallback.deactivate()
  }
})

test('finds the daemon and the CLIs on Windows, Linux and macOS', () => {
  // The same socket paths as the daemon's store::data_dir() and ipc::endpoint().
  assert.equal(defaultEndpoint('win32', {}, 'C:\\Users\\u'), '\\\\.\\pipe\\remora')
  assert.equal(defaultEndpoint('linux', {}, '/home/u'), '/home/u/.local/state/remora/remora.sock')
  assert.equal(defaultEndpoint('darwin', {}, '/Users/u'), '/Users/u/Library/Application Support/remora/remora.sock')
  assert.equal(defaultEndpoint('linux', { REMORA_DATA_DIR: '/tmp/r' }, '/home/u'), '/tmp/r/remora.sock')
  // A Dock-started app's PATH lacks ~/.local/bin, where Claude Code's installer puts `claude`.
  const installed = (p: string) => p === '/Users/u/.local/bin/claude'
  assert.equal(resolveExe('claude', 'darwin', { PATH: '/usr/bin:/bin' }, '/Users/u', installed), '/Users/u/.local/bin/claude')
  assert.equal(resolveExe('remora', 'linux', { PATH: '/usr/bin' }, '/home/u', () => false), 'remora')
  assert.equal(resolveExe('/opt/remora', 'linux', {}, '/home/u', () => true), '/opt/remora')
  assert.equal(resolveExe('remora', 'win32', {}, 'C:\\u', () => true), 'remora')
})

test('runAgent pipes the prompt on stdin and reports a missing CLI clearly', async () => {
  // `node -e` stands in for the agent: it echoes stdin back, the way `claude -p` prints its answer.
  const node = process.execPath
  assert.equal(await runAgent('claude', '  hello agent\n', { exe: node, args: ['-e', 'process.stdin.pipe(process.stdout)'], timeoutMs: 10_000 }), 'hello agent')
  await assert.rejects(runAgent('claude', 'x', { exe: node, args: ['-e', 'console.error("not signed in");process.exit(3)'], timeoutMs: 10_000 }), /Claude Code exited with code 3: not signed in/)
  await assert.rejects(runAgent('claude', 'x', { exe: 'remora-no-such-agent-cli', timeoutMs: 10_000 }), /Could not find `remora-no-such-agent-cli`/)
})
