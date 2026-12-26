use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures::FutureExt;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tree_sitter_tags::TagsContext;

use crate::domain::ports::{Tool, ToolSpec};
use crate::repomap::{self, Def};

pub struct Diff;

/// Probe once per working root so the advertised schema stays stable.
pub(super) fn for_root(root: &Path) -> Option<std::sync::Arc<dyn Tool>> {
    let mut command = std::process::Command::new("git");
    command
        .current_dir(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::process::detach_terminal(&mut command);
    let output = command.output().ok()?;
    if output.status.success() && output.stdout.trim_ascii() == b"true" {
        Some(std::sync::Arc::new(Diff))
    } else {
        None
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Selection<T> {
    One(T),
    List(Vec<T>),
}

impl<T> Selection<T> {
    fn items(&self) -> &[T] {
        match self {
            Self::One(item) => std::slice::from_ref(item),
            Self::List(items) => items,
        }
    }
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Auto,
    Patch,
    Signatures,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<Selection<String>>,
    symbol: Option<String>,
    hunk: Option<Selection<usize>>,
    context: Option<usize>,
    #[serde(default)]
    mode: Mode,
}

impl Args {
    fn auto_index(&self) -> bool {
        self.mode == Mode::Auto && self.context.is_none() && self.hunk.is_none()
    }

    /// Resolved file targets. An empty result means a repo-wide overview.
    /// Paths may leave the working directory: each one is diffed inside the
    /// Git repository that contains it (approval is required upstream).
    fn targets(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let Some(paths) = &self.path else {
            ensure!(
                self.symbol.is_none()
                    && self.hunk.is_none()
                    && self.context.is_none()
                    && self.mode != Mode::Patch,
                "provide path for targeted changes"
            );
            return Ok(vec![]);
        };
        ensure!(
            self.context.is_none_or(|n| n <= 50),
            "context must be between 0 and 50"
        );
        ensure!(
            self.symbol.is_none() || self.hunk.is_none(),
            "choose symbol or hunk"
        );
        ensure!(
            self.mode != Mode::Signatures
                || (self.context.is_none() && self.hunk.is_none() && self.symbol.is_none()),
            "signatures accepts only an optional path"
        );
        if let Some(ids) = &self.hunk {
            ensure!(
                !ids.items().is_empty() && !ids.items().contains(&0),
                "hunk numbers start at 1"
            );
        }
        let mut files = Vec::new();
        for path in paths.items() {
            let full = super::resolve_path(root, path)?;
            ensure!(
                !full.is_dir(),
                "provide file paths or omit path for an overview"
            );
            if !files.contains(&full) {
                files.push(full);
            }
        }
        ensure!(!files.is_empty(), "provide at least one file");
        ensure!(
            files.len() == 1 || (self.hunk.is_none() && self.symbol.is_none()),
            "use one file with hunk or symbol"
        );
        Ok(files)
    }
}

impl Tool for Diff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "diff".into(),
            description: "Local Git changes vs HEAD (staged and unstaged). No arguments lists files, counts, definitions and untracked paths. Batch paths for review. Large patches default to a hunk index; request the full patch with mode=patch or the hunks of one definition with symbol.".into(),
            parameters: json!({
                "type":"object",
                "properties":{
                    "path":{"anyOf":[{"type":"string"},{"type":"array","items":{"type":"string"},"minItems":1}],"description":"File or files. A path may leave the working directory; it is diffed inside the Git repository that contains it."},
                    "mode":{"type":"string","enum":["auto","patch","signatures"],"description":"patch requires path and requests full changes. Oversized batches index large files. signatures lists affected declarations across the working directory or selected files."},
                    "context":{"type":"integer","minimum":0,"maximum":50,"description":"Force patch with this many context lines (default 1, 0 for changes only)"},
                    "symbol":{"type":"string","description":"Matching hunks for a definition in one file"},
                    "hunk":{"anyOf":[{"type":"integer","minimum":1},{"type":"array","items":{"type":"integer","minimum":1},"minItems":1}],"description":"One or more 1-based hunk numbers in one file"}
                },
                "additionalProperties":false
            }),
        }
    }

    fn mutating(&self) -> bool {
        false
    }

    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, Result<String>> {
        let root = root.to_owned();
        async move { run_with_budget(args, &root, super::MAX_TOOL_OUTPUT).await }.boxed()
    }
}

pub(super) async fn run_with_budget(args: Value, root: &Path, cap: usize) -> Result<String> {
    tokio::time::timeout(
        Duration::from_secs(30),
        inspect(root, super::parse(args)?, cap),
    )
    .await
    .context("git diff timed out")?
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args([
            "--literal-pathspecs",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    crate::process::detach_terminal(command.as_std_mut());
    let out = command.output().await.context("starting git")?;
    ensure!(
        out.status.success(),
        "git {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn inspect(root: &Path, mut args: Args, cap: usize) -> Result<String> {
    let targets = args.targets(root)?;
    // Targets outside the working directory are diffed inside the Git
    // repository that contains them, relative to its top level.
    let mut tops: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut jobs: Vec<(PathBuf, String)> = Vec::with_capacity(targets.len() + 1);
    if targets.is_empty() {
        jobs.push((root.to_path_buf(), ".".into()));
    } else {
        for full in &targets {
            let (cwd, rel) = match full.strip_prefix(root) {
                Ok(rel) => (root.to_path_buf(), rel.to_string_lossy().into_owned()),
                Err(_) => {
                    let parent = full.parent().context("file path has no parent")?;
                    let top = match tops.get(parent).cloned() {
                        Some(top) => top,
                        None => {
                            let top = git(parent, &["rev-parse", "--show-toplevel"])
                                .await
                                .context("path is not inside a Git repository")
                                .map(|out| PathBuf::from(out.trim()))?;
                            tops.insert(parent.to_path_buf(), top.clone());
                            top
                        }
                    };
                    let rel = full
                        .strip_prefix(&top)
                        .context("diff path escaped its repository")?;
                    (top, rel.to_string_lossy().into_owned())
                }
            };
            jobs.push((cwd, rel));
        }
    }
    // An unborn branch has no HEAD. hash-object without -w does not write objects.
    let mut bases: BTreeMap<PathBuf, String> = BTreeMap::new();
    let batch = targets.len() > 1 && args.mode != Mode::Signatures;
    // Decide which patches fit only after seeing all file sizes.
    if batch {
        args.mode = Mode::Patch;
    }
    let mut files = Vec::with_capacity(jobs.len());
    for (i, (cwd, rel)) in jobs.iter().enumerate() {
        let base = match bases.get(cwd).cloned() {
            Some(base) => base,
            None => {
                let base = match git(cwd, &["rev-parse", "--verify", "HEAD"]).await {
                    Ok(id) => id.trim().to_owned(),
                    Err(_) => git(cwd, &["hash-object", "-t", "tree", "--stdin"])
                        .await?
                        .trim()
                        .to_owned(),
                };
                bases.insert(cwd.clone(), base.clone());
                base
            }
        };
        let mut file = inspect_path(cwd, &base, rel, &args).await?;
        if file.is_empty() && args.path.is_some() {
            // Keep the in-root message on the relative path as before; show the
            // resolved path for targets that live outside the working directory.
            let shown = if cwd.as_path() == root {
                rel.clone()
            } else {
                targets[i].display().to_string()
            };
            file = format!("{shown}: no local changes found.\n");
        }
        files.push(file);
    }
    if batch {
        return Ok(batch_output(files, cap, args.context.unwrap_or(1)));
    }
    let mut result: String = files.into_iter().collect();
    if result.is_empty() {
        return Ok("No local changes found.".into());
    }
    if args.mode == Mode::Signatures {
        result.insert_str(
            0,
            "Signatures: added, removed, modified (signature unchanged).\n",
        );
    }
    if args.path.is_none() {
        result.insert_str(0, "Changes vs HEAD.\n");
    }
    Ok(result)
}

// Reserve a summary for every file, then fit the cheapest complete patches.
// Spend the remaining space on hunk headers, one round at a time so that an
// early file with many changes cannot hide the rest of the batch.
fn batch_output(files: Vec<String>, cap: usize, context: usize) -> String {
    if files.iter().map(String::len).sum::<usize>() <= cap {
        return files.into_iter().collect();
    }
    let mut views = Vec::with_capacity(files.len());
    let mut indexes = Vec::new();
    for (i, file) in files.iter().enumerate() {
        let headers: Vec<_> = file
            .lines()
            .filter(|line| line.starts_with("@@ "))
            .collect();
        let summary = file.lines().next().unwrap_or_default();
        let label = format!(
            "{summary} [index: {} hunks, context={context}, select with path + hunk]\n",
            headers.len()
        );
        if headers.is_empty() || label.len() >= file.len() {
            views.push(file.clone());
        } else {
            indexes.push((i, headers));
            views.push(label);
        }
    }
    let Some(mut free) = cap.checked_sub(views.iter().map(String::len).sum()) else {
        // Even the file list cannot fit. The agent spills the full result.
        return files.into_iter().collect();
    };
    indexes.sort_by_key(|(i, _)| files[*i].len() - views[*i].len());
    indexes.retain(|(i, _)| {
        let extra = files[*i].len() - views[*i].len();
        if extra > free {
            return true;
        }
        free -= extra;
        views[*i].clone_from(&files[*i]);
        false
    });
    let mut row = 0;
    while !indexes.is_empty() {
        indexes.retain(|(i, headers)| {
            let Some(header) = headers.get(row) else {
                return false;
            };
            let line = format!("#{} {}\n", row + 1, super::clip(header, 100));
            if line.len() > free {
                return false;
            }
            free -= line.len();
            views[*i].push_str(&line);
            true
        });
        row += 1;
    }
    views.concat()
}

async fn inspect_path(cwd: &Path, base: &str, relative: &str, args: &Args) -> Result<String> {
    let diff = [
        "diff",
        "--relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        "--submodule=short",
        base,
    ];
    // Avoid materializing a repository-wide patch just to list files. Raw paths
    // from -z also work with tabs, spaces and Git pathspec metacharacters.
    let stats = git(
        cwd,
        &[&diff[..], &["--numstat", "-z", "--", relative]].concat(),
    )
    .await?;
    let mut result = String::new();
    let mut annotated = 0;
    for row in stats.split_terminator('\0') {
        let mut fields = row.splitn(3, '\t');
        let added = fields.next().unwrap_or_default();
        let removed = fields.next().context("missing deletion count")?;
        let path = fields.next().context("missing diff path")?;
        let counts = if added == "-" {
            "binary".into()
        } else {
            format!("+{added} -{removed}")
        };
        let summary = format!("{path} {counts}");
        if args.path.is_some() {
            ensure!(path == relative, "provide one file path from diff()");
        } else if added == "-" || repomap::languages().for_path(path).is_none() {
            let note = if added != "-" && args.mode == Mode::Signatures {
                " (signatures unavailable)"
            } else {
                ""
            };
            result.push_str(&format!("{summary}{note}\n"));
            continue;
        } else if annotated >= 32 || added.parse::<usize>()? + removed.parse::<usize>()? > 5000 {
            result.push_str(&format!("{summary} (symbols skipped)\n"));
            continue;
        }
        annotated += 1;
        let context = format!("-U{}", args.context.unwrap_or(1));
        let patch = git(cwd, &[&diff[..], &[&context, "--", path]].concat()).await?;
        let (_, body) = patch
            .split_once('\n')
            .context("file changed during diff, retry")?;
        result.push_str(&render(cwd, base, path, &summary, body, args).await?);
    }
    if args.path.is_none() || result.is_empty() {
        let others = git(
            cwd,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                relative,
            ],
        )
        .await?;
        for path in others.split_terminator('\0') {
            result.push_str(&format!("? {path} (untracked, use read)\n"));
        }
    }
    Ok(result)
}

struct Hunk<'a> {
    text: &'a str,
    names: BTreeSet<&'a str>,
    selected: bool,
}

// Only changed lines count. Context can include an unrelated nearby definition.
fn annotate<'a>(
    text: &'a str,
    old: &'a [Def],
    new: &'a [Def],
    symbol: Option<&str>,
) -> Result<Hunk<'a>> {
    let mut lines = text.lines();
    let mut fields = lines.next().context("empty hunk")?.split_whitespace();
    let mut start = || -> Result<usize> {
        let range = fields.next().context("missing hunk range")?;
        Ok(range[1..].split(',').next().unwrap_or_default().parse()?)
    };
    let (mut before, mut after) = (start()?, start()?);
    let mut hunk = Hunk {
        text,
        names: BTreeSet::new(),
        selected: symbol.is_none(),
    };
    for line in lines {
        let (defs, number) = match line.as_bytes().first() {
            Some(b'+') => {
                after += 1;
                (new, after - 1)
            }
            Some(b'-') => {
                before += 1;
                (old, before - 1)
            }
            Some(b' ') => {
                before += 1;
                after += 1;
                continue;
            }
            _ => continue,
        };
        let enclosing = defs.iter().filter(|d| d.start <= number && number <= d.end);
        if let Some(query) = symbol
            && enclosing.clone().any(|d| super::symbol::matches(d, query))
        {
            hunk.selected = true;
        }
        if let Some(d) = enclosing.min_by_key(|d| d.end - d.start) {
            hunk.names.insert(&d.qualified_name);
        }
    }
    Ok(hunk)
}

fn names(defs: BTreeSet<&str>, limit: usize) -> String {
    let extra = defs.len().saturating_sub(limit);
    let mut list = defs.into_iter().take(limit).collect::<Vec<_>>().join(", ");
    if extra > 0 {
        list.push_str(&format!(" (+{extra} more)"));
    }
    list
}

async fn render(
    cwd: &Path,
    base: &str,
    path: &str,
    summary: &str,
    body: &str,
    args: &Args,
) -> Result<String> {
    if body.contains("\ndiff --git ") {
        ensure!(
            args.hunk.is_none() && args.symbol.is_none(),
            "file type changed, use diff(path)"
        );
        return Ok(if args.path.is_some() && args.mode != Mode::Signatures {
            format!("{summary}\n{body}")
        } else {
            format!("{summary} (type change)\n")
        });
    }
    let Some((metadata, changes)) = body.split_once("\n@@ ") else {
        ensure!(
            args.symbol.is_none() && args.hunk.is_none(),
            "no text hunks in {path}"
        );
        return Ok(if args.path.is_some() && args.mode != Mode::Signatures {
            format!("{summary}\n{body}\n")
        } else {
            format!("{summary}\n")
        });
    };
    if args.path.is_some()
        && args.symbol.is_none()
        && args.hunk.is_none()
        && args.mode != Mode::Signatures
        && (!args.auto_index() || body.len() <= super::MIN_TOOL_OUTPUT)
    {
        return Ok(format!("{summary}\n{body}\n"));
    }
    let mut old = Vec::new();
    let mut new = Vec::new();
    if args.hunk.is_none()
        && let Some(config) = repomap::languages().for_path(path)
    {
        let full = cwd.join(path);
        let mut ctx = TagsContext::new();
        if full.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Ok(text) = std::fs::read_to_string(full)
        {
            new = repomap::navigation_defs(&mut ctx, config, &text);
        }
        if !metadata.contains("new file mode")
            && let Ok(text) = git(cwd, &["cat-file", "blob", &format!("{base}:./{path}")]).await
        {
            old = repomap::navigation_defs(&mut ctx, config, &text);
        }
    }
    let mut hunks = Vec::new();
    for text in changes.split("\n@@ ") {
        hunks.push(annotate(text, &old, &new, args.symbol.as_deref())?);
    }
    if args.mode == Mode::Signatures {
        let touched: BTreeSet<_> = hunks.iter().flat_map(|h| h.names.iter().copied()).collect();
        let signatures = |defs: &[Def]| {
            defs.iter()
                .filter(|d| touched.contains(d.qualified_name.as_str()))
                .map(super::symbol::signature)
                .collect::<BTreeSet<_>>()
        };
        let before = signatures(&old);
        let after = signatures(&new);
        let mut out = format!("{summary}\n");
        if touched.is_empty() {
            out.push_str("[no recognized definitions in changed lines]\n");
        }
        for declaration in before.difference(&after) {
            out.push_str(&format!("removed: {declaration}\n"));
        }
        for declaration in &after {
            let mark = if before.contains(declaration) {
                "modified"
            } else {
                "added"
            };
            out.push_str(&format!("{mark}: {declaration}\n"));
        }
        return Ok(out);
    }
    if args.path.is_none() {
        let all = hunks.iter().flat_map(|h| h.names.iter().copied()).collect();
        let list = names(all, 10);
        return Ok(if list.is_empty() {
            format!("{summary}\n")
        } else {
            format!("{summary}  {list}\n")
        });
    }
    if let Some(ids) = &args.hunk {
        ensure!(
            ids.items().iter().all(|&id| id <= hunks.len()),
            "hunk out of range for {path}, expected 1..={}",
            hunks.len()
        );
    }
    let mut selected = String::new();
    let mut index = String::new();
    for (i, h) in hunks.into_iter().enumerate() {
        let n = i + 1;
        if !h.selected
            || args
                .hunk
                .as_ref()
                .is_some_and(|ids| !ids.items().contains(&n))
        {
            continue;
        }
        if !args.auto_index() || selected.len() <= super::MIN_TOOL_OUTPUT {
            selected.push_str("@@ ");
            selected.push_str(h.text);
            if !selected.ends_with('\n') {
                selected.push('\n');
            }
        }
        if !args.auto_index() {
            continue;
        }
        let header = h
            .text
            .lines()
            .next()
            .unwrap_or_default()
            .split_once(" @@")
            .map_or("", |(range, _)| range);
        index.push_str(&format!("#{n} @@ {header} @@  {}\n", names(h.names, 6)));
    }
    ensure!(
        !selected.is_empty(),
        "no matching hunks in {path}; use diff(path) to inspect this file"
    );
    if args.auto_index() && selected.len() > super::MIN_TOOL_OUTPUT {
        return Ok(format!(
            "{summary} — use hunk=[1,2] to select blocks or mode=patch for all matching changes\n{index}"
        ));
    }
    Ok(format!("{summary}\n{metadata}\n{selected}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::lsp::tests::Workspace;

    async fn repo() -> Workspace {
        let dir = Workspace::new();
        git(&dir.0, &["init", "-q"]).await.unwrap();
        dir
    }

    async fn commit(dir: &Workspace) {
        git(&dir.0, &["add", "."]).await.unwrap();
        git(
            &dir.0,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "initial",
            ],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn overview_and_selectors_cover_both_sides_and_skip_context() {
        let dir = repo().await;
        let path = "a b.rs";
        dir.file(
            path,
            "fn removed() {}\nfn same() {}\n\n\n\nfn last() { old(); }\n",
        );
        commit(&dir).await;
        dir.file(
            path,
            "fn added() {}\nfn same() {}\n\n\n\nfn last() { old(); }\n",
        );
        git(&dir.0, &["add", path]).await.unwrap();
        dir.file(
            path,
            "fn added() {}\nfn same() {}\n\n\n\nfn last() { new(); }\n",
        );
        dir.file("notes.md", "private contents");
        let summary = Diff.run(json!({}), &dir.0).await.unwrap();
        assert!(
            summary.contains("a b.rs +2 -2") && summary.contains("added, last, removed"),
            "{summary}"
        );
        assert!(
            summary.contains("? notes.md")
                && !summary.contains("private contents")
                && !summary.contains("same")
        );
        let file = Diff.run(json!({"path":path}), &dir.0).await.unwrap();
        assert!(
            file.contains("+fn added") && file.contains("-fn removed") && file.contains("+fn last")
        );
        let first = Diff
            .run(json!({"path":path,"symbol":"removed"}), &dir.0)
            .await
            .unwrap();
        assert!(first.contains("-fn removed") && !first.contains("+fn last"));
        assert_eq!(
            first,
            Diff.run(json!({"path":path,"hunk":1}), &dir.0)
                .await
                .unwrap()
        );
        assert!(
            Diff.run(json!({"path":path,"symbol":"same"}), &dir.0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn large_patch_has_stable_hunk_numbers_and_literal_paths() {
        let dir = repo().await;
        let path = "[x].txt";
        dir.file(path, "one\na\nb\nc\nd\ntwo\n");
        dir.file("x.txt", "other\n");
        commit(&dir).await;
        dir.file(
            path,
            &format!("{}\na\nb\nc\nd\nlast\n", "large".repeat(900)),
        );
        dir.file("x.txt", "unrelated\n");
        let index = Diff.run(json!({"path":path}), &dir.0).await.unwrap();
        assert!(
            index.contains("#1 @@") && index.contains("#2 @@") && !index.contains("largelarge"),
            "{index}"
        );
        let second = Diff
            .run(json!({"path":path,"hunk":2}), &dir.0)
            .await
            .unwrap();
        assert!(
            second.contains("+last")
                && !second.contains("largelarge")
                && !second.contains("unrelated")
        );
        assert!(
            Diff.run(json!({"path":path,"hunk":3}), &dir.0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn batch_budget_keeps_small_patches_and_indexes_large_files_in_request_order() {
        let dir = repo().await;
        dir.file("big.txt", "old\n");
        dir.file("small.txt", "old\n");
        dir.file("last.txt", "old\n");
        commit(&dir).await;
        dir.file("big.txt", &"A".repeat(6000));
        dir.file("small.txt", "tiny change\n");
        dir.file("last.txt", &"B".repeat(6000));
        let args = json!({"path":["big.txt","small.txt","last.txt"],"context":0});
        let full = Diff.run(args.clone(), &dir.0).await.unwrap();
        assert!(full.contains("+AAAA") && full.contains("+BBBB"));
        let registry = super::super::ToolRegistry::new(
            dir.0.clone(),
            std::sync::Arc::new(crate::skills::Skills::default()),
        );
        let out = registry
            .run_with_history(
                crate::domain::message::Access::ReadOnly,
                None,
                "diff",
                &args.to_string(),
                &[],
                4000,
            )
            .await
            .unwrap();
        assert!(out.len() <= 4000 && out.starts_with("big.txt"), "{out}");
        assert_eq!(out.matches("#1 @@").count(), 2, "{out}");
        assert_eq!(out.matches("context=0").count(), 2);
        assert!(!out.contains("+AAAA") && !out.contains("+BBBB"));
        assert!(out.find("+tiny change").unwrap() < out.find("last.txt").unwrap());
        let selected = Diff
            .run(json!({"path":"last.txt","hunk":1,"context":0}), &dir.0)
            .await
            .unwrap();
        assert!(selected.contains("+BBBB"));
    }

    #[test]
    fn compact_indexes_share_bytes_and_preserve_unicode() {
        let patch = |name: &str| {
            format!(
                "{name} +10 -10\n{}",
                "@@ -1 +1 @@ имя\n-old\n+new\n".repeat(10)
            )
        };
        let files = vec![patch("первый"), patch("последний")];
        let out = batch_output(files.clone(), 300, 1);
        assert!(out.len() <= 300, "{out}");
        assert_eq!(out.matches("#1 @@").count(), 2, "{out}");
        assert!(out.contains("последний") && !out.contains("#10 @@"));
        // If even the labels exceed the budget keep the original for spilling.
        assert_eq!(batch_output(files.clone(), 1, 1), files.concat());
    }

    #[tokio::test]
    async fn batched_paths_honor_context_order_and_literal_names() {
        let dir = repo().await;
        dir.file("a.txt", "keep this\nold\nkeep that\n");
        dir.file("b space.txt", "before\n");
        dir.file("clean.txt", "same\n");
        commit(&dir).await;
        dir.file("a.txt", "keep this\nnew\nkeep that\n");
        dir.file("b space.txt", "after\n");
        let out = Diff
            .run(
                json!({"path":["b space.txt","a.txt","./a.txt","clean.txt"],"context":0}),
                &dir.0,
            )
            .await
            .unwrap();
        assert!(
            out.starts_with("b space.txt") && out.contains("+after") && out.contains("-old\n+new"),
            "{out}"
        );
        assert_eq!(out.matches("+new").count(), 1);
        assert!(out.contains("clean.txt: no local changes") && !out.contains(" keep that"));
        let expanded = Diff
            .run(json!({"path":"a.txt","context":2}), &dir.0)
            .await
            .unwrap();
        assert!(expanded.contains(" keep that"));
    }

    #[tokio::test]
    async fn explicit_patch_and_hunk_lists_bypass_index_without_losing_trailing_edits() {
        let dir = repo().await;
        dir.file("a.txt", "a\n1\n2\n3\nb\n1\n2\n3\nc\n");
        commit(&dir).await;
        dir.file(
            "a.txt",
            &format!("{}\n1\n2\n3\nB\n1\n2\n3\nC\n", "A".repeat(4500)),
        );
        for args in [
            json!({"path":"a.txt","mode":"patch"}),
            json!({"path":"a.txt","context":0}),
        ] {
            let out = Diff.run(args, &dir.0).await.unwrap();
            assert!(out.contains("+AAAA") && out.contains("+B\n") && out.contains("+C\n"));
        }
        let out = Diff
            .run(json!({"path":"a.txt","hunk":[3,1,3]}), &dir.0)
            .await
            .unwrap();
        assert!(out.contains("+AAAA") && !out.contains("+B\n") && out.ends_with("+C\n"));
        assert_eq!(out.matches("+C\n").count(), 1);
        assert!(
            Diff.run(json!({"path":"a.txt","hunk":[1,4]}), &dir.0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn signatures_cover_added_removed_and_body_only_changes() {
        let dir = repo().await;
        dir.file(
            "lib.rs",
            "fn removed() {}\nfn same() {}\nfn f() {\n old();\n}\n",
        );
        commit(&dir).await;
        dir.file(
            "lib.rs",
            "fn added() { private(); }\nfn same() {}\nfn f() {\n changed();\n}\n",
        );
        let out = Diff
            .run(json!({"path":"lib.rs","mode":"signatures"}), &dir.0)
            .await
            .unwrap();
        assert!(
            out.contains("removed: fn removed()")
                && out.contains("added: fn added()")
                && out.contains("modified: fn f()"),
            "{out}"
        );
        assert!(
            !out.contains("same") && !out.contains("private") && !out.contains("changed()"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn pathless_signatures_cover_tracked_changes_and_list_untracked_paths() {
        let dir = repo().await;
        dir.file("a.rs", "fn removed() {}\n");
        dir.file("b.rs", "fn kept() { old(); }\n");
        dir.file("notes.txt", "before\n");
        commit(&dir).await;
        let args = json!({"mode":"signatures"});
        assert_eq!(
            Diff.run(args.clone(), &dir.0).await.unwrap(),
            "No local changes found."
        );
        dir.file("a.rs", "fn added() {}\n");
        git(&dir.0, &["add", "a.rs"]).await.unwrap();
        dir.file("b.rs", "fn kept() { changed(); }\n");
        dir.file("notes.txt", "after\n");
        dir.file("new.rs", "fn private() {}\n");
        let out = Diff.run(args, &dir.0).await.unwrap();
        assert!(
            out.starts_with(
                "Changes vs HEAD.\nSignatures: added, removed, modified (signature unchanged)."
            ),
            "{out}"
        );
        for expected in [
            "a.rs +1 -1",
            "removed: fn removed()",
            "added: fn added()",
            "b.rs +1 -1",
            "modified: fn kept()",
            "notes.txt +1 -1 (signatures unavailable)",
            "? new.rs",
        ] {
            assert!(out.contains(expected), "{out}");
        }
        assert!(!out.contains("private") && !out.contains("changed()"));
        let batch = Diff
            .run(json!({"mode":"signatures","path":["a.rs","b.rs"]}), &dir.0)
            .await
            .unwrap();
        assert_eq!(batch.matches("Signatures:").count(), 1);
        assert!(!batch.contains("notes.txt") && !batch.contains("new.rs"));
        let overview = Diff.run(json!({}), &dir.0).await.unwrap();
        assert!(!overview.contains("Signatures:") && !overview.contains("fn added()"));
    }

    #[tokio::test]
    async fn invalid_batches_fail_before_reading_files() {
        let dir = repo().await;
        for args in [
            json!({"path":[]}),
            json!({"path":["a","../outside"]}),
            json!({"path":"a","hunk":[]}),
            json!({"path":["a","b"],"hunk":1}),
            json!({"path":"a","context":51}),
            json!({"path":"a","mode":"signatures","context":0}),
            json!({"mode":"patch"}),
            json!({"mode":"signatures","context":0}),
            json!({"mode":"signatures","hunk":1}),
            json!({"mode":"signatures","symbol":"f"}),
        ] {
            assert!(Diff.run(args, &dir.0).await.is_err());
        }
    }

    #[tokio::test]
    async fn binary_untracked_and_ignored_files_do_not_expose_contents() {
        let dir = repo().await;
        dir.file(".gitignore", "ignored.txt\n");
        dir.file("blob.bin", "before\0binary");
        commit(&dir).await;
        dir.file("blob.bin", "after\0binary");
        dir.file("ignored.txt", "ignored");
        dir.file("new.txt", "secret");
        let out = Diff.run(json!({}), &dir.0).await.unwrap();
        assert!(
            out.contains("blob.bin binary") && out.contains("? new.txt"),
            "{out}"
        );
        assert!(!out.contains("ignored") && !out.contains("secret") && !out.contains("after"));
        let out = Diff.run(json!({"path":"new.txt"}), &dir.0).await.unwrap();
        assert!(out.contains("untracked") && !out.contains("secret"));
    }

    #[tokio::test]
    async fn unborn_branch_clean_tree_and_subdirectory_scope() {
        let dir = repo().await;
        std::fs::create_dir(dir.0.join("inner")).unwrap();
        let sub = dir.0.join("inner");
        dir.file("inner/lib.rs", "fn gone() {}\n");
        dir.file("outside.rs", "fn outer() {}\n");
        git(&dir.0, &["add", "."]).await.unwrap();
        let out = Diff.run(json!({}), &sub).await.unwrap();
        assert!(
            out.contains("lib.rs +1 -0") && !out.contains("outside"),
            "{out}"
        );
        commit(&dir).await;
        assert!(
            Diff.run(json!({}), &sub)
                .await
                .unwrap()
                .contains("No local changes")
        );
        dir.file("outside.rs", "fn changed() {}\n");
        std::fs::remove_file(sub.join("lib.rs")).unwrap();
        let out = Diff.run(json!({}), &sub).await.unwrap();
        assert!(
            out.contains("lib.rs +0 -1") && out.contains("gone") && !out.contains("outside"),
            "{out}"
        );
        // An explicit path may leave the working directory and diff inside the
        // repository that contains it, even when a pathless overview stays scoped.
        let out = Diff
            .run(json!({"path":"../outside.rs"}), &sub)
            .await
            .unwrap();
        assert!(
            out.contains("outside.rs") && out.contains("fn changed"),
            "{out}"
        );
        for args in [
            json!({"hunk":1}),
            json!({"path":"lib.rs","hunk":0}),
            json!({"path":"lib.rs","symbol":"gone","hunk":1}),
        ] {
            assert!(Diff.run(args, &sub).await.is_err());
        }
    }

    #[tokio::test]
    async fn paths_outside_the_root_diff_in_their_own_repository() {
        let dir = Workspace::new();
        std::fs::create_dir(dir.0.join("a")).unwrap();
        std::fs::create_dir(dir.0.join("b")).unwrap();
        let (a, b) = (dir.0.join("a"), dir.0.join("b"));
        for repo in [&a, &b] {
            git(repo, &["init", "-q"]).await.unwrap();
        }
        std::fs::write(b.join("lib.rs"), "fn f() { old(); }\n").unwrap();
        std::fs::write(dir.0.join("loose.rs"), "not tracked\n").unwrap();
        git(&b, &["add", "."]).await.unwrap();
        git(
            &b,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "initial",
            ],
        )
        .await
        .unwrap();
        std::fs::write(b.join("lib.rs"), "fn f() { new(); }\n").unwrap();
        let out = Diff
            .run(json!({"path": ["../b/lib.rs"]}), &a)
            .await
            .unwrap();
        assert!(
            out.contains("lib.rs +1 -1") && out.contains("fn f"),
            "{out}"
        );
        // A file outside every Git repository is still an error.
        assert!(Diff.run(json!({"path":"../loose.rs"}), &a).await.is_err());
    }
}
