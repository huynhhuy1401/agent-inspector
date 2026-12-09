//! Watches the working folder of each active session and credits file changes to the tool call
//! running at that moment (`notify` uses ReadDirectoryChangesW on Windows: no admin needed).

use crate::state::{now_ms, State};
use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// A session counts as active (and gets its folder watched) this long after its last record.
pub const ACTIVE_FOR_MS: i64 = 10 * 60 * 1000;

pub struct FileWatch {
    watchers: HashMap<PathBuf, RecommendedWatcher>,
    tx: Sender<notify::Result<Event>>,
}

impl FileWatch {
    pub fn start(state: Arc<Mutex<State>>) -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("remora-files".into())
            .spawn(move || pump(rx, state))
            .expect("spawn file thread");
        Self {
            watchers: HashMap::new(),
            tx,
        }
    }

    /// Watches exactly the folders in `wanted`.
    pub fn sync(&mut self, wanted: &HashSet<PathBuf>) {
        self.watchers.retain(|p, _| wanted.contains(p));
        for p in wanted {
            if self.watchers.contains_key(p) || !p.is_dir() {
                continue;
            }
            let tx = self.tx.clone();
            match notify::recommended_watcher(move |ev| {
                let _ = tx.send(ev);
            }) {
                Ok(mut w) => {
                    if w.watch(p, RecursiveMode::Recursive).is_ok() {
                        self.watchers.insert(p.clone(), w);
                    }
                }
                Err(e) => eprintln!("remora: cannot watch {}: {e}", p.display()),
            }
        }
    }

    pub fn watched(&self) -> usize {
        self.watchers.len()
    }
}

/// The folders that should be watched right now.
pub fn wanted_folders(st: &State) -> HashSet<PathBuf> {
    let now = now_ms();
    st.sessions
        .values()
        .filter(|s| {
            st.live_agent_for(&s.id).is_some()
                || now - s.parser.meta.last_ms.unwrap_or(0) < ACTIVE_FOR_MS
        })
        .filter_map(|s| s.parser.meta.cwd.as_ref().map(PathBuf::from))
        .collect()
}

fn norm(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn ignored(rel: &str) -> bool {
    let r = rel.replace('/', "\\");
    r == ".git" || r.starts_with(".git\\") || r.contains("\\.git\\")
}

fn pump(rx: Receiver<notify::Result<Event>>, state: Arc<Mutex<State>>) {
    while let Ok(ev) = rx.recv() {
        let Ok(ev) = ev else { continue };
        let op = match ev.kind {
            EventKind::Create(_) => 'C',
            EventKind::Remove(_) => 'D',
            EventKind::Modify(ModifyKind::Metadata(_)) => continue,
            EventKind::Modify(_) => 'M',
            _ => continue,
        };
        let now = now_ms();
        let mut st = state.lock().unwrap();
        for path in &ev.paths {
            if op != 'D' && path.is_dir() {
                continue;
            }
            let full = norm(path);
            let hits: Vec<(String, String, String)> = st
                .sessions
                .values()
                .filter(|s| {
                    now - s.parser.meta.last_ms.unwrap_or(0) < ACTIVE_FOR_MS
                        || st.live_agent_for(&s.id).is_some()
                })
                .filter_map(|s| {
                    let cwd = norm(Path::new(s.parser.meta.cwd.as_deref()?));
                    let rest = full.strip_prefix(&cwd)?.strip_prefix('\\')?;
                    // Keep the original casing for display.
                    let rel = path.to_string_lossy()[path.to_string_lossy().len() - rest.len()..]
                        .to_string();
                    if ignored(&rel) {
                        return None;
                    }
                    let span = s.file_span_at(now, &rel)?;
                    Some((s.id.clone(), span, rel))
                })
                .collect();
            for (sid, span, rel) in hits {
                st.record_file(&sid, &span, rel, op, now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_git_internals() {
        assert!(ignored(".git\\index"));
        assert!(ignored("sub\\.git\\HEAD"));
        assert!(!ignored("src\\.gitignore"));
        assert!(!ignored(".github\\ci.yml"));
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(norm(Path::new("C:/Repo/Src/")), "c:\\repo\\src");
    }
}
