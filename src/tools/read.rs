use std::path::Path;

use super::symbol;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::ports::{Tool, ToolSpec};

pub struct Read;

/// Retained for subagents explicitly restricted to the old file-only tool.
pub struct ReadFile;

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    symbol: Option<symbol::Names>,
    #[serde(default)]
    outline: bool,
    offset: Option<usize>,
    limit: Option<usize>,
    column: Option<usize>,
}

const OUTLINE_THRESHOLD: usize = 4096;
// For a continued line, leave room for its number even at the smallest agent budget.
const MAX_LINE_BYTES: usize = super::MIN_TOOL_OUTPUT - 22;

impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read files or definitions. Give path, symbol, or both. Prefer symbol for known names. Path alone shows an outline for structured files over 4096 bytes, otherwise text. For source lines use offset and optional limit instead of symbol or outline. Truncated results include the next offset and, for partial lines, column.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File, or directory for symbol search (default: project root)" },
                    "symbol": { "anyOf": [{"type":"string"}, {"type":"array", "items":{"type":"string"}, "minItems":1}], "description":"Exact definition name, qualified name (Type::method), Markdown heading, or list of these" },
                    "outline": { "type":"boolean", "description":"List definitions and line ranges for a file without bodies" },
                    "offset": { "type": "integer", "description": "1-based line to start from" },
                    "limit": { "type": "integer", "description": "Max lines to return (default: through end of file, subject to output budget)" },
                    "column": { "type": "integer", "minimum": 1, "description": "1-based Unicode character column in the starting line (default 1); use the returned continuation for long lines" }
                }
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

impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file with 1-based line numbers. Pass only path for the whole file, or offset and limit for a specific range. Truncated results include the next offset and, for partial lines, column.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the working directory" },
                    "offset": { "type": "integer", "description": "1-based line to start from" },
                    "limit": { "type": "integer", "description": "Max lines to return (default: through end of file, subject to output budget)" },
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

impl Read {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: Args = super::parse(args)?;
        let range = a.offset.is_some() || a.limit.is_some() || a.column.is_some();
        let path = a.path.as_deref().unwrap_or(".");
        ensure!(!path.trim().is_empty(), "path cannot be empty");
        if let Some(names) = &a.symbol {
            ensure!(
                !range && !a.outline,
                "use symbol without outline or line ranges"
            );
            return symbol::lookup(root, path, names);
        }
        ensure!(a.path.is_some(), "provide path or symbol");
        ensure!(!a.outline || !range, "use outline without line ranges");
        let file = super::resolve_path(root, path)?;
        ensure!(
            !file.is_dir(),
            "pass symbol to search a directory, or use list_dir"
        );
        let text = std::fs::read_to_string(file).with_context(|| format!("reading {path}"))?;
        if !range && (a.outline || text.len() > OUTLINE_THRESHOLD) {
            if let Some(list) = symbol::file_outline(path, &text) {
                return Ok(list);
            }
            ensure!(
                !a.outline,
                "no outline available for {path}; use offset=1 for text"
            );
        }
        Ok(lines(&text, &a))
    }
}

impl ReadFile {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: Args = super::parse(args)?;
        let path = a.path.as_deref().context("provide path")?;
        let file = super::resolve_path(root, path)?;
        let text = std::fs::read_to_string(file).with_context(|| format!("reading {path}"))?;
        Ok(lines(&text, &a))
    }
}

fn lines(text: &str, a: &Args) -> String {
    let start = a.offset.unwrap_or(1).max(1);
    let limit = a.limit.unwrap_or(usize::MAX);
    let total = text.lines().count();
    let column = a.column.unwrap_or(1).max(1);
    let mut out = String::new();
    let mut shown_end = start - 1;
    for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
        if out.len() >= super::MAX_TOOL_OUTPUT {
            break;
        }
        let first_column = if i == start - 1 { column } else { 1 };
        let begin = line
            .char_indices()
            .nth(first_column - 1)
            .map_or(line.len(), |(byte, _)| byte);
        let rest = &line[begin..];
        let n = i + 1;
        shown_end = n;
        if rest.len() > MAX_LINE_BYTES && (text.len() > OUTLINE_THRESHOLD || first_column > 1) {
            let end = rest.floor_char_boundary(MAX_LINE_BYTES);
            out.push_str(&format!("{n:>5}\t{}\n", &rest[..end]));
            out.push_str(&format!(
                "[showing lines {start}–{n} of {total}, line {n} incomplete; next offset={n} column={}]\n",
                first_column + rest[..end].chars().count()
            ));
            return out;
        }
        out.push_str(&format!("{n:>5}\t{rest}\n"));
    }
    if !out.is_empty() && shown_end < total {
        out.push_str(&format!(
            "[showing lines {start}–{shown_end} of {total}; next offset={}]\n",
            shown_end + 1
        ));
    }
    if out.is_empty() {
        out.push_str("(empty)");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_outline_respects_byte_threshold_and_explicit_ranges() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let body = "fn work() {\n    execute();\n}\n//";
        let small = format!("{body}{}", "a".repeat(4096 - body.len()));
        root.file("small.rs", &small);
        root.file("large.rs", &format!("{small}x"));
        root.file("empty.rs", &"// text\n".repeat(600));
        root.file("log.txt", &"log\n".repeat(1100));
        let read = |args| Read.call(args, &root.0).unwrap();
        assert!(
            read(json!({"path":"small.rs"}))
                .ends_with(&format!("{}\n", small.lines().last().unwrap()))
        );
        for args in [
            json!({"path":"small.rs","outline":true}),
            json!({"path":"large.rs"}),
        ] {
            let out = read(args);
            assert!(out.lines().next().unwrap().contains(", 4 lines]"), "{out}");
            assert!(out.contains("1-3 fn work()"), "{out}");
            assert!(!out.contains("execute();"));
        }
        assert!(
            read(json!({"path":"large.rs","offset":2,"limit":1}))
                .starts_with("    2\t    execute();")
        );
        assert!(read(json!({"path":"large.rs","symbol":"work"})).contains("execute();"));
        assert!(read(json!({"path":"empty.rs"})).starts_with("    1\t// text"));
        assert!(read(json!({"path":"log.txt"})).ends_with(" 1100\tlog\n"));
    }

    #[test]
    fn project_lookup_disambiguates_each_query_and_scopes_to_directory() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        std::fs::create_dir(root.0.join("src")).unwrap();
        root.file(
            "src/a.rs",
            "struct A;\nimpl A {\n fn go() {\n  left();\n }\n}\nfn unique() { found(); }\n",
        );
        root.file("b.rs", "fn go() {\n right();\n}\n");
        root.file("doc.md", "# Some heading\nwords\n");
        let read = |args| Read.call(args, &root.0).unwrap();
        let out = read(json!({"symbol":["go","unique","missing","Some heading"]}));
        assert!(
            out.contains("src/a.rs:3-5") && out.contains("b.rs:1-3"),
            "{out}"
        );
        assert!(
            out.contains("found();")
                && out.contains("words")
                && out.contains("no definition `missing`"),
            "{out}"
        );
        assert!(!out.contains("left();") && !out.contains("right();"));
        assert!(read(json!({"symbol":"A::go"})).contains("left();"));
        assert!(read(json!({"path":"src","symbol":"go"})).contains("left();"));
        assert!(read(json!({"path":"b.rs","symbol":"go"})).contains("right();"));
        assert!(
            Read.call(json!({"symbol":"absent"}), &root.0)
                .unwrap_err()
                .to_string()
                .contains("grep")
        );
    }

    #[test]
    fn ambiguous_methods_in_one_file_return_signatures_without_bodies() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file(
            "a.rs",
            "impl A {\n fn run() { left(); }\n}\nimpl B {\n fn run() { right(); }\n}\n",
        );
        let out = Read
            .call(json!({"path":"a.rs","symbol":"run"}), &root.0)
            .unwrap();
        assert!(out.contains("A::run") && out.contains("B::run"), "{out}");
        assert!(!out.contains("left()") && !out.contains("right()"));
    }

    #[test]
    fn project_heading_does_not_pull_in_code_for_individual_words() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("guide.md", "# Using read\nSee examples.\n");
        root.file("a.rs", "fn read() { load(); }\n");
        let out = Read.call(json!({"symbol":"Using read"}), &root.0).unwrap();
        assert!(
            out.contains("See examples.") && !out.contains("load()"),
            "{out}"
        );
        let out = Read
            .call(json!({"symbol":["Using read", "read", "read"]}), &root.0)
            .unwrap();
        assert!(out.contains("See examples."));
        assert_eq!(out.matches("load()").count(), 1);
    }

    #[test]
    fn invalid_selectors_do_not_fall_back_to_broad_reads() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("a.rs", "fn f() {}\n");
        for args in [
            json!({}),
            json!({"path":"."}),
            json!({"symbol":[]}),
            json!({"symbol":" "}),
            json!({"path":"a.rs","symbol":"f","limit":1}),
            json!({"path":"a.rs","symbol":"f","outline":true}),
            json!({"path":"a.rs","outline":true,"offset":2}),
        ] {
            assert!(Read.call(args, &root.0).is_err());
        }
    }

    #[test]
    fn path_alone_reads_past_300_lines_and_500_characters() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let line = "a".repeat(800);
        root.file(
            "source.txt",
            &format!("{}{line}\nlast\n", "short\n".repeat(300)),
        );
        let out = Read.call(json!({"path":"source.txt"}), &root.0).unwrap();
        assert!(out.ends_with(&format!("  301\t{line}\n  302\tlast\n")));
        assert_eq!(out.lines().count(), 302);
    }

    #[test]
    fn long_lines_continue_at_unicode_columns_without_skipping_source() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let long = format!("a{}", "я🦀".repeat(1600));
        root.file("source.txt", &format!("first\n{long}\nlast\n"));
        let tool = Read;
        let first = tool.call(json!({"path":"source.txt"}), &root.0).unwrap();
        assert!(first.starts_with("    1\tfirst\n    2\t"));
        assert!(first.contains("line 2 incomplete; next offset=2 column=1327"));
        assert!(!first.contains("last"));
        let second = tool
            .call(
                json!({"path":"source.txt", "offset":2, "column":1327}),
                &root.0,
            )
            .unwrap();
        assert!(second.contains("line 2 incomplete; next offset=2 column=2653"));
        let third = tool
            .call(
                json!({"path":"source.txt", "offset":2, "column":2653}),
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
        let tool = Read;
        let out = tool
            .call(json!({"path":"source.txt", "offset":2, "limit":1}), &root.0)
            .unwrap();
        assert_eq!(out, "    2\ttwo\n[showing lines 2–2 of 3; next offset=3]\n");
        for args in [
            json!({"path":"source.txt", "offset":10}),
            json!({"path":"source.txt", "limit":0}),
        ] {
            assert_eq!(tool.call(args, &root.0).unwrap(), "(empty)");
        }
    }
}
