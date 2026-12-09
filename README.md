# Agent Inspector

**See what your coding agent really did.** Agent Inspector is an [Orca](https://github.com/stablyai/orca)
plugin that shows a live trace of every step your agent takes and, for each tool call, what it did on
your machine: the processes it started, their CPU, memory and disk use, the files it touched, and
anything it left running.

Trace viewers show you that an agent ran `npm test` for 24 seconds. Agent Inspector also shows that
the call spawned a 7-process tree, used 41 s of CPU, peaked at 2.1 GB of RAM and wrote 302 files,
and that the `npm run dev &` after it left a Vite server listening on `:5173` after the agent moved
on, with a button to stop it.

Runs on **Windows**, **Linux** and **macOS** (Apple Silicon), with Claude Code.

## What you get

- **Trace:** one line per step, newest turn first, with your prompt as each turn's header. A row says
  what the step did ("Ran npm test", "Edited session.ts"), then its most notable number (processes,
  peak RAM or files, or tokens for the model's own steps) and its duration. Failed steps show the
  last lines of their output. Steps that left processes running list them with a guarded **Kill**.
  Subagent steps fold under the call that launched them. In a wide panel each row also gets a
  timing bar, with idle gaps folded out.
- **Summary** on top: failures and leftover processes (click either to filter), the session's CPU,
  peak RAM, processes, files and tokens, and an overview strip with one tick per step (click a tick
  to jump to that step).
- **Search and filters:** All, Failed, Slow (over 5 s) and Processes (touched the OS).
- **Inspector** for the selected step (`j`/`k` to move, `Esc` to close) with these tabs:
  - Summary: status, duration, exit code, CPU, memory, disk, the error, leftover processes and the
    process tree
  - Input and Output
  - Processes, with command lines
  - Files
  - **Explain with AI**: your own coding agent (Claude Code by default, or Codex or Gemini CLI) runs
    once, headless and without tools, and explains the call. It uses the agent's own sign-in, so
    there is no API key. Failed steps also get an *Explain with AI* button in the list.
- **Its own tab:** press *Open in tab* in the panel, or run **Agent Inspector: Open in tab** from the
  command palette. In the sidebar the inspector slides in over the list; in a tab it docks on the
  right.

The panel follows the agent in the focused Orca workspace, or you can pick any session.

## Install

Agent Inspector reads its data from **remora**, a small background program (a daemon) written in
Rust. It needs no admin rights.

1. **Get remora** from the [releases page](https://github.com/huynhhuy1401/agent-inspector/releases):

   ```bash
   # macOS (Apple Silicon)
   mkdir -p ~/.local/bin && curl -fL https://github.com/huynhhuy1401/agent-inspector/releases/latest/download/remora-aarch64-apple-darwin -o ~/.local/bin/remora && chmod +x ~/.local/bin/remora
   # Linux (x86-64; one static binary for any distribution)
   mkdir -p ~/.local/bin && curl -fL https://github.com/huynhhuy1401/agent-inspector/releases/latest/download/remora-x86_64-unknown-linux-musl -o ~/.local/bin/remora && chmod +x ~/.local/bin/remora
   ```

   On Windows, download `remora-x86_64-pc-windows-msvc.exe`, rename it to `remora.exe` and put it
   in a folder on your `PATH`. Or build it on any of the three with Rust:

   ```bash
   cargo install --git https://github.com/huynhhuy1401/agent-inspector remora
   ```

   The plugin also looks in `~/.local/bin`, `~/.cargo/bin` and Homebrew's folders when Orca's `PATH`
   lacks them. Anywhere else works too: set the full path in Settings → Agent Inspector.

2. **Install the plugin** in Orca:

   ```powershell
   orca plugin install huynhhuy1401/agent-inspector
   ```

   Orca asks you to approve it, because the plugin runs its own code (it talks to the daemon and
   starts it when needed).

3. **Open it:** click Agent Inspector's icon (a pulse line) in Orca's right sidebar. The panel starts
   the daemon if it isn't running.

**Settings** (Settings → Agent Inspector): where `remora` is (default: on `PATH`), whether the panel
starts the daemon for you, and which agent *Explain with AI* uses (`claude`, `codex` or `gemini`).

## Privacy

Everything stays on your machine. The daemon reads Claude Code's own transcripts in
`~/.claude/projects`, watches the processes your agents start and the files in their working folder,
and serves that to the panel over a local-only pipe (a Unix socket only you can open on Linux and
macOS). Nothing is sent anywhere. *Explain with AI* sends
one tool call's details to the agent you picked, and only when you press the button; its headless runs
are ignored by the daemon, so they never show up as sessions.

## How it works

```
 Claude Code (claude.exe) ──writes──▶ ~/.claude/projects/<p>/<session>.jsonl  (+ subagents/*.jsonl)
        │ spawns
        ▼
 cmd.exe → powershell.exe → node.exe …           files in the session's folder
        │                                              │
        ▼ Toolhelp snapshot every 150 ms               ▼ ReadDirectoryChangesW
 ┌───────────────────────────── remora daemon ─────────────────────────────┐
 │ transcript tailer   → spans (tool_use ↔ tool_result, model turns, subagents)│
 │ process sampler     → agents, descendants, CPU/RAM/IO, exits, ports        │
 │ attribution         → which tool call started which process / wrote which file │
 │ SQLite (WAL)        → history survives restarts                            │
 │ \\.\pipe\remora      → newline-delimited JSON                               │
 └──────────────────────────────────┬──────────────────────────────────────┘
                                    ▼
          Orca plugin worker (Node, node:net) ──▶ panel (ui/panel.html)
```

The parts that do the systems work:

- **Finding the agent's session without hooks.** Orca starts Claude as
  `claude.exe … --resume=<session id>`. remora reads every agent process's command line with
  `NtQueryInformationProcess(ProcessCommandLineInformation)`, which needs no debug rights, and maps
  it to its transcript. When there's no session flag, it matches by transcript start time.
- **Tracking descendants.** Each Toolhelp snapshot walks parent PIDs up to an agent or an
  already-tracked process. Identity is `(pid, creation time)`, so a reused PID never inherits the
  wrong history.
- **No process missed.** remora puts each agent in a job object of its own (allowed for your own
  processes, nested inside any job Orca uses), tied to an I/O completion port. Windows posts
  `JOB_OBJECT_MSG_NEW_PROCESS` the moment any descendant starts, so even a process that lives one
  millisecond is opened, with its command line read, before it exits. The job allows breakaway and
  never kills anything.
- **Nothing lost between samples.** remora keeps an open handle to every tracked process. Windows
  keeps the process object alive while a handle exists, so after a 50 ms process exits remora still
  reads its final CPU time, peak working set, I/O bytes and exit code.
- **Attribution.** A new process belongs to the tool span that was open when it was created,
  preferring shell tools. Children inherit their parent's span. Because the transcript line can land
  after the process appears, attribution is retried for 10 s.
- **Orphans.** A process still alive 5 s after its tool call returned is an orphan. Listening ports
  come from `GetExtendedTcpTable`. Kill is offered only for processes remora saw an agent start,
  children first, and only after checking the creation time again.
- **Single instance and local only.** The pipe is created with `FILE_FLAG_FIRST_PIPE_INSTANCE` and
  `PIPE_REJECT_REMOTE_CLIENTS`.
- **Survives Orca restarts.** `remora start` launches the daemon with `CREATE_BREAKAWAY_FROM_JOB`
  (falling back without it), so it leaves the plugin worker's job object and keeps running.

**On Linux and macOS** the same design runs on each system's own sources, behind one small OS
interface ([`daemon/src/sys`](daemon/src/sys)):

- **Linux** reads `/proc`: `stat` for parents, CPU time and start time, `status` for resident and
  peak memory, `io` for bytes read and written, `cmdline`, and `net/tcp{,6}` plus each process's
  `fd` links for listening ports.
- **macOS** uses libproc (`proc_listallpids`, `proc_pidinfo`, `proc_pid_rusage`),
  `sysctl(KERN_PROCARGS2)` for command lines, and `lsof` for listening ports. CPU times arrive in
  Mach ticks, which on Apple Silicon are 125/3 ns each, not 1 ns.
- Neither system tells an unprivileged program when a process starts, so one thread walks only the
  agents' process trees (`/proc/<pid>/task/*/children`, `proc_listchildpids`) every 5 ms and opens
  each new process at once, keeping its command line and numbers in case it exits right away.
- A process is known by its PID plus its start time, as on Windows. Claude Code's native installer
  runs a binary named after its version (`~/.local/share/claude/versions/2.1.310`), so agents are
  recognised by path as well as by name.
- The pipe becomes a Unix socket in a folder only you can open, a `flock` keeps it to one daemon, and
  `remora start` detaches with `setsid`.
- The one real difference: these systems give a process's exit code only to its parent, and forget
  its numbers once it is reaped. remora keeps the last sample, so a process that lives only a few
  milliseconds can show less CPU than it used, and an exit code appears only when remora catches the
  process before its parent reaps it.

The panel loads a session's whole trace once, then merges in only the newest steps every 1.5 s, so
long sessions stay complete without re-sending everything.

## The remora CLI

The daemon doubles as a command-line tool:

```powershell
remora start              # the daemon, in the background
remora sessions           # recent Claude Code sessions, ● = agent running now
remora tail               # live trace of the latest live session
remora parse <file.jsonl> # offline: the spans of any transcript
```

## Repository layout

| Path | What it is |
|---|---|
| `orca-plugin.json`, [`src/`](src), [`ui/`](ui) | The Orca plugin: the worker (TypeScript, no build step) and the panel (one HTML page). |
| [`daemon/`](daemon) | remora, the Rust daemon and CLI: transcript tailer, process sampler, file watcher, SQLite store, local pipe server. `src/sys` and `src/ipc` hold the Windows, Linux and macOS parts. |

## Develop

```powershell
cd daemon; cargo test; cd ..         # unit tests, then tests/e2e.rs: a real daemon and a fake agent on this OS
orca plugin test .                   # the worker, against a fake daemon on a private pipe
start ui\panel.html                  # the panel in a browser, on demo data (?layout=tab for the tab)
orca plugin dev load .               # load this folder into Orca; it prints a fingerprint to approve
orca plugin shot local.agent-inspector   # a PNG of the panel exactly as Orca draws it
```

CI runs formatting, clippy and both test suites on Windows, Linux and macOS (Apple Silicon) for every
push. A `vX.Y.Z` tag builds the release binaries for all three.

## Limits

- **Claude Code transcripts only** for now. Codex keeps similar logs under `~/.codex/sessions`.
- **Short-lived processes.** On Windows none are missed: each agent runs in a job object of remora's
  own, so Windows reports every process it starts the moment it starts, and remora keeps its final
  numbers. Linux and macOS give unprivileged programs no such event, so remora scans the agents'
  process trees every 5 ms; a process that lives under 5 ms can be missed there.
- **Files.** File changes are seen only inside the session's working folder, and file *reads* not at
  all. Recording every file a subprocess reads needs kernel tracing (ETW, fanotify or eBPF, Endpoint
  Security), which requires admin rights.
- Attribution between **parallel tool calls** in the same session is a best guess (it prefers the
  shell tool).

## License

MIT, see [LICENSE](LICENSE). The bundled fonts, the icons and the libraries inside `remora.exe` keep
their own licenses: see [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
