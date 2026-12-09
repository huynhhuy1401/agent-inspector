//! Windows: thin, safe wrappers over the Win32 calls remora needs.
//!
//! Key trick: once a process is seen, remora keeps a handle to it open. Windows keeps the process
//! object alive while a handle exists, so even after the process exits remora can still read its
//! final CPU time, peak memory, I/O counters and exit code: nothing is lost between two samples.

#![allow(clippy::upper_case_acronyms)]

use super::{Metrics, ProcEntry, Status};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessIoCounters, GetProcessTimes, OpenProcess, TerminateProcess,
    WaitForSingleObject, IO_COUNTERS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const SYNCHRONIZE: u32 = 0x0010_0000;
/// `PROCESSINFOCLASS::ProcessCommandLineInformation` (Windows 8.1+).
const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: u32,
        info: *mut c_void,
        len: u32,
        ret_len: *mut u32,
    ) -> i32;
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        table: *mut c_void,
        size: *mut u32,
        order: i32,
        af: u32,
        class: i32,
        reserved: u32,
    ) -> u32;
}

/// Every process on the machine right now (pid, parent pid, image name). ~1 ms for 300 processes.
pub fn snapshot() -> Vec<ProcEntry> {
    let mut out = Vec::with_capacity(512);
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let len = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            out.push(ProcEntry {
                pid: e.th32ProcessID,
                ppid: e.th32ParentProcessID,
                exe: String::from_utf16_lossy(&e.szExeFile[..len]),
                path: String::new(),
            });
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    out
}

/// An owned process handle, plus the command line when it was read at the process's birth (it
/// lives in the process's own memory, so it is gone once the process exits).
pub struct ProcHandle(HANDLE, Option<String>);

// A process handle is a kernel object reference; it can be used from any thread.
unsafe impl Send for ProcHandle {}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

impl ProcHandle {
    /// Opens a handle good for querying and waiting. Fails for protected and other users' processes.
    pub fn open(pid: u32) -> Option<Self> {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if h.is_null() {
            None
        } else {
            Some(Self(h, None))
        }
    }

    /// Creation time (Unix ms) and total CPU time (kernel + user, ms).
    pub fn times(&self) -> Option<(i64, u64)> {
        unsafe {
            let (mut c, mut e, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) =
                (zeroed(), zeroed(), zeroed(), zeroed());
            if GetProcessTimes(self.0, &mut c, &mut e, &mut k, &mut u) == 0 {
                return None;
            }
            Some((filetime_to_unix_ms(ft64(c)), (ft64(k) + ft64(u)) / 10_000))
        }
    }

    pub fn metrics(&self) -> Metrics {
        let mut m = Metrics::default();
        if let Some((_, cpu)) = self.times() {
            m.cpu_ms = cpu;
        }
        unsafe {
            let mut pmc: PROCESS_MEMORY_COUNTERS = zeroed();
            pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(self.0, &mut pmc, pmc.cb) != 0 {
                m.working_set = pmc.WorkingSetSize as u64;
                m.peak_working_set = pmc.PeakWorkingSetSize as u64;
            }
            let mut io: IO_COUNTERS = zeroed();
            if GetProcessIoCounters(self.0, &mut io) != 0 {
                m.io_read = io.ReadTransferCount;
                m.io_write = io.WriteTransferCount;
            }
        }
        m
    }

    /// Running, or exited with its exit code (the handle keeps the code readable).
    pub fn status(&self) -> Status {
        unsafe {
            if WaitForSingleObject(self.0, 0) != WAIT_OBJECT_0 {
                return Status::Running;
            }
            let mut code = 0u32;
            // A signalled handle means the process has exited, even if its code is 259 (STILL_ACTIVE).
            Status::Exited((GetExitCodeProcess(self.0, &mut code) != 0).then_some(code))
        }
    }

    /// The full command line, read from the target's PEB by the kernel (no debug rights needed).
    pub fn command_line(&self) -> Option<String> {
        if self.1.is_some() {
            return self.1.clone();
        }
        unsafe {
            let mut len = 0u32;
            let st = NtQueryInformationProcess(
                self.0,
                PROCESS_COMMAND_LINE_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut len,
            );
            if st != STATUS_INFO_LENGTH_MISMATCH || len == 0 {
                return None;
            }
            // u64 buffer keeps the UNICODE_STRING header aligned.
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let st = NtQueryInformationProcess(
                self.0,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr().cast(),
                len,
                &mut len,
            );
            if st < 0 {
                return None;
            }
            // UNICODE_STRING { Length: u16, MaximumLength: u16, Buffer: *const u16 }
            #[repr(C)]
            struct UnicodeString {
                length: u16,
                _max: u16,
                buffer: *const u16,
            }
            let us = &*(buf.as_ptr() as *const UnicodeString);
            if us.buffer.is_null() {
                return None;
            }
            let chars = std::slice::from_raw_parts(us.buffer, us.length as usize / 2);
            Some(String::from_utf16_lossy(chars))
        }
    }
}

/// Kills one process, but only if it is still the same process (same creation time) we tracked:
/// PIDs get reused, and we must never kill a stranger.
pub fn terminate(pid: u32, expected_create_ms: i64) -> Result<(), String> {
    unsafe {
        let h = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if h.is_null() {
            return Err(format!(
                "cannot open pid {pid} (already gone or access denied)"
            ));
        }
        let guard = ProcHandle(h, None);
        match guard.times() {
            Some((created, _)) if super::same_start(created, expected_create_ms) => {}
            _ => {
                return Err(format!(
                    "pid {pid} is now a different process; not killing it"
                ))
            }
        }
        if TerminateProcess(guard.0, 1) == 0 {
            return Err(format!("TerminateProcess failed for pid {pid}"));
        }
    }
    Ok(())
}

/// Listening TCP ports (IPv4 and IPv6) of the given processes.
pub fn listening_ports(pids: &HashSet<u32>) -> HashMap<u32, Vec<u16>> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: i32 = 3;
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    if pids.is_empty() {
        return map;
    }
    for (af, row_size, port_off, pid_off) in
        [(AF_INET, 24usize, 8usize, 20usize), (AF_INET6, 56, 20, 52)]
    {
        let mut size = 0u32;
        unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
        }
        if size == 0 {
            continue;
        }
        let mut buf = vec![0u8; size as usize + 1024];
        size = buf.len() as u32;
        let rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc != 0 {
            continue;
        }
        let rd = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        let n = rd(0) as usize;
        for i in 0..n {
            let base = 4 + i * row_size;
            if base + row_size > buf.len() {
                break;
            }
            let pid = rd(base + pid_off);
            if !pids.contains(&pid) {
                continue;
            }
            // The port sits in the low 16 bits in network byte order.
            let raw = rd(base + port_off);
            let port = (((raw & 0xFF) << 8) | ((raw >> 8) & 0xFF)) as u16;
            let e = map.entry(pid).or_default();
            if !e.contains(&port) {
                e.push(port);
            }
        }
    }
    map
}

fn ft64(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// FILETIME counts 100 ns ticks since 1601-01-01.
fn filetime_to_unix_ms(t: u64) -> i64 {
    (t as i64 - 116_444_736_000_000_000) / 10_000
}

// ---------------- job objects: every descendant of an agent, the moment it starts ----------------
//
// Polling can miss a process that starts and exits between two samples. So each agent is put in a
// job object of remora's own, tied to an I/O completion port: Windows then posts a message the
// moment any process joins the job, and children join their parent's job. A thread opens each new
// process at once; the handle keeps it readable after it exits. No admin rights are needed for
// processes the user owns, and since Windows 8 a process can be in several (nested) jobs.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectAssociateCompletionPortInformation,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK,
};
use windows_sys::Win32::System::Threading::{
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_SET_QUOTA,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
};

const JOB_OBJECT_MSG_NEW_PROCESS: u32 = 6;
const INFINITE: u32 = 0xFFFF_FFFF;
/// How long a born process's handle is kept: long enough for the sampler to open its own.
const KEEP_BIRTHS: Duration = Duration::from_secs(10);

struct Birth {
    entry: ProcEntry,
    handle: ProcHandle,
    at: Instant,
}

struct Watcher {
    port: usize,
    births: Mutex<Vec<Birth>>,
    /// agent pid → its job handle
    jobs: Mutex<HashMap<u32, usize>>,
}

fn watcher() -> Option<&'static Watcher> {
    static W: OnceLock<Option<Watcher>> = OnceLock::new();
    W.get_or_init(|| {
        let port =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
        if port.is_null() {
            return None;
        }
        let port = port as usize;
        std::thread::Builder::new()
            .name("remora-jobs".into())
            .spawn(move || births_loop(port))
            .ok()?;
        Some(Watcher {
            port,
            births: Mutex::new(Vec::new()),
            jobs: Mutex::new(HashMap::new()),
        })
    })
    .as_ref()
}

fn births_loop(port: usize) {
    loop {
        let (mut msg, mut key, mut ov): (u32, usize, *mut OVERLAPPED) =
            (0, 0, std::ptr::null_mut());
        let ok = unsafe {
            GetQueuedCompletionStatus(port as HANDLE, &mut msg, &mut key, &mut ov, INFINITE)
        };
        if ok == 0 || msg != JOB_OBJECT_MSG_NEW_PROCESS {
            continue;
        }
        // For job messages the "overlapped" pointer carries the process id.
        let pid = ov as usize as u32;
        let Some(mut handle) = ProcHandle::open(pid) else {
            continue;
        };
        handle.1 = handle.command_line();
        let entry = ProcEntry {
            pid,
            ppid: parent_pid(&handle).unwrap_or(0),
            exe: image_name(&handle),
            path: String::new(),
        };
        if let Some(w) = watcher() {
            let mut births = w.births.lock().unwrap();
            births.retain(|b| b.at.elapsed() < KEEP_BIRTHS);
            births.push(Birth {
                entry,
                handle,
                at: Instant::now(),
            });
        }
    }
}

/// The parent's pid, from the kernel's basic process information.
fn parent_pid(h: &ProcHandle) -> Option<u32> {
    #[repr(C)]
    struct BasicInfo {
        exit_status: i32,
        peb: *mut c_void,
        affinity: usize,
        base_priority: i32,
        pid: usize,
        parent: usize,
    }
    let mut info: BasicInfo = unsafe { zeroed() };
    let mut len = 0u32;
    let size = size_of::<BasicInfo>() as u32;
    let st = unsafe {
        NtQueryInformationProcess(h.0, 0, (&mut info as *mut BasicInfo).cast(), size, &mut len)
    };
    (st >= 0).then_some(info.parent as u32)
}

/// The image's file name, like a Toolhelp snapshot gives it (`cmd.exe`).
fn image_name(h: &ProcHandle) -> String {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) }
        == 0
    {
        return String::new();
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().unwrap_or(&path).to_string()
}

/// Starts reporting every process the agent starts from now on. Safe to call again for one pid.
pub fn watch_agent(pid: u32) -> bool {
    let Some(w) = watcher() else { return false };
    let mut jobs = w.jobs.lock().unwrap();
    if jobs.contains_key(&pid) {
        return true;
    }
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return false;
        }
        // Breakaway stays allowed, so no program the agent runs can fail because of this job.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let port = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: pid as usize as *mut c_void,
            CompletionPort: w.port as HANDLE,
        };
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
            && SetInformationJobObject(
                job,
                JobObjectAssociateCompletionPortInformation,
                (&port as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
            ) != 0
            && !process.is_null()
            && AssignProcessToJobObject(job, process) != 0;
        if !process.is_null() {
            CloseHandle(process);
        }
        if !ok {
            CloseHandle(job);
            return false;
        }
        jobs.insert(pid, job as usize);
    }
    true
}

/// Lets go of an agent's job once the agent is gone. The job never kills anything.
pub fn unwatch_agent(pid: u32) {
    if let Some(w) = watcher() {
        if let Some(job) = w.jobs.lock().unwrap().remove(&pid) {
            unsafe { CloseHandle(job as HANDLE) };
        }
    }
}

/// Processes born in agents' jobs since the last call, with handles opened at birth, including
/// any that already exited.
pub fn take_births() -> Vec<(ProcEntry, ProcHandle)> {
    let Some(w) = watcher() else {
        return Vec::new();
    };
    let mut births = w.births.lock().unwrap();
    births.retain(|b| b.at.elapsed() < KEEP_BIRTHS);
    births.drain(..).map(|b| (b.entry, b.handle)).collect()
}
