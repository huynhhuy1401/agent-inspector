//! Everything the daemon knows, behind one mutex: sessions (spans from transcripts), agent
//! processes, the processes those agents spawned, and files touched in their working folders.

use crate::session::Session;
use crate::sys::{self, ProcEntry, ProcHandle, Status};
use crate::transcript::{Span, SpanKind};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// A process is an orphan when it outlives the tool call that started it by this long.
pub const ORPHAN_AFTER_MS: i64 = 5_000;
/// How long after its creation an unattributed process may still be matched to a span (the
/// transcript line can land after the process appears).
const ATTRIBUTE_WINDOW_MS: i64 = 10_000;
/// Processes that are just plumbing: never tracked.
const IGNORED_EXES: &[&str] = &["conhost.exe", "openconsole.exe"];
/// Hook runners: tracked but hidden by default, and never attributed to a tool call.
const HOOK_MARKERS: &[&str] = &[
    "agent-hook",
    "hook claude",
    "cargo-agents hook",
    "remora hook",
];
/// A step's processes changing only their CPU, memory or disk numbers move the session's version
/// at most this often while the step runs, and at most `IDLE_METRICS_EVERY_MS` once it has ended
/// (a dev server left running keeps ticking). Anything else a view shows moves it at once.
const RUNNING_METRICS_EVERY_MS: i64 = 2_000;
const IDLE_METRICS_EVERY_MS: i64 = 30_000;
/// File changes kept per session and per step: one build writing thousands of files must not use
/// up the session's record. Changes past either limit are only counted (`files_more`).
pub const FILES_PER_SESSION: usize = 20_000;
pub const FILES_PER_STEP: usize = 2_000;
/// A trace carries the newest prompts up to `PROMPTS_MAX`, so every step it sends falls in its own
/// turn: the newest `PROMPTS_FULL` with up to 600 bytes, older ones with their first line.
const PROMPTS_MAX: usize = 2_000;
const PROMPTS_FULL: usize = 300;

pub type ProcKey = (u32, i64); // (pid, creation time ms): unique even when PIDs are reused

/// One tool call's OS totals: processes, CPU ms, peak memory, bytes read, bytes written, processes
/// alive, orphans among them, and their listening ports.
type SpanOs = (usize, u64, u64, u64, u64, usize, usize, Vec<u16>);

pub struct Agent {
    pub pid: u32,
    pub create_ms: i64,
    pub session: Option<String>,
    pub cmdline: String,
    _handle: Option<ProcHandle>,
}

pub struct TrackedProc {
    pub pid: u32,
    pub ppid: u32,
    pub create_ms: i64,
    pub exe: String,
    pub cmdline: String,
    pub session: Option<String>,
    pub agent_pid: u32,
    pub span: Option<String>,
    pub hook: bool,
    pub exited_ms: Option<i64>,
    pub exit_code: Option<u32>,
    pub metrics: sys::Metrics,
    pub ports: Vec<u16>,
    pub orphan: bool,
    pub handle: Option<ProcHandle>,
}

impl TrackedProc {
    pub fn key(&self) -> ProcKey {
        (self.pid, self.create_ms)
    }
    pub fn alive(&self) -> bool {
        self.exited_ms.is_none()
    }
    fn to_json(&self) -> Value {
        json!({
            "pid": self.pid, "ppid": self.ppid, "create_ms": self.create_ms, "exe": self.exe,
            "cmdline": crate::transcript::one_line(&self.cmdline, 400), "span": self.span,
            "hook": self.hook, "alive": self.alive(), "exited_ms": self.exited_ms,
            "exit_code": self.exit_code, "cpu_ms": self.metrics.cpu_ms,
            "ram": self.metrics.working_set, "peak_ram": self.metrics.peak_working_set,
            "io_read": self.metrics.io_read, "io_write": self.metrics.io_write,
            "ports": self.ports, "orphan": self.orphan,
        })
    }
}

#[derive(Clone)]
pub struct FileTouch {
    pub op: char, // C created, M modified, D deleted
    pub ts: i64,
}

#[derive(Default)]
pub struct State {
    pub sessions: HashMap<String, Session>,
    pub agents: HashMap<u32, Agent>,
    pub procs: HashMap<ProcKey, TrackedProc>,
    /// session → (span, relative path) → last touch
    pub files: HashMap<String, BTreeMap<(String, String), FileTouch>>,
    /// session → span → file changes seen but not kept (see `FILES_PER_STEP`). Not stored: after a
    /// restart only the session limit (a full log) still shows.
    pub files_more: HashMap<String, HashMap<String, usize>>,
    pub dirty_procs: HashSet<ProcKey>,
    pub dirty_files: Vec<(String, String, String, char, i64)>,
    pub started_ms: i64,
    /// When an agent was last seen running or a client last sent a request.
    pub last_activity_ms: i64,
    /// From `--idle-exit`: how long the daemon may go without activity before it quits.
    pub idle_exit_ms: Option<i64>,
    /// Processes that looked like Claude Code but are no agent session (headless one-shots such as
    /// the plugin's "Explain", the Claude desktop app, other Node programs), remembered by
    /// (pid, creation time) so they are not reopened every sample.
    pub skipped_agents: HashSet<ProcKey>,
    /// Handles opened the moment a process started (see `sys::take_births`), used in place of
    /// opening by PID, which fails once a short-lived process is gone.
    pub born: HashMap<u32, ProcHandle>,
    /// Every transcript on disk by session id, loaded or not, so the session list can offer the
    /// ones that are not loaded too.
    pub known: HashMap<String, Known>,
}

/// A transcript found on disk. `peek` (with the modification time it was read at) is filled in
/// for sessions that are not loaded, and read again when the file changes.
pub struct Known {
    pub project: String,
    pub path: std::path::PathBuf,
    pub mtime_ms: i64,
    pub peek: Option<(i64, crate::session::Peek)>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The session id Orca/Claude passed on the command line, if any.
pub fn session_arg(cmdline: &str) -> Option<String> {
    let toks: Vec<&str> = cmdline.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        let t = t.trim_matches('"');
        for flag in ["--resume", "--session-id", "-r"] {
            if let Some(v) = t.strip_prefix(&format!("{flag}=")) {
                return valid_uuid(v);
            }
            if t == flag {
                if let Some(v) = toks.get(i + 1) {
                    if let Some(id) = valid_uuid(v.trim_matches('"')) {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

fn valid_uuid(s: &str) -> Option<String> {
    let ok = s.len() == 36 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then(|| s.to_ascii_lowercase())
}

/// What a snapshot row alone says about a process being Claude Code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentGuess {
    No,
    /// A JavaScript runtime: Claude Code when installed from npm, so the command line decides.
    Runtime,
    /// Named like Claude Code; the command line still rules out look-alikes.
    Yes,
}

/// Claude Code is `claude.exe` on Windows and `claude` elsewhere. Its native installer on Linux and
/// macOS keeps the binary at `~/.local/share/claude/versions/<version>` behind a `claude` link, so
/// when started through the real path its name is a version number and only the path tells.
fn agent_guess(e: &ProcEntry) -> AgentGuess {
    let exe = e.exe.to_ascii_lowercase();
    if exe == "claude.exe"
        || exe == "claude"
        || e.path.contains("/claude/versions/")
        || e.path.ends_with("/claude")
    {
        AgentGuess::Yes
    } else if matches!(exe.as_str(), "node" | "node.exe" | "bun" | "bun.exe") {
        AgentGuess::Runtime
    } else {
        AgentGuess::No
    }
}

/// Claude Code installed from npm: `node …/@anthropic-ai/claude-code/cli.js`.
fn is_claude_code_cmd(cmd: &str) -> bool {
    cmd.contains("claude-code")
}

/// The Claude desktop app shares the name (`claude.exe`, `Claude`), as do its Electron helpers.
fn is_desktop_app_cmd(cmd: &str) -> bool {
    cmd.contains("AnthropicClaude") || cmd.contains(".app/Contents/") || cmd.contains("--type=")
}

/// A one-shot run that writes no transcript, so there is no session to show.
fn is_headless_cmd(cmd: &str) -> bool {
    cmd.split_whitespace()
        .any(|t| t.trim_matches('"') == "--no-session-persistence")
}

fn is_hook_cmd(cmd: &str) -> bool {
    let c = cmd.to_ascii_lowercase();
    HOOK_MARKERS.iter().any(|m| c.contains(m))
}

impl State {
    /// One sampling pass over a process snapshot. `ports` is passed every few passes.
    pub fn sample(&mut self, snap: &[ProcEntry], now: i64, ports: Option<&HashMap<u32, Vec<u16>>>) {
        let by_pid: HashMap<u32, &ProcEntry> = snap.iter().map(|e| (e.pid, e)).collect();
        let mut touched: HashSet<String> = HashSet::new();

        // 1. Agents come and go.
        self.agents.retain(|pid, a| {
            let alive = by_pid.contains_key(pid)
                && a._handle
                    .as_ref()
                    .is_none_or(|h| h.status() == Status::Running);
            if !alive {
                sys::unwatch_agent(*pid);
            }
            alive
        });
        self.skipped_agents.retain(|(pid, _)| {
            by_pid
                .get(pid)
                .is_some_and(|e| agent_guess(e) != AgentGuess::No)
        });
        for e in snap {
            let guess = agent_guess(e);
            if guess == AgentGuess::No
                || self.agents.contains_key(&e.pid)
                || self.skipped_agents.iter().any(|k| k.0 == e.pid)
            {
                continue;
            }
            let handle = ProcHandle::open(e.pid);
            let create_ms = handle.as_ref().and_then(|h| h.times()).map_or(now, |t| t.0);
            let cmdline = handle
                .as_ref()
                .and_then(|h| h.command_line())
                .unwrap_or_default();
            let no_session = (guess == AgentGuess::Runtime && !is_claude_code_cmd(&cmdline))
                || is_desktop_app_cmd(&cmdline)
                || is_headless_cmd(&cmdline);
            if no_session {
                self.skipped_agents.insert((e.pid, create_ms));
                continue;
            }
            let session = session_arg(&cmdline);
            // From now on its processes are reported the moment they start (Windows).
            sys::watch_agent(e.pid);
            self.agents.insert(
                e.pid,
                Agent {
                    pid: e.pid,
                    create_ms,
                    session,
                    cmdline,
                    _handle: handle,
                },
            );
        }
        self.resolve_agents_without_session_arg();

        // 2. New descendants of agents (or of processes we already track).
        let mut live_by_pid: HashMap<u32, ProcKey> = self
            .procs
            .values()
            .filter(|p| p.alive())
            .map(|p| (p.pid, p.key()))
            .collect();
        for e in snap {
            if self.agents.contains_key(&e.pid) || live_by_pid.contains_key(&e.pid) {
                continue;
            }
            if IGNORED_EXES.iter().any(|x| e.exe.eq_ignore_ascii_case(x)) {
                continue;
            }
            // Walk up the parent chain until an agent or a tracked process.
            let mut cur = e.ppid;
            let mut anchor = None;
            for _ in 0..40 {
                if let Some(a) = self.agents.get(&cur) {
                    anchor = Some((a.pid, a.create_ms, None::<ProcKey>));
                    break;
                }
                if let Some(&k) = live_by_pid.get(&cur) {
                    anchor = Some((cur, k.1, Some(k)));
                    break;
                }
                match by_pid.get(&cur) {
                    Some(p) if p.ppid != cur && p.ppid != 0 => cur = p.ppid,
                    _ => break,
                }
            }
            let Some((_, anchor_created, parent_key)) = anchor else {
                continue;
            };
            let Some(handle) = self.born.remove(&e.pid).or_else(|| ProcHandle::open(e.pid)) else {
                continue;
            };
            let Some((create_ms, _)) = handle.times() else {
                continue;
            };
            if create_ms + 50 < anchor_created {
                continue; // the "parent" PID was reused after this process started
            }
            let cmdline = handle.command_line().unwrap_or_default();
            let (session, agent_pid, parent_span, parent_hook) =
                match parent_key.and_then(|k| self.procs.get(&k)) {
                    Some(p) => (p.session.clone(), p.agent_pid, p.span.clone(), p.hook),
                    None => {
                        let a = &self.agents[&cur];
                        (a.session.clone(), a.pid, None, false)
                    }
                };
            let hook = parent_hook || is_hook_cmd(&cmdline);
            let span = if hook {
                None
            } else {
                parent_span.or_else(|| {
                    session
                        .as_ref()
                        .and_then(|s| self.sessions.get(s))
                        .and_then(|s| s.tool_span_at(create_ms, 400))
                })
            };
            if let Some(s) = &session {
                touched.insert(s.clone());
            }
            let p = TrackedProc {
                pid: e.pid,
                ppid: e.ppid,
                create_ms,
                exe: e.exe.clone(),
                cmdline,
                session,
                agent_pid,
                span,
                hook,
                exited_ms: None,
                exit_code: None,
                metrics: handle.metrics(),
                ports: Vec::new(),
                orphan: false,
                handle: Some(handle),
            };
            self.dirty_procs.insert(p.key());
            live_by_pid.insert(p.pid, p.key());
            self.procs.insert(p.key(), p);
        }

        self.born.clear();

        // 3. Metrics, exits, late attribution, orphans. What a view shows besides the numbers (a
        // process ending, becoming an orphan, opening a port, being credited to a step) moves the
        // session's version at once. CPU, memory and disk numbers alone move it only now and then
        // (see RUNNING_METRICS_EVERY_MS), so one long-lived process does not make the session look
        // changed on every sample and every view fetch it all again.
        let mut metrics_moved: HashMap<String, bool> = HashMap::new(); // session → for a running step
        let agent_sessions: HashMap<u32, Option<String>> = self
            .agents
            .values()
            .map(|a| (a.pid, a.session.clone()))
            .collect();
        let span_of: HashMap<ProcKey, Option<String>> = self
            .procs
            .iter()
            .map(|(k, p)| (*k, p.span.clone()))
            .collect();
        let key_by_pid: HashMap<u32, ProcKey> = self
            .procs
            .values()
            .filter(|p| p.alive())
            .map(|p| (p.pid, p.key()))
            .collect();
        for p in self.procs.values_mut() {
            let Some(h) = p.handle.as_ref() else { continue };
            let before = (
                p.metrics.cpu_ms,
                p.metrics.peak_working_set,
                p.metrics.io_write,
            );
            p.metrics = h.metrics();
            let mut shown = false; // a change a view shows, other than the numbers
            if let Status::Exited(code) = h.status() {
                p.exit_code = code;
                p.exited_ms = Some(now);
                p.handle = None;
                shown = true;
            } else if before
                != (
                    p.metrics.cpu_ms,
                    p.metrics.peak_working_set,
                    p.metrics.io_write,
                )
            {
                self.dirty_procs.insert(p.key());
                // Only a process credited to a step has its numbers shown.
                if let (Some(sid), Some(span_id)) = (&p.session, &p.span) {
                    let running = self
                        .sessions
                        .get(sid)
                        .and_then(|s| s.span(span_id))
                        .is_some_and(|s| s.end_ms.is_none());
                    *metrics_moved.entry(sid.clone()).or_default() |= running;
                }
            }
            if let Some(ports) = ports {
                let new = ports.get(&p.pid).cloned().unwrap_or_default();
                if p.alive() && new != p.ports {
                    p.ports = new;
                    shown = true;
                }
            }
            if p.session.is_none() {
                if let Some(Some(s)) = agent_sessions.get(&p.agent_pid) {
                    p.session = Some(s.clone());
                    shown = true;
                }
            }
            if p.span.is_none() && !p.hook && now - p.create_ms < ATTRIBUTE_WINDOW_MS {
                let inherited = key_by_pid
                    .get(&p.ppid)
                    .and_then(|k| span_of.get(k).cloned().flatten());
                let found = inherited.or_else(|| {
                    p.session
                        .as_ref()
                        .and_then(|s| self.sessions.get(s))
                        .and_then(|s| s.tool_span_at(p.create_ms, 400))
                });
                if found.is_some() {
                    p.span = found;
                    shown = true;
                }
            }
            if p.alive() && !p.orphan {
                if let (Some(sid), Some(span_id)) = (&p.session, &p.span) {
                    let ended = self
                        .sessions
                        .get(sid)
                        .and_then(|s| s.span(span_id))
                        .and_then(|s| s.end_ms);
                    if ended.is_some_and(|e| now - e > ORPHAN_AFTER_MS) {
                        p.orphan = true;
                        shown = true;
                    }
                }
            }
            if shown {
                self.dirty_procs.insert(p.key());
                if let Some(s) = &p.session {
                    touched.insert(s.clone());
                }
            }
        }
        for s in touched {
            if let Some(sess) = self.sessions.get_mut(&s) {
                sess.version += 1;
                sess.metrics_ms = now;
            }
        }
        for (s, running) in metrics_moved {
            let every = if running {
                RUNNING_METRICS_EVERY_MS
            } else {
                IDLE_METRICS_EVERY_MS
            };
            if let Some(sess) = self.sessions.get_mut(&s) {
                if now - sess.metrics_ms >= every {
                    sess.version += 1;
                    sess.metrics_ms = now;
                }
            }
        }
    }

    /// PIDs of the tracked processes still running (whose listening ports are worth looking up).
    pub fn live_pids(&self) -> HashSet<u32> {
        self.procs
            .values()
            .filter(|p| p.alive())
            .map(|p| p.pid)
            .collect()
    }

    /// True when a daemon started with `--idle-exit` has gone that long with no agent running
    /// and no request, so there is nothing to record and nobody looking.
    pub fn idle_expired(&self, now: i64) -> bool {
        self.idle_exit_ms
            .is_some_and(|limit| self.agents.is_empty() && now - self.last_activity_ms >= limit)
    }

    /// Claude started without a session id on its command line: match it to the session whose
    /// transcript began shortly after the process started.
    fn resolve_agents_without_session_arg(&mut self) {
        let claimed: HashSet<String> = self
            .agents
            .values()
            .filter_map(|a| a.session.clone())
            .collect();
        let pending: Vec<(u32, i64)> = self
            .agents
            .values()
            .filter(|a| a.session.is_none())
            .map(|a| (a.pid, a.create_ms))
            .collect();
        for (pid, created) in pending {
            let best = self
                .sessions
                .values()
                .filter(|s| !claimed.contains(&s.id))
                .filter_map(|s| s.parser.meta.first_ms.map(|f| (s, f - created)))
                .filter(|(_, d)| (-5_000..=600_000).contains(d))
                .min_by_key(|(_, d)| *d);
            if let Some((s, _)) = best {
                let id = s.id.clone();
                if let Some(a) = self.agents.get_mut(&pid) {
                    a.session = Some(id);
                }
            }
        }
    }

    /// Records a change to a file in a session's folder, credited to the step that made it. Past
    /// `FILES_PER_STEP` for the step or `FILES_PER_SESSION` for the session, a change to a file not
    /// yet on record is only counted, so a view can say that tracking stopped there.
    pub fn record_file(&mut self, session: &str, span: &str, rel: String, op: char, ts: i64) {
        let log = self.files.entry(session.to_string()).or_default();
        let key = (span.to_string(), rel);
        let known = log.get(&key).map(|t| t.op);
        if known.is_none()
            && (log.len() >= FILES_PER_SESSION || step_files(log, span) >= FILES_PER_STEP)
        {
            *self
                .files_more
                .entry(session.to_string())
                .or_default()
                .entry(span.to_string())
                .or_default() += 1;
        } else {
            // Created-then-written is still "created"; anything then deleted is "deleted".
            let op = match (known, op) {
                (Some('C'), 'M') => 'C',
                _ => op,
            };
            self.dirty_files
                .push((session.to_string(), span.to_string(), key.1.clone(), op, ts));
            log.insert(key, FileTouch { op, ts });
        }
        if let Some(s) = self.sessions.get_mut(session) {
            s.version += 1;
        }
    }

    pub fn live_agent_for(&self, session: &str) -> Option<&Agent> {
        self.agents
            .values()
            .find(|a| a.session.as_deref() == Some(session))
    }

    // ---------- views ----------

    /// The newest sessions, loaded ones with their counts and the others (`loaded: false`) as far as
    /// a peek at their transcript tells: no step, failure or process counts until one is opened.
    pub fn sessions_view(&self, limit: usize) -> Value {
        let last = |s: &Session| s.parser.meta.last_ms.unwrap_or(s.mtime_ms);
        let mut loaded: Vec<&Session> = self.sessions.values().collect();
        loaded.sort_by_key(|s| std::cmp::Reverse(last(s)));
        let mut rows: Vec<(i64, Value)> = loaded
            .into_iter()
            .take(limit)
            .map(|s| {
                let spans = s.spans();
                let orphans = self.procs.values().filter(|p| p.session.as_deref() == Some(&s.id) && p.orphan && p.alive()).count();
                let agent = self.live_agent_for(&s.id);
                (last(s), json!({
                    "id": s.id, "project": s.project, "title": s.parser.meta.title, "cwd": s.parser.meta.cwd,
                    "branch": s.parser.meta.branch, "model": s.parser.meta.model,
                    "first_ms": s.parser.meta.first_ms, "last_ms": last(s),
                    "live": agent.is_some(), "agent_pid": agent.map(|a| a.pid),
                    "spans": spans.len(), "errors": spans.iter().filter(|x| x.is_error).count(),
                    "orphans": orphans, "cost_usd": s.parser.meta.cost_usd, "version": s.version, "loaded": true,
                }))
            })
            .collect();
        for (id, k) in &self.known {
            let Some((_, p)) = k.peek.as_ref().filter(|_| !self.sessions.contains_key(id)) else {
                continue;
            };
            let last = p.last_ms.unwrap_or(k.mtime_ms);
            rows.push((last, json!({
                "id": id, "project": k.project, "title": p.title, "cwd": p.cwd, "branch": p.branch, "model": null,
                "first_ms": p.first_ms, "last_ms": last, "live": false, "agent_pid": null,
                "spans": null, "errors": null, "orphans": null, "cost_usd": null, "version": 0, "loaded": false,
            })));
        }
        rows.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        rows.truncate(limit);
        json!({ "ok": true, "sessions": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>() })
    }

    fn span_os(&self, session: &str) -> HashMap<&str, SpanOs> {
        let mut m: HashMap<&str, SpanOs> = HashMap::new();
        for p in self.procs.values() {
            if p.session.as_deref() != Some(session) || p.hook {
                continue;
            }
            let Some(span) = p.span.as_deref() else {
                continue;
            };
            let e = m.entry(span).or_default();
            e.0 += 1;
            e.1 += p.metrics.cpu_ms;
            e.2 = e.2.max(p.metrics.peak_working_set);
            e.3 += p.metrics.io_read;
            e.4 += p.metrics.io_write;
            if p.alive() {
                e.5 += 1;
                if p.orphan {
                    e.6 += 1;
                }
                e.7.extend(p.ports.iter().copied());
            }
        }
        m
    }

    /// A session's newest `limit` steps with their OS totals, the session's totals and its
    /// prompts. Answers only `unchanged` when the session is still at version `since` of this run
    /// of the daemon (`epoch`, its start time): versions start over when the daemon restarts, so
    /// an old one could otherwise match by chance. A client that sends no epoch is not checked.
    pub fn trace_view(
        &self,
        id: &str,
        since: Option<u64>,
        epoch: Option<i64>,
        limit: usize,
        with_model: bool,
    ) -> Value {
        let Some(s) = self.sessions.get(id) else {
            return json!({ "ok": false, "error": "unknown session" });
        };
        if since == Some(s.version) && epoch.is_none_or(|e| e == self.started_ms) {
            return json!({ "ok": true, "unchanged": true, "version": s.version, "epoch": self.started_ms });
        }
        let os = self.span_os(id);
        let mut file_counts: HashMap<&str, usize> = HashMap::new();
        if let Some(f) = self.files.get(id) {
            for (span, _) in f.keys() {
                *file_counts.entry(span.as_str()).or_default() += 1;
            }
        }
        let files_more = self.files_more.get(id);
        let all = s.spans();
        let (mut tin, mut tout, mut errors, mut tools) = (0u64, 0u64, 0usize, 0usize);
        let (mut cache_read, mut cache_write) = (0u64, 0u64);
        for x in &all {
            tin += x.tokens_in;
            cache_read += x.tokens_cache_read;
            cache_write += x.tokens_cache_write;
            tout += x.tokens_out;
            errors += x.is_error as usize;
            tools += (x.kind == SpanKind::Tool) as usize;
        }
        let shown: Vec<&&Span> = all
            .iter()
            .filter(|x| with_model || x.kind == SpanKind::Tool)
            .collect();
        let skip = shown.len().saturating_sub(limit);
        let spans: Vec<Value> = shown[skip..]
            .iter()
            .map(|x| {
                let o = os.get(x.id.as_str()).cloned().unwrap_or_default();
                let mut ports = o.7.clone();
                ports.sort_unstable();
                ports.dedup();
                let mut v = json!({
                    "id": x.id, "kind": x.kind, "name": x.name, "label": x.label,
                    "start_ms": x.start_ms, "end_ms": x.end_ms, "is_error": x.is_error,
                    "parent": x.parent, "agent": x.agent, "tokens_in": x.tokens_in, "tokens_out": x.tokens_out,
                    "preview": crate::transcript::truncate(x.output.trim(), 280),
                    "os": { "procs": o.0, "cpu_ms": o.1, "peak_ram": o.2, "io_read": o.3, "io_write": o.4,
                            "alive": o.5, "orphans": o.6, "ports": ports,
                            "files": file_counts.get(x.id.as_str()).copied().unwrap_or(0),
                            "files_more": files_more.and_then(|m| m.get(&x.id)).copied().unwrap_or(0) }
                });
                // Only model requests have cache tokens; tool steps leave them out to keep long
                // traces small.
                if x.kind == SpanKind::Model {
                    v["tokens_cache_read"] = x.tokens_cache_read.into();
                    v["tokens_cache_write"] = x.tokens_cache_write.into();
                }
                v
            })
            .collect();
        let mine = || {
            self.procs
                .values()
                .filter(|p| p.session.as_deref() == Some(id) && !p.hook)
        };
        let agent = self.live_agent_for(id);
        let m = &s.parser.meta;
        let files = self.files.get(id).map_or(0, |f| f.len());
        // Every prompt up to PROMPTS_MAX, so no step lands in the wrong turn; the older ones short.
        let all_prompts = &s.parser.prompts;
        let skipped = all_prompts.len().saturating_sub(PROMPTS_MAX);
        let sent = all_prompts.len() - skipped;
        let prompts: Vec<Value> = all_prompts[skipped..]
            .iter()
            .enumerate()
            .map(|(k, p)| {
                let text = if sent - k <= PROMPTS_FULL {
                    crate::transcript::truncate(&p.text, 600)
                } else {
                    crate::transcript::one_line(&p.text, 100)
                };
                json!({ "ts": p.ts, "text": text })
            })
            .collect();
        json!({
            "ok": true, "version": s.version, "epoch": self.started_ms, "now_ms": now_ms(),
            "session": { "id": s.id, "title": m.title, "cwd": m.cwd, "branch": m.branch, "model": m.model,
                         "first_ms": m.first_ms, "last_ms": m.last_ms, "cost_usd": m.cost_usd,
                         "live": agent.is_some(), "agent_pid": agent.map(|a| a.pid) },
            "stats": {
                "spans": all.len(), "tools": tools, "errors": errors, "tokens_in": tin, "tokens_out": tout,
                "tokens_cache_read": cache_read, "tokens_cache_write": cache_write,
                "procs": mine().filter(|p| p.span.is_some()).count(),
                "tool_cpu_ms": mine().filter(|p| p.span.is_some()).map(|p| p.metrics.cpu_ms).sum::<u64>(),
                "peak_ram": mine().map(|p| p.metrics.peak_working_set).max().unwrap_or(0),
                "orphans": mine().filter(|p| p.orphan && p.alive()).count(),
                "files": files,
                "files_capped": files >= FILES_PER_SESSION,
                "files_more": files_more.map_or(0, |m| m.values().sum::<usize>()),
                "hidden": shown.len() - spans.len(),
            },
            "spans": spans,
            "prompts": prompts,
            "prompts_skipped": skipped,
        })
    }

    pub fn span_view(&self, id: &str, span_id: &str) -> Value {
        let Some(s) = self.sessions.get(id) else {
            return json!({ "ok": false, "error": "unknown session" });
        };
        let Some(span) = s.span(span_id) else {
            return json!({ "ok": false, "error": "unknown span" });
        };
        let mut procs: Vec<&TrackedProc> = self
            .procs
            .values()
            .filter(|p| p.session.as_deref() == Some(id) && p.span.as_deref() == Some(span_id))
            .collect();
        procs.sort_by_key(|p| p.create_ms);
        let mut files: Vec<Value> = Vec::new();
        let mut groups: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(f) = self.files.get(id) {
            for ((sp, path), t) in f.iter() {
                if sp != span_id {
                    continue;
                }
                let top = top_dir(path);
                *groups.entry(top).or_default() += 1;
                if files.len() < 300 {
                    files.push(json!({ "path": path, "op": t.op.to_string(), "ts": t.ts }));
                }
            }
        }
        json!({
            "ok": true, "span": span,
            "procs": procs.iter().map(|p| p.to_json()).collect::<Vec<_>>(),
            "files": files,
            "file_groups": groups.into_iter().map(|(d, n)| json!({ "dir": d, "count": n })).collect::<Vec<_>>(),
        })
    }

    pub fn procs_view(&self, id: &str, include_hooks: bool) -> Value {
        let mut v: Vec<&TrackedProc> = self
            .procs
            .values()
            .filter(|p| p.session.as_deref() == Some(id) && (include_hooks || !p.hook))
            .collect();
        v.sort_by_key(|p| std::cmp::Reverse(p.create_ms));
        v.truncate(500);
        json!({ "ok": true, "procs": v.iter().map(|p| p.to_json()).collect::<Vec<_>>() })
    }

    pub fn files_view(&self, id: &str) -> Value {
        let mut rows: Vec<Value> = self
            .files
            .get(id)
            .map(|f| {
                f.iter()
                    .map(|((span, path), t)| json!({ "span": span, "path": path, "op": t.op.to_string(), "ts": t.ts }))
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by_key(|r| std::cmp::Reverse(r["ts"].as_i64().unwrap_or(0)));
        rows.truncate(1000);
        json!({ "ok": true, "files": rows })
    }

    /// Kills a tracked process and every tracked, still-running descendant of it.
    pub fn kill_tree(&mut self, pid: u32, create_ms: i64) -> Value {
        let Some(root) = self.procs.get(&(pid, create_ms)) else {
            return json!({ "ok": false, "error": "remora only kills processes it saw an agent start" });
        };
        if !root.alive() {
            return json!({ "ok": false, "error": "process already exited" });
        }
        let mut victims = vec![root.key()];
        let mut i = 0;
        while i < victims.len() {
            let (ppid, pc) = victims[i];
            for p in self
                .procs
                .values()
                .filter(|p| p.alive() && p.ppid == ppid && p.create_ms >= pc)
            {
                if !victims.contains(&p.key()) {
                    victims.push(p.key());
                }
            }
            i += 1;
        }
        // Children first, so nothing respawns under a dying parent.
        let mut killed = Vec::new();
        let mut errors = Vec::new();
        for (p, c) in victims.iter().rev() {
            match sys::terminate(*p, *c) {
                Ok(()) => killed.push(*p),
                Err(e) => errors.push(e),
            }
        }
        json!({ "ok": errors.is_empty() || !killed.is_empty(), "killed": killed, "errors": errors })
    }
}

/// Groups `coverage/lcov/index.html` under `coverage/`, and top-level files under their name.
pub fn top_dir(rel: &str) -> String {
    match rel.find(['\\', '/']) {
        Some(i) => format!("{}/", &rel[..i]),
        None => rel.to_string(),
    }
}

/// How many file changes a step has on record (a session's log is ordered by step).
fn step_files(log: &BTreeMap<(String, String), FileTouch>, span: &str) -> usize {
    log.range((span.to_string(), String::new())..)
        .take_while(|((s, _), _)| s == span)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_session_id_on_command_line() {
        let id = "9096aaba-67c3-4ee7-8d8f-a29bcfef13af";
        assert_eq!(
            session_arg(&format!("claude.exe --verbose --resume={id} --x")).as_deref(),
            Some(id)
        );
        assert_eq!(
            session_arg(&format!("claude.exe --session-id {id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            session_arg(&format!("claude -r \"{id}\"")).as_deref(),
            Some(id)
        );
        assert_eq!(session_arg("claude.exe --resume"), None);
        assert_eq!(session_arg("claude.exe --resume=not-a-uuid"), None);
    }

    #[test]
    fn recognises_hook_runners() {
        assert!(is_hook_cmd(
            r"C:\Users\x\.orca\agent-hooks\orca-agent-hook.exe claude"
        ));
        assert!(is_hook_cmd("cargo-agents hook claude stop"));
        assert!(is_headless_cmd(
            r#"claude.exe -p --no-session-persistence --tools """#
        ));
        assert!(!is_headless_cmd("claude.exe --resume=1b2c"));
        assert!(!is_hook_cmd("npm test"));
    }

    #[test]
    fn recognises_claude_code_on_every_platform() {
        let row = |exe: &str, path: &str| ProcEntry {
            pid: 1,
            ppid: 0,
            exe: exe.into(),
            path: path.into(),
        };
        assert_eq!(agent_guess(&row("claude.exe", "")), AgentGuess::Yes);
        assert_eq!(
            agent_guess(&row(
                "claude",
                "/home/u/.local/share/claude/versions/2.1.310"
            )),
            AgentGuess::Yes
        );
        assert_eq!(
            agent_guess(&row(
                "2.1.310",
                "/home/u/.local/share/claude/versions/2.1.310"
            )),
            AgentGuess::Yes
        );
        assert_eq!(
            agent_guess(&row("node", "/usr/bin/node")),
            AgentGuess::Runtime
        );
        assert_eq!(agent_guess(&row("bash", "/usr/bin/bash")), AgentGuess::No);
        assert!(is_claude_code_cmd(
            "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js --resume x"
        ));
        assert!(!is_claude_code_cmd("node server.js"));
        assert!(is_desktop_app_cmd(
            r"C:\Users\x\AppData\Local\AnthropicClaude\app-1.0\claude.exe"
        ));
        assert!(is_desktop_app_cmd(
            "/Applications/Claude.app/Contents/MacOS/Claude"
        ));
        assert!(is_desktop_app_cmd(r"claude.exe --type=gpu-process"));
        assert!(!is_desktop_app_cmd("claude --resume=1b2c"));
    }

    #[test]
    fn groups_paths_by_top_directory() {
        assert_eq!(top_dir("coverage\\lcov\\index.html"), "coverage/");
        assert_eq!(top_dir("README.md"), "README.md");
    }

    /// A state holding one loaded session, `s1`, with `prompts` prompts one second apart.
    fn one_session(prompts: usize) -> State {
        let mut s = Session::new("s1".into(), "p".into(), "s1.jsonl".into());
        for i in 0..prompts {
            s.parser.prompts.push(crate::transcript::Prompt {
                ts: i as i64 * 1000,
                text: format!("prompt {i}\n{}", "x".repeat(700)),
            });
        }
        let mut st = State {
            started_ms: 42,
            ..State::default()
        };
        st.sessions.insert("s1".into(), s);
        st
    }

    #[test]
    fn keeps_file_changes_up_to_the_step_and_session_limits() {
        let mut st = one_session(0);
        for i in 0..FILES_PER_STEP + 5 {
            st.record_file("s1", "toolu_build", format!("out\\{i}.o"), 'C', 1);
        }
        // A file already on record still updates past the limit.
        st.record_file("s1", "toolu_build", "out\\0.o".into(), 'D', 2);
        st.record_file("s1", "toolu_edit", "src\\a.rs".into(), 'M', 3);
        assert_eq!(st.files["s1"].len(), FILES_PER_STEP + 1);
        let first = ("toolu_build".to_string(), "out\\0.o".to_string());
        assert_eq!(st.files["s1"][&first].op, 'D');
        assert_eq!(st.files_more["s1"]["toolu_build"], 5);
        assert_eq!(step_files(&st.files["s1"], "toolu_edit"), 1);

        let v = st.trace_view("s1", None, None, 100, true);
        assert_eq!(v["stats"]["files"], FILES_PER_STEP + 1);
        assert_eq!(v["stats"]["files_more"], 5);
        assert_eq!(v["stats"]["files_capped"], false);

        // The session limit: steps after it keep nothing new.
        let mut st = one_session(0);
        for i in 0..FILES_PER_SESSION {
            st.record_file(
                "s1",
                &format!("toolu_{}", i / 1000),
                format!("f{i}"),
                'C',
                1,
            );
        }
        st.record_file("s1", "toolu_late", "late.txt".into(), 'C', 2);
        assert_eq!(st.files_more["s1"]["toolu_late"], 1);
        let v = st.trace_view("s1", None, None, 100, true);
        assert_eq!(v["stats"]["files_capped"], true);
    }

    #[test]
    fn answers_unchanged_only_for_the_same_run() {
        let st = one_session(1);
        let version = st.sessions["s1"].version;
        let same = st.trace_view("s1", Some(version), Some(42), 100, true);
        assert_eq!(same["unchanged"], true);
        assert_eq!(same["epoch"], 42);
        // A version from before a restart is a different version, even with the same number.
        let restarted = st.trace_view("s1", Some(version), Some(7), 100, true);
        assert!(restarted["unchanged"].is_null());
        assert_eq!(restarted["epoch"], 42);
        // Clients that send no epoch keep the old behaviour.
        assert_eq!(
            st.trace_view("s1", Some(version), None, 100, true)["unchanged"],
            true
        );
    }

    #[test]
    fn sends_every_prompt_so_old_steps_keep_their_turn() {
        let v = one_session(PROMPTS_FULL + 10).trace_view("s1", None, None, 100, true);
        let prompts = v["prompts"].as_array().unwrap();
        assert_eq!(prompts.len(), PROMPTS_FULL + 10);
        assert_eq!(v["prompts_skipped"], 0);
        // The oldest are cut to their first line; the newest keep up to 600 bytes.
        assert_eq!(prompts[0]["text"], "prompt 0");
        assert!(prompts[PROMPTS_FULL + 9]["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("prompt {}\nxxx", PROMPTS_FULL + 9)));

        let v = one_session(PROMPTS_MAX + 3).trace_view("s1", None, None, 100, true);
        assert_eq!(v["prompts"].as_array().unwrap().len(), PROMPTS_MAX);
        assert_eq!(v["prompts_skipped"], 3);
        assert_eq!(v["prompts"][0]["ts"], 3000);
    }

    #[test]
    fn refuses_to_kill_untracked_processes() {
        let mut s = State::default();
        let r = s.kill_tree(std::process::id(), 0);
        assert_eq!(r["ok"], false);
    }

    #[test]
    fn lists_sessions_that_are_not_loaded_from_a_peek() {
        let known = |title: Option<&str>, mtime_ms: i64, last_ms: Option<i64>, peeked: bool| {
            let peek = crate::session::Peek {
                title: title.map(str::to_string),
                cwd: Some(r"C:\code\gaku".into()),
                branch: Some("feat/core".into()),
                first_ms: None,
                last_ms,
            };
            Known {
                project: "C--code-gaku".into(),
                path: std::path::PathBuf::from("x.jsonl"),
                mtime_ms,
                peek: peeked.then_some((mtime_ms, peek)),
            }
        };
        let mut s = State::default();
        // Written to late, but its last event is old: it sorts by the event.
        s.known.insert(
            "old".into(),
            known(Some("DeltaDB"), 9_000, Some(1_000), true),
        );
        s.known.insert("new".into(), known(None, 5_000, None, true));
        s.known
            .insert("unread".into(), known(None, 99_000, None, false));
        let v = s.sessions_view(10);
        let rows = v["sessions"].as_array().unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            ["new", "old"],
            "newest first; not peeked yet, not listed"
        );
        assert_eq!(rows[1]["title"], "DeltaDB");
        assert_eq!(rows[1]["last_ms"], 1_000);
        assert_eq!(rows[1]["loaded"], false);
        assert!(rows[1]["spans"].is_null());
        assert_eq!(s.sessions_view(1)["sessions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn quits_when_idle_only_with_no_agent_running() {
        let mut s = State {
            last_activity_ms: 1_000,
            ..State::default()
        };
        assert!(!s.idle_expired(i64::MAX / 2), "started without --idle-exit");
        s.idle_exit_ms = Some(600_000);
        assert!(!s.idle_expired(600_999));
        assert!(s.idle_expired(601_000));
        s.agents.insert(
            7,
            Agent {
                pid: 7,
                create_ms: 0,
                session: None,
                cmdline: String::new(),
                _handle: None,
            },
        );
        assert!(!s.idle_expired(10_000_000), "an agent is running");
    }
}
