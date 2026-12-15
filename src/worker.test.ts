// Runs src/worker.ts against a fake remora daemon on a private named pipe, and a fake GitHub on a
// local port.
import { assert, mockHost, mountWorker, test } from 'orca/testing'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs'
import { createServer as createHttpServer } from 'node:http'
import { createServer, type Server } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import * as main from './worker'
import { ask } from './daemon'
import { DownloadError, fetchBuild, planBuild, pluginRoot, readPin, removeOldCopies, targetOf, type Pin } from './builds'
import { runAgent } from './explain'
import { ANSWER_BYTES, fitDetail, splitSpans } from './pieces'
import { dataDir, defaultEndpoint, resolveExe } from './platform'

const PIPE = `\\\\.\\pipe\\remora-test-${process.pid}`

// The tests never touch the real data folder, or a build that happens to sit in the checkout's bin/.
const TMP = mkdtempSync(join(tmpdir(), 'agent-inspector-test-'))
process.env.REMORA_DATA_DIR = join(TMP, 'data')
const NO_PLUGIN = join(TMP, 'no-plugin')
process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN

const TARGETS = ['x86_64-pc-windows-msvc', 'x86_64-unknown-linux-musl', 'aarch64-apple-darwin']
const TARGET = targetOf(process.platform, process.arch)
const FILE = `remora-${TARGET}${process.platform === 'win32' ? '.exe' : ''}`
const sha256 = (s: string) => createHash('sha256').update(s).digest('hex')

/** A plugin folder whose bin/ holds a fake local build for this computer; null where it has none. */
function fakePlugin(dir: string, content: string): string | null {
  if (!TARGET) return null
  const root = join(TMP, dir)
  mkdirSync(join(root, 'bin'), { recursive: true })
  writeFileSync(join(root, 'bin', FILE), content)
  return root
}

/** A plugin folder whose remora-builds.json names `pin` for every target. */
function pinnedPlugin(dir: string, pin: Pin): string {
  const root = join(TMP, dir)
  mkdirSync(root, { recursive: true })
  writeFileSync(join(root, 'remora-builds.json'), JSON.stringify({ version: '9.9.9', builds: Object.fromEntries(TARGETS.map((t) => [t, pin])) }))
  return root
}

/** A stand-in for GitHub's release downloads: `files` by path, anything else 404. With `hold`, the
 *  second half of each file waits for `release()`. */
async function fakeGitHub(files: Record<string, string>, hold = false) {
  const hits: string[] = []
  let release = () => {}
  const held = new Promise<void>((r) => (release = r))
  const server = createHttpServer(async (req, res) => {
    hits.push(req.url ?? '')
    const body = files[req.url ?? '']
    if (body === undefined) return void res.writeHead(404, 'Not Found').end()
    // GitHub answers a release download with a redirect to its file host.
    if (body.startsWith('redirect:')) return void res.writeHead(302, { location: body.slice('redirect:'.length) }).end()
    res.writeHead(200, { 'content-length': Buffer.byteLength(body) })
    if (!hold) return void res.end(body)
    res.write(body.slice(0, body.length / 2))
    await held
    res.end(body.slice(body.length / 2))
  })
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r))
  const port = (server.address() as { port: number }).port
  return {
    url: (path: string) => `http://127.0.0.1:${port}${path}`,
    hits,
    release: () => release(),
    close: () => {
      release()
      server.closeAllConnections()
      server.close()
    },
  }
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

test("passes along the daemon's run, which its versions belong to", async () => {
  const pipe = `${PIPE}-epoch`
  process.env.REMORA_PIPE = pipe
  const { server, seen } = await fakeDaemon(
    (req) => (req.since === 7 && req.epoch === 42 ? { ok: true, unchanged: true, version: 7, epoch: 42 } : { ok: true, version: 7, epoch: 42, spans: [], stats: {}, session: {} }),
    pipe
  )
  const worker = await mountWorker(main, { host: mockHost() })
  try {
    assert.deepEqual(await worker.request('remora.trace', { session: 's1', since: 7, epoch: 42 }), { unchanged: true, version: 7, epoch: 42 })
    // The same version number from an earlier run of the daemon is a different version.
    const other: any = await worker.request('remora.trace', { session: 's1', since: 7, epoch: 41 })
    assert.equal(other.unchanged, false)
    assert.equal(other.epoch, 42)
    assert.equal(seen.find((r) => r.cmd === 'trace').epoch, 42)
  } finally {
    await worker.deactivate()
    server.close()
    delete process.env.REMORA_PIPE
  }
})

test('fails at once when the daemon hangs up without answering', async () => {
  const pipe = `${PIPE}-hangup`
  process.env.REMORA_PIPE = pipe
  // A daemon that died while answering: the connection closes with no answer.
  const server = createServer((sock) => sock.on('data', () => sock.end()))
  await new Promise<void>((r) => server.listen(pipe, () => r()))
  try {
    const t = Date.now()
    await assert.rejects(ask({ cmd: 'status' }, 10_000), (e: any) => e.code === 'unavailable')
    assert.ok(Date.now() - t < 3000, `took ${Date.now() - t} ms, not the 10 s timeout`)
  } finally {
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

test('finds its own folder and the release builds it names, the way Orca loads it', () => {
  delete process.env.AGENT_INSPECTOR_ROOT
  try {
    const root = pluginRoot()
    assert.ok(existsSync(join(root, 'orca-plugin.json')), root)
    // remora-builds.json, which the release workflow writes, names a build for every target.
    for (const target of TARGETS) {
      const pin = readPin(root, target)
      assert.ok(pin, `remora-builds.json names no build for ${target}`)
      assert.match(pin.url, /^https:\/\/github\.com\/huynhhuy1401\/agent-inspector\/releases\/download\/v\d+\.\d+\.\d+\//)
      assert.ok(pin.url.endsWith(`/${pin.file}`) && pin.file.includes(target), pin.url)
    }
  } finally {
    process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN
  }
})

test('copies a local build into the data folder once, and again when it changes', async () => {
  const root = join(TMP, 'plugin-copy')
  const data = join(TMP, 'copies')
  const name = 'remora-x86_64-pc-windows-msvc.exe'
  mkdirSync(join(root, 'bin'), { recursive: true })
  writeFileSync(join(root, 'bin', name), 'build one')
  const one: any = planBuild(root, data, 'win32', 'x64')
  assert.match(one.exe, /[\\/]bin[\\/][0-9a-f]{12}[\\/]remora\.exe$/)
  await fetchBuild(one, undefined, 'win32')
  assert.equal(readFileSync(one.exe, 'utf8'), 'build one')
  // A damaged copy is replaced; an intact one is kept.
  writeFileSync(one.exe, 'damaged')
  await fetchBuild(one, undefined, 'win32')
  assert.equal(readFileSync(one.exe, 'utf8'), 'build one')
  // A new build gets its own folder; the old copy goes once the new one runs.
  writeFileSync(join(root, 'bin', name), 'build two')
  const two: any = planBuild(root, data, 'win32', 'x64')
  assert.notEqual(two.exe, one.exe)
  await fetchBuild(two, undefined, 'win32')
  removeOldCopies(data, two.hash)
  assert.equal(existsSync(one.exe), false)
  assert.equal(readFileSync(two.exe, 'utf8'), 'build two')
  // Windows on Arm runs the x64 build; other computers have none yet.
  assert.equal((planBuild(root, data, 'win32', 'arm64') as any).exe, two.exe)
  assert.match((planBuild(root, data, 'linux', 'arm64') as any).missing, /no remora build for Linux on arm64/)
  assert.match((planBuild(root, data, 'darwin', 'arm64') as any).missing, /remora-builds\.json has none for aarch64-apple-darwin/)
})

test('downloads the release build once, and refuses one that does not match', async () => {
  const body = 'a remora build'
  const gh = await fakeGitHub({ '/v9/remora': body, '/v9/bigger': `${body}, and more`, '/release/remora': 'redirect:/v9/remora' })
  const data = join(TMP, 'downloads')
  const pin: Pin = { file: 'remora', url: gh.url('/release/remora'), size: body.length, sha256: sha256(body) }
  try {
    const plan: any = planBuild(pinnedPlugin('plugin-pinned', pin), data, 'linux', 'x64')
    assert.equal(plan.exe, join(data, 'bin', pin.sha256.slice(0, 12), 'remora'))
    const seen: number[] = []
    await fetchBuild(plan, (got) => seen.push(got), 'linux')
    assert.equal(readFileSync(plan.exe, 'utf8'), body)
    assert.equal(seen[seen.length - 1], body.length)
    assert.deepEqual(gh.hits, ['/release/remora', '/v9/remora'])
    // The copy is checked and kept: no second download.
    await fetchBuild(plan, undefined, 'linux')
    assert.equal(gh.hits.length, 2)

    // Into a folder of their own: `data` already has an intact copy of the build with that hash.
    const refused = async (p: Pin, message: RegExp, mismatch: boolean) => {
      const plan: any = planBuild(pinnedPlugin('plugin-refused', p), join(TMP, 'refused'), 'linux', 'x64')
      const e: any = await fetchBuild(plan, undefined, 'linux').then(
        () => null,
        (err) => err,
      )
      assert.ok(e instanceof DownloadError, String(e))
      assert.match(e.message, message)
      assert.equal(e.mismatch, mismatch)
      assert.equal(existsSync(plan.exe), false)
    }
    await refused({ ...pin, sha256: sha256('another build') }, /does not match the SHA-256/, true)
    await refused({ ...pin, url: gh.url('/v9/bigger') }, /larger than the 14 bytes/, true)
    await refused({ ...pin, url: gh.url('/v9/gone'), sha256: sha256('x') }, /127\.0\.0\.1:\d+ answered 404 Not Found/, false)
  } finally {
    gh.close()
  }
  // A port nothing listens on any more (and no connection to it is pooled).
  const dead = await fakeGitHub({})
  dead.close()
  const offline: any = planBuild(pinnedPlugin('plugin-offline', { ...pin, url: dead.url('/v9/remora'), sha256: sha256('y') }), data, 'linux', 'x64')
  await assert.rejects(fetchBuild(offline, undefined, 'linux'), /could not reach 127\.0\.0\.1:\d+: connect ECONNREFUSED/)
})

test('downloads remora on its first start, showing how far it got', async () => {
  if (!TARGET) return
  const body = 'not really a program, but the expected file'
  const gh = await fakeGitHub({ [`/v9/${FILE}`]: body }, true)
  process.env.REMORA_PIPE = `${PIPE}-download`
  process.env.AGENT_INSPECTOR_START_WAIT_MS = '300'
  const pin: Pin = { file: FILE, url: gh.url(`/v9/${FILE}`), size: body.length, sha256: sha256(body) }
  process.env.AGENT_INSPECTOR_ROOT = pinnedPlugin('plugin-first-start', pin)
  const worker = await mountWorker(main, { host: mockHost() })
  try {
    // Half the file is in: the answer says so, and the download carries on.
    const first: any = await worker.request('remora.status')
    assert.equal(first.preparing, true, JSON.stringify(first))
    assert.match(first.error, /^Downloading remora from GitHub: 0\.0 of 0\.0 MB\.$/)
    gh.release()
    // Then it starts the file, which is no real program here, and says so.
    let s: any = first
    for (let i = 0; i < 40 && s.preparing; i++) s = await worker.request('remora.status')
    assert.equal(s.running, false)
    assert.match(s.hint, /could not start remora/)
    const exe = join(dataDir(), 'bin', pin.sha256.slice(0, 12), process.platform === 'win32' ? 'remora.exe' : 'remora')
    assert.ok(s.hint.includes(exe), s.hint)
    assert.equal(readFileSync(exe, 'utf8'), body)
    assert.equal(gh.hits.length, 1)
  } finally {
    await worker.deactivate()
    gh.close()
    delete process.env.AGENT_INSPECTOR_START_WAIT_MS
  }

  // A build GitHub does not have: the panel hears why, and how to get remora another way.
  const gone = await fakeGitHub({})
  const missing: Pin = { ...pin, url: gone.url('/v9/gone'), sha256: sha256('gone') }
  process.env.AGENT_INSPECTOR_ROOT = pinnedPlugin('plugin-gone', missing)
  const again = await mountWorker(main, { host: mockHost() })
  try {
    const s: any = await again.request('remora.status')
    assert.equal(s.running, false)
    assert.match(s.error, /^Could not download remora: 127\.0\.0\.1:\d+ answered 404 Not Found\.$/)
    assert.ok(s.hint.includes(missing.url), s.hint)
    // It waits before downloading again on its own; Start remora tries at once.
    assert.equal(((await again.request('remora.status')) as any).error, s.error)
    assert.equal(gone.hits.length, 1)
    await again.request('remora.status', { start: true })
    assert.equal(gone.hits.length, 2)
  } finally {
    await again.deactivate()
    gone.close()
    delete process.env.REMORA_PIPE
    process.env.AGENT_INSPECTOR_ROOT = NO_PLUGIN
  }
})

test('keeps its own remora running, and replaces any other one', async () => {
  const root = fakePlugin('plugin-replace', 'not really a program')
  if (!root) return
  const own: any = planBuild(root, dataDir())
  await fetchBuild(own)
  let exe = own.exe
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
    assert.match(s.hint, /could not start remora/)
    assert.ok(s.hint.includes(own.exe), s.hint)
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

// Orca refuses a panel request whose answer is over 1 MiB.
const MiB = 1024 * 1024
const size = (v: unknown) => Buffer.byteLength(JSON.stringify(v))
const step = (i: number) => ({ id: `toolu_${i}`, kind: 'tool', name: 'Bash', label: `Ran step ${i}`, start_ms: 1_000 + i, preview: 'x'.repeat(480) })

test('splits a long trace into pieces that each fit one answer, newest first', () => {
  const trace = { version: 3, stats: { spans: 3000 }, spans: Array.from({ length: 3000 }, (_, i) => step(i)) }
  const pieces = splitSpans(trace)
  assert.ok(pieces.length >= 3, `${pieces.length} pieces`)
  assert.ok(size({ ...trace, spans: pieces[0], rest: 'token-0000000000000-000000' }) <= ANSWER_BYTES)
  for (const p of pieces.slice(1)) assert.ok(size({ spans: p, rest: 'token-0000000000000-000000' }) <= ANSWER_BYTES)
  // Every step exactly once, the newest in the first piece, each piece in order.
  assert.deepEqual(pieces.slice().reverse().flat().map((s) => s.id), trace.spans.map((s) => s.id))
  assert.equal(pieces[0][pieces[0].length - 1].id, 'toolu_2999')
  // A short trace stays whole.
  assert.equal(splitSpans({ spans: [step(1), step(2)] }).length, 1)
  assert.deepEqual(splitSpans({ spans: [] }), [[]])
})

test('sends a trace over 1 MiB in pieces the panel puts back together', async () => {
  const pipe = `${PIPE}-long`
  process.env.REMORA_PIPE = pipe
  const spans = Array.from({ length: 3000 }, (_, i) => step(i))
  const { server } = await fakeDaemon((req) => (req.cmd === 'trace' ? { ok: true, version: 9, stats: { spans: spans.length }, session: { id: 's1' }, spans } : { ok: false }), pipe)
  const worker = await mountWorker(main, { host: mockHost() })
  try {
    assert.ok(size({ spans }) > MiB, 'the trace has to be over 1 MiB for this test')
    const first: any = await worker.request('remora.trace', { session: 's1', limit: 1e6 })
    assert.ok(size(first) < MiB, `first answer ${size(first)} bytes`)
    assert.equal(first.version, 9)
    const got = [...first.spans]
    for (let token = first.rest; token; ) {
      const piece: any = await worker.request('remora.trace.rest', { token })
      assert.ok(size(piece) < MiB, `piece ${size(piece)} bytes`)
      got.push(...piece.spans)
      token = piece.rest
    }
    assert.equal(got.length, spans.length)
    assert.equal(new Set(got.map((s) => s.id)).size, spans.length)
    // A token is good for one trace only.
    await assert.rejects(worker.request('remora.trace.rest', { token: first.rest }), /expired/)
  } finally {
    await worker.deactivate()
    server.close()
    delete process.env.REMORA_PIPE
  }
})

test('cuts a step with thousands of processes to fit, keeping the ones still running', () => {
  const proc = (i: number) => ({ pid: i, exe: 'node.exe', cmdline: `node worker.js --shard ${i} ${'-'.repeat(300)}`, alive: i % 1000 === 7, orphan: false, ports: [] })
  const detail = { span: { id: 'toolu_big', label: 'Ran npm test' }, procs: Array.from({ length: 4000 }, (_, i) => proc(i)), files: [], file_groups: [] }
  assert.ok(size(detail) > MiB)
  const fit = fitDetail(detail)
  assert.ok(size(fit) <= ANSWER_BYTES, `${size(fit)} bytes`)
  assert.equal(fit.procs_omitted, 4000 - fit.procs.length)
  // The four still running are kept; the order stays as it was.
  assert.deepEqual(fit.procs.filter((p) => p.alive).map((p) => p.pid), [7, 1007, 2007, 3007])
  assert.ok(fit.procs.every((p, i) => i === 0 || p.pid > fit.procs[i - 1].pid))
  // A detail that fits is left alone.
  const small = { ...detail, procs: detail.procs.slice(0, 10) }
  assert.equal(fitDetail(small), small)
})
