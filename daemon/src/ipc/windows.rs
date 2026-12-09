//! The named-pipe transport: `FILE_FLAG_FIRST_PIPE_INSTANCE` makes a second daemon fail to bind,
//! and `PIPE_REJECT_REMOTE_CLIENTS` keeps the pipe local.

use super::{handle_client, report, Handler};
use serde_json::Value;
use std::fs::File;
use std::io;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

const ERROR_PIPE_BUSY: i32 = 231;

pub fn default_endpoint() -> String {
    r"\\.\pipe\remora".to_string()
}

fn create_instance(name: &str, first: bool) -> io::Result<HANDLE> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let open_mode = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let h = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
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

/// Owns the pipe name. Binding fails when another daemon already owns it.
pub struct Listener {
    name: String,
    first: Option<HANDLE>,
}

unsafe impl Send for Listener {}

impl Listener {
    pub fn bind() -> io::Result<Self> {
        let name = super::endpoint();
        let first = create_instance(&name, true)?;
        Ok(Self {
            name,
            first: Some(first),
        })
    }

    /// Accepts clients forever, one thread each.
    pub fn serve<F>(mut self, handler: F) -> !
    where
        F: Fn(Value) -> Value + Send + Sync + 'static,
    {
        let handler: Arc<Handler> = Arc::new(handler);
        loop {
            let h = match self.first.take() {
                Some(h) => h,
                None => match create_instance(&self.name, false) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("remora: CreateNamedPipe failed: {e}");
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                },
            };
            let connected = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0
                || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
            if !connected {
                unsafe { CloseHandle(h) };
                continue;
            }
            // The File owns the handle from here on and closes it when the client is done.
            let file = unsafe { File::from_raw_handle(h as RawHandle) };
            let handler = handler.clone();
            std::thread::spawn(move || {
                report(
                    file.try_clone()
                        .and_then(|writer| handle_client(file, writer, &*handler)),
                );
            });
        }
    }
}

/// Opens the pipe, waiting while every instance is busy.
pub fn connect(name: &str, timeout: Duration) -> io::Result<(File, File)> {
    let start = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
        {
            Ok(f) => {
                let writer = f.try_clone()?;
                return Ok((f, writer));
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
}
