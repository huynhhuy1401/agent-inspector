// Runs src/worker.ts against a fake remora daemon on a private named pipe.
import { assert, mockHost, mountWorker, test } from 'orca/testing'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs'
import { createServer, type Server } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import * as main from './worker'
import { bundledName, pluginRoot, prepareBundled, removeOldCopies } from './bundled'
import { runAgent } from './explain'
import { dataDir, defaultEndpoint, resolveExe } from './platform'

const PIPE = `\\\\.\\pipe\\remora-test-${process.pid}`

// The tests never touch the real data folder, or a build that happens to sit in the checkout's bin/.
const TMP = mkdtempSync(join(tmpdir(), 'agent-inspector-test-'))
process.env.REMORA_DATA_DIR = join(TMP, 'data')
const NO_PLUGIN = join(TMP, 'no-plugin')
process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN

/** A plugin folder whose bin/ holds a fake build for this computer; null where none is bundled. */
function fakePlugin(dir: string, content: string): string | null {
  const name = bundledName(process.platform, process.arch)
  if (!name) return null
  const root = join(TMP, dir)
  mkdirSync(join(root, 'bin'), { recursive: true })
  writeFileSync(join(root, 'bin', name), content)
  return root
}

/** A daemon stand-in. With `quit`, a `shutdown` request closes it, as the real one exits. */
function fakeDaemon(answer: (req: any) => unknown, pipe = PIPE, quit = false): Promise<{ server: Server; seen: any[] }> {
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
        if (quit && req.cmd === 'shutdown') server.close()
      }
    })
  })
  return new Promise((resolve) => server.listen(pipe, () => resolve({ server, seen })))
}

async function until(what: string, check: () => boolean): Promise<void> {
  for (let i = 0; i < 60 && !check(); i++) await new Promise((r) => setTimeout(r, 50))
  assert.ok(check(), `timed out waiting for ${what}`)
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

test('finds its own folder, which holds bin/, the way Orca loads it', () => {
  delete process.env.AGENT_INSPECTOR_ROOT
  try {
    assert.ok(existsSync(join(pluginRoot(), 'orca-plugin.json')), pluginRoot())
  } finally {
    process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN
  }
})

test('copies the bundled build into the data folder once, and again when it changes', () => {
  const root = join(TMP, 'plugin-copy')
  const data = join(TMP, 'copies')
  const name = 'remora-x86_64-pc-windows-msvc.exe'
  mkdirSync(join(root, 'bin'), { recursive: true })
  writeFileSync(join(root, 'bin', name), 'build one')
  const one: any = prepareBundled(root, data, 'win32', 'x64')
  assert.match(one.exe, /[\\/]bin[\\/][0-9a-f]{12}[\\/]remora\.exe$/)
  assert.equal(readFileSync(one.exe, 'utf8'), 'build one')
  // A damaged copy is replaced; an intact one is kept.
  writeFileSync(one.exe, 'damaged')
  assert.equal((prepareBundled(root, data, 'win32', 'x64') as any).exe, one.exe)
  assert.equal(readFileSync(one.exe, 'utf8'), 'build one')
  // A new build (a plugin update) gets its own folder; the old copy goes once the new one runs.
  writeFileSync(join(root, 'bin', name), 'build two')
  const two: any = prepareBundled(root, data, 'win32', 'x64')
  assert.notEqual(two.exe, one.exe)
  removeOldCopies(data, two.hash)
  assert.equal(existsSync(one.exe), false)
  assert.equal(readFileSync(two.exe, 'utf8'), 'build two')
  // Windows on Arm runs the x64 build; other computers have none yet.
  assert.equal(bundledName('win32', 'arm64'), name)
  assert.match((prepareBundled(root, data, 'linux', 'arm64') as any).missing, /no remora build for Linux on arm64/)
  assert.match((prepareBundled(root, data, 'darwin', 'arm64') as any).missing, /bin\/remora-aarch64-apple-darwin is missing/)
})

test('keeps the bundled remora running, and replaces any other one', async () => {
  const root = fakePlugin('plugin-replace', 'not really a program')
  if (!root) return
  const own: string = (prepareBundled(root, dataDir()) as any).exe
  let exe = own
  const pipe = `${PIPE}-replace`
  process.env.REMORA_PIPE = pipe
  process.env.AGENT_INSPECTOR_ROOT = root
  const { server, seen } = await fakeDaemon(
    (req) => (req.cmd === 'status' ? { ok: true, version: '0.2.0', pid: 9, exe, agents: [], tracked_procs: 0, watched_folders: 0 } : { ok: true }),
    pipe,
    true,
  )
  try {
    const keep = await mountWorker(main, { host: mockHost() })
    assert.equal(((await keep.request('remora.status')) as any).running, true)
    assert.equal(seen.some((r) => r.cmd === 'shutdown'), false)
    await keep.deactivate()

    // An older remora (one installed by hand, or a previous version's copy) holds the endpoint.
    exe = join(TMP, 'elsewhere', 'remora.exe')
    const replace = await mountWorker(main, { host: mockHost() })
    const s: any = await replace.request('remora.status')
    assert.equal(seen.some((r) => r.cmd === 'shutdown'), true)
    // It then starts its own copy, which is no real program here, and says so.
    assert.equal(s.running, false)
    assert.match(s.hint, /could not start the remora that comes with it/)
    assert.ok(s.hint.includes(own), s.hint)
    await replace.deactivate()
  } finally {
    server.close()
    delete process.env.REMORA_PIPE
    process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN
  }
})

test('checks on remora when an agent starts working', async () => {
  const pipe = `${PIPE}-wake`
  process.env.REMORA_PIPE = pipe
  const { server, seen } = await fakeDaemon(() => ({ ok: true, version: '0.2.0', pid: 9, agents: [], tracked_procs: 0, watched_folders: 0 }), pipe)
  const worker = await mountWorker(main, { host: mockHost() })
  try {
    await worker.emit('agent.status.changed', { workspaceId: null, paneKey: 'p', state: 'done', receivedAt: Date.now() })
    await new Promise((r) => setTimeout(r, 200))
    assert.equal(seen.length, 0)
    await worker.emit('agent.status.changed', { workspaceId: null, paneKey: 'p', state: 'working', receivedAt: Date.now() })
    await until('a status request', () => seen.some((r) => r.cmd === 'status'))
  } finally {
    await worker.deactivate()
    server.close()
    delete process.env.REMORA_PIPE
  }
})

test('finds the daemon and the CLIs on Windows, Linux and macOS', () => {
  // The same folders and socket paths as the daemon's store::data_dir() and ipc::endpoint().
  assert.equal(dataDir('win32', { LOCALAPPDATA: 'C:\\Users\\u\\AppData\\Local' }, 'C:\\Users\\u'), 'C:\\Users\\u\\AppData\\Local\\remora')
  assert.equal(dataDir('darwin', {}, '/Users/u'), '/Users/u/Library/Application Support/remora')
  assert.equal(dataDir('linux', { REMORA_DATA_DIR: '/tmp/r' }, '/home/u'), '/tmp/r')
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
