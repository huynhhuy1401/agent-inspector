//! Thin, safe wrappers over the Win32 calls Remora needs. Everything here works for a normal
//! (non-admin) user on processes that user owns.
//!
//! Key trick: once a process is seen, Remora keeps a handle to it open. Windows keeps the process
//! object alive while a handle exists, so even after the process exits we can still read its final
//! CPU time, peak memory, I/O counters and exit code: nothing is lost between two samples.

#![allow(clippy::upper_case_acronyms)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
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
const STILL_ACTIVE: u32 = 259;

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

/// One row of a Toolhelp process snapshot.
#[derive(Clone, Debug)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub exe: String,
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
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push(ProcEntry {
                pid: e.th32ProcessID,
                ppid: e.th32ParentProcessID,
                exe: String::from_utf16_lossy(&e.szExeFile[..len]),
            });
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    out
}

/// An owned process handle, closed on drop.
pub struct ProcHandle(HANDLE);

// A process handle is a kernel object reference; it can be used from any thread.
unsafe impl Send for ProcHandle {}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Metrics {
    pub cpu_ms: u64,
    pub working_set: u64,
    pub peak_working_set: u64,
    pub io_read: u64,
    pub io_write: u64,
}

impl ProcHandle {
    /// Opens a handle good for querying and waiting. Fails for protected and other users' processes.
    pub fn open(pid: u32) -> Option<Self> {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if h.is_null() {
            None
        } else {
            Some(Self(h))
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

    /// `Some(exit code)` once the process has exited.
    pub fn exit_code(&self) -> Option<u32> {
        unsafe {
            if WaitForSingleObject(self.0, 0) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0u32;
            if GetExitCodeProcess(self.0, &mut code) == 0 || code == STILL_ACTIVE {
                // STILL_ACTIVE after a signalled wait means the process really did exit with 259.
                return Some(code);
            }
            Some(code)
        }
    }

    /// The full command line, read from the target's PEB by the kernel (no debug rights needed).
    pub fn command_line(&self) -> Option<String> {
        unsafe {
            let mut len = 0u32;
            let st = NtQueryInformationProcess(self.0, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut len);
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
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(format!("cannot open pid {pid} (already gone or access denied)"));
        }
        let guard = ProcHandle(h);
        match guard.times() {
            Some((created, _)) if (created - expected_create_ms).abs() <= 1 => {}
            _ => return Err(format!("pid {pid} is now a different process; not killing it")),
        }
        if TerminateProcess(guard.0, 1) == 0 {
            return Err(format!("TerminateProcess failed for pid {pid}"));
        }
    }
    Ok(())
}

/// Listening TCP ports (IPv4 and IPv6) per owning PID.
pub fn listening_ports() -> HashMap<u32, Vec<u16>> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: i32 = 3;
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    for (af, row_size, port_off, pid_off) in [(AF_INET, 24usize, 8usize, 20usize), (AF_INET6, 56, 20, 52)] {
        let mut size = 0u32;
        unsafe {
            GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, af, TCP_TABLE_OWNER_PID_LISTENER, 0);
        }
        if size == 0 {
            continue;
        }
        let mut buf = vec![0u8; size as usize + 1024];
        size = buf.len() as u32;
        let rc = unsafe {
            GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, af, TCP_TABLE_OWNER_PID_LISTENER, 0)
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
            // The port sits in the low 16 bits in network byte order.
            let raw = rd(base + port_off);
            let port = (((raw & 0xFF) << 8) | ((raw >> 8) & 0xFF)) as u16;
            let pid = rd(base + pid_off);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_itself() {
        let me = std::process::id();
        assert!(snapshot().iter().any(|p| p.pid == me));
        let h = ProcHandle::open(me).expect("open self");
        let (created, _) = h.times().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        assert!(created <= now && now - created < 600_000);
        assert!(h.command_line().unwrap().len() > 3);
        assert!(h.metrics().peak_working_set > 0);
        assert_eq!(h.exit_code(), None);
    }

    #[test]
    fn reads_final_stats_after_exit() {
        let mut child = std::process::Command::new("cmd").args(["/c", "exit 7"]).spawn().unwrap();
        let h = ProcHandle::open(child.id()).unwrap();
        child.wait().unwrap();
        assert_eq!(h.exit_code(), Some(7));
        assert!(h.times().is_some());
    }

    #[test]
    fn refuses_to_kill_a_reused_pid() {
        let me = std::process::id();
        assert!(terminate(me, 0).is_err());
    }
}
