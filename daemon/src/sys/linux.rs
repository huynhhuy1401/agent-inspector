//! Linux: everything comes from `/proc`. There are no handles to other processes, so a process is
//! recognised by its PID plus its start time, and an exited one keeps its last sampled numbers.

use super::{Metrics, ProcEntry, Status};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::OnceLock;

/// The fields of `/proc/<pid>/stat` that remora uses.
struct Stat {
    ppid: u32,
    comm: String,
    state: u8,
    cpu_ticks: u64,
    start_ticks: u64,
    /// Field 52, the wait status: filled in once the process has exited (a zombie).
    exit_code: Option<u32>,
}

fn read_stat(pid: u32) -> Option<Stat> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // "pid (comm) state ppid …": comm may hold spaces and parentheses, so cut at the last ')'.
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let comm = raw.get(open + 1..close)?.to_string();
    let f: Vec<&str> = raw.get(close + 1..)?.split_whitespace().collect();
    // f[0] is field 3 (the state), so field n is f[n - 3].
    let num = |n: usize| f.get(n - 3).and_then(|s| s.parse::<u64>().ok());
    Some(Stat {
        ppid: num(4)? as u32,
        comm,
        state: f.first()?.bytes().next()?,
        cpu_ticks: num(14)? + num(15)?,
        start_ticks: num(22)?,
        exit_code: num(52).map(|w| ((w >> 8) & 0xff) as u32),
    })
}

fn clock_ticks() -> u64 {
    static TICKS: OnceLock<u64> = OnceLock::new();
    *TICKS.get_or_init(|| match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        t if t > 0 => t as u64,
        _ => 100,
    })
}

fn ticks_to_ms(ticks: u64) -> u64 {
    ticks * 1000 / clock_ticks()
}

/// Wall-clock time of boot, in Unix ms: start times are clock ticks since boot.
fn boot_ms() -> i64 {
    static BOOT: OnceLock<i64> = OnceLock::new();
    *BOOT.get_or_init(|| {
        let ms = |clock: libc::clockid_t| {
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            unsafe { libc::clock_gettime(clock, &mut ts) };
            ts.tv_sec as i64 * 1000 + ts.tv_nsec as i64 / 1_000_000
        };
        ms(libc::CLOCK_REALTIME) - ms(libc::CLOCK_BOOTTIME)
    })
}

/// Every process on the machine right now: pid, parent pid, short name and executable path.
pub fn snapshot() -> Vec<ProcEntry> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()))
        .filter_map(entry)
        .collect()
}

/// One process's snapshot row.
pub(super) fn entry(pid: u32) -> Option<ProcEntry> {
    let st = read_stat(pid)?;
    let path = fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned());
    Some(ProcEntry {
        pid,
        ppid: st.ppid,
        exe: st.comm,
        path: path.unwrap_or_default(),
    })
}

/// A process's direct children, from each of its threads' `children` file.
pub(super) fn children(pid: u32) -> Vec<u32> {
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for t in tasks.flatten() {
        if let Ok(list) = fs::read_to_string(t.path().join("children")) {
            out.extend(
                list.split_whitespace()
                    .filter_map(|c| c.parse::<u32>().ok()),
            );
        }
    }
    out
}

/// A process remembered by PID and start time, with its last good sample.
pub struct ProcHandle {
    pid: u32,
    start_ticks: u64,
    /// Read when opened: a process caught at birth may be gone before anyone asks.
    cmd: Option<String>,
    last: Cell<Metrics>,
}

impl ProcHandle {
    /// Fails only when the process is already gone.
    pub fn open(pid: u32) -> Option<Self> {
        let st = read_stat(pid)?;
        let h = Self {
            pid,
            start_ticks: st.start_ticks,
            cmd: read_cmdline(pid),
            last: Cell::new(Metrics::default()),
        };
        h.metrics();
        Some(h)
    }

    /// `/proc/<pid>/stat`, as long as the PID still names the same process.
    fn stat(&self) -> Option<Stat> {
        read_stat(self.pid).filter(|s| s.start_ticks == self.start_ticks)
    }

    /// Start time (Unix ms) and total CPU time (user + system, ms).
    /// Once the process is gone, the last CPU time seen.
    pub fn times(&self) -> Option<(i64, u64)> {
        let cpu = self
            .stat()
            .map_or(self.last.get().cpu_ms, |st| ticks_to_ms(st.cpu_ticks));
        Some((boot_ms() + ticks_to_ms(self.start_ticks) as i64, cpu))
    }

    /// The latest numbers, or the last ones seen once the process is gone.
    pub fn metrics(&self) -> Metrics {
        let mut m = self.last.get();
        let Some(st) = self.stat() else { return m };
        m.cpu_ms = m.cpu_ms.max(ticks_to_ms(st.cpu_ticks));
        if let Ok(status) = fs::read_to_string(format!("/proc/{}/status", self.pid)) {
            for line in status.lines() {
                if let Some(v) = kib(line, "VmRSS:") {
                    m.working_set = v;
                }
                if let Some(v) = kib(line, "VmHWM:") {
                    m.peak_working_set = m.peak_working_set.max(v);
                }
            }
        }
        // rchar/wchar count every read and write, like Windows' I/O transfer counters.
        if let Ok(io) = fs::read_to_string(format!("/proc/{}/io", self.pid)) {
            for line in io.lines() {
                if let Some(v) = line
                    .strip_prefix("rchar:")
                    .and_then(|v| v.trim().parse().ok())
                {
                    m.io_read = v;
                }
                if let Some(v) = line
                    .strip_prefix("wchar:")
                    .and_then(|v| v.trim().parse().ok())
                {
                    m.io_write = v;
                }
            }
        }
        self.last.set(m);
        m
    }

    pub fn status(&self) -> Status {
        match self.stat() {
            Some(st) if st.state == b'Z' || st.state == b'X' => Status::Exited(st.exit_code),
            Some(_) => Status::Running,
            None => Status::Exited(None),
        }
    }

    pub fn command_line(&self) -> Option<String> {
        self.cmd.clone().or_else(|| read_cmdline(self.pid))
    }
}

fn read_cmdline(pid: u32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    // Kernel threads and zombies have no command line.
    (!args.is_empty()).then(|| super::join_args(args))
}

/// `VmRSS:    1234 kB` → bytes.
fn kib(line: &str, key: &str) -> Option<u64> {
    let v = line.strip_prefix(key)?.trim().strip_suffix("kB")?.trim();
    v.parse::<u64>().ok().map(|k| k * 1024)
}

/// Kills one process, but only if it is still the same process (same start time) we tracked:
/// PIDs get reused, and we must never kill a stranger.
pub fn terminate(pid: u32, expected_create_ms: i64) -> Result<(), String> {
    let h = ProcHandle::open(pid).ok_or_else(|| format!("pid {pid} is already gone"))?;
    match h.times() {
        Some((created, _)) if super::same_start(created, expected_create_ms) => {}
        _ => {
            return Err(format!(
                "pid {pid} is now a different process; not killing it"
            ))
        }
    }
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } != 0 {
        return Err(format!(
            "cannot kill pid {pid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Listening TCP ports (IPv4 and IPv6) of the given processes: the listening sockets come from
/// `/proc/net/tcp{,6}`, and each process's open file descriptors say which sockets are its own.
pub fn listening_ports(pids: &HashSet<u32>) -> HashMap<u32, Vec<u16>> {
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    if pids.is_empty() {
        return map;
    }
    let mut port_by_inode: HashMap<u64, u16> = HashMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            // sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode …
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 || f[3] != "0A" {
                continue; // 0A is TCP_LISTEN
            }
            let port = f[1]
                .rsplit(':')
                .next()
                .and_then(|p| u16::from_str_radix(p, 16).ok());
            if let (Some(port), Ok(inode)) = (port, f[9].parse::<u64>()) {
                port_by_inode.insert(inode, port);
            }
        }
    }
    if port_by_inode.is_empty() {
        return map;
    }
    for &pid in pids {
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            let inode = target
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|s| s.parse().ok());
            if let Some(&port) = inode.and_then(|i: u64| port_by_inode.get(&i)) {
                let e = map.entry(pid).or_default();
                if !e.contains(&port) {
                    e.push(port);
                }
            }
        }
    }
    map
}
