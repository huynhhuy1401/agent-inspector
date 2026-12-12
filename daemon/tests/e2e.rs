//! End to end, on the real OS: a private remora daemon, a fake agent that makes one tool call (it
//! starts a child process) and writes its transcript, and a check that the daemon pinned the child
//! process on that tool call. Run alone with `cargo test --test e2e`.
//!
//! The fake agent is this test binary itself, copied as `claude` (`claude.exe` on Windows) and run
//! with `--fake-agent`, so the daemon takes it for Claude Code.

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "0e2e0e2e-0000-4000-8000-000000000001";
const TOOL: &str = "toolu_e2e";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--fake-agent") {
        fake_agent();
        return;
    }
    if args.iter().any(|a| a == "--list") {
        println!("e2e: test");
        return;
    }
    // `cargo test some_name` passes the filter to every test binary: run only when it fits.
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if !filters.is_empty() && !filters.iter().any(|f| "e2e".contains(f.as_str())) {
        return;
    }
    run();
    idle_exit();
    println!("test e2e ... ok");
}

/// A daemon started with `--idle-exit`, the way the Orca plugin starts it, quits by itself once no
/// agent runs and nobody asks anything. Where a real coding agent runs (a developer's machine),
/// the daemon rightly keeps going, so the check is skipped there; CI runners have no agent.
fn idle_exit() {
    let tmp = std::env::temp_dir().join(format!("remora-e2e-idle-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    fs::create_dir_all(&home).unwrap();
    let endpoint = if cfg!(windows) {
        format!(r"\\.\pipe\remora-e2e-idle-{}", std::process::id())
    } else {
        tmp.join("d.sock").to_string_lossy().into_owned()
    };
    let child = Command::new(env!("CARGO_BIN_EXE_remora"))
        .args(["daemon", "--idle-exit", "2"])
        .env("REMORA_PIPE", &endpoint)
        .env("REMORA_DATA_DIR", tmp.join("data"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the daemon");
    let mut daemon = Guard {
        child,
        endpoint: Some(endpoint.clone()),
    };
    let status = wait_for("the idle daemon", Duration::from_secs(15), || {
        rpc(&endpoint, json!({ "cmd": "status" }))
    });
    assert_eq!(status["idle_exit_secs"], 2, "{status}");
    assert!(
        status["exe"].as_str().is_some_and(|exe| !exe.is_empty()),
        "no exe in {status}"
    );
    // That status request restarted the 2 s count; nothing asks anything from here on.
    let asked = Instant::now();
    loop {
        if let Some(code) = daemon.child.try_wait().unwrap() {
            assert!(code.success(), "the idle daemon failed: {code}");
            println!(
                "e2e: the idle daemon quit {:?} after the last request",
                asked.elapsed()
            );
            break;
        }
        if asked.elapsed() > Duration::from_secs(8) {
            let st = rpc(&endpoint, json!({ "cmd": "status" })).expect("status");
            let agents = st["agents"].as_array().map_or(0, Vec::len);
            assert!(
                agents > 0,
                "an idle daemon with no agent kept running: {st}"
            );
            println!("e2e: idle exit not checked: {agents} coding agent(s) run on this machine");
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(daemon);
    let _ = fs::remove_dir_all(&tmp);
}

fn run() {
    let tmp = std::env::temp_dir().join(format!("remora-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let project = home.join(".claude").join("projects").join("e2e");
    let work = tmp.join("work");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&work).unwrap();
    let transcript = project.join(format!("{SESSION}.jsonl"));
    let endpoint = if cfg!(windows) {
        format!(r"\\.\pipe\remora-e2e-{}", std::process::id())
    } else {
        tmp.join("d.sock").to_string_lossy().into_owned()
    };

    // A prompt, then a Bash call that has not returned yet.
    let t0 = now_ms();
    append(&transcript, prompt(t0 - 1000, &work));
    append(&transcript, tool_use(t0));

    let daemon = Command::new(env!("CARGO_BIN_EXE_remora"))
        .arg("daemon")
        .env("REMORA_PIPE", &endpoint)
        .env("REMORA_DATA_DIR", tmp.join("data"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdout(Stdio::null())
        .spawn()
        .expect("start the daemon");
    let daemon = Guard {
        child: daemon,
        endpoint: Some(endpoint.clone()),
    };
    wait_for("the daemon", Duration::from_secs(15), || {
        rpc(&endpoint, json!({ "cmd": "ping" }))
    });

    let agent_exe = tmp.join("bin").join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    fs::create_dir_all(agent_exe.parent().unwrap()).unwrap();
    fs::copy(std::env::current_exe().unwrap(), &agent_exe).unwrap();
    let go = tmp.join("go");
    let agent = Command::new(&agent_exe)
        .args(["--fake-agent", &format!("--resume={SESSION}")])
        .env("REMORA_E2E_TRANSCRIPT", &transcript)
        .env("REMORA_E2E_GO", &go)
        .spawn()
        .expect("start the fake agent");
    let agent_pid = agent.id();
    let mut agent = Guard {
        child: agent,
        endpoint: None,
    };

    // The daemon follows an agent's children closely (and so catches a short-lived one) only once
    // it has taken the process for an agent. A fixed wait for that was too short on a busy CI
    // runner, so the fake agent starts its tool call when the daemon lists it.
    wait_for(
        "the daemon to see the fake agent",
        Duration::from_secs(30),
        || {
            let status = rpc(&endpoint, json!({ "cmd": "status" }))?;
            let agents = status["agents"].as_array()?;
            agents.iter().any(|a| a["pid"] == agent_pid).then_some(())
        },
    );
    // Linux and macOS: the 5 ms tree scan picks up a new agent within about 100 ms.
    std::thread::sleep(Duration::from_millis(300));
    fs::write(&go, "go").unwrap();

    // The daemon has to recognise the agent, see its child process, pin it on the open tool call,
    // and notice that it exited.
    let detail = wait_for("the tool call's processes", Duration::from_secs(30), || {
        let d = rpc(
            &endpoint,
            json!({ "cmd": "span", "session": SESSION, "span": TOOL }),
        )?;
        let procs = d["procs"].as_array()?;
        (!procs.is_empty() && procs.iter().all(|p| p["alive"] == false)).then_some(d)
    });
    assert!(
        agent.child.wait().unwrap().success(),
        "the fake agent failed"
    );
    let procs = detail["procs"].as_array().unwrap();
    for p in procs {
        assert!(
            p["create_ms"].as_i64().unwrap() >= t0 - 2000,
            "start time off: {p}"
        );
        assert!(!p["exe"].as_str().unwrap_or("").is_empty(), "no name: {p}");
    }
    // The short-lived process is caught too: by the agent's job object on Windows (with its exit
    // code), by the 5 ms tree scan on Linux and macOS.
    let quick = procs
        .iter()
        .find(|p| p["cmdline"].as_str().unwrap_or("").contains("exit 3"));
    assert!(
        quick.is_some(),
        "the short-lived process was missed: {detail}"
    );
    if cfg!(windows) {
        assert_eq!(quick.unwrap()["exit_code"], 3, "{detail}");
    }

    // The tool result lands in the trace, with the OS numbers on the span.
    let span = wait_for("the tool result", Duration::from_secs(15), || {
        let t = rpc(
            &endpoint,
            json!({ "cmd": "trace", "session": SESSION, "limit": 100 }),
        )?;
        let span = t["spans"]
            .as_array()?
            .iter()
            .find(|s| s["id"] == TOOL)?
            .clone();
        span["end_ms"].is_i64().then_some(span)
    });
    assert!(
        span["os"]["procs"].as_u64().unwrap() >= 1,
        "no processes on the span: {span}"
    );

    let names: Vec<&str> = procs
        .iter()
        .map(|p| p["exe"].as_str().unwrap_or("?"))
        .collect();
    println!("e2e: the tool call's processes: {}", names.join(", "));
    drop(agent);
    drop(daemon);
    let _ = fs::remove_dir_all(&tmp);
}

/// The fake Claude Code: waits to be noticed, runs one tool call, and records its result.
fn fake_agent() {
    let transcript =
        PathBuf::from(std::env::var_os("REMORA_E2E_TRANSCRIPT").expect("transcript path"));
    // The test says go once the daemon has taken this process for an agent.
    let go = PathBuf::from(std::env::var_os("REMORA_E2E_GO").expect("go file path"));
    let waiting = Instant::now();
    while !go.exists() {
        assert!(
            waiting.elapsed() < Duration::from_secs(60),
            "the test never said go"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // A process too short for polling to see: it exits in a few milliseconds.
    let quick = if cfg!(windows) {
        Command::new("cmd").args(["/c", "exit 3"]).status()
    } else {
        Command::new("sh")
            .args(["-c", "sleep 0.03; exit 3"])
            .status()
    };
    quick.expect("run the short-lived process");
    let mut child = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/c", "ping -n 3 127.0.0.1 >nul"]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 1.5"]);
        c
    };
    child.status().expect("run the tool's child process");
    append(&transcript, tool_result(now_ms()));
    // Stay alive a moment, like an agent between calls.
    std::thread::sleep(Duration::from_millis(1500));
}

/// Kills a child process when the test ends, passing or not.
struct Guard {
    child: Child,
    /// A daemon's endpoint: ask it to shut down first.
    endpoint: Option<String>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(endpoint) = &self.endpoint {
            let _ = rpc(endpoint, json!({ "cmd": "shutdown" }));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One request to the private daemon, through `remora rpc`.
fn rpc(endpoint: &str, req: Value) -> Option<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_remora"))
        .args(["rpc", &req.to_string()])
        .env("REMORA_PIPE", endpoint)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn wait_for<T>(what: &str, limit: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = check() {
            return v;
        }
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn stamp(ms: i64) -> String {
    let t = chrono::DateTime::from_timestamp_millis(ms).unwrap();
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn append(path: &Path, line: Value) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn prompt(ms: i64, cwd: &Path) -> Value {
    json!({ "type": "user", "timestamp": stamp(ms), "cwd": cwd, "sessionId": SESSION,
            "message": { "role": "user", "content": [{ "type": "text", "text": "run the tests" }] } })
}

fn tool_use(ms: i64) -> Value {
    json!({ "type": "assistant", "timestamp": stamp(ms), "sessionId": SESSION,
            "message": { "id": "msg_e2e", "model": "claude-test", "role": "assistant",
                         "content": [{ "type": "tool_use", "id": TOOL, "name": "Bash",
                                       "input": { "command": "sleep 1.5" } }],
                         "usage": { "input_tokens": 10, "output_tokens": 5 } } })
}

fn tool_result(ms: i64) -> Value {
    json!({ "type": "user", "timestamp": stamp(ms), "sessionId": SESSION,
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": TOOL,
                                                      "content": "done" }] } })
}
