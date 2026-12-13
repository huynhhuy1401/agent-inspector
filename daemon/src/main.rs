//! remora — rides along with your coding agents and records what their tool calls really do.

mod daemon;
mod filewatch;
mod ipc;
mod session;
mod state;
mod store;
mod sys;
mod transcript;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "remora — see what your coding agents' tool calls really do

USAGE:
  remora start                 start the daemon in the background
  remora stop                  stop the daemon
  remora status                daemon status, live agents, tracked processes
  remora sessions [N]          recent agent sessions
  remora tail [SESSION]        live trace of a session (default: the latest live one)
  remora parse FILE.jsonl      print the spans of a transcript, offline
  remora daemon                run the daemon in this terminal
  remora rpc JSON              send one raw request to the daemon and print its answer

OPTIONS:
  --idle-exit SECS             with start or daemon: quit once no agent has run and no request
                               has come for SECS seconds (the Orca plugin starts remora this way)
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("daemon") => daemon::run(idle_exit(&args)),
        Some("start") => cmd_start(idle_exit(&args)),
        Some("stop") => cmd_simple(json!({ "cmd": "shutdown" })),
        Some("status") => cmd_simple(json!({ "cmd": "status" })),
        Some("sessions") => cmd_sessions(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(15)),
        Some("tail") => cmd_tail(args.get(1).cloned()),
        Some("parse") => match args.get(1) {
            Some(f) => cmd_parse(PathBuf::from(f)),
            None => usage(),
        },
        Some("rpc") => match args.get(1).map(|j| serde_json::from_str::<Value>(j)) {
            Some(Ok(req)) => cmd_simple(req),
            Some(Err(e)) => {
                eprintln!("remora: not JSON: {e}");
                2
            }
            None => usage(),
        },
        Some("version" | "--version" | "-V") => {
            println!("remora {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => usage(),
    };
    std::process::exit(code);
}

fn usage() -> i32 {
    eprint!("{USAGE}");
    2
}

/// The seconds after `--idle-exit`, when given and above zero.
fn idle_exit(args: &[String]) -> Option<u64> {
    let i = args.iter().position(|a| a == "--idle-exit")?;
    args.get(i + 1)?.parse().ok().filter(|&secs| secs > 0)
}

// ---------------- daemon control ----------------

fn cmd_start(idle_exit: Option<u64>) -> i32 {
    if ipc::daemon_running() {
        println!("remora daemon already running");
        return 0;
    }
    match spawn_daemon(idle_exit) {
        Ok(pid) => {
            for _ in 0..60 {
                if ipc::daemon_running() {
                    println!("remora daemon started (pid {pid})");
                    return 0;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!(
                "remora: daemon did not come up; see {}",
                log_path().display()
            );
            1
        }
        Err(e) => {
            eprintln!("remora: cannot start daemon: {e}");
            1
        }
    }
}

fn log_path() -> PathBuf {
    store::data_dir().join("remora.log")
}

/// The arguments of the background `remora daemon` that `remora start` launches.
fn daemon_args(idle_exit: Option<u64>) -> Vec<String> {
    let mut args = vec!["daemon".to_string()];
    if let Some(secs) = idle_exit {
        args.extend(["--idle-exit".to_string(), secs.to_string()]);
    }
    args
}

/// Starts `remora daemon` with no console window, detached from this process. It first tries to
/// break away from any job object the caller is in (Orca runs plugin workers in one), so the
/// daemon survives when the caller exits.
#[cfg(windows)]
fn spawn_daemon(idle_exit: Option<u64>) -> std::io::Result<u32> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    std::fs::create_dir_all(store::data_dir()).ok();
    let exe = std::env::current_exe()?;
    let mut last_err = None;
    for flags in [
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
    ] {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path())?;
        match std::process::Command::new(&exe)
            .args(daemon_args(idle_exit))
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .creation_flags(flags)
            .spawn()
        {
            Ok(child) => return Ok(child.id()),
            Err(e) => last_err = Some(e), // breakaway not allowed by the job: retry without it
        }
    }
    Err(last_err.unwrap())
}

/// Starts `remora daemon` in a session of its own, so it has no controlling terminal and outlives
/// the terminal, or the Orca plugin worker, that started it.
#[cfg(unix)]
fn spawn_daemon(idle_exit: Option<u64>) -> std::io::Result<u32> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(store::data_dir()).ok();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(daemon_args(idle_exit))
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe, which is all pre_exec requires.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    Ok(cmd.spawn()?.id())
}

fn ask(req: Value) -> Result<Value, String> {
    ipc::request(&req, Duration::from_secs(5))
        .map_err(|e| format!("daemon not reachable ({e}); run `remora start`"))
}

fn ask_autostart(req: Value) -> Result<Value, String> {
    if !ipc::daemon_running() && cmd_start(None) != 0 {
        return Err("could not start the daemon".into());
    }
    ask(req)
}

fn cmd_simple(req: Value) -> i32 {
    match ask(req) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap());
            0
        }
        Err(e) => {
            eprintln!("remora: {e}");
            1
        }
    }
}

fn cmd_sessions(n: usize) -> i32 {
    let v = match ask_autostart(json!({ "cmd": "sessions", "limit": n })) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("remora: {e}");
            return 1;
        }
    };
    for s in v["sessions"].as_array().into_iter().flatten() {
        println!("{}", session_line(s));
    }
    0
}

/// One row of `remora sessions`. A session remora hasn't loaded has no counts until something
/// opens it (`remora tail`, or the plugin's panel).
fn session_line(s: &Value) -> String {
    let counts = match (s["spans"].as_u64(), s["errors"].as_u64()) {
        (Some(spans), Some(errors)) => format!("{spans:>4} spans {errors:>3} err"),
        _ => "not loaded".into(),
    };
    // Any `.jsonl` file is listed, so the id need not be a UUID: cut it by characters, not bytes.
    let id: String = s["id"].as_str().unwrap_or("").chars().take(8).collect();
    format!(
        "{} {id:<8}  {counts:<18}  {:<10} {}",
        if s["live"].as_bool() == Some(true) {
            "●"
        } else {
            " "
        },
        ago(s["last_ms"].as_i64().unwrap_or(0)),
        s["title"].as_str().or(s["cwd"].as_str()).unwrap_or(""),
    )
}

// ---------------- tail ----------------

fn pick_session(want: Option<String>) -> Result<(String, Value), String> {
    let v = ask_autostart(json!({ "cmd": "sessions", "limit": 200 }))?;
    let list = v["sessions"].as_array().cloned().unwrap_or_default();
    let found = match want.as_deref() {
        None | Some("--latest") => list
            .iter()
            .find(|s| s["live"] == true)
            .or(list.first())
            .cloned(),
        Some(p) => list
            .iter()
            .find(|s| s["id"].as_str().is_some_and(|id| id.starts_with(p)))
            .cloned(),
    };
    found
        .map(|s| (s["id"].as_str().unwrap_or("").to_string(), s))
        .ok_or_else(|| "no matching session; see `remora sessions`".into())
}

fn cmd_tail(want: Option<String>) -> i32 {
    let (id, meta) = match pick_session(want) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("remora: {e}");
            return 1;
        }
    };
    println!(
        "\x1b[1m🐟 remora\x1b[0m  {}  \x1b[2m{} · {}\x1b[0m\n",
        meta["title"].as_str().unwrap_or("(untitled)"),
        meta["cwd"].as_str().unwrap_or("?"),
        id
    );
    // span id → (start printed, end printed, orphan warned)
    let mut seen: HashMap<String, (bool, bool, bool)> = HashMap::new();
    let mut first = true;
    let mut cutoff = i64::MIN;
    loop {
        let v = match ask(
            json!({ "cmd": "trace", "session": id, "limit": if first { 30 } else { 400 } }),
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("remora: {e}");
                return 1;
            }
        };
        let spans = v["spans"].as_array().cloned().unwrap_or_default();
        if first {
            // Later polls ask for more history; never print anything older than the first page.
            cutoff = spans
                .first()
                .and_then(|s| s["start_ms"].as_i64())
                .unwrap_or(i64::MIN);
        }
        first = false;
        for s in spans
            .iter()
            .filter(|s| s["start_ms"].as_i64().unwrap_or(0) >= cutoff)
        {
            let sid = s["id"].as_str().unwrap_or("").to_string();
            let e = seen.entry(sid.clone()).or_insert((false, false, false));
            let ended = s["end_ms"].is_i64();
            if !ended && !e.0 {
                println!(
                    "{}  \x1b[33m▶\x1b[0m {:<11} {}",
                    clock(s["start_ms"].as_i64().unwrap_or(0)),
                    s["name"].as_str().unwrap_or(""),
                    s["label"].as_str().unwrap_or("")
                );
                e.0 = true;
            }
            if ended && !e.1 {
                print_done(s);
                e.0 = true;
                e.1 = true;
                if s["os"]["procs"].as_u64().unwrap_or(0) > 0 {
                    if let Ok(d) = ask(json!({ "cmd": "span", "session": id, "span": sid })) {
                        print_procs(&d);
                    }
                }
            }
            if s["os"]["orphans"].as_u64().unwrap_or(0) > 0 && !e.2 {
                let ports: Vec<String> = s["os"]["ports"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| format!(":{p}"))
                    .collect();
                println!(
                    "              \x1b[33m⚠ {} process(es) from \"{}\" still running after the call returned {}\x1b[0m",
                    s["os"]["orphans"], s["label"].as_str().unwrap_or(""), ports.join(" ")
                );
                e.2 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(700));
    }
}

fn print_done(s: &Value) {
    let start = s["start_ms"].as_i64().unwrap_or(0);
    let dur = s["end_ms"].as_i64().unwrap_or(start) - start;
    let label = s["label"].as_str().unwrap_or("");
    if s["kind"] == "model" {
        println!(
            "{}  \x1b[2m· model {:>6}  {}→{} tok  {}\x1b[0m",
            clock(s["end_ms"].as_i64().unwrap_or(start)),
            fmt_dur(dur),
            fmt_num(s["tokens_in"].as_u64().unwrap_or(0)),
            fmt_num(s["tokens_out"].as_u64().unwrap_or(0)),
            label
        );
        return;
    }
    let os = &s["os"];
    let mut extra = String::new();
    if os["procs"].as_u64().unwrap_or(0) > 0 {
        extra = format!(
            "  \x1b[36mcpu {} · peak {} · {} proc\x1b[0m",
            fmt_dur(os["cpu_ms"].as_i64().unwrap_or(0)),
            fmt_bytes(os["peak_ram"].as_u64().unwrap_or(0)),
            os["procs"]
        );
    }
    if os["files"].as_u64().unwrap_or(0) > 0 {
        extra.push_str(&format!("  \x1b[35m{} files\x1b[0m", os["files"]));
    }
    let (mark, color) = if s["is_error"] == true {
        ("✗", "31")
    } else {
        ("✓", "32")
    };
    let sub = if s["agent"].is_string() { "  ↳ " } else { "" };
    println!(
        "{}  \x1b[{color}m{mark}\x1b[0m {sub}{:<11} {:>6}  {}{}",
        clock(s["end_ms"].as_i64().unwrap_or(start)),
        s["name"].as_str().unwrap_or(""),
        fmt_dur(dur),
        label,
        extra
    );
}

fn print_procs(d: &Value) {
    let procs = d["procs"].as_array().cloned().unwrap_or_default();
    let pids: Vec<u64> = procs.iter().filter_map(|p| p["pid"].as_u64()).collect();
    for p in &procs {
        let depth = {
            let mut depth = 0;
            let mut parent = p["ppid"].as_u64();
            while let Some(pp) = parent {
                if !pids.contains(&pp) || depth > 8 {
                    break;
                }
                depth += 1;
                parent = procs
                    .iter()
                    .find(|x| x["pid"].as_u64() == Some(pp))
                    .and_then(|x| x["ppid"].as_u64());
            }
            depth
        };
        let status = if p["alive"] == true {
            if p["orphan"] == true {
                "\x1b[33mRUNNING (orphan)\x1b[0m".to_string()
            } else {
                "running".to_string()
            }
        } else {
            format!("exit {}", p["exit_code"])
        };
        println!(
            "              \x1b[2m{}└ {:<14} pid {:<6} cpu {:>6}  peak {:>8}  {}\x1b[0m",
            "  ".repeat(depth),
            p["exe"].as_str().unwrap_or(""),
            p["pid"],
            fmt_dur(p["cpu_ms"].as_i64().unwrap_or(0)),
            fmt_bytes(p["peak_ram"].as_u64().unwrap_or(0)),
            status
        );
    }
}

// ---------------- parse (offline) ----------------

fn cmd_parse(path: PathBuf) -> i32 {
    if !path.is_file() {
        eprintln!("remora: no such file: {}", path.display());
        return 1;
    }
    let id = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut s = session::Session::new(id, String::new(), path);
    s.refresh();
    let m = &s.parser.meta;
    println!(
        "🐟 {}  ({})\n",
        m.title.as_deref().unwrap_or("(untitled)"),
        m.cwd.as_deref().unwrap_or("?")
    );
    let spans = s.spans();
    for sp in &spans {
        let v = serde_json::to_value(sp).unwrap();
        let mut v = v;
        v["os"] = json!({});
        if sp.end_ms.is_some() {
            print_done(&v);
        } else {
            println!(
                "{}  \x1b[33m▶\x1b[0m {:<11} {}  (no result yet)",
                clock(sp.start_ms),
                sp.name,
                sp.label
            );
        }
    }
    let tools = spans
        .iter()
        .filter(|x| x.kind == transcript::SpanKind::Tool)
        .count();
    let errs = spans.iter().filter(|x| x.is_error).count();
    println!(
        "\n{} spans · {} tool calls · {} failed",
        spans.len(),
        tools,
        errs
    );
    0
}

// ---------------- formatting ----------------

fn clock(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%H:%M:%S%.3f").to_string())
        .unwrap_or_default()
}

fn ago(ms: i64) -> String {
    let d = (state::now_ms() - ms).max(0) / 1000;
    match d {
        0..=59 => format!("{d}s ago"),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86_399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86_400),
    }
}

pub fn fmt_dur(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn fmt_num(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_idle_exit() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(idle_exit(&args("start --idle-exit 600")), Some(600));
        assert_eq!(idle_exit(&args("start")), None);
        assert_eq!(idle_exit(&args("start --idle-exit")), None);
        assert_eq!(idle_exit(&args("start --idle-exit soon")), None);
        assert_eq!(idle_exit(&args("daemon --idle-exit 0")), None);
        assert_eq!(daemon_args(Some(600)), ["daemon", "--idle-exit", "600"]);
        assert_eq!(daemon_args(None), ["daemon"]);
    }

    #[test]
    fn lists_sessions_not_loaded_without_counts() {
        let now = state::now_ms();
        let loaded = json!({ "id": "9096aaba-67c3-4ee7-8d8f-a29bcfef13af", "live": true,
            "spans": 3112, "errors": 34, "last_ms": now, "title": "System programming" });
        assert_eq!(
            session_line(&loaded),
            "● 9096aaba  3112 spans  34 err  0s ago     System programming"
        );
        let unloaded = json!({ "id": "6538ba32-0000-4000-8000-000000000000", "live": false,
            "spans": null, "errors": null, "loaded": false, "last_ms": now - 3 * 86_400_000,
            "title": null, "cwd": "C:\\work\\app" });
        assert_eq!(
            session_line(&unloaded),
            "  6538ba32  not loaded          3d ago     C:\\work\\app"
        );
        // Any transcript on disk is listed, whatever its file is called.
        let odd = json!({ "id": "ñotes", "spans": null, "last_ms": now, "title": "notes" });
        assert_eq!(
            session_line(&odd),
            "  ñotes     not loaded          0s ago     notes"
        );
    }

    #[test]
    fn formats_units() {
        assert_eq!(fmt_dur(950), "950ms");
        assert_eq!(fmt_dur(24_400), "24.4s");
        assert_eq!(fmt_dur(125_000), "2m05s");
        assert_eq!(fmt_bytes(2_254_857_830), "2.1 GB");
        assert_eq!(fmt_num(18_400), "18.4k");
    }
}
