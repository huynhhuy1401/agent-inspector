// "Explain with AI": runs the coding-agent CLI the person already uses (Claude Code, Codex or
// Gemini) once, headless, and returns its answer: Claude Code without tools, Codex in a read-only
// sandbox, Gemini CLI with its defaults. No API key: the agent uses its own sign-in, the same as
// when Orca runs it.
import { spawn } from 'node:child_process'
import { tmpdir } from 'node:os'
import { resolveExe } from './platform'

export const EXPLAIN_AGENTS = {
  claude: { label: 'Claude Code', exe: 'claude', shell: false, args: ['-p', '--no-session-persistence', '--tools', '', '--output-format', 'text'] },
  codex: { label: 'Codex', exe: 'codex', shell: true, args: ['exec', '--skip-git-repo-check', '--sandbox', 'read-only', '-'] },
  gemini: { label: 'Gemini CLI', exe: 'gemini', shell: true, args: ['-p', '"Answer the request above."'] }, // shell: true joins args as-is, so quote here
} as const
export type ExplainAgent = keyof typeof EXPLAIN_AGENTS

export function explainAgent(value: unknown): ExplainAgent {
  return typeof value === 'string' && value in EXPLAIN_AGENTS ? (value as ExplainAgent) : 'claude'
}

/** Sends `prompt` on stdin and resolves with what the agent printed. */
export function runAgent(agent: ExplainAgent, prompt: string, opts: { signal?: AbortSignal; timeoutMs?: number; exe?: string; args?: string[] } = {}): Promise<string> {
  const a = EXPLAIN_AGENTS[agent]
  const exe = resolveExe(opts.exe || a.exe)
  const args = opts.args ?? [...a.args]
  return new Promise((resolve, reject) => {
    let out = ''
    let err = ''
    let done = false
    const child = spawn(exe, args, { cwd: tmpdir(), shell: a.shell, windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] })
    const finish = (e: Error | null, text?: string) => {
      if (done) return
      done = true
      clearTimeout(timer)
      opts.signal?.removeEventListener('abort', onAbort)
      if (e) {
        if (child.exitCode === null) child.kill()
        reject(e)
      } else resolve(text ?? '')
    }
    const onAbort = () => finish(new Error('Cancelled.'))
    const timer = setTimeout(() => finish(new Error(`${a.label} did not answer within ${Math.round((opts.timeoutMs ?? 120_000) / 1000)} s.`)), opts.timeoutMs ?? 120_000)
    opts.signal?.addEventListener('abort', onAbort)
    child.stdout.setEncoding('utf8').on('data', (d: string) => (out += d))
    child.stderr.setEncoding('utf8').on('data', (d: string) => (err += d))
    child.on('error', (e: NodeJS.ErrnoException) =>
      finish(new Error(e.code === 'ENOENT' ? `Could not find \`${exe}\`. Install ${a.label}, or pick another agent in Settings → Agent Inspector.` : e.message)),
    )
    child.on('close', (code) => {
      const text = out.trim()
      if (code === 0 && text) finish(null, text)
      else finish(new Error(`${a.label} exited with code ${code}${err.trim() ? `: ${err.trim().slice(-400)}` : text ? `: ${text.slice(-400)}` : ''}`))
    })
    child.stdin.on('error', () => {}) // the agent may exit before reading everything
    child.stdin.end(prompt)
  })
}
