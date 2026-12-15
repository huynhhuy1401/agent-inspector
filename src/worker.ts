// Agent Inspector's worker: gets and runs the remora daemon (see builds.ts), relays panel requests
// to it and, on request, asks the person's coding agent to explain a tool call. Runs in Orca's
// plugin Node process; no build step.
import type { OrcaWorkerApi } from 'orca/worker'
import type { DaemonStatus, SpanDetail, SpanRow } from './protocol'
import { ask, askOk, DaemonError, startDaemon, stopDaemon } from './daemon'
import { DownloadError, fetchBuild, planBuild, pluginRoot, removeOldCopies, type Build, type Plan } from './builds'
import { EXPLAIN_AGENTS, explainAgent, runAgent } from './explain'
import { fitDetail, splitSpans } from './pieces'
import { dataDir, resolveExe } from './platform'
import { existsSync, mkdirSync, readFileSync, realpathSync, statSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'

const REPO = 'https://github.com/huynhhuy1401/agent-inspector'
const TAB = 'Agent Inspector' // the file the tab opens; matches customEditors[0].filenames in orca-plugin.json
const DIR = 'agent-inspector'
const PLACEHOLDER = 'Agent Inspector. This file only exists so Orca can open Agent Inspector in a tab.\n'

/** Orca shows plugin UI in a main tab only as a custom editor for a file inside a workspace, so
 *  Agent Inspector opens a placeholder file named `Agent Inspector` there (the editor ignores its
 *  content). It goes in `.git/agent-inspector/` when `.git` is a folder, so git never sees it;
 *  otherwise (worktrees, plain folders) in `.agent-inspector/`, which is added to git's exclude
 *  list when there is one. Returns the workspace-relative path. */
export function tabFile(root: string): string {
  const write = (abs: string) => {
    if (!existsSync(abs)) {
      mkdirSync(dirname(abs), { recursive: true })
      writeFileSync(abs, PLACEHOLDER)
    }
  }
  const dotGit = join(root, '.git')
  if (existsSync(dotGit) && statSync(dotGit).isDirectory()) {
    write(join(dotGit, DIR, TAB))
    return `.git/${DIR}/${TAB}`
  }
  write(join(root, `.${DIR}`, TAB))
  try {
    // A worktree's `.git` is a file: "gitdir: <dir>"; that dir's `commondir` names the shared one.
    const gitdir = readFileSync(dotGit, 'utf8').match(/^gitdir:\s*(.+)$/m)?.[1]?.trim()
    if (gitdir) {
      const gd = resolve(root, gitdir)
      const common = existsSync(join(gd, 'commondir')) ? resolve(gd, readFileSync(join(gd, 'commondir'), 'utf8').trim()) : gd
      const exclude = join(common, 'info', 'exclude')
      const cur = existsSync(exclude) ? readFileSync(exclude, 'utf8') : ''
      if (!new RegExp(`^/?\\.${DIR}/?$`, 'm').test(cur)) {
        mkdirSync(dirname(exclude), { recursive: true })
        writeFileSync(exclude, `${cur}${cur && !cur.endsWith('\n') ? '\n' : ''}.${DIR}/\n`)
      }
    }
  } catch {
    // not a git checkout: nothing to exclude
  }
  return `.${DIR}/${TAB}`
}

async function openTab(orca: OrcaWorkerApi): Promise<{ opened: true }> {
  const ctx = await orca.host.call('workspace.readContext', undefined)
  const { workspaces } = await orca.host.call('workspace.list', {})
  const ws = workspaces.find((w) => w.id === ctx?.workspaceId) ?? workspaces.find((w) => w.hostId === 'local' || !w.hostId)
  if (!ws) throw new DaemonError('Open a workspace in Orca first.', 'invalid_params')
  return orca.host.call('editor.open', { workspaceId: ws.id, path: tabFile(ws.path) })
}

// ---------------- running remora ----------------

/** A remora the plugin starts quits after this long with no agent running and no request. The
 *  plugin starts it again when an agent gets to work or the panel opens. */
const IDLE_EXIT_SECS = 600
/** How long to wait before starting remora on its own again after a try. */
const RETRY_START_MS = 15_000
/** How long to wait before downloading remora on its own again after a download failed, and after
 *  one that came back as a different file. */
const RETRY_DOWNLOAD_MS = 2 * 60_000
const RETRY_MISMATCH_MS = 30 * 60_000
/** How long to wait before trying again to replace another remora that would not quit. */
const RETRY_REPLACE_MS = 5 * 60_000
/** How long a status request waits for a start before answering with how far it got, so the
 *  panel can show a slow download's progress. The start carries on meanwhile. */
const START_WAIT_MS = 4_000

let lastStartAttempt = 0
let downloadRetryAt = 0
let lastReplace = 0
let lastWake = 0
/** Why the last start failed, reported until remora runs. */
let lastFailure: { error: string; hint: string } | null = null
let planned: Plan | null = null
/** The start under way, shared by every request that comes in meanwhile. */
let starting: Promise<DaemonStatus> | null = null
let progress: { got: number; size: number } | null = null

type Launch = { exe: string; custom: true } | { exe: string; custom: false; build: Build }

const setPath = 'set its full path in Settings → Agent Inspector'

/** Which build this computer runs, decided once per worker. A failure is retried. */
function plan(orca: OrcaWorkerApi): Plan {
  if (planned) return planned
  try {
    return (planned = planBuild(pluginRoot(), dataDir()))
  } catch (e) {
    orca.log(`finding the remora build failed: ${(e as Error).message}`)
    return { missing: `Could not read the remora build: ${(e as Error).message}` }
  }
}

/** Which remora to run: the release build Agent Inspector downloads, unless Settings names another. */
async function launch(orca: OrcaWorkerApi): Promise<Launch | { error: string; hint: string }> {
  const setting = String((await orca.settings.get('daemonPath')) ?? '').trim()
  // "remora", the default before Agent Inspector got remora itself, means no choice was made.
  if (setting && setting !== 'remora') return { exe: resolveExe(setting), custom: true }
  const p = plan(orca)
  if ('exe' in p) return { exe: p.exe, custom: false, build: p }
  if (setting === 'remora') return { exe: resolveExe(setting), custom: true }
  return { error: p.missing, hint: `Build remora from source (${REPO}#build-remora-yourself) and ${setPath}.` }
}

/** Why getting the build failed, and what the person can do about it. */
function fetchFailure(build: Build, e: unknown): { error: string; hint: string } {
  const message = (e as Error)?.message ?? String(e)
  if (!('pin' in build)) return { error: `Could not copy remora into ${dataDir()}: ${message}.`, hint: 'Check that folder, then press Start remora.' }
  if (e instanceof DownloadError && e.mismatch)
    return { error: `The remora download was not the file Agent Inspector expects (${message}), so it was not run.`, hint: `Try again later. If it keeps happening, please report it at ${REPO}/issues.` }
  if (!(e instanceof DownloadError)) return { error: `Could not save remora into ${dataDir()}: ${message}.`, hint: 'Check that folder, then press Start remora.' }
  return {
    error: `Could not download remora: ${message}.`,
    hint: `Agent Inspector downloads remora, the program that watches your agents, from GitHub the first time it runs. Check your connection, then press Start remora. Or download ${build.pin.url} yourself and ${setPath}.`,
  }
}

/** Whether two paths name the same file. */
function sameFile(a: unknown, b: string): boolean {
  if (typeof a !== 'string' || !a) return false
  const norm = (p: string) => {
    let r: string
    try {
      r = realpathSync.native(p)
    } catch {
      r = resolve(p)
    }
    return process.platform === 'win32' ? r.replace(/^\\\\\?\\/, '').toLowerCase() : r
  }
  return norm(a) === norm(b)
}

function running(s: any, started = false): DaemonStatus {
  return { running: true, ...(started ? { started: true } : {}), version: s.version, pid: s.pid, agents: s.agents.length, trackedProcs: s.tracked_procs, watched: s.watched_folders }
}

/** Gets the build (downloading it the first time), then starts it. With `replacing`, the remora
 *  that answered then is stopped first, once the build is ready, so a failed download leaves it be. */
async function start(orca: OrcaWorkerApi, how: Launch, replacing?: any): Promise<DaemonStatus> {
  lastStartAttempt = Date.now()
  if (!how.custom) {
    try {
      await fetchBuild(how.build, (got, size) => (progress = { got, size }))
    } catch (e) {
      planned = null // decide again next time, in case the plugin folder changed
      lastFailure = fetchFailure(how.build, e)
      if ('pin' in how.build) downloadRetryAt = Date.now() + (e instanceof DownloadError && e.mismatch ? RETRY_MISMATCH_MS : RETRY_DOWNLOAD_MS)
      orca.log(`getting remora failed: ${(e as Error)?.message ?? e}`)
      return replacing ? running(replacing) : { running: false, ...lastFailure }
    } finally {
      progress = null
    }
  }
  if (replacing && !(await stopDaemon())) {
    orca.log('the other remora did not quit; using it')
    return running(replacing)
  }
  const r = await startDaemon(how.exe, ['--idle-exit', String(IDLE_EXIT_SECS)])
  orca.log(`remora start (${how.exe}) → ${r.ok ? 'ok' : 'failed'}: ${r.output}`)
  const s = r.ok ? await askOk<any>({ cmd: 'status' }, 2000).catch(() => null) : null
  if (s) {
    lastFailure = null
    if (!how.custom) removeOldCopies(dataDir(), how.build.hash)
    return running(s, true)
  }
  planned = null // copy or download it again next time, in case the file was the problem
  lastFailure = {
    error: r.output || 'remora did not start.',
    hint: how.custom
      ? `Check the remora path in Settings → Agent Inspector (now ${how.exe}), or clear it to use the remora Agent Inspector downloads.`
      : `Agent Inspector could not start remora (${how.exe}). If your antivirus stopped it, allow that file, then press Start remora.`,
  }
  return { running: false, ...lastFailure }
}

/** Starts remora unless a start is already under way, which it then joins. */
function begin(orca: OrcaWorkerApi, how: Launch, replacing?: any): Promise<DaemonStatus> {
  if (starting) return starting
  const p: Promise<DaemonStatus> = start(orca, how, replacing).finally(() => {
    if (starting === p) starting = null
  })
  return (starting = p)
}

/** Waits up to START_WAIT_MS for a start; if it takes longer (a slow download), answers with
 *  `meanwhile`, or with how far the start got, and lets the start carry on. */
async function settle(p: Promise<DaemonStatus>, meanwhile?: DaemonStatus): Promise<DaemonStatus> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const late = new Promise<DaemonStatus>((resolve) => {
    // Tests wait less.
    timer = setTimeout(() => resolve(meanwhile ?? preparing()), Number(process.env.AGENT_INSPECTOR_START_WAIT_MS) || START_WAIT_MS)
  })
  try {
    return await Promise.race([p, late])
  } finally {
    clearTimeout(timer)
  }
}

function preparing(): DaemonStatus {
  const mb = (n: number) => (n / 1048576).toFixed(1)
  return progress
    ? {
        running: false,
        preparing: true,
        error: `Downloading remora from GitHub: ${mb(progress.got)} of ${mb(progress.size)} MB.`,
        hint: 'Agent Inspector downloads remora, the program that watches your agents, the first time it runs, and checks it against the SHA-256 it ships with.',
      }
    : { running: false, preparing: true, error: 'Starting remora…', hint: '' }
}

/** Is remora up? Starts it when it is not and `autoStart` is on (or the person pressed Start), and
 *  replaces any remora other than Agent Inspector's own, such as an older version left running. */
async function status(orca: OrcaWorkerApi, forceStart: boolean): Promise<DaemonStatus> {
  const how = await launch(orca)
  const s = await askOk<any>({ cmd: 'status' }, 1500).catch(() => null)
  if (s) {
    if ('exe' in how && !how.custom && !sameFile(s.exe, how.exe) && !starting && Date.now() - lastReplace > RETRY_REPLACE_MS) {
      lastReplace = Date.now()
      orca.log(`replacing remora ${s.version} (${s.exe ?? 'an older build'}) with Agent Inspector's own`)
      // The other remora keeps answering while the new build downloads.
      return settle(begin(orca, how, s), running(s))
    }
    lastFailure = null
    return running(s)
  }
  if ('error' in how) return { running: false, ...how }
  if (starting) return settle(starting)
  const auto = (await orca.settings.get('autoStart')) !== false
  const now = Date.now()
  if (forceStart || (auto && now - lastStartAttempt > RETRY_START_MS && now >= downloadRetryAt)) return settle(begin(orca, how))
  if (lastFailure) return { running: false, ...lastFailure }
  return { running: false, error: 'remora is not running.', hint: auto ? '' : 'Starting it automatically is turned off in Settings → Agent Inspector.' }
}

// ---------------- long traces ----------------

/** The older pieces of long traces, by token, until the panel asks for them. */
const rests = new Map<string, { pieces: SpanRow[][]; at: number }>()
let restSeq = 0
const REST_TTL_MS = 60_000

/** A trace too big for one answer (Orca refuses answers over 1 MiB, about 2,000 steps) goes out
 *  with its newest steps and a `rest` token; `remora.trace.rest` hands out the older ones. */
function firstPiece<T extends { spans: SpanRow[] }>(trace: T): T & { rest?: string } {
  const pieces = splitSpans(trace)
  if (pieces.length === 1) return trace
  const now = Date.now()
  for (const [token, r] of rests) if (now - r.at > REST_TTL_MS) rests.delete(token)
  const token = `${now}-${++restSeq}`
  rests.set(token, { pieces: pieces.slice(1), at: now })
  return { ...trace, spans: pieces[0], rest: token }
}

function nextPiece(token: string): { spans: SpanRow[]; rest: string | null } {
  const r = rests.get(token)
  if (!r) throw new DaemonError('The rest of that trace expired before the panel asked for it.', 'action_failed')
  const spans = r.pieces.shift() ?? []
  r.at = Date.now()
  if (!r.pieces.length) rests.delete(token)
  return { spans, rest: r.pieces.length ? token : null }
}

/** Asks remora; when it is not running (it quits when idle), starts it and asks again. */
async function call<T = any>(orca: OrcaWorkerApi, req: Record<string, unknown>, timeoutMs?: number): Promise<T> {
  try {
    return await askOk<T>(req, timeoutMs)
  } catch (e) {
    if (!(e instanceof DaemonError) || e.code !== 'unavailable') throw e
    if (!(await status(orca, false)).running) throw e
    return askOk<T>(req, timeoutMs)
  }
}

function explainPrompt(d: SpanDetail): string {
  const s = d.span
  const dur = s.end_ms ? `${((s.end_ms - s.start_ms) / 1000).toFixed(1)}s` : 'still running'
  const procs = d.procs
    .slice(0, 25)
    .map((p) => `- ${p.exe} pid ${p.pid} (parent ${p.ppid}) ${p.alive ? (p.orphan ? 'STILL RUNNING after the call returned' : 'running') : `exit ${p.exit_code}`}, cpu ${p.cpu_ms}ms, peak ${(p.peak_ram / 1048576).toFixed(0)}MB${p.ports.length ? `, listening ${p.ports.join(',')}` : ''}: ${p.cmdline.slice(0, 160)}`)
    .join('\n')
  const files = d.file_groups.map((g) => `- ${g.dir} (${g.count})`).join('\n')
  return [
    `A coding agent ran the tool "${s.name}" (${dur}, ${s.is_error ? 'FAILED' : 'succeeded'}).`,
    `Input:\n${(s.input ?? '').slice(0, 6000)}`,
    `Output:\n${(s.output ?? '').slice(0, 8000)}`,
    procs ? `Processes it started (observed by the OS):\n${procs}` : 'It started no processes.',
    files ? `Files it changed:\n${files}` : '',
    'You are a precise debugging assistant for AI coding agents. Do not use tools; answer from the data above.',
    'In at most 8 short bullet points of Markdown: what happened, why it failed (if it did), anything suspicious (leftover processes, heavy resource use, unexpected files), and the most likely fix.',
  ]
    .filter(Boolean)
    .join('\n\n')
}

export default function activate(orca: OrcaWorkerApi): void {
  // What one worker remembers starts fresh with it, even when Orca reuses the module.
  planned = lastFailure = progress = null
  starting = null
  rests.clear()
  lastStartAttempt = downloadRetryAt = lastReplace = lastWake = 0

  orca.panels.handle('remora.status', (input) => status(orca, input?.start === true))

  // An agent got to work: make sure remora runs to record it, even with no panel open.
  orca.events.on('agent.status.changed', async (e) => {
    if (e.state !== 'working' || Date.now() - lastWake < 30_000) return
    lastWake = Date.now()
    await status(orca, false).catch((err) => orca.log(`checking on remora failed: ${(err as Error).message}`))
  })

  orca.panels.handle('remora.sessions', async () => (await call(orca, { cmd: 'sessions', limit: 60 })).sessions)

  orca.panels.handle('remora.trace', async ({ session, since, epoch, limit, model }) => {
    const v = await call(orca, { cmd: 'trace', session, since, epoch, limit: limit ?? 120, model: model ?? true })
    // `epoch` names the daemon's run, which its versions belong to (remora 0.2.4 sends none).
    if (v.unchanged) return v.epoch === undefined ? { unchanged: true, version: v.version } : { unchanged: true, version: v.version, epoch: v.epoch }
    return { unchanged: false, ...firstPiece(v) }
  })
  orca.panels.handle('remora.trace.rest', ({ token }) => nextPiece(token))

  orca.panels.handle('remora.span', async ({ session, span }) => fitDetail(await call<SpanDetail>(orca, { cmd: 'span', session, span })))
  orca.panels.handle('remora.procs', async ({ session }) => (await call(orca, { cmd: 'procs', session })).procs)
  orca.panels.handle('remora.files', async ({ session }) => (await call(orca, { cmd: 'files', session })).files)

  orca.panels.handle('remora.kill', async ({ pid, createMs }) => {
    const r = await ask<any>({ cmd: 'kill', pid, create_ms: createMs })
    if (!r.ok) throw new DaemonError(r.error ?? r.errors?.join('; ') ?? 'kill failed', 'action_failed')
    orca.log(`killed ${r.killed.join(', ')}`)
    return { killed: r.killed, errors: r.errors }
  })

  orca.panels.handle('remora.openTab', () => openTab(orca))
  orca.commands.register('agent-inspector.openTab', async () => {
    await openTab(orca)
    return 'Opened Agent Inspector in a tab'
  })

  orca.panels.handle('remora.explain.info', async () => {
    const agent = explainAgent(await orca.settings.get('explainAgent'))
    return { agent, label: EXPLAIN_AGENTS[agent].label }
  })

  orca.panels.handle('remora.explain', async ({ session, span }, { signal }) => {
    const agent = explainAgent(await orca.settings.get('explainAgent'))
    const detail = await call<SpanDetail>(orca, { cmd: 'span', session, span })
    try {
      const markdown = await runAgent(agent, explainPrompt(detail), { signal, timeoutMs: 120_000 })
      return { markdown, agent: EXPLAIN_AGENTS[agent].label }
    } catch (e) {
      throw new DaemonError((e as Error).message, 'action_failed')
    }
  })
}
