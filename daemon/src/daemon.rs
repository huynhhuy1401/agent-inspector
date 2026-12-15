//! The daemon: four background loops around one shared `State`, and the pipe server in front.
//!
//! - transcripts (every 300 ms): tail active session files, discover new ones every 5 s
//! - sampler (every 150 ms): process snapshot → agents, descendants, metrics; ports every ~2 s
//! - housekeeping (every 1 s): flush to SQLite, keep file watchers in sync, and with
//!   `--idle-exit` quit once no agent has run and no request has come for that long
//! - peek (every 5 s): the title, folder and branch of the sessions that are not loaded, for the
//!   session list

use crate::filewatch::{self, FileWatch};
use crate::ipc::Listener;
use crate::session::{self, Session};
use crate::state::{now_ms, Known, State};
use crate::store::Store;
use crate::sys;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Sessions modified within this window are loaded at start; older ones load on request.
const LOAD_WINDOW_MS: i64 = 48 * 3600 * 1000;
/// How many of the newest sessions that are not loaded get peeked at for the session list.
const PEEK_MAX: usize = 200;
const SAMPLE_EVERY: Duration = Duration::from_millis(150);
const PORTS_EVERY_N_SAMPLES: u32 = 13;

static WATCHED: AtomicUsize = AtomicUsize::new(0);

pub fn run(idle_exit_secs: Option<u64>) -> ! {
    // One lock guards all the state, so a thread that panics while holding it would leave every
    // later request failing while the pipe stays taken, and no new daemon could start. So a panic
    // ends the process, saying so in remora.log (stderr), and the plugin starts a fresh daemon.
    // Release builds abort on a panic anyway (Cargo.toml); this also covers debug builds.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!(
            "remora: {} a thread panicked, exiting so a fresh daemon can start",
            chrono::Utc::now().to_rfc3339()
        );
        report(info);
        std::process::exit(101);
    }));
    let listener = match Listener::bind() {
        Ok(l) => l,
        Err(_) => {
            eprintln!(
                "remora: a daemon is already running ({})",
                crate::ipc::endpoint()
            );
            std::process::exit(1);
        }
    };
    let state = Arc::new(Mutex::new(State {
        started_ms: now_ms(),
        last_activity_ms: now_ms(),
        idle_exit_ms: idle_exit_secs
            .map(|secs| i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)),
        ..State::default()
    }));
    let store = match Store::open_default() {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("remora: history disabled, cannot open database: {e}");
            None
        }
    };

    // Initial load.
    {
        let t = Instant::now();
        let mut st = state.lock().unwrap();
        let cutoff = now_ms() - LOAD_WINDOW_MS;
        let found = session::discover();
        remember(&mut st, &found);
        for (id, project, path, mtime) in found {
            if mtime >= cutoff {
                let mut s = Session::new(id.clone(), project, path);
                s.refresh();
                st.sessions.insert(id, s);
            }
        }
        if let Some(store) = &store {
            if let Err(e) = store.load(&mut st) {
                eprintln!("remora: loading history failed: {e}");
            }
        }
        eprintln!(
            "remora: loaded {} sessions in {:?}",
            st.sessions.len(),
            t.elapsed()
        );
    }

    spawn("remora-transcripts", {
        let state = state.clone();
        move || transcripts_loop(state)
    });
    spawn("remora-sampler", {
        let state = state.clone();
        move || sampler_loop(state)
    });
    spawn("remora-housekeeping", {
        let state = state.clone();
        move || housekeeping_loop(state, store)
    });
    spawn("remora-peek", {
        let state = state.clone();
        move || peek_loop(state)
    });

    eprintln!("remora: listening on {}", crate::ipc::endpoint());
    listener.serve(move |req| handle(&state, req))
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .expect("spawn thread");
}

fn transcripts_loop(state: Arc<Mutex<State>>) {
    let mut last_discover = Instant::now();
    let mut tick: u64 = 0;
    loop {
        std::thread::sleep(Duration::from_millis(300));
        tick += 1;
        let now = now_ms();
        let mut st = state.lock().unwrap();
        let live: std::collections::HashSet<String> = st
            .agents
            .values()
            .filter_map(|a| a.session.clone())
            .collect();
        for s in st.sessions.values_mut() {
            // Hot sessions every pass, cold ones every ~5 s.
            let hot = live.contains(&s.id) || now - s.mtime_ms < 15 * 60 * 1000;
            if hot || tick.is_multiple_of(16) {
                s.refresh();
            }
        }
        if last_discover.elapsed() > Duration::from_secs(5) {
            last_discover = Instant::now();
            let cutoff = now - LOAD_WINDOW_MS;
            let found = session::discover();
            remember(&mut st, &found);
            for (id, project, path, mtime) in found {
                if mtime >= cutoff && !st.sessions.contains_key(&id) {
                    let mut s = Session::new(id.clone(), project, path);
                    s.refresh();
                    st.sessions.insert(id, s);
                }
            }
        }
    }
}

/// Keeps `known` in step with the transcripts on disk.
fn remember(st: &mut State, found: &[(String, String, PathBuf, i64)]) {
    let ids: HashSet<&str> = found.iter().map(|f| f.0.as_str()).collect();
    st.known.retain(|id, _| ids.contains(id.as_str()));
    for (id, project, path, mtime) in found {
        let k = st.known.entry(id.clone()).or_insert_with(|| Known {
            project: project.clone(),
            path: path.clone(),
            mtime_ms: *mtime,
            peek: None,
        });
        k.mtime_ms = *mtime;
    }
}

/// Peeks at the newest transcripts that are not loaded (see `session::peek`), and again when one
/// changes, so the session list can offer them. The files are read outside the lock.
fn peek_loop(state: Arc<Mutex<State>>) {
    loop {
        let todo: Vec<(String, PathBuf, i64)> = {
            let st = state.lock().unwrap();
            let mut waiting: Vec<(&String, &Known)> = st
                .known
                .iter()
                .filter(|(id, _)| !st.sessions.contains_key(*id))
                .collect();
            waiting.sort_by_key(|(_, k)| std::cmp::Reverse(k.mtime_ms));
            waiting
                .into_iter()
                .take(PEEK_MAX)
                .filter(|(_, k)| k.peek.as_ref().is_none_or(|(at, _)| *at != k.mtime_ms))
                .map(|(id, k)| (id.clone(), k.path.clone(), k.mtime_ms))
                .collect()
        };
        for (id, path, mtime) in todo {
            let peek = session::peek(&path).unwrap_or_default();
            if let Some(k) = state.lock().unwrap().known.get_mut(&id) {
                k.peek = Some((mtime, peek));
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn sampler_loop(state: Arc<Mutex<State>>) {
    let me = std::process::id();
    let mut n: u32 = 0;
    loop {
        let t = Instant::now();
        // Snapshot outside the lock; drop ourselves so the daemon never tracks itself.
        let mut snap: Vec<sys::ProcEntry> = sys::snapshot()
            .into_iter()
            .filter(|p| p.pid != me)
            .collect();
        // Processes the OS reported starting since the last pass, even ones already gone.
        let mut born = std::collections::HashMap::new();
        for (entry, handle) in sys::take_births() {
            if !snap.iter().any(|p| p.pid == entry.pid) {
                snap.push(entry.clone());
            }
            born.insert(entry.pid, handle);
        }
        // Ports only of tracked processes: Linux and macOS look them up per process. The lock is
        // released before the lookup (on macOS it runs lsof).
        let ports = n.is_multiple_of(PORTS_EVERY_N_SAMPLES).then(|| {
            let pids = state.lock().unwrap().live_pids();
            sys::listening_ports(&pids)
        });
        {
            let mut st = state.lock().unwrap();
            st.born = born;
            let now = now_ms();
            st.sample(&snap, now, ports.as_ref());
            if !st.agents.is_empty() {
                st.last_activity_ms = now;
            }
        }
        n = n.wrapping_add(1);
        std::thread::sleep(SAMPLE_EVERY.saturating_sub(t.elapsed()));
    }
}

fn housekeeping_loop(state: Arc<Mutex<State>>, mut store: Option<Store>) {
    let mut fw = FileWatch::start(state.clone());
    let mut tick: u64 = 0;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        tick += 1;
        let wanted = {
            let mut st = state.lock().unwrap();
            if let Some(store) = store.as_mut() {
                if let Err(e) = store.flush(&mut st) {
                    eprintln!("remora: flush failed: {e}");
                }
            }
            // Everything is flushed just above, so quitting here loses nothing.
            if st.idle_expired(now_ms()) {
                eprintln!(
                    "remora: no agent and no request for {} s, exiting",
                    st.idle_exit_ms.unwrap_or(0) / 1000
                );
                std::process::exit(0);
            }
            tick.is_multiple_of(2)
                .then(|| filewatch::wanted_folders(&st))
        };
        if let Some(w) = wanted {
            fw.sync(&w);
            WATCHED.store(fw.watched(), Ordering::Relaxed);
        }
    }
}

/// Loads a session that is older than the start-up window, on first request.
fn ensure_session(st: &mut State, id: &str) -> bool {
    if st.sessions.contains_key(id) {
        return true;
    }
    if let Some((id, project, path, _)) =
        session::discover().into_iter().find(|(sid, ..)| sid == id)
    {
        let mut s = Session::new(id.clone(), project, path);
        s.refresh();
        st.sessions.insert(id, s);
        if let Ok(store) = Store::open_default() {
            let _ = store.load(st);
        }
        return true;
    }
    false
}

fn handle(state: &Arc<Mutex<State>>, req: Value) -> Value {
    let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
    let session = req
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut st = state.lock().unwrap();
    st.last_activity_ms = now_ms();
    match cmd {
        "ping" => json!({ "ok": true, "pong": true }),
        "status" => json!({
            "ok": true, "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(),
            // The plugin compares this with the remora it bundles, to replace an older daemon.
            "exe": std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
            "idle_exit_secs": st.idle_exit_ms.map(|ms| ms / 1000),
            "uptime_ms": now_ms() - st.started_ms, "sessions": st.sessions.len(),
            "agents": st.agents.values().map(|a| json!({ "pid": a.pid, "session": a.session, "create_ms": a.create_ms, "cmdline": crate::transcript::one_line(&a.cmdline, 160) })).collect::<Vec<_>>(),
            "tracked_procs": st.procs.len(), "alive_procs": st.procs.values().filter(|p| p.alive()).count(),
            "watched_folders": WATCHED.load(Ordering::Relaxed),
            "data_dir": crate::store::data_dir(),
        }),
        "sessions" => {
            st.sessions_view(req.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize)
        }
        "trace" => {
            if !ensure_session(&mut st, &session) {
                return json!({ "ok": false, "error": "unknown session" });
            }
            let since = req.get("since").and_then(Value::as_u64);
            let epoch = req.get("epoch").and_then(Value::as_i64);
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            let with_model = req.get("model").and_then(Value::as_bool).unwrap_or(true);
            st.trace_view(&session, since, epoch, limit, with_model)
        }
        "span" => {
            ensure_session(&mut st, &session);
            st.span_view(
                &session,
                req.get("span").and_then(Value::as_str).unwrap_or(""),
            )
        }
        "procs" => st.procs_view(
            &session,
            req.get("hooks").and_then(Value::as_bool).unwrap_or(false),
        ),
        "files" => st.files_view(&session),
        "kill" => {
            let pid = req.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let created = req.get("create_ms").and_then(Value::as_i64).unwrap_or(0);
            st.kill_tree(pid, created)
        }
        "shutdown" => json!({ "ok": true, "_exit": true }),
        _ => json!({ "ok": false, "error": format!("unknown cmd '{cmd}'") }),
    }
}
