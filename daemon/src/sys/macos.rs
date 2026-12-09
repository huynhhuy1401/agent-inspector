//! macOS: libproc for the process table and the CPU, memory and disk counters, `sysctl` for
//! command lines, and `lsof` for listening ports. As on Linux, a process is recognised by its PID
//! plus its start time, and an exited one keeps its last sampled numbers.

use super::{Metrics, ProcEntry, Status};
use libc::{c_int, c_void};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::mem::{size_of, zeroed};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    let buf = (&mut info as *mut libc::proc_bsdinfo).cast::<c_void>();
    let n = unsafe { libc::proc_pidinfo(pid as c_int, libc::PROC_PIDTBSDINFO, 0, buf, size) };
    (n == size).then_some(info)
}

fn task_info(pid: u32) -> Option<libc::proc_taskinfo> {
    let mut info: libc::proc_taskinfo = unsafe { zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as c_int;
    let buf = (&mut info as *mut libc::proc_taskinfo).cast::<c_void>();
    let n = unsafe { libc::proc_pidinfo(pid as c_int, libc::PROC_PIDTASKINFO, 0, buf, size) };
    (n == size).then_some(info)
}

fn rusage(pid: u32) -> Option<libc::rusage_info_v4> {
    let mut ri: libc::rusage_info_v4 = unsafe { zeroed() };
    let buf = (&mut ri as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>();
    (unsafe { libc::proc_pid_rusage(pid as c_int, libc::RUSAGE_INFO_V4, buf) } == 0).then_some(ri)
}

fn exe_path(pid: u32) -> String {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as c_int, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

fn c_name(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Mach absolute time → nanoseconds. On Apple Silicon one tick is 125/3 ns, not 1 ns.
#[allow(deprecated)] // libc points Mach APIs at the mach2 crate; this one call is all remora needs
fn mach_to_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut tb: libc::mach_timebase_info = unsafe { zeroed() };
        let rc = unsafe { libc::mach_timebase_info(&mut tb) };
        if rc == 0 && tb.denom != 0 {
            (tb.numer as u64, tb.denom as u64)
        } else {
            (1, 1)
        }
    });
    (ticks as u128 * numer as u128 / denom as u128) as u64
}

fn cpu_ms(t: &libc::proc_taskinfo) -> u64 {
    mach_to_ns(t.pti_total_user + t.pti_total_system) / 1_000_000
}

fn start_us(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

/// Every process on the machine right now: pid, parent pid, short name and executable path.
pub fn snapshot() -> Vec<ProcEntry> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let bytes = (pids.len() * size_of::<libc::pid_t>()) as c_int;
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if n <= 0 {
        return Vec::new();
    }
    pids.truncate(n as usize);
    pids.into_iter()
        .filter(|&p| p > 0)
        .filter_map(|p| entry(p as u32))
        .collect()
}

/// One process's snapshot row.
pub(super) fn entry(pid: u32) -> Option<ProcEntry> {
    let info = bsd_info(pid)?;
    let name = c_name(&info.pbi_name);
    let exe = if name.is_empty() {
        c_name(&info.pbi_comm)
    } else {
        name
    };
    Some(ProcEntry {
        pid,
        ppid: info.pbi_ppid,
        exe,
        path: exe_path(pid),
    })
}

/// A process's direct children.
pub(super) fn children(pid: u32) -> Vec<u32> {
    let mut pids = vec![0 as libc::pid_t; 512];
    let bytes = (pids.len() * size_of::<libc::pid_t>()) as c_int;
    let n =
        unsafe { libc::proc_listchildpids(pid as libc::pid_t, pids.as_mut_ptr().cast(), bytes) };
    if n <= 0 {
        return Vec::new();
    }
    pids.truncate((n as usize).min(pids.len()));
    pids.into_iter()
        .filter(|&p| p > 0)
        .map(|p| p as u32)
        .collect()
}

/// A process remembered by PID and start time, with its last good sample.
pub struct ProcHandle {
    pid: u32,
    start_us: u64,
    /// Read when opened: a process caught at birth may be gone before anyone asks.
    cmd: Option<String>,
    last: Cell<Metrics>,
}

impl ProcHandle {
    /// Fails only when the process is already gone.
    pub fn open(pid: u32) -> Option<Self> {
        let info = bsd_info(pid)?;
        let h = Self {
            pid,
            start_us: start_us(&info),
            cmd: proc_args(pid),
            last: Cell::new(Metrics::default()),
        };
        h.metrics();
        Some(h)
    }

    /// The process's BSD info, as long as the PID still names the same process.
    fn info(&self) -> Option<libc::proc_bsdinfo> {
        bsd_info(self.pid).filter(|i| start_us(i) == self.start_us)
    }

    /// Start time (Unix ms) and total CPU time (user + system, ms).
    /// Once the process is gone, the last CPU time seen.
    pub fn times(&self) -> Option<(i64, u64)> {
        let alive = self.info().is_some();
        let cpu = task_info(self.pid)
            .filter(|_| alive)
            .map_or(self.last.get().cpu_ms, |t| cpu_ms(&t));
        Some(((self.start_us / 1000) as i64, cpu))
    }

    /// The latest numbers, or the last ones seen once the process is gone.
    pub fn metrics(&self) -> Metrics {
        let mut m = self.last.get();
        if self.info().is_none() {
            return m;
        }
        if let Some(t) = task_info(self.pid) {
            m.cpu_ms = m.cpu_ms.max(cpu_ms(&t));
            m.working_set = t.pti_resident_size;
        }
        if let Some(r) = rusage(self.pid) {
            m.peak_working_set = m
                .peak_working_set
                .max(r.ri_lifetime_max_phys_footprint)
                .max(m.working_set);
            m.io_read = r.ri_diskio_bytesread;
            m.io_write = r.ri_diskio_byteswritten;
        }
        self.last.set(m);
        m
    }

    pub fn status(&self) -> Status {
        match self.info() {
            // A zombie still carries its exit status until the parent reaps it.
            Some(i) if i.pbi_status == libc::SZOMB => {
                Status::Exited(Some((i.pbi_xstatus >> 8) & 0xff))
            }
            Some(_) => Status::Running,
            None => Status::Exited(None),
        }
    }

    pub fn command_line(&self) -> Option<String> {
        self.cmd.clone().or_else(|| proc_args(self.pid))
    }
}

/// The argument vector from `sysctl(KERN_PROCARGS2)`: argc, the executable path, NUL padding, then
/// argc NUL-terminated arguments (the environment follows).
fn proc_args(pid: u32) -> Option<String> {
    let mut argmax: c_int = 0;
    let mut size = size_of::<c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 || argmax <= 0 {
        return None;
    }
    let mut buf = vec![0u8; argmax as usize];
    let mut size = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let rest = &buf[4..];
    let rest = &rest[rest.iter().position(|&b| b == 0)?..]; // skip the executable path
    let rest = &rest[rest.iter().position(|&b| b != 0)?..]; // and the padding after it
    let args: Vec<String> = rest
        .split(|&b| b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (!args.is_empty()).then(|| super::join_args(args))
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

/// Listening TCP ports of the given processes, from `lsof` (macOS ships it). libproc can report
/// sockets too, but its socket structs are not in the `libc` crate.
pub fn listening_ports(pids: &HashSet<u32>) -> HashMap<u32, Vec<u16>> {
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    if pids.is_empty() {
        return map;
    }
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // -a ANDs the filters; -F pn prints one "p<pid>" line per process and one "n<address>" per socket.
    let out = Command::new("/usr/sbin/lsof")
        .args([
            "-nP",
            "-a",
            "-iTCP",
            "-sTCP:LISTEN",
            "-p",
            &list,
            "-F",
            "pn",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return map };
    let mut pid = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse::<u32>().ok();
        } else if let (Some(addr), Some(pid)) = (line.strip_prefix('n'), pid) {
            if let Some(port) = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
                let e = map.entry(pid).or_default();
                if !e.contains(&port) {
                    e.push(port);
                }
            }
        }
    }
    map
}
