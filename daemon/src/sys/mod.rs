//! The OS layer: the few process and network facts remora needs, behind one small API with a
//! Windows, a Linux and a macOS implementation. Everything here works for a normal (non-admin)
//! user, on processes that user owns.
//!
//! The platforms differ in one way that matters. Windows keeps an exited process's kernel object
//! alive while remora holds a handle to it, so its final CPU time, memory peak and exit code can
//! still be read. Linux and macOS have no such handle: an exit code reaches only the parent, and a
//! process's numbers vanish once it is reaped. There remora keeps the last sample, and it reports
//! an exit code only when it catches the process as a zombie, before the parent reaps it.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{listening_ports, snapshot, terminate, ProcHandle};
#[cfg(target_os = "macos")]
pub use macos::{listening_ports, snapshot, terminate, ProcHandle};
#[cfg(windows)]
pub use windows::{
    listening_ports, snapshot, take_births, terminate, unwatch_agent, watch_agent, ProcHandle,
};

#[cfg(unix)]
pub use births::{take_births, unwatch_agent, watch_agent};
#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;

/// One row of a process snapshot.
#[derive(Clone, Debug, Default)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    /// The process name: the image name on Windows (`claude.exe`), the short name on Linux and
    /// macOS (`claude`).
    pub exe: String,
    /// The executable's full path where the OS gives it cheaply (Linux, macOS); empty on Windows.
    pub path: String,
}

/// Resource use of one process since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    pub cpu_ms: u64,
    pub working_set: u64,
    pub peak_working_set: u64,
    pub io_read: u64,
    pub io_write: u64,
}

/// Whether a process still runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Exited, with the exit code when the OS still has it (see the module docs).
    Exited(Option<u32>),
}

/// How far apart two readings of one process's start time may be. Windows and macOS report it
/// exactly. Linux counts clock ticks since boot, which remora turns into wall time, so readings
/// from two daemon runs can differ by a little clock drift; a reused PID starts far later.
#[cfg(target_os = "linux")]
const START_SLACK_MS: i64 = 1_000;
#[cfg(not(target_os = "linux"))]
const START_SLACK_MS: i64 = 1;

/// True when two start times belong to the same process: PIDs get reused, start times don't.
pub fn same_start(a: i64, b: i64) -> bool {
    (a - b).abs() <= START_SLACK_MS
}

/// Joins an argument vector into one display string, quoting arguments that contain spaces.
#[cfg(unix)]
fn join_args(args: impl IntoIterator<Item = String>) -> String {
    args.into_iter()
        .map(|a| {
            if a.contains(char::is_whitespace) {
                format!("\"{a}\"")
            } else {
                a
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Linux and macOS give an unprivileged program no event when a process starts (the kernel's
/// process connector, eBPF and Endpoint Security all need root). So one thread walks only the
/// agents' process trees, every 5 ms instead of the whole system every 150 ms, and opens each new
/// process the moment it appears. A process that lives under 5 ms can still slip through.
#[cfg(unix)]
mod births {
    use super::{backend, ProcEntry, ProcHandle};
    use std::collections::{HashMap, HashSet};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    const EVERY: Duration = Duration::from_millis(5);

    struct Scanner {
        agents: Mutex<HashSet<u32>>,
        births: Mutex<Vec<(ProcEntry, ProcHandle)>>,
    }

    fn scanner() -> &'static Scanner {
        static S: OnceLock<Scanner> = OnceLock::new();
        S.get_or_init(|| {
            let _ = std::thread::Builder::new()
                .name("remora-births".into())
                .spawn(scan_loop);
            Scanner {
                agents: Mutex::new(HashSet::new()),
                births: Mutex::new(Vec::new()),
            }
        })
    }

    fn scan_loop() {
        // Processes already seen in the trees, so each is opened once.
        let mut known: HashSet<u32> = HashSet::new();
        loop {
            std::thread::sleep(EVERY);
            let agents: Vec<u32> = scanner().agents.lock().unwrap().iter().copied().collect();
            if agents.is_empty() {
                known.clear();
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let mut seen = HashSet::new();
            let mut fresh = Vec::new();
            let mut stack = agents;
            while let Some(pid) = stack.pop() {
                for child in backend::children(pid) {
                    if !seen.insert(child) {
                        continue;
                    }
                    if !known.contains(&child) {
                        if let (Some(entry), Some(handle)) =
                            (backend::entry(child), ProcHandle::open(child))
                        {
                            fresh.push((entry, handle));
                        }
                    }
                    stack.push(child);
                }
            }
            known = seen; // forget the gone, so a reused PID is opened again
            if !fresh.is_empty() {
                let mut births = scanner().births.lock().unwrap();
                births.extend(fresh);
                if births.len() > 10_000 {
                    births.drain(..5_000); // nobody is taking them
                }
            }
        }
    }

    /// Starts following the agent's process tree closely.
    pub fn watch_agent(pid: u32) -> bool {
        scanner().agents.lock().unwrap().insert(pid);
        true
    }

    pub fn unwatch_agent(pid: u32) {
        scanner().agents.lock().unwrap().remove(&pid);
    }

    /// Processes that appeared in agents' trees since the last call, with handles opened while
    /// they ran, including any that already exited.
    pub fn take_births() -> Vec<(ProcEntry, ProcHandle)> {
        let mut by_pid: HashMap<u32, (ProcEntry, ProcHandle)> = HashMap::new();
        for (e, h) in scanner().births.lock().unwrap().drain(..) {
            by_pid.insert(e.pid, (e, h));
        }
        by_pid.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::process::{Child, Command};
    use std::time::Duration;

    #[test]
    fn sees_itself() {
        let me = std::process::id();
        assert!(snapshot().iter().any(|p| p.pid == me));
        let h = ProcHandle::open(me).expect("open self");
        let (created, _) = h.times().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        assert!(
            created <= now + START_SLACK_MS && now - created < 600_000,
            "created {created}, now {now}"
        );
        assert!(h.command_line().unwrap().len() > 3);
        assert!(h.metrics().peak_working_set > 0);
        assert_eq!(h.status(), Status::Running);
    }

    fn exits_with_7() -> Child {
        #[cfg(windows)]
        let c = Command::new("cmd").args(["/c", "exit 7"]).spawn();
        #[cfg(unix)]
        let c = Command::new("sh").args(["-c", "sleep 0.2; exit 7"]).spawn();
        c.unwrap()
    }

    #[test]
    fn reads_the_exit_code_before_the_parent_reaps() {
        let mut child = exits_with_7();
        let h = ProcHandle::open(child.id()).expect("open child");
        std::thread::sleep(Duration::from_millis(700));
        // Exited but not yet waited for: a zombie on Unix, a signalled handle on Windows.
        let before = h.status();
        child.wait().unwrap();
        if cfg!(target_os = "macos") {
            // macOS reports a zombie's status as well; accept a missing code rather than guess.
            assert!(
                matches!(before, Status::Exited(Some(7) | None)),
                "{before:?}"
            );
        } else {
            assert_eq!(before, Status::Exited(Some(7)));
        }
        assert!(matches!(h.status(), Status::Exited(_)));
    }

    #[test]
    fn refuses_to_kill_a_reused_pid() {
        assert!(terminate(std::process::id(), 0).is_err());
    }

    #[test]
    fn finds_no_ports_for_no_processes() {
        assert!(listening_ports(&HashSet::new()).is_empty());
    }

    #[test]
    fn finds_a_listening_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let me = std::process::id();
        let ports = listening_ports(&HashSet::from([me]));
        assert!(
            ports.get(&me).is_some_and(|p| p.contains(&port)),
            "{ports:?} lacks {port}"
        );
    }
}
