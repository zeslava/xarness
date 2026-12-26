//! Repository map for the system prompt: every file with its line count and the definitions
//! found by tree-sitter tag queries. Built once and kept byte-identical between requests so
//! the server's KV cache stays valid; it is only rebuilt on `/map` and on compaction. Definitions
//! are listed without line numbers: those go stale with every edit, names rarely do, and
//! `read` finds code by name.
//!
//! Over budget, definitions are kept by importance: files are ranked by PageRank over the
//! graph "file references a name defined in file", and each definition scores by its file's
//! rank plus the rank flowing into it through references.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use ignore::WalkBuilder;
use tree_sitter_tags::{TagsConfiguration, TagsContext};

/// ~2k tokens at 3 chars/token; a fixed cost in every request, so keep it small.
const BUDGET_BYTES: usize = 6000;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_LINE_CHARS: usize = 120;

pub struct RepoMap {
    pub text: String,
    pub files: usize,
}

pub(crate) struct Def {
    /// Line of the name; `start..=end` is the whole node.
    pub line: usize,
    /// Exact name offset in UTF-8 bytes, for semantic navigation.
    pub name_byte: usize,
    pub node_bytes: Option<Range<usize>>,
    pub start: usize,
    pub end: usize,
    pub name: String,
    /// Scope-qualified name accepted by read, without signature syntax.
    pub qualified_name: String,
    pub text: String,
    /// Header line of the innermost enclosing impl/class/trait/module.
    pub parent: Option<String>,
    depth: Depth,
}

impl Def {
    pub(crate) fn declaration(&self) -> String {
        if self.qualified_name == self.name {
            self.text.clone()
        } else {
            format!("{}: {}", self.qualified_name, self.text)
        }
    }
}

/// Ordered by how early a definition is dropped when the map is over budget.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Depth {
    TopLevel,
    /// Impl blocks and methods.
    Member,
    /// Methods of trait impls: repetitive, and the `impl Trait for Type` line says enough.
    TraitMember,
    /// Values are less useful for navigating behavior than callable definitions.
    Value,
}

struct File {
    path: String,
    lines: Option<usize>,
    defs: Vec<Def>,
    /// Names referenced from this file (calls, types), with repeats.
    refs: Vec<String>,
}

pub fn build(root: &Path) -> Option<RepoMap> {
    let (mut files, sources): (Vec<File>, Vec<Option<String>>) = WalkBuilder::new(root)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| {
            let src = e
                .metadata()
                .is_ok_and(|m| m.len() <= MAX_FILE_BYTES)
                .then(|| std::fs::read_to_string(e.path()).ok())
                .flatten();
            let file = File {
                path: crate::tools::display(root, e.path()),
                lines: src.as_ref().map(|s| s.lines().count()),
                defs: Vec::new(),
                refs: Vec::new(),
            };
            (file, src)
        })
        .unzip();
    if files.is_empty() {
        return None;
    }

    // Parsing is wasted if even the bare paths don't fit.
    let paths_len = render(&files, None).len();
    if paths_len > BUDGET_BYTES {
        return Some(RepoMap {
            text: truncated_paths(&files),
            files: files.len(),
        });
    }
    let langs = languages();
    let mut ctx = TagsContext::new();
    for (file, src) in files.iter_mut().zip(&sources) {
        if let (Some(src), Some(config)) = (src, langs.for_path(&file.path)) {
            (file.defs, file.refs) = tags(&mut ctx, config, src, true);
        }
    }
    let shown = select(&files, BUDGET_BYTES - paths_len);
    Some(RepoMap {
        text: render(&files, Some(&shown)),
        files: files.len(),
    })
}

/// `shown[file][def]`: which definitions to list; `None` renders only paths.
fn render(files: &[File], shown: Option<&[Vec<bool>]>) -> String {
    let mut out = String::new();
    for (i, f) in files.iter().enumerate() {
        path_line(&mut out, f);
        let Some(shown) = shown else {
            continue;
        };
        for (d, _) in f.defs.iter().zip(&shown[i]).filter(|(_, s)| **s) {
            out.push_str(&def_line(d));
        }
    }
    out
}

fn def_line(d: &Def) -> String {
    let indent = if matches!(d.depth, Depth::Member | Depth::TraitMember) {
        "    "
    } else {
        "  "
    };
    format!("{indent}{}\n", d.declaration())
}

/// Takes definitions in priority order while they fit. Stops at the first one that doesn't,
/// so a container (which scores at least as high as its members and comes first) is never
/// skipped while its members are shown.
fn select(files: &[File], budget: usize) -> Vec<Vec<bool>> {
    let priority = priorities(files);
    let mut order: Vec<(usize, usize)> = files
        .iter()
        .enumerate()
        .flat_map(|(i, f)| (0..f.defs.len()).map(move |d| (i, d)))
        .collect();
    // Stable, so ties keep file and line order.
    order.sort_by(|&(a, x), &(b, y)| priority[b][y].total_cmp(&priority[a][x]));
    let mut shown: Vec<Vec<bool>> = files.iter().map(|f| vec![false; f.defs.len()]).collect();
    let mut used = 0;
    for (i, d) in order {
        let len = def_line(&files[i].defs[d]).len();
        if used + len > budget {
            break;
        }
        used += len;
        shown[i][d] = true;
    }
    shown
}

struct Edge<'a> {
    from: usize,
    to: usize,
    name: &'a str,
    weight: f64,
}

fn priorities(files: &[File]) -> Vec<Vec<f64>> {
    let mut definers: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, f) in files.iter().enumerate() {
        for d in &f.defs {
            let v = definers.entry(d.name.as_str()).or_default();
            if v.last() != Some(&i) {
                v.push(i);
            }
        }
    }
    let mut edges = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &f.refs {
            *counts.entry(r.as_str()).or_default() += 1;
        }
        for (name, count) in counts {
            let Some(targets) = definers.get(name) else {
                continue;
            };
            // Sublinear in repeats; a name defined in many files (`new`, `run`) says little
            // about which of them is meant.
            let weight = (count as f64).sqrt() / targets.len() as f64;
            for &to in targets.iter().filter(|&&t| t != i) {
                edges.push(Edge {
                    from: i,
                    to,
                    name,
                    weight,
                });
            }
        }
    }
    let mut out_weight = vec![0.0; files.len()];
    for e in &edges {
        out_weight[e.from] += e.weight;
    }
    let rank = pagerank(&edges, &out_weight);

    let mut inflow: BTreeMap<(usize, &str), f64> = BTreeMap::new();
    for e in &edges {
        *inflow.entry((e.to, e.name)).or_default() += rank[e.from] * e.weight / out_weight[e.from];
    }
    files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut p: Vec<f64> = f
                .defs
                .iter()
                .map(|d| {
                    let depth = match d.depth {
                        Depth::TopLevel | Depth::Member => 1.0,
                        Depth::TraitMember | Depth::Value => 0.1,
                    };
                    rank[i] * depth + inflow.get(&(i, d.name.as_str())).unwrap_or(&0.0)
                })
                .collect();
            // Members come after their container, so walking backwards carries scores up
            // through nested containers.
            for k in (0..f.defs.len()).rev() {
                if let Some(c) = container(&f.defs, k) {
                    p[c] = p[c].max(p[k]);
                }
            }
            p
        })
        .collect()
}

pub(crate) fn container(defs: &[Def], k: usize) -> Option<usize> {
    let d = &defs[k];
    let parent = d.parent.as_ref()?;
    defs.iter()
        .enumerate()
        .filter(|&(i, c)| i != k && &c.text == parent && c.start <= d.start && d.end <= c.end)
        .min_by_key(|(_, c)| c.end - c.start)
        .map(|(i, _)| i)
}

fn pagerank(edges: &[Edge], out_weight: &[f64]) -> Vec<f64> {
    const DAMPING: f64 = 0.85;
    let n = out_weight.len();
    let mut rank = vec![1.0 / n as f64; n];
    for _ in 0..30 {
        let dangling: f64 = (0..n)
            .filter(|&i| out_weight[i] == 0.0)
            .map(|i| rank[i])
            .sum();
        let mut next = vec![(1.0 - DAMPING + DAMPING * dangling) / n as f64; n];
        for e in edges {
            next[e.to] += DAMPING * rank[e.from] * e.weight / out_weight[e.from];
        }
        rank = next;
    }
    rank
}

fn truncated_paths(files: &[File]) -> String {
    let mut out = String::new();
    for (i, f) in files.iter().enumerate() {
        let mut line = String::new();
        path_line(&mut line, f);
        if out.len() + line.len() > BUDGET_BYTES - 64 {
            let _ = writeln!(out, "… and {} more files", files.len() - i);
            break;
        }
        out.push_str(&line);
    }
    out
}

fn path_line(out: &mut String, f: &File) {
    let _ = match f.lines {
        Some(n) => writeln!(out, "{} ({n} lines)", f.path),
        None => writeln!(out, "{}", f.path),
    };
}

pub(crate) fn defs(ctx: &mut TagsContext, config: &TagsConfiguration, src: &str) -> Vec<Def> {
    tags(ctx, config, src, true).0
}

/// Navigation also needs definitions in tests and multiple definitions on a single line.
pub(crate) fn navigation_defs(
    ctx: &mut TagsContext,
    config: &TagsConfiguration,
    src: &str,
) -> Vec<Def> {
    tags(ctx, config, src, false).0
}

/// Definitions and referenced names; repository-map callers omit test modules.
fn tags(
    ctx: &mut TagsContext,
    config: &TagsConfiguration,
    src: &str,
    skip_tests: bool,
) -> (Vec<Def>, Vec<String>) {
    if config.language == tree_sitter_svelte_ng::LANGUAGE.into() {
        return svelte_tags(ctx, config, src);
    }
    if config.language == tree_sitter_md::LANGUAGE.into() {
        return (markdown_defs(config, src), Vec::new());
    }
    code_tags(ctx, config, src, skip_tests)
}

/// Section nodes do not delimit Setext headings, so derive section bounds from heading levels.
fn markdown_defs(config: &TagsConfiguration, src: &str) -> Vec<Def> {
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&config.language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(src, None) else {
        return Vec::new();
    };
    let mut pending = vec![tree.root_node()];
    let mut headings = Vec::new();
    while let Some(node) = pending.pop() {
        match node.kind() {
            "atx_heading" | "setext_heading" => headings.push(node),
            "document" | "section" => {
                let mut cursor = node.walk();
                pending.extend(node.named_children(&mut cursor));
            }
            // Headings in block quotes, lists, and code blocks are not document sections.
            _ => {}
        }
    }
    headings.sort_by_key(|node| node.start_byte());
    let last_line = src.lines().count();
    let mut defs: Vec<Def> = Vec::new();
    let mut parents: Vec<(usize, usize)> = Vec::new();
    for heading in headings {
        let mut cursor = heading.walk();
        let level = heading
            .named_children(&mut cursor)
            .find_map(|child| match child.kind() {
                "atx_h1_marker" | "setext_h1_underline" => Some(1),
                "atx_h2_marker" | "setext_h2_underline" => Some(2),
                "atx_h3_marker" => Some(3),
                "atx_h4_marker" => Some(4),
                "atx_h5_marker" => Some(5),
                "atx_h6_marker" => Some(6),
                _ => None,
            })
            .unwrap_or(1);
        while let Some(&(parent_level, index)) = parents.last() {
            if parent_level < level {
                break;
            }
            defs[index].end = heading.start_position().row;
            parents.pop();
        }
        let Some(content) = heading.child_by_field_name("heading_content") else {
            continue;
        };
        let mut title = src[content.byte_range()].trim();
        if heading.kind() == "atx_heading" {
            let without_closing = title.trim_end_matches('#');
            if without_closing.is_empty() || without_closing.ends_with(char::is_whitespace) {
                title = without_closing.trim_end();
            }
        }
        let name = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() {
            continue;
        }
        let parent = parents.last().map(|&(_, index)| &defs[index]);
        let qualified_name =
            parent.map_or_else(|| name.clone(), |d| format!("{}.{name}", d.qualified_name));
        let text = crate::tools::clip(&format!("{} {name}", "#".repeat(level)), MAX_LINE_CHARS)
            .into_owned();
        let def = Def {
            line: heading.start_position().row + 1,
            node_bytes: None,
            name_byte: content.start_byte() + src[content.byte_range()].len()
                - src[content.byte_range()].trim_start().len(),
            start: heading.start_position().row + 1,
            end: last_line,
            name,
            qualified_name,
            text,
            parent: parent.map(|d| d.text.clone()),
            depth: if parent.is_some() {
                Depth::Member
            } else {
                Depth::TopLevel
            },
        };
        parents.push((level, defs.len()));
        defs.push(def);
    }
    defs
}

/// Parse the component structurally, then use the existing tag queries for embedded scripts.
/// Offsets stay relative to the original component, including scripts starting mid-line.
fn svelte_tags(
    ctx: &mut TagsContext,
    config: &TagsConfiguration,
    src: &str,
) -> (Vec<Def>, Vec<String>) {
    let (mut defs, mut refs) = code_tags(ctx, config, src, false);
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&config.language).is_err() {
        return (defs, refs);
    }
    let Some(tree) = parser.parse(src, None) else {
        return (defs, refs);
    };
    let langs = languages();
    let mut nodes = vec![tree.root_node()];
    while let Some(node) = nodes.pop() {
        let mut cursor = node.walk();
        if node.kind() != "script_element" {
            nodes.extend(node.named_children(&mut cursor));
            continue;
        }
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        let ts = children
            .iter()
            .find(|n| n.kind() == "start_tag")
            .is_some_and(|start| {
                start.named_children(&mut start.walk()).any(|attr| {
                    attr.kind() == "attribute"
                        && attr
                            .named_child(0)
                            .is_some_and(|name| &src[name.byte_range()] == "lang")
                        && attr.named_child(1).is_some_and(|value| {
                            matches!(
                                src[value.byte_range()].trim_matches(['\'', '"']),
                                "ts" | "typescript"
                            )
                        })
                })
            });
        let script_config = if ts {
            langs.ts.as_ref()
        } else {
            langs.js.as_ref()
        };
        let Some(script_config) = script_config else {
            continue;
        };
        for body in children.iter().filter(|n| n.kind() == "raw_text") {
            // Multiple definitions on one line are common in compact component scripts.
            let (mut script_defs, script_refs) =
                code_tags(ctx, script_config, &src[body.byte_range()], false);
            for def in &mut script_defs {
                def.line += body.start_position().row;
                def.start += body.start_position().row;
                def.end += body.start_position().row;
                def.name_byte += body.start_byte();
                if let Some(bytes) = &mut def.node_bytes {
                    bytes.start += body.start_byte();
                    bytes.end += body.start_byte();
                }
            }
            defs.extend(script_defs);
            refs.extend(script_refs);
        }
    }
    defs.sort_by_key(|d| d.name_byte);
    (defs, refs)
}

fn code_tags(
    ctx: &mut TagsContext,
    config: &TagsConfiguration,
    src: &str,
    skip_tests: bool,
) -> (Vec<Def>, Vec<String>) {
    let Ok((tags, _)) = ctx.generate_tags(config, src.as_bytes(), None) else {
        return (Vec::new(), Vec::new());
    };
    let newlines: Vec<usize> = src.match_indices('\n').map(|(i, _)| i).collect();
    let line_of = |byte: usize| newlines.partition_point(|&i| i < byte) + 1;
    let mut tests: Vec<Range<usize>> = Vec::new();
    let mut trait_impls: Vec<Range<usize>> = Vec::new();
    let mut classes: Vec<Range<usize>> = Vec::new();
    let mut containers: Vec<(Range<usize>, String)> = Vec::new();
    let mut scopes: Vec<(Range<usize>, String)> = Vec::new();
    let mut found: Vec<(Range<usize>, Def)> = Vec::new();
    let mut refs: Vec<(Range<usize>, String)> = Vec::new();
    for tag in tags.flatten() {
        let kind = config.syntax_type_name(tag.syntax_type_id);
        if !tag.is_definition {
            refs.push((tag.range.clone(), src[tag.name_range.clone()].to_string()));
        }
        // Impl blocks are only references in the Rust query, but they tell which type the
        // following methods belong to.
        if !tag.is_definition && kind != "implementation" {
            continue;
        }
        if skip_tests && kind == "module" && &src[tag.name_range.clone()] == "tests" {
            tests.push(tag.range);
            continue;
        }
        let line = src[tag.line_range.clone()].trim();
        // `mod foo;` only repeats the file tree.
        if kind == "module" && line.ends_with(';') {
            continue;
        }
        let line = line.strip_suffix('{').unwrap_or(line).trim_end();
        if kind == "implementation" && line.contains(" for ") {
            trait_impls.push(tag.range.clone());
        }
        if kind == "class" {
            classes.push(tag.range.clone());
        }
        let depth = match kind {
            "constant" => Depth::Value,
            "implementation" => Depth::Member,
            "method" if within(&tag.range, &trait_impls) => Depth::TraitMember,
            "method" => Depth::Member,
            // Python methods are tagged as plain functions.
            "function" if within(&tag.range, &classes) => Depth::Member,
            _ => Depth::TopLevel,
        };
        let text = crate::tools::clip(line, MAX_LINE_CHARS).into_owned();
        let name = src[tag.name_range.clone()].to_string();
        if matches!(kind, "implementation" | "class" | "interface" | "module") {
            containers.push((tag.range.clone(), text.clone()));
        }
        if matches!(
            kind,
            "implementation" | "class" | "interface" | "module" | "function" | "method"
        ) {
            // Trait impl tags name the trait, while their members belong to the target type.
            let scope = if kind == "implementation" {
                line.rsplit_once(" for ")
                    .map(|(_, ty)| {
                        ty.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                            .next()
                            .unwrap_or(&name)
                    })
                    .unwrap_or(&name)
            } else {
                &name
            };
            scopes.push((tag.range.clone(), scope.to_string()));
        }
        // Go receivers are scopes without enclosing declaration nodes.
        let header = &src[tag.range.start..tag.name_range.start];
        let receiver = (kind == "method")
            .then(|| {
                header
                    .strip_prefix("func")?
                    .trim_start()
                    .strip_prefix('(')?
                    .split_once(')')
            })
            .flatten()
            .and_then(|(receiver, _)| receiver.split_whitespace().last())
            .map(|ty| ty.trim_start_matches('*').split('[').next().unwrap_or(ty));
        let def = Def {
            line: tag.span.start.row + 1,
            node_bytes: Some(tag.range.clone()),
            name_byte: tag.name_range.start,
            start: line_of(tag.range.start),
            end: line_of(tag.range.end.saturating_sub(1)),
            qualified_name: receiver.map_or_else(|| name.clone(), |ty| format!("{ty}.{name}")),
            name,
            text,
            parent: None,
            depth,
        };
        found.push((tag.range, def));
    }
    let separator = if config.language == tree_sitter_rust::LANGUAGE.into() {
        "::"
    } else {
        "."
    };
    let mut defs: Vec<Def> = found
        .into_iter()
        .filter(|(r, _)| !within(r, &tests))
        .map(|(r, mut d)| {
            let mut parents: Vec<_> = scopes
                .iter()
                .filter(|(o, _)| *o != r && o.start <= r.start && r.end <= o.end)
                .collect();
            parents.sort_by_key(|(o, _)| std::cmp::Reverse(o.len()));
            parents.dedup_by(|a, b| a.0 == b.0);
            if !parents.is_empty() {
                let mut names: Vec<_> = parents.iter().map(|(_, name)| name.as_str()).collect();
                names.push(&d.qualified_name);
                d.qualified_name = names.join(separator);
            }
            d.parent = containers
                .iter()
                .filter(|(o, _)| *o != r && o.start <= r.start && r.end <= o.end)
                .min_by_key(|(o, _)| o.len())
                .map(|(_, t)| t.clone());
            d
        })
        .collect();
    if skip_tests {
        defs.sort_by_key(|d| d.line);
        defs.dedup_by_key(|d| d.line);
    } else {
        defs.sort_by_key(|d| d.name_byte);
    }
    let refs = refs
        .into_iter()
        .filter(|(r, _)| !within(r, &tests))
        .map(|(_, n)| n)
        .collect();
    (defs, refs)
}

fn within(r: &Range<usize>, outer: &[Range<usize>]) -> bool {
    outer.iter().any(|o| o.start <= r.start && r.end <= o.end)
}

/// Compiling the tag queries is not free, and `read` needs them on every call.
pub(crate) fn languages() -> &'static Languages {
    static LANGS: OnceLock<Languages> = OnceLock::new();
    LANGS.get_or_init(Languages::new)
}

const RUST_CONSTS_QUERY: &str = r#"
(source_file (const_item name: (identifier) @name) @definition.constant)
(source_file (static_item name: (identifier) @name) @definition.constant)
(declaration_list (const_item name: (identifier) @name) @definition.constant)
(declaration_list (static_item name: (identifier) @name) @definition.constant)
"#;

/// The stock query only sees plain and method calls; types and `Type::f()` paths carry most
/// of the cross-file links in Rust.
const RUST_REFS_QUERY: &str = r#"
(impl_item type: (generic_type type: (type_identifier) @name) !trait) @reference.implementation
(impl_item trait: (generic_type type: (type_identifier) @name)) @reference.implementation
(call_expression function: (scoped_identifier name: (identifier) @name)) @reference.call
(scoped_identifier path: (identifier) @name) @reference.type
(type_identifier) @name @reference.type
"#;

/// The grammar crate ships no tags query.
const BASH_QUERY: &str = "(function_definition name: (word) @name) @definition.function";

const SVELTE_QUERY: &str =
    "(snippet_statement (snippet_start (snippet_name) @name)) @definition.function";

const MARKDOWN_QUERY: &str = r#"
(section (atx_heading heading_content: (inline) @name)) @definition.section
(section (setext_heading heading_content: (paragraph) @name)) @definition.section
"#;

pub(crate) struct Languages {
    rust: Option<TagsConfiguration>,
    go: Option<TagsConfiguration>,
    js: Option<TagsConfiguration>,
    ts: Option<TagsConfiguration>,
    tsx: Option<TagsConfiguration>,
    python: Option<TagsConfiguration>,
    bash: Option<TagsConfiguration>,
    svelte: Option<TagsConfiguration>,
    markdown: Option<TagsConfiguration>,
}

impl Languages {
    fn new() -> Self {
        // The TypeScript query only covers TS-specific nodes; functions and classes come from
        // the JavaScript one, which the TS grammar extends.
        let ts_query = format!(
            "{}\n{}\n(internal_module name: (identifier) @name) @definition.module",
            tree_sitter_javascript::TAGS_QUERY,
            tree_sitter_typescript::TAGS_QUERY
        );
        // The stock Rust query has no consts/statics, which often hold tables worth reading.
        // Anchored to items and impl/mod bodies so locals inside function bodies stay out.
        let rust_query = format!(
            "{}\n{RUST_CONSTS_QUERY}\n{RUST_REFS_QUERY}",
            tree_sitter_rust::TAGS_QUERY
        );
        let config =
            |lang: tree_sitter::Language, query: &str| TagsConfiguration::new(lang, query, "").ok();
        Self {
            rust: config(tree_sitter_rust::LANGUAGE.into(), &rust_query),
            go: config(tree_sitter_go::LANGUAGE.into(), tree_sitter_go::TAGS_QUERY),
            js: config(
                tree_sitter_javascript::LANGUAGE.into(),
                tree_sitter_javascript::TAGS_QUERY,
            ),
            ts: config(
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                &ts_query,
            ),
            tsx: config(tree_sitter_typescript::LANGUAGE_TSX.into(), &ts_query),
            python: config(
                tree_sitter_python::LANGUAGE.into(),
                tree_sitter_python::TAGS_QUERY,
            ),
            bash: config(tree_sitter_bash::LANGUAGE.into(), BASH_QUERY),
            svelte: config(tree_sitter_svelte_ng::LANGUAGE.into(), SVELTE_QUERY),
            markdown: config(tree_sitter_md::LANGUAGE.into(), MARKDOWN_QUERY),
        }
    }

    pub(crate) fn for_source(&self, path: &str, text: &str) -> Option<&TagsConfiguration> {
        self.for_path(path).or_else(|| {
            let shebang = text.lines().next()?.strip_prefix("#!")?;
            for word in shebang.split_whitespace() {
                match word.rsplit('/').next()? {
                    "sh" | "bash" | "dash" => return self.bash.as_ref(),
                    "python" | "python3" => return self.python.as_ref(),
                    "node" | "nodejs" => return self.js.as_ref(),
                    _ => {}
                }
            }
            None
        })
    }

    pub(crate) fn for_path(&self, path: &str) -> Option<&TagsConfiguration> {
        let ext = Path::new(path).extension()?.to_str()?;
        match ext {
            "rs" => self.rust.as_ref(),
            "go" => self.go.as_ref(),
            "js" | "jsx" | "mjs" | "cjs" => self.js.as_ref(),
            "ts" | "mts" | "cts" => self.ts.as_ref(),
            "tsx" => self.tsx.as_ref(),
            "py" | "pyi" => self.python.as_ref(),
            "sh" | "bash" => self.bash.as_ref(),
            "svelte" => self.svelte.as_ref(),
            "md" | "markdown" => self.markdown.as_ref(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_configs_compile() {
        let langs = Languages::new();
        assert!(langs.rust.is_some());
        assert!(langs.go.is_some());
        assert!(langs.js.is_some());
        assert!(langs.ts.is_some());
        assert!(langs.tsx.is_some());
        assert!(langs.python.is_some());
        assert!(langs.bash.is_some());
        assert!(langs.svelte.is_some());
        assert!(langs.markdown.is_some());
    }

    #[test]
    fn markdown_sections_have_scopes_and_exclude_headings_inside_code() {
        let src = "# Guide\nintro\n\n## Getting started\nbody\n### Установка 🦀\nnested\n\n```md\n# fake heading\n```\n\n## Next ###\nlast\n\nAppendix\n========\nend\n";
        let defs = defs(
            &mut TagsContext::new(),
            languages().for_path("guide.md").unwrap(),
            src,
        );
        assert_eq!(
            defs.iter()
                .map(|d| d.qualified_name.as_str())
                .collect::<Vec<_>>(),
            [
                "Guide",
                "Guide.Getting started",
                "Guide.Getting started.Установка 🦀",
                "Guide.Next",
                "Appendix"
            ]
        );
        let getting_started = &defs[1];
        assert_eq!(getting_started.start, 4);
        assert_eq!(getting_started.end, 12);
        assert_eq!(
            &src[getting_started.name_byte..][.."Getting started".len()],
            "Getting started"
        );
        assert_eq!(defs[4].start, 16);
        assert_eq!(defs[4].end, 18);
        assert!(languages().for_path("guide.markdown").is_some());
    }

    #[test]
    fn svelte_scripts_and_snippets_preserve_source_locations_and_scopes() {
        let src = r#"<!-- <script>function commented() {}</script> -->
<p>Заголовок 🦀</p>
<script context="module">export function shared() { return 1; }</script>
<script lang='ts'>
  interface Props { title: string; }
  /** Save the title. */
  const save = async (title: string) => {
    return shared() + title;
  };
  function outer() {
    const inner = () => save('x');
  }
</script>
{#snippet row(title)}
  <span>{title}</span>
{/snippet}
<style>.title::before { content: 'function fake() {}'; }</style>
"#;
        let config = languages().for_path("TitleEditor.svelte").unwrap();
        let (defs, refs) = tags(&mut TagsContext::new(), config, src, true);
        let names: Vec<_> = defs.iter().map(|d| d.qualified_name.as_str()).collect();
        assert_eq!(
            names,
            ["shared", "Props", "save", "outer", "outer.inner", "row"]
        );
        assert!(refs.iter().any(|r| r == "shared"));
        for def in &defs {
            assert_eq!(
                &src[def.name_byte..def.name_byte + def.name.len()],
                def.name
            );
            assert_eq!(
                src[..def.name_byte].bytes().filter(|&b| b == b'\n').count() + 1,
                def.line
            );
        }
        let save = defs.iter().find(|d| d.name == "save").unwrap();
        assert_eq!((save.start, save.end), (7, 9));
        let snippet = defs.iter().find(|d| d.name == "row").unwrap();
        assert_eq!((snippet.start, snippet.end), (14, 16));
    }

    #[test]
    fn svelte_inline_scripts_and_javascript_are_not_deduplicated_by_line() {
        let src = "<p>🦀</p><script>function first() {} const second = () => first();</script>";
        let defs = defs(
            &mut TagsContext::new(),
            languages().for_path("x.svelte").unwrap(),
            src,
        );
        assert_eq!(
            defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(defs[0].name_byte, src.find("first").unwrap());
        assert_eq!(defs[1].name_byte, src.find("second").unwrap());
    }

    #[test]
    fn python_and_bash_defs() {
        let langs = Languages::new();
        let src = "class A:\n    def m(self):\n        pass\n\ndef f():\n    pass\n";
        let py = defs(&mut TagsContext::new(), langs.python.as_ref().unwrap(), src);
        let got: Vec<_> = py
            .iter()
            .map(|d| (d.line, d.name.as_str(), d.depth))
            .collect();
        assert_eq!(
            got,
            [
                (1, "A", Depth::TopLevel),
                (2, "m", Depth::Member),
                (5, "f", Depth::TopLevel),
            ]
        );
        let src = "build() {\n  make\n}\nfunction run {\n  build\n}\n";
        let sh = defs(&mut TagsContext::new(), langs.bash.as_ref().unwrap(), src);
        let got: Vec<_> = sh
            .iter()
            .map(|d| (d.start, d.end, d.name.as_str()))
            .collect();
        assert_eq!(got, [(1, 3, "build"), (4, 6, "run")]);
    }

    #[test]
    fn scoped_names_in_map_cover_supported_languages() {
        let cases = [
            (
                "x.rs",
                "mod outer {\nstruct A<T>(T);\nimpl<T> A<T> {\nfn run() {}\n}\n}\n",
                "outer::A::run",
            ),
            (
                "x.rs",
                "struct A;\nimpl Tr for A {\nfn run() {}\n}\n",
                "A::run",
            ),
            (
                "x.go",
                "package p\ntype A[T any] struct {}\nfunc (a *A[T]) run() {}\n",
                "A.run",
            ),
            ("x.js", "class A {\nrun() {}\n}\n", "A.run"),
            (
                "x.ts",
                "namespace outer {\nexport class A {\nrun() {}\n}\n}\n",
                "outer.A.run",
            ),
            ("x.tsx", "class A {\nrun() {}\n}\n", "A.run"),
            (
                "x.py",
                "class Outer:\n    class A:\n        def run(self):\n            pass\n",
                "Outer.A.run",
            ),
            (
                "x.py",
                "def outer():\n    def run():\n        pass\n",
                "outer.run",
            ),
            ("x.sh", "run() {\n true\n}\n", "run"),
        ];
        for (path, src, expected) in cases {
            let defs = defs(
                &mut TagsContext::new(),
                languages().for_path(path).unwrap(),
                src,
            );
            let d = defs.iter().find(|d| d.name == "run").unwrap();
            assert_eq!(d.qualified_name, expected, "{path}: {src}");
            assert!(def_line(d).contains(expected), "{path}: {src}");
        }
    }

    #[test]
    fn limited_budget_keeps_methods_before_unreferenced_values() {
        let src = "const FIRST: &str = \"long descriptive text\";\n\
                   const SECOND: &str = \"more descriptive text\";\n\
                   struct Store;\nimpl Store {\nfn read() {}\n}\n";
        let defs = defs(
            &mut TagsContext::new(),
            languages().for_path("store.rs").unwrap(),
            src,
        );
        let budget = defs
            .iter()
            .filter(|d| d.depth != Depth::Value)
            .map(|d| def_line(d).len())
            .sum();
        let files = [File {
            path: "store.rs".into(),
            lines: Some(src.lines().count()),
            defs,
            refs: Vec::new(),
        }];
        let shown = select(&files, budget);
        let map = render(&files, Some(&shown));
        assert!(map.contains("Store::read"), "{map}");
        assert!(!map.contains("FIRST"), "{map}");
        assert!(!map.contains("SECOND"), "{map}");
        assert_eq!(map.len(), render(&files, None).len() + budget);
    }

    #[test]
    fn rust_defs_levels() {
        let src = "pub struct A;\nimpl A {\n    pub fn new() -> Self {\n        A\n    }\n}\n\
                   impl Tr for A {\n    fn f() {}\n}\nmod sub;\n\
                   #[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        let langs = Languages::new();
        let defs = defs(&mut TagsContext::new(), langs.rust.as_ref().unwrap(), src);
        let got: Vec<_> = defs
            .iter()
            .map(|d| (d.line, d.text.as_str(), d.depth))
            .collect();
        assert_eq!(
            got,
            [
                (1, "pub struct A;", Depth::TopLevel),
                (2, "impl A", Depth::Member),
                (3, "pub fn new() -> Self", Depth::Member),
                (7, "impl Tr for A", Depth::Member),
                (8, "fn f() {}", Depth::TraitMember),
            ]
        );
    }
}
