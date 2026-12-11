//! Crash-safe history in SQLite (WAL mode). Spans are always rebuilt from the transcripts; what
//! only Remora saw (processes, files) is stored here so it survives a daemon restart.

use crate::state::{FileTouch, State, TrackedProc};
use crate::sys::{Metrics, ProcHandle};
use rusqlite::{params, Connection};
use std::path::PathBuf;

pub struct Store {
    db: Connection,
}

/// Where remora keeps its database and log, and on Linux and macOS its socket:
/// `%LOCALAPPDATA%\remora`, `~/Library/Application Support/remora` or `~/.local/state/remora`.
/// `REMORA_DATA_DIR` overrides it. It depends on nothing but the home folder, so the daemon and
/// the plugin worker always agree on it.
pub fn data_dir() -> PathBuf {
    match std::env::var_os("REMORA_DATA_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => platform_base().join("remora"),
    }
}

#[cfg(windows)]
fn platform_base() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(target_os = "macos")]
fn platform_base() -> PathBuf {
    home().join("Library").join("Application Support")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_base() -> PathBuf {
    home().join(".local").join("state")
}

#[cfg(unix)]
fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

impl Store {
    pub fn open_default() -> rusqlite::Result<Self> {
        let dir = data_dir();
        std::fs::create_dir_all(&dir).ok();
        Self::open(dir.join("remora.db"))
    }

    pub fn open(path: PathBuf) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS procs(
               pid INTEGER, create_ms INTEGER, ppid INTEGER, exe TEXT, cmdline TEXT,
               session TEXT, agent_pid INTEGER, span TEXT, hook INTEGER,
               exited_ms INTEGER, exit_code INTEGER, cpu_ms INTEGER, ram INTEGER, peak_ram INTEGER,
               io_read INTEGER, io_write INTEGER, ports TEXT, orphan INTEGER, updated_ms INTEGER,
               PRIMARY KEY(pid, create_ms));
             CREATE INDEX IF NOT EXISTS procs_session ON procs(session);
             CREATE TABLE IF NOT EXISTS files(
               session TEXT, span TEXT, path TEXT, op TEXT, ts INTEGER,
               PRIMARY KEY(session, span, path));",
        )?;
        Ok(Self { db })
    }

    /// Writes every changed process and file touch in one transaction.
    pub fn flush(&mut self, st: &mut State) -> rusqlite::Result<usize> {
        if st.dirty_procs.is_empty() && st.dirty_files.is_empty() {
            return Ok(0);
        }
        let now = crate::state::now_ms();
        let tx = self.db.transaction()?;
        let mut n = 0;
        {
            let mut up = tx.prepare_cached(
                "INSERT OR REPLACE INTO procs VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            )?;
            for k in st.dirty_procs.drain() {
                let Some(p) = st.procs.get(&k) else { continue };
                up.execute(params![
                    p.pid,
                    p.create_ms,
                    p.ppid,
                    p.exe,
                    p.cmdline,
                    p.session,
                    p.agent_pid,
                    p.span,
                    p.hook,
                    p.exited_ms,
                    p.exit_code,
                    p.metrics.cpu_ms as i64,
                    p.metrics.working_set as i64,
                    p.metrics.peak_working_set as i64,
                    p.metrics.io_read as i64,
                    p.metrics.io_write as i64,
                    serde_json::to_string(&p.ports).unwrap_or_default(),
                    p.orphan,
                    now
                ])?;
                n += 1;
            }
            let mut fi =
                tx.prepare_cached("INSERT OR REPLACE INTO files VALUES(?1,?2,?3,?4,?5)")?;
            for (session, span, path, op, ts) in st.dirty_files.drain(..) {
                fi.execute(params![session, span, path, op.to_string(), ts])?;
                n += 1;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Loads the stored processes and files of the sessions in `st`. A process recorded as still
    /// running is re-attached if the same process (same PID and creation time) is still alive.
    pub fn load(&self, st: &mut State) -> rusqlite::Result<()> {
        let ids: Vec<String> = st.sessions.keys().cloned().collect();
        let mut q = self
            .db
            .prepare_cached("SELECT * FROM procs WHERE session = ?1")?;
        let mut fq = self
            .db
            .prepare_cached("SELECT span, path, op, ts FROM files WHERE session = ?1")?;
        for id in &ids {
            let rows = q.query_map(params![id], |r| {
                Ok(TrackedProc {
                    pid: r.get(0)?,
                    create_ms: r.get(1)?,
                    ppid: r.get(2)?,
                    exe: r.get(3)?,
                    cmdline: r.get(4)?,
                    session: r.get(5)?,
                    agent_pid: r.get(6)?,
                    span: r.get(7)?,
                    hook: r.get(8)?,
                    exited_ms: r.get(9)?,
                    exit_code: r.get(10)?,
                    metrics: Metrics {
                        cpu_ms: r.get::<_, i64>(11)? as u64,
                        working_set: r.get::<_, i64>(12)? as u64,
                        peak_working_set: r.get::<_, i64>(13)? as u64,
                        io_read: r.get::<_, i64>(14)? as u64,
                        io_write: r.get::<_, i64>(15)? as u64,
                    },
                    ports: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or_default(),
                    orphan: r.get(17)?,
                    handle: None,
                })
            })?;
            for p in rows {
                let mut p = p?;
                if p.exited_ms.is_none() {
                    match ProcHandle::open(p.pid) {
                        Some(h)
                            if h.times()
                                .is_some_and(|(c, _)| crate::sys::same_start(c, p.create_ms)) =>
                        {
                            p.handle = Some(h)
                        }
                        _ => p.exited_ms = Some(crate::state::now_ms()),
                    }
                }
                st.procs.insert(p.key(), p);
            }
            let files = fq.query_map(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let log = st.files.entry(id.clone()).or_default();
            for f in files {
                let (span, path, op, ts) = f?;
                log.insert(
                    (span, path),
                    FileTouch {
                        op: op.chars().next().unwrap_or('M'),
                        ts,
                    },
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;

    #[test]
    fn round_trips_processes_and_files() {
        let dir = std::env::temp_dir().join(format!("remora-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let mut st = State::default();
        st.sessions.insert(
            "s1".into(),
            Session::new("s1".into(), "p".into(), dir.join("s1.jsonl")),
        );
        let p = TrackedProc {
            pid: 4242,
            create_ms: 1,
            ppid: 1,
            exe: "node.exe".into(),
            cmdline: "node x".into(),
            session: Some("s1".into()),
            agent_pid: 9,
            span: Some("toolu_x".into()),
            hook: false,
            exited_ms: Some(5),
            exit_code: Some(0),
            metrics: Metrics {
                cpu_ms: 10,
                working_set: 1,
                peak_working_set: 2048,
                io_read: 3,
                io_write: 4,
            },
            ports: vec![5173],
            orphan: true,
            handle: None,
        };
        st.dirty_procs.insert(p.key());
        st.procs.insert(p.key(), p);
        st.record_file("s1", "toolu_x", "src\\a.ts".into(), 'M', 7);
        let mut store = Store::open(path.clone()).unwrap();
        assert_eq!(store.flush(&mut st).unwrap(), 2);

        let mut fresh = State::default();
        fresh.sessions.insert(
            "s1".into(),
            Session::new("s1".into(), "p".into(), dir.join("s1.jsonl")),
        );
        Store::open(path).unwrap().load(&mut fresh).unwrap();
        let back = &fresh.procs[&(4242, 1)];
        assert_eq!(back.metrics.peak_working_set, 2048);
        assert_eq!(back.ports, vec![5173]);
        assert!(back.orphan);
        assert_eq!(fresh.files["s1"].len(), 1);
        drop(store);
        std::fs::remove_dir_all(&dir).ok();
    }
}
