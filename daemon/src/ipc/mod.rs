//! Local IPC: one JSON request per line, one JSON answer per line. On Windows the endpoint is the
//! named pipe `\\.\pipe\remora`, which rejects remote clients; on Linux and macOS it is the Unix
//! socket `<data dir>/remora.sock`, in a folder only the user can open. Either way only one daemon
//! can own it. `REMORA_PIPE` names another endpoint (tests run a private daemon that way).

use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

pub use imp::Listener;

const MAX_REQUEST: usize = 1 << 20;

/// The pipe name or socket path that the daemon listens on and clients connect to.
pub fn endpoint() -> String {
    std::env::var("REMORA_PIPE").unwrap_or_else(|_| imp::default_endpoint())
}

/// What answers a request. An answer carrying `"_exit": true` stops the daemon once it is sent.
type Handler = dyn Fn(Value) -> Value + Send + Sync;

/// Serves one client until it hangs up.
fn handle_client(reader: impl Read, mut writer: impl Write, handler: &Handler) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.len() > MAX_REQUEST {
            writeln!(
                writer,
                "{}",
                json!({ "ok": false, "error": "request too large" })
            )?;
            return Ok(());
        }
        let answer = match serde_json::from_str::<Value>(line.trim()) {
            Ok(req) => handler(req),
            Err(e) => json!({ "ok": false, "error": format!("bad json: {e}") }),
        };
        let exit = answer
            .get("_exit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        writeln!(writer, "{answer}")?;
        writer.flush()?;
        if exit {
            std::process::exit(0);
        }
    }
}

/// Logs a client's I/O error, except the usual hang-up.
fn report(result: io::Result<()>) {
    if let Err(e) = result {
        if e.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("remora: client error: {e}");
        }
    }
}

/// Sends one request to the running daemon and returns its answer.
pub fn request(req: &Value, timeout: Duration) -> io::Result<Value> {
    let (reader, mut writer) = imp::connect(&endpoint(), timeout)?;
    writeln!(writer, "{req}")?;
    writer.flush()?;
    let mut line = String::new();
    BufReader::new(reader).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn daemon_running() -> bool {
    request(&json!({ "cmd": "ping" }), Duration::from_millis(500)).is_ok()
}
