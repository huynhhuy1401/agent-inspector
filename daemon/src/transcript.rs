//! Incremental parser for Claude Code session transcripts (`~/.claude/projects/<p>/<id>.jsonl`).
//!
//! The parser is fed one line at a time, so the daemon can tail a file that is still being
//! written. It turns the record stream into spans:
//! - one **tool span** per `tool_use` block, closed by the matching `tool_result`;
//! - one **model span** per assistant message, from the event before it to its last block.

use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// Inputs and outputs are kept up to this many bytes per span.
pub const MAX_TEXT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SpanKind {
    Model,
    Tool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Span {
    /// `toolu_…` for tools, `m:<message id>` for model requests.
    pub id: String,
    pub kind: SpanKind,
    /// Tool name, or the model id.
    pub name: String,
    /// One-line summary: the command, the file, the pattern…
    pub label: String,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub is_error: bool,
    /// The tool span that launched the subagent this span belongs to.
    pub parent: Option<String>,
    /// Subagent id, when the span comes from a subagent transcript.
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub input: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// A model request's tokens, kept apart because they cost and mean different things: fresh
    /// input, input read back from the prompt cache, input written to it, and output. Adding the
    /// cached ones up across requests counts the same context again on every request.
    pub tokens_in: u64,
    pub tokens_cache_read: u64,
    pub tokens_cache_write: u64,
    pub tokens_out: u64,
}

impl Span {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_open(&self) -> bool {
        self.end_ms.is_none()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SessionMeta {
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub first_ms: Option<i64>,
    pub last_ms: Option<i64>,
    pub cost_usd: Option<f64>,
}

/// Something the person typed: the start of a turn.
#[derive(Clone, Debug, Serialize)]
pub struct Prompt {
    pub ts: i64,
    pub text: String,
}

#[derive(Default)]
pub struct TranscriptParser {
    pub spans: Vec<Span>,
    pub prompts: Vec<Prompt>,
    pub meta: SessionMeta,
    index: HashMap<String, usize>,
    /// Time of the last user / tool_result / assistant record: where the next model span starts.
    last_event_ms: Option<i64>,
    agent: Option<String>,
    parent: Option<String>,
    /// Bumped whenever a line changes something.
    pub changes: u64,
}

impl TranscriptParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// A parser for a subagent transcript: its spans hang under the tool span `parent`.
    pub fn for_subagent(agent: String, parent: Option<String>) -> Self {
        Self {
            agent: Some(agent),
            parent,
            ..Self::default()
        }
    }

    pub fn span(&self, id: &str) -> Option<&Span> {
        self.index.get(id).map(|&i| &self.spans[i])
    }

    pub fn feed_line(&mut self, line: &str) {
        let line = line.trim();
        // Request blobs repeat the whole prompt and are by far the biggest lines: skip them unparsed.
        if line.is_empty() || line.starts_with(r#"{"type":"api-request"#) {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts);
        if let Some(ts) = ts {
            self.meta.first_ms = Some(self.meta.first_ms.map_or(ts, |f| f.min(ts)));
            self.meta.last_ms = Some(self.meta.last_ms.map_or(ts, |l| l.max(ts)));
        }
        if self.meta.cwd.is_none() {
            if let Some(cwd) = v.get("cwd").and_then(Value::as_str) {
                self.meta.cwd = Some(cwd.to_string());
            }
        }
        if let Some(b) = v.get("gitBranch").and_then(Value::as_str) {
            if !b.is_empty() {
                self.meta.branch = Some(b.to_string());
            }
        }
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "ai-title" => {
                self.meta.title = v.get("aiTitle").and_then(Value::as_str).map(str::to_string);
                self.changes += 1;
            }
            "custom-title" => {
                self.meta.title = v
                    .get("customTitle")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.changes += 1;
            }
            "summary" if self.meta.title.is_none() => {
                self.meta.title = v.get("summary").and_then(Value::as_str).map(str::to_string);
            }
            "cost-state" => {
                self.meta.cost_usd = v.get("totalCostUSD").and_then(Value::as_f64);
                self.changes += 1;
            }
            "assistant" => {
                if let Some(ts) = ts {
                    self.on_assistant(&v, ts);
                }
            }
            "user" => {
                if let Some(ts) = ts {
                    self.on_user(&v, ts);
                }
            }
            _ => {}
        }
    }

    fn on_assistant(&mut self, v: &Value, ts: i64) {
        let Some(msg) = v.get("message") else { return };
        let msg_id = msg
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("model")
            .to_string();
        if model != "<synthetic>" {
            self.meta.model = Some(model.clone());
        }
        let blocks = msg
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        // Model span for this message.
        let sid = format!("m:{msg_id}");
        let u = Usage::of(msg.get("usage"));
        let idx = match self.index.get(&sid) {
            Some(&i) => i,
            None => {
                let start = self.last_event_ms.unwrap_or(ts).min(ts);
                self.push(Span {
                    id: sid.clone(),
                    kind: SpanKind::Model,
                    name: model,
                    label: String::new(),
                    start_ms: start,
                    end_ms: Some(ts),
                    is_error: false,
                    parent: self.parent.clone(),
                    agent: self.agent.clone(),
                    input: String::new(),
                    output: String::new(),
                    tokens_in: 0,
                    tokens_cache_read: 0,
                    tokens_cache_write: 0,
                    tokens_out: 0,
                })
            }
        };
        {
            let s = &mut self.spans[idx];
            s.end_ms = Some(s.end_ms.unwrap_or(ts).max(ts));
            // A message comes in several records, each with the usage so far.
            s.tokens_in = s.tokens_in.max(u.input);
            s.tokens_cache_read = s.tokens_cache_read.max(u.cache_read);
            s.tokens_cache_write = s.tokens_cache_write.max(u.cache_write);
            s.tokens_out = s.tokens_out.max(u.output);
            for b in &blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                        if s.output.len() < MAX_TEXT {
                            if !s.output.is_empty() {
                                s.output.push('\n');
                            }
                            s.output.push_str(&truncate(t, MAX_TEXT - s.output.len()));
                        }
                        if s.label.is_empty() || s.label == "thinking" {
                            s.label = one_line(t, 90);
                        }
                    }
                    Some("thinking") if s.label.is_empty() => s.label = "thinking".into(),
                    Some("tool_use") => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("?");
                        let calls = if s.label.starts_with("→ ") {
                            format!("{}, {name}", s.label)
                        } else {
                            format!("→ {name}")
                        };
                        s.label = calls;
                    }
                    _ => {}
                }
            }
        }

        // Tool spans.
        for b in &blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(id) = b.get("id").and_then(Value::as_str) else {
                continue;
            };
            if self.index.contains_key(id) {
                continue;
            }
            let name = b
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            let input = b.get("input").cloned().unwrap_or(Value::Null);
            self.push(Span {
                id: id.to_string(),
                kind: SpanKind::Tool,
                label: summarize_input(&name, &input),
                name,
                start_ms: ts,
                end_ms: None,
                is_error: false,
                parent: self.parent.clone(),
                agent: self.agent.clone(),
                input: truncate(
                    &serde_json::to_string_pretty(&input).unwrap_or_default(),
                    MAX_TEXT,
                ),
                output: String::new(),
                tokens_in: 0,
                tokens_cache_read: 0,
                tokens_cache_write: 0,
                tokens_out: 0,
            });
        }
        self.last_event_ms = Some(ts);
        self.changes += 1;
    }

    fn on_user(&mut self, v: &Value, ts: i64) {
        self.last_event_ms = Some(ts);
        if self.agent.is_none() && v.get("isMeta").and_then(Value::as_bool) != Some(true) {
            if let Some(text) = prompt_text(v.pointer("/message/content")) {
                self.prompts.push(Prompt { ts, text });
                self.changes += 1;
            }
        }
        let Some(content) = v.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        for b in content {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(&i) = self.index.get(id) else {
                continue;
            };
            let s = &mut self.spans[i];
            s.end_ms = Some(ts.max(s.start_ms));
            s.is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            s.output = truncate(&result_text(b.get("content")), MAX_TEXT);
            self.changes += 1;
        }
    }

    fn push(&mut self, span: Span) -> usize {
        let i = self.spans.len();
        self.index.insert(span.id.clone(), i);
        self.spans.push(span);
        i
    }
}

/// A model request's token usage, as the API reports it.
#[derive(Default)]
struct Usage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

impl Usage {
    fn of(u: Option<&Value>) -> Self {
        let Some(u) = u else {
            return Self::default();
        };
        let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        Self {
            input: g("input_tokens"),
            cache_read: g("cache_read_input_tokens"),
            cache_write: g("cache_creation_input_tokens"),
            output: g("output_tokens"),
        }
    }
}

/// The person's words in a user record: the first text block that is not injected context
/// (`<system-reminder>`, `<command-name>`, …). None for tool results.
fn prompt_text(c: Option<&Value>) -> Option<String> {
    let pick = |t: &str| {
        let t = t.trim();
        (!t.is_empty() && !t.starts_with('<')).then(|| truncate(t, 2000))
    };
    match c? {
        Value::String(s) => pick(s),
        Value::Array(parts) => parts.iter().find_map(|p| {
            (p.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| p.get("text").and_then(Value::as_str))
                .flatten()
                .and_then(pick)
        }),
        _ => None,
    }
}

fn result_text(c: Option<&Value>) -> String {
    match c {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => p.get("text").and_then(Value::as_str).map(str::to_string),
                Some("image") => Some("[image]".into()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A short label for a tool call, picked per tool.
pub fn summarize_input(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let pick = match name {
        "Bash" | "PowerShell" => s("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            s("file_path").or(s("notebook_path")).map(return_tail)
        }
        "Grep" | "Glob" => s("pattern"),
        "WebFetch" => s("url"),
        "WebSearch" => s("query"),
        "Agent" | "Task" => s("description").or(s("prompt")),
        "Skill" => s("skill"),
        _ => None,
    };
    let text = pick.map(str::to_string).or_else(|| {
        input
            .as_object()
            .and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string)))
    });
    one_line(&text.unwrap_or_default(), 90)
}

/// The last two components of a path: `src/auth/session.ts` → `auth/session.ts`.
fn return_tail(p: &str) -> &str {
    let b = p.as_bytes();
    let mut seps = 0;
    for i in (0..b.len()).rev() {
        if b[i] == b'/' || b[i] == b'\\' {
            seps += 1;
            if seps == 2 {
                return &p[i + 1..];
            }
        }
    }
    p
}

pub fn one_line(s: &str, max: usize) -> String {
    let first = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.chars().count() <= max {
        first.to_string()
    } else {
        let mut t: String = first.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [{} more bytes]", &s[..end], s.len() - end)
}

/// RFC 3339 → milliseconds since the Unix epoch.
pub fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
{"type":"user","timestamp":"2026-12-07T16:00:00.000Z","cwd":"C:\\repo","gitBranch":"main","message":{"role":"user","content":[{"type":"text","text":"fix the bug"}]}}
{"type":"api-request-blob","message":{"content":"huge"}}
{"type":"assistant","timestamp":"2026-12-07T16:00:02.000Z","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"hmm"}],"usage":{"input_tokens":10,"cache_read_input_tokens":90,"output_tokens":5}}}
{"type":"assistant","timestamp":"2026-12-07T16:00:03.000Z","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"toolu_a","name":"Bash","input":{"command":"npm test\nsecond line","description":"Run tests"}},{"type":"tool_use","id":"toolu_b","name":"Read","input":{"file_path":"C:\\repo\\src\\auth\\session.ts"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":90,"output_tokens":40}}}
{"type":"user","timestamp":"2026-12-07T16:00:03.500Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"file body"}]}}
{"type":"user","timestamp":"2026-12-07T16:00:10.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_a","is_error":true,"content":[{"type":"text","text":"2 tests failed"}]}]}}
{"type":"ai-title","aiTitle":"Fix auth bug"}
{"type":"assistant","timestamp":"2026-12-07T16:00:12.000Z","message":{"id":"msg_2","model":"claude-opus-5-5","content":[{"type":"text","text":"Found it.\nMore."}],"usage":{"input_tokens":200,"output_tokens":3}}}
"#;

    fn parse() -> TranscriptParser {
        let mut p = TranscriptParser::new();
        for l in FIXTURE.lines() {
            p.feed_line(l);
        }
        p
    }

    #[test]
    fn pairs_tool_calls_with_results() {
        let p = parse();
        let bash = p.span("toolu_a").unwrap();
        assert_eq!(bash.kind, SpanKind::Tool);
        assert_eq!(bash.label, "npm test");
        assert_eq!(bash.end_ms.unwrap() - bash.start_ms, 7000);
        assert!(bash.is_error);
        assert_eq!(bash.output, "2 tests failed");
        let read = p.span("toolu_b").unwrap();
        assert_eq!(read.label, "auth\\session.ts");
        assert!(!read.is_error);
        assert_eq!(read.end_ms.unwrap() - read.start_ms, 500);
    }

    #[test]
    fn builds_model_spans_from_previous_event() {
        let p = parse();
        let m1 = p.span("m:msg_1").unwrap();
        assert_eq!(m1.kind, SpanKind::Model);
        assert_eq!(m1.end_ms.unwrap() - m1.start_ms, 3000); // user prompt at :00 → last block at :03
                                                            // Fresh input and cache reads stay apart, and the message's last record has the totals.
        assert_eq!(
            (
                m1.tokens_in,
                m1.tokens_cache_read,
                m1.tokens_cache_write,
                m1.tokens_out
            ),
            (10, 90, 0, 40)
        );
        assert_eq!(m1.label, "→ Bash, Read");
        let m2 = p.span("m:msg_2").unwrap();
        assert_eq!(m2.start_ms, parse_ts("2026-12-07T16:00:10.000Z").unwrap());
        assert_eq!(m2.label, "Found it.");
    }

    #[test]
    fn reads_session_meta_and_skips_blobs() {
        let p = parse();
        assert_eq!(p.meta.cwd.as_deref(), Some("C:\\repo"));
        assert_eq!(p.meta.branch.as_deref(), Some("main"));
        assert_eq!(p.meta.title.as_deref(), Some("Fix auth bug"));
        assert_eq!(p.spans.len(), 4);
        // Tool results are not prompts; the typed text is.
        assert_eq!(p.prompts.len(), 1);
        assert_eq!(p.prompts[0].text, "fix the bug");
    }

    #[test]
    fn open_tool_span_until_result_arrives() {
        let mut p = TranscriptParser::new();
        // Up to and including toolu_b's result (the fixture starts with a blank line).
        for l in FIXTURE.lines().take(6) {
            p.feed_line(l);
        }
        assert!(p.span("toolu_a").unwrap().is_open());
        assert!(!p.span("toolu_b").unwrap().is_open());
    }

    #[test]
    fn truncates_on_char_boundary() {
        let t = truncate("héllo wörld", 2);
        assert!(t.starts_with('h'));
        assert!(t.contains("more bytes"));
    }
}
