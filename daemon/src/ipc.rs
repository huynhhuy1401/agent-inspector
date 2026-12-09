//! Local IPC over a Windows named pipe, `\\.\pipe\remora`: one JSON request per line, one JSON
//! answer per line. Remote clients are rejected, and only one daemon can own the pipe name.

use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

pub const PIPE_NAME: &str = r"\\.\pipe\remora";
const MAX_REQUEST: usize = 1 << 20;
const ERROR_PIPE_BUSY: i32 = 231;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_instance(first: bool) -> io::Result<HANDLE> {
    let name = wide(PIPE_NAME);
    let open_mode = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            std::ptr::null(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(h)
    }
}

/// Claims the pipe name. Fails when another daemon already owns it.
pub struct Listener {
    first: Option<HANDLE>,
}

unsafe impl Send for Listener {}

impl Listener {
    pub fn bind() -> io::Result<Self> {
        Ok(Self { first: Some(create_instance(true)?) })
    }

    /// Accepts clients forever, one thread each. `handler` answers a request; an answer with
    /// `"_exit": true` stops the daemon after it is sent.
    pub fn serve<F>(mut self, handler: F) -> !
    where
        F: Fn(Value) -> Value + Send + Sync + 'static,
    {
        let handler = std::sync::Arc::new(handler);
        loop {
            let h = match self.first.take() {
                Some(h) => h,
                None => match create_instance(false) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("remora: CreateNamedPipe failed: {e}");
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                },
            };
            let connected =
                unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
            if !connected {
                unsafe { CloseHandle(h) };
                continue;
            }
            // The File owns the handle from here on and closes it when the client is done.
            let file = unsafe { File::from_raw_handle(h as RawHandle) };
            let handler = handler.clone();
            std::thread::spawn(move || {
                if let Err(e) = handle_client(file, &*handler) {
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        eprintln!("remora: client error: {e}");
                    }
                }
            });
        }
    }
}

fn handle_client(file: File, handler: &(dyn Fn(Value) -> Value + Send + Sync)) -> io::Result<()> {
    let mut writer = file.try_clone()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.len() > MAX_REQUEST {
            writeln!(writer, "{}", json!({ "ok": false, "error": "request too large" }))?;
            return Ok(());
        }
        let answer = match serde_json::from_str::<Value>(line.trim()) {
            Ok(req) => handler(req),
            Err(e) => json!({ "ok": false, "error": format!("bad json: {e}") }),
        };
        let exit = answer.get("_exit").and_then(Value::as_bool).unwrap_or(false);
        writeln!(writer, "{answer}")?;
        writer.flush()?;
        if exit {
            std::process::exit(0);
        }
    }
}

/// Sends one request to the running daemon and returns its answer.
pub fn request(req: &Value, timeout: Duration) -> io::Result<Value> {
    let start = Instant::now();
    let file = loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    };
    let mut w = file.try_clone()?;
    writeln!(w, "{req}")?;
    w.flush()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn daemon_running() -> bool {
    request(&json!({ "cmd": "ping" }), Duration::from_millis(500)).is_ok()
}
