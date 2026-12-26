use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::domain::message::ToolCall;

/// One model request of the current session, for `/stats`.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Request {
    pub id: String,
    pub context_window: Option<u32>,
    pub window_source: String,
    pub output_reserve: u32,
    pub max_tokens: Option<u32>,
    pub estimate_scale: f64,
    pub messages: usize,
    pub outcome: String,
    /// `provider/model`, filled in by the TUI when empty.
    pub model: String,
    /// Subagent that made the request.
    pub agent: Option<String>,
    pub compact: bool,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub cached_tokens: Option<u32>,
    /// Our char-based estimate of the prompt; `context` adds up to it.
    pub estimated: usize,
    pub first_token_ms: Option<u64>,
    pub duration_ms: u64,
    pub tools: Vec<ToolRun>,
    pub tools_ms: u64,
    /// Estimated prompt tokens per part: system parts, roles, `tool:<name>` outputs.
    pub context: BTreeMap<String, usize>,
    /// Same keys and token estimates as context, restricted to tool calls in this prompt.
    pub context_calls: BTreeMap<String, ContextCalls>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ContextCalls {
    pub calls: usize,
    pub max: usize,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ToolRun {
    pub name: String,
    pub error: bool,
    pub bytes: usize,
    /// The output was cut by the per-result budget; see the cap markers in agent.rs.
    pub cut: bool,
    #[serde(skip)]
    read: Option<ReadEvent>,
    #[serde(skip)]
    edit: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct ReadEvent {
    turn: u64,
    kind: &'static str,
    outline: bool,
    after_outline: bool,
}

/// Local to one drive() invocation. Paths never leave the active turn.
pub struct ReadTracker {
    turn: u64,
    pending: BTreeMap<PathBuf, usize>,
}

impl ReadTracker {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            turn: NEXT.fetch_add(1, Ordering::Relaxed),
            pending: BTreeMap::new(),
        }
    }

    pub fn record(
        &mut self,
        root: &Path,
        step: usize,
        call: &ToolCall,
        output: &str,
        error: bool,
    ) -> ToolRun {
        ToolRun {
            name: call.name.clone(),
            bytes: output.len(),
            error,
            cut: output.contains("output limit reached") || output.contains("bytes cut here"),
            read: self.classify(root, step, call, output, error),
            edit: edit_mode(call),
        }
    }

    fn classify(
        &mut self,
        root: &Path,
        step: usize,
        call: &ToolCall,
        output: &str,
        error: bool,
    ) -> Option<ReadEvent> {
        let mut event = ReadEvent {
            turn: self.turn,
            kind: "",
            outline: false,
            after_outline: false,
        };
        event.kind = match call.name.as_str() {
            "read" | "read_file" | "read_symbol" | "outline" => {
                let a: Value = serde_json::from_str(&call.arguments).ok()?;
                let symbol = !a["symbol"].is_null() || !a["name"].is_null();
                let range = ["offset", "limit", "column"]
                    .iter()
                    .any(|&k| !a[k].is_null());
                event.outline = !error && output.starts_with("[outline of ");
                if let Some(path) = a["path"]
                    .as_str()
                    .and_then(|p| crate::tools::resolve_path(root, p).ok())
                {
                    // Other calls in this same response cannot have seen the outline yet.
                    if self
                        .pending
                        .get(&path)
                        .is_some_and(|&previous| previous < step)
                    {
                        self.pending.remove(&path);
                        event.after_outline = true;
                    }
                    if event.outline {
                        self.pending.insert(path, step);
                    }
                }
                if symbol {
                    "symbol"
                } else if call.name == "outline" || a["outline"] == true {
                    "outline"
                } else if event.outline {
                    "auto-outline"
                } else if range && a["offset"] == 1 && a["limit"].is_null() && a["column"].is_null()
                {
                    "offset=1 (no limit)"
                } else if range {
                    "range"
                } else if call.name == "read_symbol" {
                    "read_symbol"
                } else {
                    "path"
                }
            }
            "diff" => {
                let a: Value = serde_json::from_str(&call.arguments).ok()?;
                if !a["hunk"].is_null() {
                    "diff hunk"
                } else if !a["symbol"].is_null() {
                    "diff symbol"
                } else if a["mode"] == "signatures" {
                    "diff signatures"
                } else if a["path"].as_array().is_some_and(|paths| paths.len() > 1) {
                    "diff batch"
                } else if a["mode"] == "patch" || !a["context"].is_null() {
                    "diff patch"
                } else if !a["path"].is_null() {
                    "diff file"
                } else {
                    "diff overview"
                }
            }
            "grep" => {
                let a: Value = serde_json::from_str(&call.arguments).ok()?;
                if a["context"].as_u64().unwrap_or(0) > 0
                    && !matches!(a["mode"].as_str(), Some("count" | "files"))
                {
                    "grep+context"
                } else {
                    "grep"
                }
            }
            "run" => {
                let a: Value = serde_json::from_str(&call.arguments).ok()?;
                shell_kind(a["command"].as_str()?)?
            }
            _ => return None,
        };
        Some(event)
    }
}

fn edit_mode(call: &ToolCall) -> Option<&'static str> {
    if !matches!(
        call.name.as_str(),
        "edit_file" | "insert" | "delete_lines" | "replace_symbol" | "replace"
    ) {
        return None;
    }
    let a = serde_json::from_str::<Value>(&call.arguments).unwrap_or_default();
    Some(match call.name.as_str() {
        "insert" => "insert",
        "delete_lines" => "delete_lines",
        "replace_symbol" => "replace_symbol",
        "edit_file" if a["start_line"].is_u64() && a["end_line"].is_u64() => "edit_file",
        "edit_file" => "edit_file (invalid)",
        _ if !a["old_string"].is_string() => "replace (invalid)",
        _ if a["replace_all"] == true => "replace (all)",
        _ => "replace",
    })
}

// Attribute the full output once per run. Searches take precedence in mixed
// commands. Ignore pipeline filters, including after |& and multiline pipes.
fn shell_kind(command: &str) -> Option<&'static str> {
    static READER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[;&]|\|\||\n)\s*(?:/[^\s;|&]*/)?(sed|cat|head|tail|[ef]?grep|rg|git\s+(?:grep|diff)|ag|find|fd)(?:\s|$)").unwrap()
    });
    let mut kind = None;
    for m in READER.captures_iter(command) {
        let prefix = command[..m.get(0).unwrap().start()].trim_end();
        if prefix.ends_with('|') && !prefix.ends_with("||") {
            continue;
        }
        let args = command[m.get(0).unwrap().end()..].trim_start();
        match &m[1] {
            "sed"
                if args
                    .split_whitespace()
                    .take_while(|arg| arg.starts_with('-'))
                    .any(|arg| {
                        arg.starts_with("--in-place")
                            || (!arg.starts_with("--") && arg.contains('i'))
                    }) =>
            {
                continue;
            }
            "cat" if args.starts_with('>') || args.starts_with("<<") => continue,
            "sed" | "cat" | "head" | "tail" => kind = Some("shell read (est.)"),
            cmd if cmd.ends_with("diff") => return Some("shell diff (est.)"),
            _ => return Some("shell search (est.)"),
        }
    }
    kind
}

impl Request {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        Self {
            id: format!("{ms}-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct ModelStats {
    requests: usize,
    compacts: usize,
    prompt: u64,
    cached: u64,
    cache_prompt: u64,
    cache_samples: usize,
    first_cache: Option<(u64, u64)>,
    completion: u64,
    reasoning: u64,
    reasoning_samples: usize,
    first_token_ms: u64,
    timed: usize,
    decode_ms: u64,
    tool_calls: usize,
    tool_errors: usize,
    overflows: usize,
    reads: ReadStats,
    edits: BTreeMap<&'static str, ToolStats>,
}

#[derive(Default)]
struct ToolStats {
    calls: usize,
    errors: usize,
    cuts: usize,
    bytes: usize,
}

impl ToolStats {
    fn label(&self, name: &str) -> String {
        let mut label = format!("{name} {}", self.calls);
        if self.errors > 0 {
            label.push_str(&format!(", {} err", self.errors));
        }
        if self.cuts > 0 {
            label.push_str(&format!(", {} cut", self.cuts));
        }
        label
    }
}

#[derive(Default)]
struct ReadStats {
    by_kind: BTreeMap<&'static str, ToolStats>,
    by_turn: BTreeMap<u64, usize>,
    outlines: usize,
    after: BTreeMap<&'static str, usize>,
}

impl ReadStats {
    fn add(&mut self, t: &ToolRun) {
        let Some(r) = &t.read else { return };
        let s = self.by_kind.entry(r.kind).or_default();
        s.calls += 1;
        s.bytes += t.bytes;
        *self.by_turn.entry(r.turn).or_default() += t.bytes;
        self.outlines += usize::from(r.outline);
        if r.after_outline {
            *self.after.entry(r.kind).or_default() += 1;
        }
    }

    fn append(&self, out: &mut Vec<String>) {
        if self.by_turn.is_empty() {
            return;
        }
        let mut totals: Vec<_> = self.by_turn.values().copied().collect();
        totals.sort_unstable();
        let n = totals.len();
        let median = totals[(n - 1) / 2].midpoint(totals[n / 2]);
        let mut kinds: Vec<_> = self.by_kind.iter().collect();
        kinds.sort_by_key(|(_, s)| std::cmp::Reverse(s.calls));
        let details = kinds
            .into_iter()
            .map(|(kind, s)| format!("{kind} {} ({:.1} KiB)", s.calls, s.bytes as f64 / 1024.0))
            .collect::<Vec<_>>();
        out.push(format!("  reads & searches: {}", details.join(" · ")));
        out.push(format!(
            "  median output per reading turn: {:.1} KiB ({n} turns)",
            median as f64 / 1024.0
        ));
        if self.outlines > 0 {
            let mut next = self
                .after
                .iter()
                .map(|(kind, n)| format!("{kind} {n}"))
                .collect::<Vec<_>>();
            let unmatched = self
                .outlines
                .saturating_sub(self.after.values().sum::<usize>());
            next.push(format!("none {unmatched}"));
            out.push(format!(
                "  after outline ({}), next read at same path: {}",
                self.outlines,
                next.join(" · ")
            ));
        }
    }
}

pub fn summary(reqs: &[Request]) -> String {
    if reqs.is_empty() {
        return "no metrics yet".into();
    }
    let mut models: BTreeMap<&str, ModelStats> = BTreeMap::new();
    let mut tools: BTreeMap<&str, ToolStats> = BTreeMap::new();
    for r in reqs {
        let m = models.entry(r.model.as_str()).or_default();
        m.requests += 1;
        m.compacts += r.compact as usize;
        m.prompt += r.prompt_tokens.unwrap_or(0) as u64;
        if let (Some(cached), Some(prompt)) = (r.cached_tokens, r.prompt_tokens)
            && prompt > 0
        {
            let cached = cached.min(prompt);
            if m.requests == 1 {
                m.first_cache = Some((prompt.into(), cached.into()));
            }
            m.cached += cached as u64;
            m.cache_prompt += prompt as u64;
            m.cache_samples += 1;
        }
        m.completion += r.completion_tokens.unwrap_or(0) as u64;
        if let Some(tokens) = r.reasoning_tokens {
            m.reasoning += u64::from(tokens);
            m.reasoning_samples += 1;
        }
        if let Some(t) = r.first_token_ms {
            m.first_token_ms += t;
            m.timed += 1;
            if r.completion_tokens.is_some() {
                m.decode_ms += r.duration_ms.saturating_sub(t);
            }
        }
        m.tool_calls += r.tools.len();
        m.tool_errors += r.tools.iter().filter(|t| t.error).count();
        m.overflows += (r.outcome == "context_overflow") as usize;
        for t in &r.tools {
            m.reads.add(t);
            if let Some(mode) = t.edit {
                let edit = m.edits.entry(mode).or_default();
                edit.calls += 1;
                edit.errors += usize::from(t.error);
            }
            let s = tools.entry(t.name.as_str()).or_default();
            s.calls += 1;
            s.errors += t.error as usize;
            s.cuts += t.cut as usize;
            s.bytes += t.bytes;
        }
    }

    let mut out = Vec::new();
    for (model, m) in &models {
        let model = if model.is_empty() { "?" } else { model };
        let compacts = match m.compacts {
            0 => String::new(),
            n => format!(" ({n} compact)"),
        };
        let cache = if m.cache_samples == 0 {
            "cached unknown".into()
        } else if m.cache_samples == m.requests {
            format!("cached {}%", percent(m.cached, m.cache_prompt))
        } else {
            format!(
                "cached {}% on {}/{} requests",
                percent(m.cached, m.cache_prompt),
                m.cache_samples,
                m.requests
            )
        };
        let mut line = format!(
            "{model}: {} requests{compacts}, prompt {} ({cache}), completion {}",
            m.requests,
            k(m.prompt as usize),
            k(m.completion as usize),
        );
        if m.reasoning_samples > 0 {
            line.push_str(&format!(
                " (reasoning {} on {}/{} requests)",
                m.reasoning, m.reasoning_samples, m.requests
            ));
        }
        if m.timed > 0 {
            line.push_str(&format!(
                ", first token {:.1}s avg",
                m.first_token_ms as f64 / m.timed as f64 / 1000.0
            ));
        }
        if m.decode_ms > 0 {
            line.push_str(&format!(
                ", {:.0} tok/s",
                m.completion as f64 / (m.decode_ms as f64 / 1000.0)
            ));
        }
        out.push(line);
        if m.requests > 1 && m.cache_samples > 0 {
            let first = m
                .first_cache
                .map_or_else(|| "unknown".into(), |(p, c)| k((p - c) as usize));
            let (prompt, cached) = m.first_cache.unwrap_or_default();
            let later_prompt = m.cache_prompt - prompt;
            let later_cached = m.cached - cached;
            let later = if later_prompt == 0 {
                "unknown".into()
            } else {
                let samples = m.cache_samples - usize::from(m.first_cache.is_some());
                let coverage = if samples == m.requests - 1 {
                    String::new()
                } else {
                    format!(" on {samples}/{} requests", m.requests - 1)
                };
                format!(
                    "{} ({:.1}% cached{coverage})",
                    k((later_prompt - later_cached) as usize),
                    100.0 * later_cached as f64 / later_prompt as f64
                )
            };
            out.push(format!(
                "  uncached prompt: first {first} · subsequent {later}"
            ));
        }
        out.push(format!(
            "  {} tool calls, {} errors ({}%), {} context overflows",
            m.tool_calls,
            m.tool_errors,
            percent(m.tool_errors as u64, m.tool_calls as u64),
            m.overflows
        ));
        m.reads.append(&mut out);
        if !m.edits.is_empty() {
            let modes = m
                .edits
                .iter()
                .map(|(mode, stats)| stats.label(mode))
                .collect::<Vec<_>>();
            out.push(format!("  edits: {}", modes.join(" · ")));
        }
    }

    if !tools.is_empty() {
        let mut list: Vec<_> = tools.into_iter().collect();
        list.sort_by_key(|(_, s)| std::cmp::Reverse(s.calls));
        let list: Vec<String> = list
            .into_iter()
            .map(|(name, s)| format!("{}, ~{}", s.label(name), k(s.bytes / 3)))
            .collect();
        out.push(format!("tools: {}", list.join(" · ")));
    }

    append_context(&mut out, reqs.last().unwrap());
    out.join("\n")
}

fn append_context(out: &mut Vec<String>, r: &Request) {
    let scale = match r.prompt_tokens {
        Some(p) if r.estimated > 0 => p as f64 / r.estimated as f64,
        _ => 1.0,
    };
    let tokens = |n: usize| k((n as f64 * scale).round() as usize);
    let mut parts = r.context.iter().collect::<Vec<_>>();
    parts.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
    let kind = if r.compact { ", compaction" } else { "" };
    out.push(format!(
        "context of the last request (~{}{kind}):",
        tokens(r.context.values().sum())
    ));
    let other = parts
        .iter()
        .filter(|(key, _)| !key.starts_with("tool:") && !key.starts_with("tool_args:"))
        .map(|(key, n)| format!("{key} {}", tokens(**n)))
        .collect::<Vec<_>>();
    if !other.is_empty() {
        out.push(format!("  {}", other.join(" · ")));
    }
    for (prefix, label) in [("tool:", "tool results"), ("tool_args:", "tool_args")] {
        let total = parts
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(_, n)| **n)
            .sum::<usize>();
        if total == 0 {
            continue;
        }
        out.push(format!("  {label} (~{}):", tokens(total)));
        for &(key, &n) in &parts {
            if let Some(name) = key.strip_prefix(prefix) {
                let mut line = format!("    {name} {}", tokens(n));
                if let Some(part) = r.context_calls.get(key) {
                    let unit = if part.calls == 1 { "call" } else { "calls" };
                    line.push_str(&format!(
                        " · {} {unit} · max {}",
                        part.calls,
                        tokens(part.max)
                    ));
                }
                out.push(line);
            }
        }
    }
}

fn percent(part: u64, total: u64) -> u64 {
    (part * 100).checked_div(total).unwrap_or(0)
}

pub fn k(n: usize) -> String {
    if n < 1000 {
        n.to_string()
    } else {
        format!("{:.1}k", n as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(prompt: Option<u32>, cached: Option<u32>) -> Request {
        Request {
            model: "test".into(),
            prompt_tokens: prompt,
            cached_tokens: cached,
            ..Default::default()
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            name: name.into(),
            arguments: args.to_string(),
            id: "id".into(),
        }
    }

    #[test]
    fn follow_up_requires_a_later_batch_and_the_same_path_and_turn() {
        use serde_json::json;
        let mut tracker = ReadTracker::new();
        let mut other = ReadTracker::new();
        let root = Path::new("/project");
        let mut r = request(None, None);
        let outline = call("read", json!({"path":"src/private.rs"}));
        let range = call("read", json!({"path":"src/private.rs","limit":5}));
        let symbol = call(
            "read",
            json!({"path":"./src/../src/private.rs","symbol":"secret"}),
        );
        let full = call("read", json!({"path":"src/private.rs","offset":1}));
        let another = call("outline", json!({"path":"other.rs"}));
        let result = "[outline of src/private.rs]";
        r.tools = vec![
            tracker.record(root, 0, &outline, result, false),
            tracker.record(root, 0, &range, "a", false),
            other.record(root, 1, &full, "a", false),
            tracker.record(root, 1, &another, result, false),
            tracker.record(root, 2, &symbol, "b", false),
            tracker.record(root, 2, &full, "c", false),
            tracker.record(root, 3, &outline, result, false),
            tracker.record(root, 4, &full, "d", false),
        ];
        let log = serde_json::to_string(&r).unwrap();
        let out = summary(&[r]);
        assert!(out.contains("auto-outline 2"), "{out}");
        assert!(out.contains("range 1"), "{out}");
        assert!(out.contains("after outline (3), next read at same path: offset=1 (no limit) 1 · symbol 1 · none 1"),"{out}");
        for private in ["private.rs", "secret", "/project"] {
            assert!(!out.contains(private) && !log.contains(private));
        }
    }

    #[test]
    fn read_volume_groups_steps_by_turn_and_separates_models() {
        use serde_json::json;
        let root = Path::new("/project");
        let mut first = ReadTracker::new();
        let mut second = ReadTracker::new();
        let mut reqs = vec![];
        for (model, tracker, step, bytes) in
            [("one", &mut first, 0, 1024), ("one", &mut second, 0, 4096)]
        {
            let mut r = request(None, None);
            r.model = model.into();
            r.tools.push(tracker.record(
                root,
                step,
                &call("grep", json!({"context":2})),
                &"a".repeat(bytes),
                false,
            ));
            reqs.push(r);
        }
        let mut r = request(None, None);
        r.model = "one".into();
        r.tools.push(first.record(
            root,
            1,
            &call("read", json!({"symbol":"x"})),
            &"x".repeat(1024),
            false,
        ));
        reqs.push(r);
        let mut r = request(None, None);
        r.model = "two".into();
        r.tools.push(ReadTracker::new().record(
            root,
            0,
            &call("run", json!({"command":"sed -n '1p' secret"})),
            &"b".repeat(1024),
            false,
        ));
        reqs.push(r);
        let out = summary(&reqs);
        let (one, two) = out.split_once("two: ").unwrap();
        assert!(
            one.contains("grep+context 2 (5.0 KiB)") && one.contains("symbol 1 (1.0 KiB)"),
            "{out}"
        );
        assert!(
            one.contains("3.0 KiB (2 turns)") && !one.contains("shell read"),
            "{out}"
        );
        assert!(two.contains("shell read (est.) 1 (1.0 KiB)") && !out.contains("secret"));
    }

    #[test]
    fn shell_estimate_detects_reader_commands_and_skips_common_edits() {
        for cmd in [
            "sed -n '4,9p' a",
            "cd src && cat main.rs",
            "cat a | head -10",
            "head -20 main.rs",
            "false || tail log",
            "/usr/bin/tail log",
        ] {
            assert_eq!(shell_kind(cmd), Some("shell read (est.)"), "{cmd}");
        }
        for cmd in [
            "sed -i 's/X/Y/' a",
            "sed --in-place a",
            "echo cat",
            "git log | head -10",
            "RUSTC_WRAPPER= CARGO_CACHE_RUSTC_INFO=0 cargo test --quiet 2>&1 | tail -30",
            "cargo test | /usr/bin/tail -20",
            "cargo test |& head -20",
            "cargo test",
            "catalog",
        ] {
            assert_eq!(shell_kind(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn diff_modes_are_separate_from_numbered_file_reads() {
        let mut r = request(None, None);
        let mut tracker = ReadTracker::new();
        for args in [
            serde_json::json!({}),
            serde_json::json!({"path":"a"}),
            serde_json::json!({"path":"a","symbol":"f"}),
            serde_json::json!({"path":"a","hunk":[2,3]}),
            serde_json::json!({"path":["a","b"],"context":0}),
            serde_json::json!({"path":["a"],"mode":"patch"}),
            serde_json::json!({"path":"a","mode":"patch"}),
            serde_json::json!({"path":"a","mode":"signatures"}),
        ] {
            r.tools
                .push(tracker.record(Path::new("."), 1, &call("diff", args), "patch", false));
        }
        let out = summary(&[r]);
        for kind in ["overview", "file", "symbol", "hunk", "batch", "signatures"] {
            assert!(out.contains(&format!("diff {kind} 1")), "{out}");
        }
        // A single-element path array is not a batch request.
        assert!(out.contains("diff patch 2"), "{out}");
    }

    #[test]
    fn cut_outputs_are_counted_per_tool() {
        let mut tracker = ReadTracker::new();
        let mut r = request(None, None);
        r.tools.push(tracker.record(
            Path::new("."),
            1,
            &call("read", serde_json::json!({"path":"a"})),
            "[output limit reached; next offset=301]\n",
            false,
        ));
        r.tools.push(tracker.record(
            Path::new("."),
            2,
            &call("read", serde_json::json!({"path":"b"})),
            "…[1200 of 4000 bytes cut here; full output saved to .xarness/tmp/x.txt]\n",
            false,
        ));
        r.tools.push(tracker.record(
            Path::new("."),
            3,
            &call("grep", serde_json::json!({"pattern":"x"})),
            "a.rs:1:x\n",
            false,
        ));
        let out = summary(&[r]);
        assert!(out.contains("read 2, 2 cut"), "{out}");
        // No err/cut suffix between the call count and the byte estimate.
        assert!(out.contains("grep 1, ~"), "{out}");
    }

    #[test]
    fn shell_search_counts_mixed_commands_once_and_skips_filters() {
        assert_eq!(
            shell_kind("git diff src/ | grep foo | head"),
            Some("shell diff (est.)")
        );
        for cmd in [
            "grep -rn needle src | head",
            "cd src && /usr/bin/rg foo",
            "git grep foo",
            "find . -name '*.rs'",
            "cat file; grep needle file",
        ] {
            assert_eq!(shell_kind(cmd), Some("shell search (est.)"), "{cmd}");
        }
        for cmd in [
            "cargo test | grep fail",
            "git log |& rg x",
            "ls |\n grep x",
            "echo grep",
            "cat > test.rs <<'EOF'",
        ] {
            assert_eq!(shell_kind(cmd), None, "{cmd}");
        }
        assert_eq!(shell_kind("cat file | grep x"), Some("shell read (est.)"));
    }

    #[test]
    fn edits_are_grouped_by_mode_and_errors_without_storing_text() {
        let mut r = request(None, None);
        let mut tracker = ReadTracker::new();
        for (name, args, error) in [
            (
                "edit_file",
                serde_json::json!({"start_line":1,"end_line":4}),
                true,
            ),
            ("replace", serde_json::json!({"old_string":"secret"}), false),
            (
                "replace",
                serde_json::json!({"old_string":"secret","replace_all":true}),
                false,
            ),
            ("edit_file", serde_json::json!({"start_line":1}), true),
            ("replace", serde_json::json!({}), true),
        ] {
            r.tools
                .push(tracker.record(Path::new("."), 1, &call(name, args), "", error));
        }
        assert!(!serde_json::to_string(&r).unwrap().contains("secret"));
        let out = summary(&[r]);
        assert!(
            out.contains(
                "edits: edit_file 1, 1 err · edit_file (invalid) 1, 1 err · replace 1 · replace (all) 1 · replace (invalid) 1, 1 err"
            ),
            "{out}"
        );
        assert!(!out.contains("reading turn"));
    }

    #[test]
    fn args_share_the_last_prompt_scale_and_count_once() {
        let mut r = request(Some(200), None);
        r.estimated = 100;
        r.context = BTreeMap::from([
            ("tool_args:run".into(), 30),
            ("tool_args:read".into(), 10),
            ("tool:run".into(), 60),
        ]);
        r.compact = true;
        r.context_calls
            .insert("tool_args:run".into(), ContextCalls { calls: 2, max: 20 });
        r.context_calls
            .insert("tool:run".into(), ContextCalls { calls: 2, max: 55 });
        let out = summary(&[r.clone(), r]);
        assert!(
            out.contains("context of the last request (~200, compaction)"),
            "{out}"
        );
        assert!(
            out.contains("tool_args (~80):\n    run 60 · 2 calls · max 40"),
            "{out}"
        );
        assert!(
            out.contains("tool results (~120):\n    run 120 · 2 calls · max 110"),
            "{out}"
        );
    }

    #[test]
    fn first_cache_is_per_model_and_never_shifts_to_the_first_known_sample() {
        let mut other = request(Some(100), Some(0));
        other.model = "other".into();
        let out = summary(&[
            request(Some(100), None),
            other,
            request(Some(1000), Some(998)),
            request(Some(50), None),
        ]);
        assert!(
            out.contains("first unknown · subsequent 2 (99.8% cached on 1/2 requests)"),
            "{out}"
        );
        let out = summary(&[
            request(Some(100), Some(0)),
            request(Some(200), Some(150)),
            request(Some(300), Some(250)),
        ]);
        assert!(
            out.contains("first 100 · subsequent 100 (80.0% cached)"),
            "{out}"
        );
    }

    #[test]
    fn reasoning_counts_only_reported_samples() {
        let mut r = request(None, None);
        r.completion_tokens = Some(100);
        assert!(!summary(&[r.clone()]).contains("reasoning"));
        let mut zero = r.clone();
        zero.reasoning_tokens = Some(0);
        let mut some = r.clone();
        some.reasoning_tokens = Some(70);
        assert!(
            summary(&[r, zero, some]).contains("completion 300 (reasoning 70 on 2/3 requests)")
        );
    }

    #[test]
    fn cache_unknown_is_distinct_from_reported_zero() {
        for r in [
            request(Some(100), None),
            request(None, Some(0)),
            request(Some(0), Some(0)),
        ] {
            let out = summary(&[r]);
            assert!(out.contains("cached unknown"), "{out}");
            assert!(!out.contains("cached 0%"));
        }
        assert!(summary(&[request(Some(100), Some(0))]).contains("cached 0%"));
    }

    #[test]
    fn cache_percentage_is_weighted_by_reported_prompt_tokens() {
        let out = summary(&[request(Some(100), Some(80)), request(Some(300), Some(120))]);
        assert!(out.contains("cached 50%"), "{out}");
        assert!(!out.contains("on 2/2"));
    }

    #[test]
    fn partial_cache_reporting_uses_only_known_requests_and_shows_coverage() {
        let out = summary(&[request(Some(100), Some(80)), request(Some(900), None)]);
        assert!(
            out.contains("prompt 1.0k (cached 80% on 1/2 requests)"),
            "{out}"
        );
        let mut other = request(Some(100), None);
        other.model = "other".into();
        let out = summary(&[request(Some(100), Some(80)), other]);
        assert!(out.contains("test: 1 requests, prompt 100 (cached 80%)"));
        assert!(out.contains("other: 1 requests, prompt 100 (cached unknown)"));
    }
}
