// The panel <-> worker contract. The worker relays most requests to the remora daemon over the
// named pipe \\.\pipe\remora; these types mirror the daemon's JSON (daemon/src/state.rs views).
export {}

export type DaemonStatus =
  | { running: true; version: string; pid: number; agents: number; trackedProcs: number; watched: number; started?: boolean }
  /** `preparing` while remora downloads or starts; `error` then says how far it got. */
  | { running: false; error: string; hint: string; preparing?: boolean }

export type SessionRow = {
  id: string
  project: string
  title: string | null
  cwd: string | null
  branch: string | null
  last_ms: number
  live: boolean
  /** False for a session remora has not loaded yet: its title, folder and branch come from a peek
   *  at the transcript, and the counts are null until it is opened. */
  loaded: boolean
  spans: number | null
  errors: number | null
  orphans: number | null
  model: string | null
  first_ms: number | null
  agent_pid: number | null
  /** Claude Code's own running total, at API list prices; null until it writes one. */
  cost_usd: number | null
  version: number
}

export type SpanOs = {
  procs: number
  cpu_ms: number
  peak_ram: number
  io_read: number
  io_write: number
  alive: number
  orphans: number
  ports: number[]
  files: number
  /** File changes seen but not kept: past 2,000 for the step or 20,000 for the session. */
  files_more?: number
}

export type SpanRow = {
  id: string
  kind: 'model' | 'tool'
  name: string
  label: string
  start_ms: number
  end_ms: number | null
  is_error: boolean
  parent: string | null
  agent: string | null
  /** A model request's fresh input tokens (remora 0.2.4 also counted the cached ones in it). */
  tokens_in: number
  tokens_out: number
  /** Model requests only: input read back from the prompt cache, and written to it. */
  tokens_cache_read?: number
  tokens_cache_write?: number
  /** The start of the output, up to 280 bytes. */
  preview: string
  os: SpanOs
}

export type TraceStats = {
  spans: number
  tools: number
  errors: number
  tokens_in: number
  tokens_out: number
  tokens_cache_read?: number
  tokens_cache_write?: number
  procs: number
  tool_cpu_ms: number
  peak_ram: number
  orphans: number
  files: number
  /** The session's file record is full, so later changes are only counted (`files_more`). */
  files_capped?: boolean
  files_more?: number
  hidden: number
}

export type Prompt = { ts: number; text: string }

export type Trace = {
  version: number
  /** The daemon's run (its start time): versions only compare within one run. */
  epoch?: number
  now_ms: number
  session: { id: string; title: string | null; cwd: string | null; branch: string | null; model: string | null; first_ms: number | null; last_ms: number | null; live: boolean; agent_pid: number | null; cost_usd: number | null }
  stats: TraceStats
  spans: SpanRow[]
  /** What the person typed, oldest first: each starts a turn. The newest 300 carry up to 600
   *  bytes, older ones their first line. */
  prompts: Prompt[]
  /** Older prompts left out (past 2,000), whose steps the panel groups as earlier turns. */
  prompts_skipped?: number
}

export type ProcRow = {
  pid: number
  ppid: number
  create_ms: number
  exe: string
  cmdline: string
  span: string | null
  hook: boolean
  alive: boolean
  exited_ms: number | null
  exit_code: number | null
  cpu_ms: number
  ram: number
  peak_ram: number
  io_read: number
  io_write: number
  ports: number[]
  orphan: boolean
}

export type FileRow = { path: string; op: 'C' | 'M' | 'D'; ts: number; span?: string }

export type SpanDetail = {
  span: SpanRow & { input?: string; output?: string }
  procs: ProcRow[]
  files: FileRow[]
  file_groups: { dir: string; count: number }[]
}

declare module 'orca' {
  interface PluginRequests {
    /** Is the daemon up? Starts it when `autoStart` is on and it is not. */
    'remora.status': { input: { start?: boolean } | undefined; output: DaemonStatus }
    'remora.sessions': { output: SessionRow[] }
    /** `unchanged: true` when the session is still at `since`. A trace over Orca's 1 MiB per answer
     *  carries its newest spans and a `rest` token for `remora.trace.rest`. */
    'remora.trace': {
      input: { session: string; since?: number; epoch?: number; limit?: number; model?: boolean }
      output: { unchanged: true; version: number; epoch?: number } | ({ unchanged: false; rest?: string } & Trace)
    }
    /** The next older piece of a long trace; `rest` is null after the last one. */
    'remora.trace.rest': { input: { token: string }; output: { spans: SpanRow[]; rest: string | null } }
    /** `procs_omitted` counts processes left out to keep the answer under 1 MiB. */
    'remora.span': { input: { session: string; span: string }; output: SpanDetail & { procs_omitted?: number } }
    'remora.procs': { input: { session: string }; output: ProcRow[] }
    'remora.files': { input: { session: string }; output: FileRow[] }
    'remora.kill': { input: { pid: number; createMs: number }; output: { killed: number[]; errors: string[] } }
    /** Asks the person's coding agent (headless; Claude Code without tools) why a tool call failed or what it did. */
    'remora.explain': { input: { session: string; span: string }; output: { markdown: string; agent: string } }
    'remora.openTab': { output: { opened: true } }
    'remora.explain.info': { output: { agent: 'claude' | 'codex' | 'gemini'; label: string } }
  }
}
