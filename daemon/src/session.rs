//! One agent session: its main transcript, its subagent transcripts, and the byte offsets we have
//! read up to. `refresh()` reads only the bytes appended since the last call.

use crate::transcript::{Span, SpanKind, TranscriptParser};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Reads a growing file line by line, remembering the offset and any unfinished last line.
#[derive(Default)]
pub struct Tail {
    offset: u64,
    partial: Vec<u8>,
}

impl Tail {
    /// Feeds every complete new line to `f`. Returns true when the file was read past its old end.
    pub fn read_new(&mut self, path: &Path, mut f: impl FnMut(&str)) -> std::io::Result<bool> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            // Truncated or replaced: start over.
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        file.take(len - self.offset).read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;

        let mut start = 0;
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                if self.partial.is_empty() {
                    f(&String::from_utf8_lossy(&buf[start..i]));
                } else {
                    self.partial.extend_from_slice(&buf[start..i]);
                    f(&String::from_utf8_lossy(&self.partial));
                    self.partial.clear();
                }
                start = i + 1;
            }
        }
        self.partial.extend_from_slice(&buf[start..]);
        Ok(true)
    }
}

pub struct Subagent {
    tail: Tail,
    parser: TranscriptParser,
}

pub struct Session {
    pub id: String,
    /// The `~/.claude/projects/<project>` folder name.
    pub project: String,
    pub path: PathBuf,
    tail: Tail,
    pub parser: TranscriptParser,
    subagents: HashMap<PathBuf, Subagent>,
    pub mtime_ms: i64,
    /// Bumped on every change the panel should redraw for.
    pub version: u64,
}

impl Session {
    pub fn new(id: String, project: String, path: PathBuf) -> Self {
        Self {
            id,
            project,
            path,
            tail: Tail::default(),
            parser: TranscriptParser::new(),
            subagents: HashMap::new(),
            mtime_ms: 0,
            version: 0,
        }
    }

    /// Reads whatever was appended to the main and subagent transcripts. True when anything changed.
    pub fn refresh(&mut self) -> bool {
        let mut changed = false;
        let parser = &mut self.parser;
        if let Ok(true) = self.tail.read_new(&self.path, |l| parser.feed_line(l)) {
            changed = true;
        }
        if let Ok(md) = std::fs::metadata(&self.path) {
            self.mtime_ms = mtime_ms(&md);
        }

        // Subagents live in `<project>/<session id>/subagents/agent-<id>.jsonl`, with a `.meta.json`
        // naming the tool call that launched them.
        let dir = self.path.with_extension("").join("subagents");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                    continue;
                }
                let sub = self.subagents.entry(p.clone()).or_insert_with(|| {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("agent");
                    let agent = stem.trim_start_matches("agent-").to_string();
                    let parent = std::fs::read_to_string(p.with_extension("meta.json"))
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .and_then(|v| {
                            v.get("toolUseId")
                                .and_then(|t| t.as_str())
                                .map(str::to_string)
                        });
                    Subagent {
                        tail: Tail::default(),
                        parser: TranscriptParser::for_subagent(agent, parent),
                    }
                });
                let parser = &mut sub.parser;
                if let Ok(true) = sub.tail.read_new(&p, |l| parser.feed_line(l)) {
                    changed = true;
                }
            }
        }
        if changed {
            self.version += 1;
        }
        changed
    }

    /// Main and subagent spans, ordered by start time.
    pub fn spans(&self) -> Vec<&Span> {
        let mut v: Vec<&Span> = self.parser.spans.iter().collect();
        for s in self.subagents.values() {
            v.extend(s.parser.spans.iter());
        }
        v.sort_by_key(|s| s.start_ms);
        v
    }

    pub fn span(&self, id: &str) -> Option<&Span> {
        self.parser
            .span(id)
            .or_else(|| self.subagents.values().find_map(|s| s.parser.span(id)))
    }

    /// Tool spans that could own a process created at `t` (open then, or ended within `slack` ms).
    pub fn tool_span_at(&self, t: i64, slack: i64) -> Option<String> {
        let mut best: Option<&Span> = None;
        for s in self.spans() {
            if s.kind != SpanKind::Tool || s.start_ms - slack > t {
                continue;
            }
            let open_at_t = s.end_ms.is_none_or(|e| t <= e + slack);
            if !open_at_t {
                continue;
            }
            // Shell tools are what spawn processes; prefer them, then the latest started.
            let score = |x: &Span| (is_shell(&x.name), x.start_ms);
            if best.is_none_or(|b| score(s) > score(b)) {
                best = Some(s);
            }
        }
        best.map(|s| s.id.clone())
    }

    /// The tool span a file write at `t` belongs to: an open Write/Edit for that file wins, then a
    /// running shell command.
    pub fn file_span_at(&self, t: i64, path: &str) -> Option<String> {
        let mut shell: Option<&Span> = None;
        for s in self.spans() {
            if s.kind != SpanKind::Tool
                || s.start_ms - 200 > t
                || s.end_ms.is_some_and(|e| t > e + 1500)
            {
                continue;
            }
            let fname = path.rsplit(['\\', '/']).next().unwrap_or(path);
            if matches!(
                s.name.as_str(),
                "Write" | "Edit" | "MultiEdit" | "NotebookEdit"
            ) && s.input.contains(fname)
            {
                return Some(s.id.clone());
            }
            if is_shell(&s.name) && shell.is_none_or(|b| s.start_ms > b.start_ms) {
                shell = Some(s);
            }
        }
        shell.map(|s| s.id.clone())
    }
}

pub fn is_shell(tool: &str) -> bool {
    matches!(tool, "Bash" | "PowerShell" | "BashOutput" | "Monitor")
}

pub fn mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// `~/.claude/projects`. The home folder comes from `USERPROFILE` or `HOME`, else from the OS:
/// Orca gives plugin workers a filtered environment, and so the remora they start, which on
/// Windows can lack both.
pub fn claude_projects_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .map(|h| h.join(".claude").join("projects"))
}

/// Every session transcript under `~/.claude/projects`, with its modification time.
pub fn discover() -> Vec<(String, String, PathBuf, i64)> {
    let mut out = Vec::new();
    let Some(root) = claude_projects_dir() else {
        return out;
    };
    let Ok(projects) = std::fs::read_dir(root) else {
        return out;
    };
    for p in projects.flatten() {
        let project = p.file_name().to_string_lossy().to_string();
        let Ok(files) = std::fs::read_dir(p.path()) else {
            continue;
        };
        for f in files.flatten() {
            let path = f.path();
            if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            let mtime = f.metadata().map(|m| mtime_ms(&m)).unwrap_or(0);
            out.push((id, project.clone(), path, mtime));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tail_handles_partial_lines_and_truncation() {
        let dir = std::env::temp_dir().join(format!("remora-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.jsonl");
        std::fs::write(&p, "one\ntw").unwrap();
        let mut t = Tail::default();
        let mut got = Vec::new();
        t.read_new(&p, |l| got.push(l.to_string())).unwrap();
        assert_eq!(got, ["one"]);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"o\nthree\n")
            .unwrap();
        t.read_new(&p, |l| got.push(l.to_string())).unwrap();
        assert_eq!(got, ["one", "two", "three"]);
        assert!(!t.read_new(&p, |_| {}).unwrap());
        std::fs::write(&p, "new\n").unwrap();
        t.read_new(&p, |l| got.push(l.to_string())).unwrap();
        assert_eq!(got.last().unwrap(), "new");
        std::fs::remove_dir_all(&dir).ok();
    }
}
