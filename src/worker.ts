// Agent Inspector's worker: relays panel requests to the remora daemon and, on request, asks the
// person's coding agent to explain a tool call. Runs in Orca's plugin Node process; no build step.
import type { OrcaWorkerApi } from 'orca/worker'
import type { DaemonStatus, SpanDetail } from './protocol'
import { ask, askOk, DaemonError, startDaemon } from './daemon'
import { EXPLAIN_AGENTS, explainAgent, runAgent } from './explain'
import { resolveExe } from './platform'
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'

let lastStartAttempt = 0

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

async function status(orca: OrcaWorkerApi, forceStart: boolean): Promise<DaemonStatus> {
  try {
    const s = await askOk<any>({ cmd: 'status' }, 1500)
    return { running: true, version: s.version, pid: s.pid, agents: s.agents.length, trackedProcs: s.tracked_procs, watched: s.watched_folders }
  } catch (e) {
    const auto = (await orca.settings.get('autoStart')) !== false
    const exe = resolveExe(String((await orca.settings.get('daemonPath')) || 'remora'))
    const recently = Date.now() - lastStartAttempt < 15_000
    if (forceStart || (auto && !recently)) {
      lastStartAttempt = Date.now()
      const r = await startDaemon(exe)
      orca.log(`remora start → ${r.ok ? 'ok' : 'failed'}: ${r.output}`)
      if (r.ok) {
        const s = await askOk<any>({ cmd: 'status' }, 2000).catch(() => null)
        if (s) return { running: true, started: true, version: s.version, pid: s.pid, agents: s.agents.length, trackedProcs: s.tracked_procs, watched: s.watched_folders }
      }
      return { running: false, error: r.output || 'could not start the daemon', hint: `Download remora for your system from ${REPO}/releases and put it on PATH, or set its full path in Settings → Agent Inspector (now: ${exe}).` }
    }
    return { running: false, error: (e as Error).message, hint: 'Run `remora start` in a terminal, or press Start.' }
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
  orca.panels.handle('remora.status', (input) => status(orca, input?.start === true))

  orca.panels.handle('remora.sessions', async () => (await askOk<any>({ cmd: 'sessions', limit: 60 })).sessions)

  orca.panels.handle('remora.trace', async ({ session, since, limit, model }) => {
    const v = await askOk<any>({ cmd: 'trace', session, since, limit: limit ?? 120, model: model ?? true })
    return v.unchanged ? { unchanged: true, version: v.version } : { unchanged: false, ...v }
  })

  orca.panels.handle('remora.span', ({ session, span }) => askOk<SpanDetail>({ cmd: 'span', session, span }))
  orca.panels.handle('remora.procs', async ({ session }) => (await askOk<any>({ cmd: 'procs', session })).procs)
  orca.panels.handle('remora.files', async ({ session }) => (await askOk<any>({ cmd: 'files', session })).files)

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
    const detail = await askOk<SpanDetail>({ cmd: 'span', session, span })
    try {
      const markdown = await runAgent(agent, explainPrompt(detail), { signal, timeoutMs: 120_000 })
      return { markdown, agent: EXPLAIN_AGENTS[agent].label }
    } catch (e) {
      throw new DaemonError((e as Error).message, 'action_failed')
    }
  })
}
