use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use tree_sitter_tags::TagsContext;

use futures::FutureExt;
use futures::future::{self, BoxFuture};

use crate::domain::ports::{Tool, ToolSpec};
use crate::repomap::{self, Def};

pub struct ReadSymbol;

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    #[serde(alias = "name")]
    symbol: Option<Names>,
}

/// Small models send either a list, one comma- or space-separated string, or a list stringified
/// as JSON (`["a", "b"]`). Markdown headings instead keep their exact text.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Names {
    One(String),
    Many(Vec<String>),
}

impl Names {
    fn exact_queries(&self) -> Vec<&str> {
        match self {
            Names::One(s) => vec![s.trim()],
            Names::Many(v) => v
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    fn for_path(&self, path: &str) -> Vec<&str> {
        if is_markdown(path) {
            self.exact_queries()
        } else {
            self.queries()
        }
    }

    // Prefer an exact heading over incidental code matches for its individual words.
    fn resolved<'a>(&'a self, seen: &[&str]) -> Vec<&'a str> {
        self.exact_queries()
            .into_iter()
            .flat_map(|query| {
                if seen.contains(&query) {
                    return vec![query];
                }
                let parts: Vec<_> = query
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .map(|s| s.trim_matches(|c: char| "[]\"'`".contains(c)))
                    .filter(|s| !s.is_empty())
                    .collect();
                if parts.iter().any(|part| seen.contains(part)) {
                    parts
                } else {
                    vec![query]
                }
            })
            .collect()
    }

    fn queries(&self) -> Vec<&str> {
        let sep = |c: char| c == ',' || c.is_whitespace();
        let parts: Vec<&str> = match self {
            Names::One(s) => s.split(sep).collect(),
            Names::Many(v) => v.iter().flat_map(|s| s.split(sep)).collect(),
        };
        parts
            .into_iter()
            .map(|s| s.trim_matches(|c: char| "[]\"'`".contains(c)))
            .filter(|s| !s.is_empty())
            .collect()
    }
}

const MAX_NAMES_LISTED: usize = 100;
const SMALL_FILE_LINES: usize = 150;

impl Tool for ReadSymbol {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_symbol".into(),
            description: "Read code by name, including docs and line numbers. Use first for known definitions. Omit path to search the project. Batch related names or Markdown headings."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "symbol": {
                        "anyOf": [{"type":"string"}, {"type":"array","items":{"type":"string"},"minItems":1}],
                        "description": "Exact name, Type::method, Markdown heading, or list"
                    },
                    "path": {"type":"string","description":"File or directory (default project root)"}
                },
                "required": ["symbol"]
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

impl ReadSymbol {
    fn call(&self, args: Value, root: &Path) -> Result<String> {
        let a: Args = super::parse(args)?;
        if let Some(names) = a.symbol {
            return lookup(root, a.path.as_deref().unwrap_or("."), &names);
        }
        // Older read_symbol calls with only a file path requested a preview.
        let path = a.path.context("provide symbol")?;
        let file = super::resolve_path(root, &path)?;
        if file.is_dir() {
            bail!("provide symbol to search a directory");
        }
        let config = repomap::languages()
            .for_path(&path)
            .context("unsupported language for preview")?;
        let src = std::fs::read_to_string(file).with_context(|| format!("reading {path}"))?;
        if src.lines().count() <= SMALL_FILE_LINES {
            return Ok(numbered(&src));
        }
        Ok(outline(&repomap::defs(
            &mut TagsContext::new(),
            config,
            &src,
        )))
    }
}

pub(super) fn file_outline(path: &str, text: &str) -> Option<String> {
    let config = repomap::languages().for_source(path, text)?;
    let defs = repomap::defs(&mut TagsContext::new(), config, text);
    let example = defs
        .iter()
        .find(|d| d.parent.is_some() && d.name != d.qualified_name)
        .or_else(|| defs.first())?;
    let path = json!(path);
    let name = json!(example.qualified_name);
    let lines = if config.language == tree_sitter_md::LANGUAGE.into() {
        format!(" For text use read(path={path}, offset=1) with optional limit.")
    } else {
        String::new()
    };
    Some(format!(
        "[outline of {path}, {} lines] Read relevant definitions by name, e.g. read_symbol(path={path}, symbol={name}).{lines}\n{}",
        text.lines().count(),
        outline(&defs)
    ))
}

pub(super) fn lookup(root: &Path, path: &str, names: &Names) -> Result<String> {
    if !names.exact_queries().iter().any(|q| !q.is_empty()) {
        bail!("provide a non-empty symbol");
    }
    let file = super::resolve_path(root, path)?;
    if file.is_dir() {
        return search_dir(&file, root, names, path);
    }
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {path}"))?;
    let Some(config) = repomap::languages().for_source(path, &text) else {
        bail!("unsupported language for {path}; use grep or read with offset");
    };
    let defs = repomap::defs(&mut TagsContext::new(), config, &text);
    let mut results = Matches::default();
    results.add(path.to_owned(), text, defs, names.for_path(path));
    results.render(names, path)
}

/// Keep source only for the first hit of each query. Later matches need just a
/// location and declaration. Group unique queries by file to merge overlapping bodies.
#[derive(Default)]
struct Matches<'a> {
    candidates: BTreeMap<&'a str, Vec<String>>,
    files: Vec<MatchedFile<'a>>,
}

struct MatchedFile<'a> {
    path: String,
    text: String,
    defs: Vec<Def>,
    queries: Vec<&'a str>,
}

impl<'a> Matches<'a> {
    fn add(&mut self, path: String, text: String, defs: Vec<Def>, mut queries: Vec<&'a str>) {
        let mut first = Vec::new();
        queries.sort_unstable();
        queries.dedup();
        for query in queries {
            for d in defs.iter().filter(|d| matches(d, query)) {
                let hits = self.candidates.entry(query).or_default();
                if hits.is_empty() {
                    first.push(query);
                }
                hits.push(format!("{path}:{}-{} {}", d.start, d.end, signature(d)));
            }
        }
        if !first.is_empty() {
            self.files.push(MatchedFile {
                path,
                text,
                defs,
                queries: first,
            });
        }
    }

    fn render(self, names: &Names, scope: &str) -> Result<String> {
        let seen: Vec<_> = self.candidates.keys().copied().collect();
        let mut requested = names.resolved(&seen);
        requested.sort_unstable();
        requested.dedup();
        let mut parts = Vec::new();
        for MatchedFile {
            path,
            text,
            defs,
            mut queries,
        } in self.files
        {
            queries.retain(|q| requested.contains(q) && self.candidates[q].len() == 1);
            if !queries.is_empty() {
                parts.push(source(&text, &defs, &queries, &path)?);
            }
        }
        for (query, hits) in self.candidates {
            if requested.contains(&query) && hits.len() > 1 {
                parts.push(format!(
                    "[ambiguous `{query}`; specify path, qualified symbol or line range]\n{}\n",
                    hits.join("\n")
                ));
            }
        }
        let missing = requested
            .into_iter()
            .filter(|q| !seen.contains(q))
            .map(|q| format!("`{q}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if parts.is_empty() {
            bail!("no definition {missing} under {scope}; try grep");
        }
        if !missing.is_empty() {
            parts.push(format!("[no definition {missing} under {scope}]\n"));
        }
        Ok(parts.join("\n"))
    }
}

fn search_dir(dir: &Path, root: &Path, names: &Names, dir_arg: &str) -> Result<String> {
    let langs = repomap::languages();
    let mut ctx = TagsContext::new();
    let mut results = Matches::default();
    let files = WalkBuilder::new(dir)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()));
    for entry in files {
        let path = super::display(root, entry.path());
        let Some(config) = langs.for_path(&path) else {
            continue;
        };
        let Ok(src) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let queries = names.for_path(&path);
        // Code tags take their names from the source. Skip parsing files that
        // cannot contain even the last component of any requested name.
        if !is_markdown(&path)
            && !queries.iter().any(|q| {
                let leaf = q.rsplit([':', '.']).next().unwrap_or(q);
                src.contains(leaf)
            })
        {
            continue;
        }
        let defs = repomap::defs(&mut ctx, config, &src);
        results.add(path, src, defs, queries);
    }
    results.render(names, dir_arg)
}

fn numbered(src: &str) -> String {
    src.lines()
        .enumerate()
        .map(|(i, l)| format!("{:>5}\t{l}\n", i + 1))
        .collect()
}

pub(super) fn signature(d: &Def) -> String {
    let mut text = d.declaration();
    // A one-line function can include its implementation in the tag's header.
    if d.start == d.end
        && !d.text.starts_with('#')
        && let Some((prefix, _)) = text.split_once('{')
        && prefix.contains(')')
    {
        text.truncate(prefix.trim_end().len());
    }
    text
}

pub(super) fn outline(defs: &[Def]) -> String {
    if defs.is_empty() {
        return "(no definitions)".into();
    }
    defs.iter()
        .map(|d| {
            let indent = if d.parent.is_some() { "    " } else { "" };
            format!("{indent}{}-{} {}\n", d.start, d.end, signature(d))
        })
        .collect()
}

fn source_range(path: &str, lines: &[&str], d: &Def) -> (usize, usize) {
    let hash_comments = matches!(
        Path::new(path).extension().and_then(|e| e.to_str()),
        Some("py" | "pyi" | "sh" | "bash")
    );
    let mut start = d.start;
    while !is_markdown(path) && start > 1 && is_preamble(lines[start - 2], hash_comments) {
        start -= 1;
    }
    (start, d.end)
}

pub(super) fn replacement_range(path: &str, src: &str, name: &str) -> Result<(usize, usize)> {
    let config = repomap::languages()
        .for_path(path)
        .context("unsupported language; use replace")?;
    let defs = repomap::navigation_defs(&mut TagsContext::new(), config, src);
    let mut found = defs.iter().filter(|d| d.qualified_name == name);
    let d = found
        .next()
        .context("definition not found; read the symbol again")?;
    if found.next().is_some() {
        bail!("ambiguous definition; use replace with unique context");
    }
    if let Some(bytes) = &d.node_bytes {
        let before = src[..bytes.start].rsplit('\n').next().unwrap_or("").trim();
        let after = src[bytes.end..].split('\n').next().unwrap_or("").trim();
        if !before.is_empty() || !after.is_empty() {
            bail!("definition shares a line with other text; use replace");
        }
    }
    Ok(source_range(path, &src.lines().collect::<Vec<_>>(), d))
}

fn source(src: &str, defs: &[Def], queries: &[&str], path: &str) -> Result<String> {
    let mut found: Vec<&Def> = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    for &query in queries {
        let mut matched = false;
        for d in defs.iter().filter(|d| matches(d, query)) {
            matched = true;
            if !found.iter().any(|f| f.line == d.line) {
                found.push(d);
            }
        }
        if !matched {
            missing.push(query);
        }
    }
    let not_found = (!missing.is_empty()).then(|| {
        let mut names: Vec<&str> = defs.iter().map(|d| d.qualified_name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        names.truncate(MAX_NAMES_LISTED);
        format!(
            "no definition {} in {path}; defined there: {}",
            missing
                .iter()
                .map(|q| format!("`{q}`"))
                .collect::<Vec<_>>()
                .join(", "),
            names.join(", ")
        )
    });
    if found.is_empty() {
        bail!(not_found.unwrap_or_else(|| "no name given".into()));
    }

    let lines: Vec<&str> = src.lines().collect();
    let mut ranges: Vec<_> = found
        .iter()
        .map(|d| source_range(path, &lines, d))
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some((_, last)) = merged.last_mut()
            && start <= *last + 1
        {
            *last = (*last).max(end);
        } else {
            merged.push((start, end));
        }
    }
    let mut out = String::new();
    for (start, end) in merged {
        if !out.is_empty() {
            out.push('\n');
        }
        let mut names: Vec<_> = found
            .iter()
            .filter(|d| start <= d.start && d.end <= end)
            .map(|d| d.qualified_name.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        out.push_str(&format!("{path}:{start}-{end} [{}]\n", names.join(", ")));
        for n in start..=end {
            let line = lines.get(n - 1).copied().unwrap_or("");
            out.push_str(&format!("{n:>5}\t{line}\n"));
        }
    }
    if let Some(note) = not_found {
        out.push_str(&format!("\n[{note}]\n"));
    }
    Ok(out)
}

pub(super) fn is_markdown(path: &str) -> bool {
    matches!(
        Path::new(path).extension().and_then(|e| e.to_str()),
        Some("md" | "markdown")
    )
}

pub(super) fn matches(d: &Def, query: &str) -> bool {
    if d.name == query || d.qualified_name == query {
        return true;
    }
    let query = query.replace("::", ".");
    let name = d.qualified_name.replace("::", ".");
    name == query || name.ends_with(&format!(".{query}")) || d.name == query
}

/// Doc comments, attributes and decorators directly above a definition belong to it.
fn is_preamble(line: &str, hash_comments: bool) -> bool {
    let t = line.trim_start();
    t.starts_with("#[")
        || t.starts_with("//")
        || t.starts_with('@')
        || hash_comments && t.starts_with('#')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_outline_keeps_the_text_read_hint() {
        let result = file_outline("guide.md", "# Setup\nInstructions").unwrap();
        assert!(result.contains(r#"read_symbol(path="guide.md", symbol="Setup")"#));
        assert!(result.contains(r#"read(path="guide.md", offset=1)"#));
    }

    const SRC: &str = "struct A;\n\nimpl A {\n    /// Makes one.\n    pub fn new() -> Self {\n        A\n    }\n}\n\nimpl B {\n    fn new() {}\n}\n";

    fn defs() -> Vec<Def> {
        let config = repomap::languages().for_path("x.rs").unwrap();
        repomap::defs(&mut TagsContext::new(), config, SRC)
    }

    #[test]
    fn markdown_reads_whole_sections_by_heading_in_files_and_directories() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("guide.md", "# Guide\n\n## Getting started\nRead this.\n### Подраздел 🦀\nKeep this too.\n\n## Other section\nDo not include this.\n");
        root.file("notes.markdown", "Other title\n===========\nOther body.\n");
        let tool = ReadSymbol;
        for path in ["guide.md", "."] {
            for name in [json!("Getting started"), json!(["Guide.Getting started"])] {
                let out = tool
                    .call(json!({"path": path, "name": name}), &root.0)
                    .unwrap();
                assert!(out.contains("Read this."), "{out}");
                assert!(out.contains("Keep this too."), "{out}");
                assert!(!out.contains("Other section"), "{out}");
                assert!(!out.contains("no definition"), "{out}");
            }
        }
        let out = tool
            .call(
                json!({"path": ".", "name": ["Getting started", "Other title", "Missing heading"]}),
                &root.0,
            )
            .unwrap();
        assert!(out.contains("Other body."), "{out}");
        assert!(out.contains("no definition `Missing heading`"), "{out}");
        let out = tool
            .call(
                json!({"path": "guide.md", "name": "Getting started"}),
                &root.0,
            )
            .unwrap();
        assert!(
            out.starts_with("guide.md:3-7 [Guide.Getting started]"),
            "{out}"
        );
        let map = repomap::build(&root.0).unwrap().text;
        assert!(map.contains("Guide.Getting started"), "{map}");
        assert!(map.contains("Other title"), "{map}");
    }

    #[test]
    fn long_source_lines_remain_verbatim_in_definitions_and_small_files() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let src = format!(
            "fn long() -> &'static str {{ \"{}END\" }}\n",
            "я🦀".repeat(400)
        );
        root.file("long.rs", &src);
        let tool = ReadSymbol;
        let expected = format!("    1\t{src}");
        for args in [
            json!({"path":"long.rs", "name":"long"}),
            json!({"path":"long.rs"}),
            json!({"path":".", "name":"long"}),
        ] {
            let out = tool.call(args, &root.0).unwrap();
            assert!(out.ends_with(&expected), "{out}");
        }
    }

    #[test]
    fn large_definitions_are_complete_and_ambiguous_queries_list_candidates() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let src = format!(
            "fn large() {{\n{}    done();\n}}\n",
            "    step();\n".repeat(450)
        );
        root.file("a.rs", &src);
        root.file("b.rs", &src);
        let tool = ReadSymbol;
        let file = tool
            .call(json!({"path":"a.rs", "name":"large"}), &root.0)
            .unwrap();
        assert_eq!(file.lines().filter(|l| l.contains('\t')).count(), 453);
        assert!(file.ends_with("  452\t    done();\n  453\t}\n"));
        let directory = tool
            .call(json!({"path":".", "name":["large", "missing"]}), &root.0)
            .unwrap();
        assert!(directory.contains("a.rs:1-453 fn large()"));
        assert!(directory.contains("b.rs:1-453 fn large()"));
        assert!(!directory.contains("done();"));
        assert!(directory.contains("[no definition `missing` under .]"));
    }

    #[test]
    fn svelte_reads_named_bodies_and_directory_search_without_template_or_css() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let src = "<script lang=ts>\n// Сохранить название\nconst save = async (name: string) => {\n  return name.trim();\n};\n</script>\n<h1>Keep template out of the result</h1>\n<style>\n".to_string()
            + &".unused { color: red; }\n".repeat(160) + "</style>\n";
        root.file("Title.svelte", &src);
        let tool = ReadSymbol;
        let result = tool
            .call(json!({"path":"Title.svelte","name":"save"}), &root.0)
            .unwrap();
        assert_eq!(
            result,
            "Title.svelte:2-5 [save]\n    2\t// Сохранить название\n    3\tconst save = async (name: string) => {\n    4\t  return name.trim();\n    5\t};\n"
        );
        let directory = tool
            .call(json!({"path":".","name":["save"]}), &root.0)
            .unwrap();
        assert_eq!(directory, result);
        let outline = tool.call(json!({"path":"Title.svelte"}), &root.0).unwrap();
        assert!(outline.contains("3-5 const save"), "{outline}");
        assert!(!outline.contains("unused"));
    }

    #[test]
    fn qualified_name_picks_impl() {
        let out = source(SRC, &defs(), &["A::new"], "x.rs").unwrap();
        assert_eq!(
            out,
            "x.rs:4-7 [A::new]\n    4\t    /// Makes one.\n    5\t    pub fn new() -> Self {\n    6\t        A\n    7\t    }\n"
        );
    }

    #[test]
    fn bare_name_returns_all_matches() {
        let out = source(SRC, &defs(), &["new"], "x.rs").unwrap();
        assert!(out.contains("   11\t    fn new() {}"));
        assert!(out.contains("    5\t"));
    }

    #[test]
    fn overlapping_definitions_are_returned_once() {
        let expected = source(SRC, &defs(), &["A"], "x.rs").unwrap();
        let out = source(SRC, &defs(), &["A::new", "A", "nope"], "x.rs").unwrap();
        let code = |s: &str| {
            s.lines()
                .filter(|line| line.contains('\t'))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(code(&out), code(&expected));
        assert!(out.starts_with("x.rs:1-1 [A]\n"));
        assert!(out.contains("x.rs:3-8 [A, A::new]\n"));
        assert_eq!(out.matches("pub fn new()").count(), 1);
        assert!(out.contains("[no definition `nope` in x.rs"));
        assert!(!out.contains("truncated"));
    }

    #[test]
    fn repeated_and_equivalent_queries_are_not_missing() {
        let expected = source(SRC, &defs(), &["A::new"], "x.rs").unwrap();
        let out = source(SRC, &defs(), &["A::new", "A.new", "A::new"], "x.rs").unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn qualified_reads_disambiguate_scopes_and_keep_source_verbatim() {
        let cases = [
            (
                "x.rs",
                "mod left {\nstruct A;\nimpl A {\nfn run() { left(); }\n}\n}\nmod right {\nstruct A;\nimpl A {\nfn run() { right(); }\n}\n}\n",
                "left::A::run",
                "right::A::run",
            ),
            (
                "x.go",
                "package p\ntype A struct {}\ntype B struct {}\nfunc (a *A) run(b B) { left() }\nfunc (b *B) run() { right() }\n",
                "A.run",
                "B.run",
            ),
            (
                "x.py",
                "class A:\n    def run(self):\n        left()\nclass B:\n    def run(self):\n        right()\n",
                "A.run",
                "B.run",
            ),
            (
                "x.js",
                "class A {\nrun() { left(); }\n}\nclass B {\nrun() { right(); }\n}\n",
                "A.run",
                "B.run",
            ),
            (
                "x.ts",
                "class A {\nrun() { left(); }\n}\nclass B {\nrun() { right(); }\n}\n",
                "A.run",
                "B.run",
            ),
        ];
        for (path, src, wanted, other) in cases {
            let defs = repomap::defs(
                &mut TagsContext::new(),
                repomap::languages().for_path(path).unwrap(),
                src,
            );
            let d = defs.iter().find(|d| d.qualified_name == wanted).unwrap();
            assert!(matches(d, wanted));
            assert!(matches(d, &wanted.replace("::", ".")));
            assert!(matches(d, &wanted.replace('.', "::")));
            assert!(!matches(d, other));
            assert!(!matches(d, &format!("wrong.{wanted}")));
            let out = source(src, &defs, &[wanted], path).unwrap();
            assert!(out.contains(&format!("[{wanted}]")), "{out}");
            assert!(out.contains("left()"), "{out}");
            assert!(!out.contains("right()"), "{out}");
            for line in out.lines().filter_map(|line| line.split_once('\t')) {
                let n: usize = line.0.trim().parse().unwrap();
                assert_eq!(line.1, src.lines().nth(n - 1).unwrap());
            }
        }
    }

    #[test]
    fn outline_has_ranges() {
        let out = outline(&defs());
        assert!(out.contains("3-8 impl A\n"));
        assert!(out.contains("    5-7 A::new: pub fn new() -> Self\n"));
    }

    #[test]
    fn missing_name_lists_defined() {
        let err = source(SRC, &defs(), &["nope"], "x.rs").unwrap_err();
        assert!(
            err.to_string()
                .contains("defined there: A, A::new, B, B::new")
        );
    }

    #[test]
    fn several_names_with_partial_miss() {
        let names: Names = serde_json::from_value(json!("A, nope")).unwrap();
        let out = source(SRC, &defs(), &names.queries(), "x.rs").unwrap();
        assert!(out.starts_with("x.rs:1-1 [A]\n    1\tstruct A;\n"));
        assert!(out.contains("[no definition `nope` in x.rs"));
        let names: Names = serde_json::from_value(json!(["A", "B::new"])).unwrap();
        assert_eq!(names.queries(), ["A", "B::new"]);
    }
}
