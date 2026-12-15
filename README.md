# Agent Inspector

**See what your coding agent really did.** Agent Inspector is an [Orca](https://github.com/stablyai/orca)
plugin that shows a live trace of every step your agent takes and, for each tool call, what it did on
your machine: the processes it started, their CPU, memory and disk use, the files it touched, and
anything it left running.

Trace viewers show you that an agent ran `npm test` for 24 seconds. Agent Inspector also shows that
the call spawned a 7-process tree, used 41 s of CPU, peaked at 2.1 GB of RAM and wrote 302 files,
and that the `npm run dev &` after it left a Vite server listening on `:5173` after the agent moved
on, with a button to stop it.

Runs on **Windows**, **Linux** and **macOS** (Apple Silicon), with Claude Code. It sets up everything it
needs by itself: install the plugin, open the panel.

## What you get

- **Trace:** one line per step, newest first: the newest turn on top, with your prompt as its header
  and its latest step right under it. A row says what the step did ("Ran npm test", "Edited
  session.ts"), then its most notable number (processes, peak RAM or files, or output tokens for the
  model's own steps) and its duration. Failed steps show the last lines of their output. Steps that
  left processes running list them with a guarded **Kill**. Subagent steps fold under the call that
  launched them, newest first too. In a wide panel each row also gets a timing bar, with idle gaps
  folded out.
- **Live:** while a turn runs, its new steps appear at the top. Scroll away or open a step, and new
  steps arrive without moving what you're reading: a line under the filters counts them, and *Show*
  (or *Jump to latest* in the turn's header) takes you back. **Pause** holds the list still while
  the counts above it keep updating.
- **The agent's state** in the header, from Orca: Working, Waiting for you (a question or an
  approval), Finished, Stopped or Failed, and for how long.
- **Summary** on top: failures and leftover processes (click either to filter), then the session's
  cost at API prices (Claude Code's own estimate: on a Pro or Max plan it isn't what you pay), CPU,
  peak RAM, processes and files.
- **Statistics** (click the row of numbers): working time, output tokens, CPU and processes for each
  turn, as four charts on one turn axis. Hover a turn to see it in all four and to pick it out in
  the list; click it to scroll there. Then the time by kind of step, the slowest steps, and the
  tokens: fresh input, read from the prompt cache, written to it, and output. Time spent waiting for
  your answer to a question or a plan is kept out of working time.
- **Changes:** a turn's *N file changes* lists the files it created, modified or deleted, split into
  those edited with Claude's own tools and those changed by commands, which Claude Code's `/rewind`
  doesn't undo.
- **Search** marks matches in place: Enter and Shift+Enter step through them ("3 / 41"), and
  *Matches only* hides the rest. **Filters:** All, Failed, Slow (over 5 s) and Processes (touched
  the OS).
- **Inspector** for the selected step (`j`/`k` to move, `Esc` to close) with these tabs:
  - Summary: status, duration, exit code, CPU, memory, disk, the error, leftover processes and the
    process tree
  - Input and Output
  - Processes, with command lines
  - Files
  - **Explain with AI**: your own coding agent (Claude Code by default, or Codex or Gemini CLI) runs
    once, headless, and explains the call: Claude Code without tools, Codex in a read-only sandbox,
    Gemini CLI with its own defaults. It uses the agent's own sign-in, so there is no API key.
    Failed steps also get an *Explain with AI* button in the list.
- **Its own tab:** press *Open in tab* in the panel, or run **Agent Inspector: Open in tab** from the
  command palette. In the sidebar the inspector opens under the list (drag the divider between them
  to resize it); in a tab it docks on the right, showing Statistics until you pick a step.

The panel follows the agent in the workspace you're looking at. Click its title to pick any other
Claude Code session on this computer instead: they're grouped by folder, with their branch and, for
the ones remora has loaded, their steps, failures and processes still running. Type to search; pick
**Follow the focused workspace** to go back.

## Install

In Orca, open **Settings → Plugins**, find **Agent Inspector** and click **Install**, or run:

```powershell
orca plugin install huynhhuy1401/agent-inspector
```

Orca asks you to approve it, because the plugin runs its own code. Then click Agent Inspector's icon
(a pulse line) in Orca's right sidebar. That's all.

Agent Inspector reads its data from **remora**, a small background program (a daemon) written in
Rust and built from [`daemon/`](daemon) in this repository. Orca's plugin catalog doesn't allow
programs inside plugins, so the first time the panel opens or an agent starts working, Agent
Inspector downloads the remora build for your computer (about 3 MB) from this repository's
[GitHub releases](https://github.com/huynhhuy1401/agent-inspector/releases) and starts it, without
admin rights. There are builds for Windows (x64, which Windows on Arm runs too), Linux (x64, one
static binary for any distribution) and macOS (Apple Silicon).

- The plugin carries each build's size and SHA-256 in [`remora-builds.json`](remora-builds.json),
  and runs a download only if it matches them exactly.
- remora runs from its data folder (`%LOCALAPPDATA%\remora\bin`, `~/.local/state/remora/bin` or
  `~/Library/Application Support/remora/bin`), so Orca can update or remove the plugin while remora
  runs. It is downloaded again only when a plugin update brings a new remora.
- It quits by itself after 10 minutes with no agent running and no panel open, and starts again when
  an agent starts working in Orca or you open the panel.
- An older remora still running, such as one you installed by hand for an earlier version, is replaced
  by Agent Inspector's own once that is downloaded.
- With *Start remora automatically* turned off, nothing is downloaded until you press **Start
  remora**. Without access to GitHub, download the build yourself from the releases page and put its
  full path under **Your own remora** in Settings → Agent Inspector.

**Settings** (Settings → Agent Inspector): whether the plugin starts remora for you, which agent
*Explain with AI* uses (`claude`, `codex` or `gemini`), and, only to run a build of your own, the path
of another remora.

### Build remora yourself

On a computer Agent Inspector has no build for (an Intel Mac, Linux on Arm), or to run your own
changes, build remora with Rust:

```bash
cargo install --git https://github.com/huynhhuy1401/agent-inspector remora
```

Then put its full path (such as `~/.cargo/bin/remora`) under **Your own remora** in Settings → Agent
Inspector.

## Privacy

Everything stays on your machine. Apart from downloading remora from GitHub (see
[Install](#install)), the plugin makes no network requests. The daemon reads Claude Code's own transcripts in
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
long sessions stay complete without re-sending everything. Orca refuses an answer over 1 MiB to a
panel, so a trace longer than about 2,000 steps comes in pieces: the newest steps first, then the
older ones.

## The remora CLI

The daemon doubles as a command-line tool. The copy Agent Inspector runs isn't on your `PATH`:
for the CLI, download remora from the [releases page](https://github.com/huynhhuy1401/agent-inspector/releases)
or build it (see [Build remora yourself](#build-remora-yourself)).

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
| [`remora-builds.json`](remora-builds.json) | The remora release builds the plugin downloads: URL, size and SHA-256 for each platform. Written by the release workflow. |
| `bin/` | Your own remora builds, for development. Ignored by Git, so never published. |

## Develop

```powershell
cd daemon; cargo test; cd ..         # unit tests, then tests/e2e.rs: a real daemon and a fake agent on this OS
orca plugin test .                   # the worker, against a fake daemon on a private pipe
start ui\panel.html                  # the panel in a browser, on demo data (?layout=tab for the tab)
orca plugin dev load .               # load this folder into Orca; it prints a fingerprint to approve
orca plugin shot local.agent-inspector   # a PNG of the panel exactly as Orca draws it
```

A development folder downloads the remora that `remora-builds.json` names (the latest release), like
any install. To run your own build instead, put it into `bin/` under its release name, or set **Your
own remora** in Settings:

```powershell
cd daemon; cargo build --release; cd ..
mkdir bin; copy daemon\target\release\remora.exe bin\remora-x86_64-pc-windows-msvc.exe
```

CI runs formatting, clippy and the daemon's tests (unit and end-to-end) on Windows, Linux and macOS
(Apple Silicon) for every push, and checks that the repository has no binary files: Orca's catalog
leaves out a release with executables, archives, symlinks, or fonts other than WOFF and WOFF2. The
worker's tests need the Orca CLI, so they run locally (`orca plugin test .`), not in CI.

### Release

Bump `version` in `orca-plugin.json` and `daemon/Cargo.toml` (then `cargo check` in `daemon/` to
update `Cargo.lock`), push to `main`, and run the Release workflow with that version:

```powershell
gh workflow run release.yml -f version=0.2.3
```

It builds remora for Windows, Linux and macOS, writes the builds' URLs, sizes and SHA-256 hashes into
`remora-builds.json`, commits that on `main`, tags the commit `v0.2.3` (the commit Orca installs) and
publishes a GitHub release with the builds, which is where the plugin downloads them from. Orca's
plugin directory picks up the tag within about 40 minutes. Run it with `-f publish=false` to only
build and check the binaries.

## Limits

- **Claude Code transcripts only** for now. Codex keeps similar logs under `~/.codex/sessions`.
- **Short-lived processes.** On Windows each agent runs in a job object of remora's own, so Windows
  reports the processes it starts as they start, and remora keeps their final numbers. Windows
  treats those reports as notifications it doesn't guarantee to deliver, so a process can still be
  missed, though rarely. Linux and macOS give unprivileged programs no such event, so remora scans
  the agents' process trees every 5 ms; a process that lives under 5 ms can be missed there.
- **Files.** File changes are seen only inside the session's working folder, and file *reads* not at
  all. Recording every file a subprocess reads needs kernel tracing (ETW, fanotify or eBPF, Endpoint
  Security), which requires admin rights. Package folders, build output and caches (`node_modules`,
  `target`, `__pycache__`, `.venv` and the like) are left out. remora keeps up to 2,000 changes per
  step and 20,000 per session; past that it only counts them, and the panel says so.
- Attribution between **parallel tool calls** in the same session is a best guess (it prefers the
  shell tool).

## License

MIT, see [LICENSE](LICENSE). The bundled fonts, the icons and the libraries inside remora keep their
own licenses: see [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
