//! The Unix-socket transport. An exclusive `flock` on `remora.lock`, held for the daemon's life,
//! is what makes a second daemon fail; the socket sits in a folder only the user can open.

use super::{handle_client, report, Handler};
use serde_json::Value;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub fn default_endpoint() -> String {
    crate::store::data_dir()
        .join("remora.sock")
        .to_string_lossy()
        .into_owned()
}

/// Owns the socket, and the lock that says so.
pub struct Listener {
    listener: UnixListener,
    _lock: File,
}

impl Listener {
    pub fn bind() -> io::Result<Self> {
        let path = PathBuf::from(super::endpoint());
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
            if dir == crate::store::data_dir() {
                // Folder permissions are the access check: macOS ignores a socket file's own mode.
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another remora daemon is running",
            ));
        }
        // Holding the lock means any socket file still there is left over from a crash.
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            _lock: lock,
        })
    }

    /// Accepts clients forever, one thread each.
    pub fn serve<F>(self, handler: F) -> !
    where
        F: Fn(Value) -> Value + Send + Sync + 'static,
    {
        let handler: Arc<Handler> = Arc::new(handler);
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let handler = handler.clone();
                    std::thread::spawn(move || {
                        report(
                            stream
                                .try_clone()
                                .and_then(|writer| handle_client(stream, writer, &*handler)),
                        );
                    });
                }
                Err(e) => {
                    eprintln!("remora: accept failed: {e}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

pub fn connect(path: &str, timeout: Duration) -> io::Result<(UnixStream, UnixStream)> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let writer = stream.try_clone()?;
    Ok((stream, writer))
}
