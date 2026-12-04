use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::ports::{Tool, ToolSpec};

pub struct ReadFile;

#[derive(Deserialize)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    column: Option<usize>,
}

const DEFAULT_LIMIT: usize = 300;
const MAX_LINE_CHARS: usize = 500;

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read text with 1-based line numbers (default 300 lines). Stops after a partial long line with exact offset/column to continue. For definition bodies, prefer read_symbol. Use offset/limit for known ranges; grep can locate unknown text. Read only when existing results lack details needed to answer.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the working directory" },
                    "offset": { "type": "integer", "description": "1-based line to start from" },
                    "limit": { "type": "integer", "description": "Max lines to return (default 300)" },
                    "column": { "type": "integer", "minimum": 1, "description": "1-based Unicode character column in the starting line (default 1); use the returned continuation for long lines" }
                },
                "required": ["path"]
            }),
        }
    }

    fn mutating(&self) -> bool {
        false
    }

    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, Result<String>> {
        future::ready(self.call(args, root)).boxed()
    }
}

impl ReadFile {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: Args = super::parse(args)?;
        let path = super::resolve_path(root, &a.path)?;
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", a.path))?;
        let start = a.offset.unwrap_or(1).max(1);
        let limit = a.limit.unwrap_or(DEFAULT_LIMIT);
        let total = text.lines().count();
        let column = a.column.unwrap_or(1).max(1);
        let mut out = String::new();
        for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
            let first_column = if i == start - 1 { column } else { 1 };
            let begin = line
                .char_indices()
                .nth(first_column - 1)
                .map_or(line.len(), |(byte, _)| byte);
            let rest = &line[begin..];
            let n = i + 1;
            if let Some((end, _)) = rest.char_indices().nth(MAX_LINE_CHARS) {
                out.push_str(&format!("{n:>5}\t{}\n", &rest[..end]));
                out.push_str(&format!(
                    "[showing lines {start}–{n} of {total}, line {n} incomplete; use offset={n} column={} to continue]\n",
                    first_column + MAX_LINE_CHARS
                ));
                return Ok(out);
            }
            out.push_str(&format!("{n:>5}\t{rest}\n"));
        }
        let shown_end = (start - 1).saturating_add(limit).min(total);
        if !out.is_empty() && shown_end < total {
            out.push_str(&format!(
                "[showing lines {start}–{shown_end} of {total}; use offset={} to continue]\n",
                shown_end + 1
            ));
        }
        if out.is_empty() {
            out.push_str("(empty)");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_continue_at_unicode_columns_without_skipping_source() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let long = "я🦀".repeat(620);
        root.file("source.txt", &format!("first\n{long}\nlast\n"));
        let tool = ReadFile;
        let first = tool.call(json!({"path":"source.txt"}), &root.0).unwrap();
        assert!(first.starts_with("    1\tfirst\n    2\t"));
        assert!(first.contains("line 2 incomplete; use offset=2 column=501"));
        assert!(!first.contains("last"));
        let second = tool
            .call(
                json!({"path":"source.txt", "offset":2, "column":501}),
                &root.0,
            )
            .unwrap();
        assert!(second.contains("line 2 incomplete; use offset=2 column=1001"));
        let third = tool
            .call(
                json!({"path":"source.txt", "offset":2, "column":1001}),
                &root.0,
            )
            .unwrap();
        assert!(third.ends_with("    3\tlast\n"));
        let mut restored = String::new();
        for part in [&first, &second, &third] {
            for line in part.lines() {
                if let Some((number, text)) = line.split_once('\t')
                    && number.trim() == "2"
                {
                    restored.push_str(text);
                }
            }
        }
        assert_eq!(restored, long);
    }

    #[test]
    fn line_ranges_and_empty_ranges_preserve_their_offsets() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("source.txt", "one\ntwo\nthree\n");
        let tool = ReadFile;
        let out = tool
            .call(json!({"path":"source.txt", "offset":2, "limit":1}), &root.0)
            .unwrap();
        assert_eq!(
            out,
            "    2\ttwo\n[showing lines 2–2 of 3; use offset=3 to continue]\n"
        );
        for args in [
            json!({"path":"source.txt", "offset":10}),
            json!({"path":"source.txt", "limit":0}),
        ] {
            assert_eq!(tool.call(args, &root.0).unwrap(), "(empty)");
        }
    }
}
