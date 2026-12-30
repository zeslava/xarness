use std::fmt::Write;
use std::path::Path;

use anyhow::Result;
use globset::Glob;
use ignore::WalkBuilder;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tree_sitter_tags::TagsContext;

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::ports::{Tool, ToolSpec};
use crate::repomap::{self, Def};

pub struct Grep;

#[derive(Deserialize)]
struct Args {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    mode: Mode,
    glob: Option<String>,
    #[serde(default)]
    context: usize,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Content,
    Files,
    Count,
}

const MAX_MATCHES: usize = 50;
const MAX_LINE_CHARS: usize = 200;
// Let a few long hits through without multiplying the budget of a broad search.
const EXTRA_HIT_CHARS: usize = 4096;
const MAX_HIT_CHARS: usize = 1024;
/// Outside the working directory (e.g. `~/.cargo`) a broad path can mean walking a huge tree.
const MAX_FILES_OUTSIDE: usize = 2000;

impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search literals, patterns or unknown names by regex respecting .gitignore. Use mode=files when only paths are needed, count for matching-line counts per file, content for source lines. Filter with path/glob. Up to 50 entries; long hits may be clipped around the first match (…). Prefer find_usages for semantic references.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Rust regex" },
                    "path": { "type": "string", "description": "File or directory (default .)" },
                    "mode": { "type": "string", "enum": ["content", "files", "count"], "description": "Default: content. Counts are matching lines." },
                    "context": { "type": "integer", "minimum": 0, "maximum": 50, "description": "Lines before and after each match in content mode (default 0); overlapping ranges merge" },
                    "glob": { "type": "string", "description": "Glob relative to search directory; *.rs includes nested files" }
                },
                "required": ["pattern"]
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

impl Grep {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: Args = super::parse(args)?;
        anyhow::ensure!(a.context <= 50, "context must be between 0 and 50");
        let re = Regex::new(&a.pattern)?;
        let glob = a
            .glob
            .as_deref()
            .map(Glob::new)
            .transpose()?
            .map(|g| g.compile_matcher());
        let path = a.path.as_deref().unwrap_or(".");
        let base = super::resolve_path(root, path)?;
        // The walk skips unreadable entries, so a wrong path would otherwise read as "no matches".
        if !base.exists() {
            anyhow::bail!("path `{path}` does not exist");
        }
        let mut out = String::new();
        let mut extra = EXTRA_HIT_CHARS;
        let mut count = 0;
        let mut files = 0;
        let outside = !base.starts_with(root);
        let mut cut = false;
        for entry in WalkBuilder::new(&base)
            .sort_by_file_name(|a, b| a.cmp(b))
            .build()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            files += 1;
            if outside && files > MAX_FILES_OUTSIDE {
                cut = true;
                break;
            }
            let candidate = entry
                .path()
                .strip_prefix(&base)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(entry.file_name()));
            if glob.as_ref().is_some_and(|g| !g.is_match(candidate)) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let rel = super::display(root, entry.path());
            if !matches!(a.mode, Mode::Content) {
                let matches = match a.mode {
                    Mode::Files => usize::from(text.lines().any(|line| re.is_match(line))),
                    Mode::Count => text.lines().filter(|line| re.is_match(line)).count(),
                    Mode::Content => unreachable!(),
                };
                if matches > 0 {
                    count += 1;
                    if count <= MAX_MATCHES {
                        match a.mode {
                            Mode::Files => {
                                let _ = writeln!(out, "{rel}");
                            }
                            Mode::Count => {
                                let _ = writeln!(out, "{rel}:{matches}");
                            }
                            Mode::Content => unreachable!(),
                        }
                    }
                }
                continue;
            }
            let mut shown = Vec::new();
            for (i, line) in text.lines().enumerate() {
                if let Some(hit) = re.find(line) {
                    count += 1;
                    if count <= MAX_MATCHES {
                        shown.push((i + 1, line, hit.range()));
                    }
                }
            }
            if shown.is_empty() {
                continue;
            }
            // Parsed only for files with shown matches, so a broad search stays cheap.
            let defs = repomap::languages()
                .for_source(&rel, &text)
                .map(|c| repomap::defs(&mut TagsContext::new(), c, &text))
                .unwrap_or_default();
            let mut lines = text.lines().enumerate().peekable();
            let mut last = 0;
            for (n, line, hit) in shown {
                if a.context > 0 {
                    // Defer trailing context until the next hit so it is never printed twice.
                    while let Some(&(i, nearby)) = lines.peek() {
                        if i + 1 >= n {
                            break;
                        }
                        lines.next();
                        if (last > 0 && i < last + a.context) || n - (i + 1) <= a.context {
                            let _ = writeln!(
                                out,
                                "{rel}-{}-{}",
                                i + 1,
                                super::clip(nearby, MAX_LINE_CHARS)
                            );
                        }
                    }
                    lines.next();
                    last = n;
                }
                let _ = write!(out, "{rel}:{n}:{}", hit_window(line, hit, &mut extra));
                if let Some(d) = enclosing(&defs, n) {
                    let _ = write!(out, "  [in {}:{}-{}]", d.qualified_name, d.start, d.end);
                }
                out.push('\n');
            }
            for (i, line) in lines.take(a.context) {
                if count > MAX_MATCHES && re.is_match(line) {
                    break;
                }
                let _ = writeln!(out, "{rel}-{}-{}", i + 1, super::clip(line, MAX_LINE_CHARS));
            }
        }
        if count > MAX_MATCHES {
            let unit = match a.mode {
                Mode::Content => "matches",
                Mode::Files | Mode::Count => "matching files",
            };
            let _ = writeln!(
                out,
                "[showing {MAX_MATCHES} of {count} {unit}; narrow the pattern, path or glob]"
            );
        }
        if cut {
            let _ = writeln!(
                out,
                "[stopped after {MAX_FILES_OUTSIDE} files outside the working directory; narrow the path to the package you need]"
            );
        }
        Ok(if out.is_empty() {
            "no matches".into()
        } else {
            out
        })
    }
}

fn hit_window<'a>(
    line: &'a str,
    hit: std::ops::Range<usize>,
    extra: &mut usize,
) -> std::borrow::Cow<'a, str> {
    let limit = MAX_HIT_CHARS.min(MAX_LINE_CHARS + *extra);
    let len = line.chars().take(limit + 1).count();
    *extra -= len.min(limit).saturating_sub(MAX_LINE_CHARS);
    if len <= limit {
        return line.into();
    }

    // Scan only near the hit, even on a single minified line.
    let room = limit - line[hit.clone()].chars().take(limit).count();
    let right = line[hit.end..].chars().take(room / 2).count();
    let start = line[..hit.start]
        .char_indices()
        .rev()
        .nth(room - right)
        .map_or(0, |(i, c)| i + c.len_utf8());
    let window = super::clip(&line[start..], limit);
    if start == 0 {
        window
    } else {
        format!("…{window}").into()
    }
}

/// The innermost definition around `line`, named the way `read` accepts it.
fn enclosing(defs: &[Def], line: usize) -> Option<&Def> {
    defs.iter()
        .filter(|d| d.start <= line && line <= d.end)
        .min_by_key(|d| d.end - d.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(root: &crate::adapters::lsp::tests::Workspace, path: &str, text: &str) {
        std::fs::create_dir_all(root.0.join(path).parent().unwrap()).unwrap();
        root.file(path, text);
    }

    #[test]
    fn long_hits_share_extra_space_across_files() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let line = format!("{}hit", "я".repeat(709));
        file(&root, "a.txt", &format!("{line}\n").repeat(8));
        file(&root, "b.txt", &line);
        let out = Grep.call(json!({"pattern":"hit"}), &root.0).unwrap();
        assert_eq!(out.matches(&line).count(), 8);
        assert!(out.ends_with(&format!("b.txt:1:…{}hit\n", "я".repeat(197))));
    }

    #[test]
    fn clipped_hits_center_on_first_match_and_use_space_at_edges() {
        let re = Regex::new("命中").unwrap();
        let render =
            |line: &str| hit_window(line, re.find(line).unwrap().range(), &mut 0).into_owned();
        let pad = "а".repeat(300);
        assert_eq!(
            render(&format!("命中{pad}")),
            format!("命中{}…", "а".repeat(198))
        );
        assert_eq!(
            render(&format!("{pad}命中{pad}命中")),
            format!("…{0}命中{0}…", "а".repeat(99))
        );
        assert_eq!(
            render(&format!("{pad}命中!")),
            format!("…{}命中!", "а".repeat(197))
        );
        let long = Regex::new("а+").unwrap();
        let line = format!("x{pad}");
        assert_eq!(
            hit_window(&line, long.find(&line).unwrap().range(), &mut 0),
            format!("…{}…", "а".repeat(200))
        );
    }

    #[test]
    fn match_reports_innermost_qualified_definition_range() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(&root, "a.rs", "impl A {\n fn go() {\n  hit();\n }\n}\n");
        let out = Grep.call(json!({"pattern":"hit"}), &root.0).unwrap();
        assert_eq!(out, "a.rs:3:  hit();  [in A::go:2-4]\n");
    }

    #[test]
    fn context_merges_overlaps_and_preserves_hits_and_counts() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(
            &root,
            "a.rs",
            "fn f() {\n hit();\n nearby();\n hit();\n}\n// omit\n// before\n// hit\n",
        );
        let out = Grep
            .call(json!({"pattern":"hit","context":1}), &root.0)
            .unwrap();
        assert_eq!(
            out,
            "a.rs-1-fn f() {\na.rs:2: hit();  [in f:1-5]\na.rs-3- nearby();\na.rs:4: hit();  [in f:1-5]\na.rs-5-}\na.rs-7-// before\na.rs:8:// hit\n"
        );
        assert_eq!(
            Grep.call(json!({"pattern":"hit","mode":"count","context":3}), &root.0)
                .unwrap(),
            "a.rs:3\n"
        );
        file(&root, "many.txt", &"hit\n".repeat(60));
        let out = Grep
            .call(
                json!({"path":"many.txt","pattern":"hit","context":2}),
                &root.0,
            )
            .unwrap();
        assert_eq!(out.lines().count(), 51);
        assert!(out.contains("showing 50 of 60 matches"));
    }

    #[test]
    fn modes_return_source_paths_or_matching_line_counts() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(
            &root,
            "a.rs",
            "fn find() {\n    hit(); hit();\n    hit();\n}\n",
        );
        file(&root, "nested/b.txt", "hit\nmiss\n");
        file(&root, "empty.txt", "miss\n");
        let tool = Grep;
        let content = tool.call(json!({"pattern":"hit"}), &root.0).unwrap();
        assert!(
            content.contains("a.rs:2:    hit(); hit();  [in find:1-4]"),
            "{content}"
        );
        assert!(content.contains("a.rs:3:    hit();  [in find:1-4]"));
        assert_eq!(
            tool.call(json!({"pattern":"hit", "mode":"files"}), &root.0)
                .unwrap(),
            "a.rs\nnested/b.txt\n"
        );
        assert_eq!(
            tool.call(json!({"pattern":"hit", "mode":"count"}), &root.0)
                .unwrap(),
            "a.rs:2\nnested/b.txt:1\n"
        );
    }

    #[test]
    fn file_globs_filter_nested_paths_and_explicit_files() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(&root, "src/a.rs", "hit\n");
        file(&root, "src/deep/b.rs", "hit\n");
        file(&root, "src/c.txt", "hit\n");
        let tool = Grep;
        for glob in ["*.rs", "**/*.rs"] {
            let out = tool
                .call(
                    json!({"pattern":"hit", "path":"src", "glob":glob, "mode":"files"}),
                    &root.0,
                )
                .unwrap();
            assert_eq!(out, "src/a.rs\nsrc/deep/b.rs\n");
        }
        assert_eq!(
            tool.call(
                json!({"pattern":"hit", "glob":"src/**/*.rs", "mode":"count"}),
                &root.0
            )
            .unwrap(),
            "src/a.rs:1\nsrc/deep/b.rs:1\n"
        );
        assert_eq!(
            tool.call(
                json!({"pattern":"hit", "path":"src/a.rs", "glob":"*.rs", "mode":"files"}),
                &root.0
            )
            .unwrap(),
            "src/a.rs\n"
        );
        assert_eq!(
            tool.call(json!({"pattern":"hit", "glob":"*.md"}), &root.0)
                .unwrap(),
            "no matches"
        );
        assert!(
            tool.call(json!({"pattern":"hit", "glob":"["}), &root.0)
                .is_err()
        );
    }

    #[test]
    fn limits_count_entries_in_each_mode_without_truncating_per_file_counts() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(&root, "many.txt", &"hit\n".repeat(80));
        let tool = Grep;
        let content = tool.call(json!({"pattern":"hit"}), &root.0).unwrap();
        assert!(content.contains("showing 50 of 80 matches"));
        assert_eq!(
            tool.call(json!({"pattern":"hit", "mode":"count"}), &root.0)
                .unwrap(),
            "many.txt:80\n"
        );
        for n in 0..55 {
            file(&root, &format!("file{n:02}.txt"), "hit\n");
        }
        for mode in ["files", "count"] {
            let out = tool
                .call(json!({"pattern":"hit", "mode":mode}), &root.0)
                .unwrap();
            assert!(out.contains("showing 50 of 56 matching files"), "{out}");
            assert_eq!(out.lines().count(), 51);
        }
    }

    #[test]
    fn globs_do_not_bypass_ignore_rules() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        file(&root, ".git/HEAD", "ref: refs/heads/main\n");
        file(&root, ".gitignore", "ignored.rs\n");
        file(&root, "ignored.rs", "hit\n");
        file(&root, "kept.rs", "hit\n");
        for mode in ["content", "files", "count"] {
            let out = Grep
                .call(
                    json!({"pattern":"hit", "glob":"*.rs", "mode":mode}),
                    &root.0,
                )
                .unwrap();
            assert!(out.contains("kept.rs"));
            assert!(!out.contains("ignored.rs"));
        }
    }
}
