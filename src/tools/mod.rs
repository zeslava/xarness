mod dependency;
mod diff;
mod edit;
mod grep;
mod jobs;
mod ls;
mod lsp;
mod mcp;
mod read;
mod run;
mod skill;
mod symbol;
mod write;

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::domain::message::{Access, Message};
use crate::domain::ports::{Tool, ToolSpec};
use crate::skills::Skills;

pub(crate) use edit::{display_arguments, edit_order};
pub(crate) use skill::NAME as SKILL_TOOL;

/// Bounds for the per-result budget computed by the agent, in bytes.
pub(crate) const MIN_TOOL_OUTPUT: usize = 4_000;
pub(crate) const MAX_TOOL_OUTPUT: usize = 16_000;

/// Tools whose `path` may leave the working directory after approval.
const PATH_TOOLS: [&str; 14] = [
    "diff",
    "read",
    "read_file",
    "read_symbol",
    "outline",
    "list_dir",
    "grep",
    "write_file",
    "delete_lines",
    "insert",
    "replace_symbol",
    "replace",
    "find_usages",
    "goto_definition",
];

pub struct ToolRegistry {
    dependencies: dependency::Cache,
    root: PathBuf,
    tools: Vec<Arc<dyn Tool>>,
    diff: Option<Arc<dyn Tool>>,
    jobs: Arc<jobs::Jobs>,
    /// Added once MCP servers connect, after startup.
    mcp: RwLock<Vec<Arc<dyn Tool>>>,
    lsp: Option<Arc<crate::adapters::lsp::Manager>>,
}

impl ToolRegistry {
    pub fn new(root: PathBuf, skills: Arc<Skills>) -> Self {
        let jobs = Arc::new(jobs::Jobs::default());
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(read::Read),
            Arc::new(read::ReadFile),
            Arc::new(symbol::ReadSymbol),
            Arc::new(read::Outline),
            Arc::new(ls::ListDir),
            Arc::new(grep::Grep),
            Arc::new(write::WriteFile),
            Arc::new(edit::Structured::Delete),
            Arc::new(edit::Structured::Insert),
            Arc::new(edit::Structured::Symbol),
            Arc::new(edit::Replace),
            Arc::new(run::RunCommand {
                jobs: Arc::clone(&jobs),
            }),
            Arc::new(jobs::JobTool {
                jobs: Arc::clone(&jobs),
            }),
        ];
        // Built-in skills are for the user and have no files to read.
        if skills.list.iter().any(|s| s.builtin.is_none()) {
            tools.push(Arc::new(skill::SkillTool { skills }));
        }
        Self {
            dependencies: dependency::Cache::default(),
            diff: diff::for_root(&root),
            root,
            tools,
            jobs,
            mcp: RwLock::default(),
            lsp: None,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn with_lsp(mut self, manager: Arc<crate::adapters::lsp::Manager>) -> Self {
        if manager.enabled() {
            self.tools.push(Arc::new(lsp::Navigation {
                manager: manager.clone(),
                references: true,
            }));
            self.tools.push(Arc::new(lsp::Navigation {
                manager: manager.clone(),
                references: false,
            }));
        }
        self.lsp = Some(manager);
        self
    }

    pub fn lsp_status(&self) -> String {
        self.lsp
            .as_ref()
            .map_or_else(|| "lsp: no servers configured".into(), |m| m.status())
    }

    pub fn lsp_manager(&self) -> Option<Arc<crate::adapters::lsp::Manager>> {
        self.lsp.clone()
    }

    /// The same tools working in `root`, for a subagent sent to another directory. MCP tools
    /// connected later are not added to it, which is fine for a registry that lives one call.
    pub fn rooted(&self, root: PathBuf) -> Self {
        Self {
            dependencies: dependency::Cache::default(),
            diff: if root == self.root {
                self.diff.clone()
            } else {
                diff::for_root(&root)
            },
            root,
            tools: self.tools.clone(),
            jobs: Arc::clone(&self.jobs),
            lsp: self.lsp.clone(),
            mcp: RwLock::new(
                self.mcp
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            ),
        }
    }

    /// `tx` receives a report for each background job that exits.
    pub fn watch_jobs(&self, tx: UnboundedSender<String>) {
        self.jobs.notify(tx);
    }

    pub fn running_jobs(&self) -> usize {
        self.jobs.running_count()
    }

    pub fn add_mcp(&self, tools: Vec<Arc<dyn Tool>>) {
        self.mcp
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(tools);
    }

    /// `allow` restricts the tools by name, for subagents.
    fn available(&self, access: Access, allow: Option<&[String]>) -> Vec<Arc<dyn Tool>> {
        let mcp = self.mcp.read().unwrap_or_else(PoisonError::into_inner);
        self.diff
            .iter()
            .chain(&self.tools)
            .filter(|t| access != Access::ReadOnly || !t.mutating())
            .chain(mcp.iter())
            .filter(|t| allow.is_none_or(|a| a.contains(&t.spec().name)))
            .cloned()
            .collect()
    }

    fn find(&self, access: Access, allow: Option<&[String]>, name: &str) -> Option<Arc<dyn Tool>> {
        self.available(access, allow)
            .into_iter()
            .find(|t| t.spec().name == name)
    }

    pub fn specs(&self, access: Access, allow: Option<&[String]>) -> Vec<ToolSpec> {
        let mut specs: Vec<_> = self
            .available(access, allow)
            .iter()
            .filter(|t| t.mcp_address().is_none())
            .map(|t| t.spec())
            // Legacy allowlists retain only the capabilities they originally granted.
            .filter(|t| allow.is_some() || t.name != "read_file")
            .collect();
        specs.extend(self.mcp_spec(access, allow));
        specs
    }

    /// Unknown tools count as mutating.
    pub fn is_mutating(&self, name: &str) -> bool {
        self.find(Access::Full, None, name)
            .is_none_or(|t| t.mutating())
    }

    /// Besides tools that always ask, a path tool asks when its `path` leaves the working
    /// directory, and a mutating tool asks unless access is full (only MCP tools are offered
    /// to a read-only run).
    pub fn needs_approval(&self, access: Access, name: &str, arguments: &str) -> bool {
        let Ok((name, arguments)) = self.resolve_call(access, None, name, arguments) else {
            return false;
        };
        if name == "mcp" {
            return false; // Local help never requires approval.
        }
        let name = name.as_str();
        let Some(tool) = self.find(Access::Full, None, name) else {
            return false;
        };
        let args = serde_json::from_str::<Value>(&arguments).unwrap_or(Value::Null);
        tool.needs_approval(&args)
            || (access != Access::Full && tool.mutating())
            || (PATH_TOOLS.contains(&name)
                && args["path"]
                    .as_array()
                    .map_or_else(|| std::slice::from_ref(&args["path"]), Vec::as_slice)
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|p| {
                        dependency::is_virtual(p) || !lexical(&self.root, p).starts_with(&self.root)
                    }))
    }

    #[cfg(test)]
    pub async fn run(
        &self,
        access: Access,
        allow: Option<&[String]>,
        name: &str,
        arguments: &str,
    ) -> Result<String> {
        self.run_with_history(access, allow, name, arguments, &[], MAX_TOOL_OUTPUT)
            .await
    }

    pub async fn run_with_history(
        &self,
        access: Access,
        allow: Option<&[String]>,
        name: &str,
        arguments: &str,
        history: &[Message],
        cap: usize,
    ) -> Result<String> {
        let (name, arguments) = self.resolve_call(access, allow, name, arguments)?;
        if name == "mcp" {
            return self.mcp_help(access, allow, &arguments);
        }
        let name = name.as_str();
        let tool = self.find(access, allow, name).ok_or_else(|| match allow {
            Some(_) if self.find(access, None, name).is_some() => {
                anyhow!("tool `{name}` is not available to this agent")
            }
            _ if self.find(Access::Full, None, name).is_some() => {
                anyhow!("tool `{name}` is not available to a read-only agent")
            }
            _ => anyhow!("unknown tool `{name}`"),
        })?;
        let mut args: Value = if arguments.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_str(&arguments).map_err(|e| anyhow!("invalid arguments: {e}"))?
        };
        if PATH_TOOLS.contains(&name) {
            if let Some(path) = args["path"].as_str().filter(|p| dependency::is_virtual(p)) {
                anyhow::ensure!(
                    matches!(
                        name,
                        "read" | "read_file" | "read_symbol" | "outline" | "grep" | "list_dir"
                    ),
                    "dependency paths are for reading and searching only"
                );
                let file = self.dependencies.resolve(&self.root, path).await?;
                if name == "outline" && file.is_dir() {
                    return dependency::outline(&file, path);
                }
                args["path"] = Value::String(
                    file.to_str()
                        .context("non-UTF-8 dependency path")?
                        .to_owned(),
                );
            } else if args["path"].as_array().is_some_and(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .any(dependency::is_virtual)
            }) {
                anyhow::bail!("dependency paths require a single path");
            }
        }
        if name == "diff" {
            return diff::run_with_budget(args, &self.root, cap).await;
        }
        let structured = edit::Structured::named(name);
        if structured.is_some() || name == "replace" {
            let can_read = allow.is_none_or(|names| {
                names
                    .iter()
                    .any(|n| matches!(n.as_str(), "read" | "read_file"))
            });
            let preview = can_read.then_some(cap);
            return if let Some(kind) = structured {
                kind.call(args, &self.root, history, preview)
            } else {
                edit::Replace.call(args, &self.root, preview)
            };
        }
        tool.run(args, &self.root).await
    }
}

pub(crate) fn parse<T: DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|e| anyhow!("invalid arguments: {e}"))
}

/// Allows any path; callers must gate access outside the working directory on approval
/// (`ToolRegistry::needs_approval`, or the agent's directory check).
/// Lexical resolution: the target may not exist yet, so no canonicalize. Symlinks are not followed.
pub(crate) fn resolve_path(root: &Path, path: &str) -> Result<PathBuf> {
    Ok(lexical(root, path))
}

/// Relative paths start at `root`; a leading `~` is the home directory.
fn lexical(root: &Path, path: &str) -> PathBuf {
    let (mut out, rest) = match (path.strip_prefix('~'), dirs::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            (home, rest.trim_start_matches('/'))
        }
        _ => (root.to_path_buf(), path),
    };
    for c in Path::new(rest).components() {
        match c {
            Component::RootDir | Component::Prefix(_) => out = PathBuf::from(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
        }
    }
    out
}

fn spill_dir(root: &Path) -> PathBuf {
    root.join(".xarness").join("tmp")
}

/// Saves the full text of an output that is shown cut, so the model can read the rest in parts
/// instead of running the command again. Returns the path relative to `root`; `None` if the
/// write fails.
pub(crate) fn spill(root: &Path, text: &str) -> Option<String> {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = spill_dir(root);
    std::fs::create_dir_all(&dir).ok()?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(ignore, "*\n").ok()?;
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let path = dir.join(format!(
        "{millis}-{}.txt",
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, text).ok()?;
    Some(display(root, &path))
}

/// Spilled outputs only matter to the conversation that produced them.
pub(crate) fn clear_spills(root: &Path) {
    let _ = std::fs::remove_dir_all(spill_dir(root));
}

pub(crate) fn spilled_note(path: &str) -> String {
    format!(
        "full output saved to {path}: search it with grep or use read with offset and limit \
         instead of repeating the call"
    )
}

/// Where a command's output that was shown cut can be read whole.
fn command_note(root: &Path, text: &str) -> String {
    match spill(root, text) {
        Some(p) => spilled_note(&p),
        None => "to read it all, redirect the command to a file and use read on it \
                 in parts"
            .into(),
    }
}

pub(crate) fn clip(line: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    match line.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &line[..i]).into(),
        None => line.into(),
    }
}

pub(crate) fn display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn init_git(root: &Path) {
        assert!(
            std::process::Command::new("git")
                .current_dir(root)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
    }

    #[tokio::test]
    async fn diff_availability_is_fixed_for_each_registry_root() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        let registry = || ToolRegistry::new(root.0.clone(), Arc::new(Skills::default()));
        let has_diff = |tools: &ToolRegistry| {
            tools
                .specs(Access::Full, None)
                .iter()
                .any(|s| s.name == "diff")
        };
        let before = registry();
        assert!(!has_diff(&before));
        assert!(before.run(Access::Full, None, "diff", "{}").await.is_err());
        init_git(&root.0);
        assert!(!has_diff(&before));
        assert!(!has_diff(&before.rooted(root.0.clone())));
        let after = registry();
        assert!(has_diff(&after));
        let sub = root.0.join("src");
        std::fs::create_dir(&sub).unwrap();
        assert!(has_diff(&before.rooted(sub)));
        // Inside .git the command succeeds but prints false.
        assert!(!has_diff(&after.rooted(root.0.join(".git"))));
        let outside = crate::adapters::lsp::tests::Workspace::new();
        assert!(!has_diff(&after.rooted(outside.0.clone())));
    }

    #[tokio::test]
    async fn diff_is_read_only_and_respects_tool_permissions() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        init_git(&root.0);
        let tools = ToolRegistry::new(root.0.clone(), Arc::new(Skills::default()));
        for access in [Access::Full, Access::Plan, Access::ReadOnly] {
            assert!(tools.specs(access, None).iter().any(|s| s.name == "diff"));
            assert!(!tools.needs_approval(access, "diff", r#"{"path":"a.rs"}"#));
            assert!(tools.needs_approval(access, "diff", r#"{"path":"../a.rs"}"#));
            assert!(tools.needs_approval(access, "diff", r#"{"path":["a.rs","../b.rs"]}"#));
            assert!(!tools.needs_approval(access, "diff", r#"{"path":["a.rs","b.rs"]}"#));
            let allow = ["read".to_string()];
            assert!(
                tools
                    .run(access, Some(&allow), "diff", "{}")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("not available")
            );
        }
    }

    #[tokio::test]
    async fn specialized_reads_are_public_and_legacy_allowlists_stay_restricted() {
        let root = crate::adapters::lsp::tests::Workspace::new();
        root.file("a.rs", "fn f() {}\n");
        let tools = ToolRegistry::new(root.0.clone(), Arc::new(Skills::default()));
        for access in [Access::Full, Access::Plan, Access::ReadOnly] {
            let specs = tools.specs(access, None);
            assert_eq!(
                specs
                    .iter()
                    .filter(|t| t.name.starts_with("read"))
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>(),
                ["read", "read_symbol"]
            );
            let read = specs.iter().find(|s| s.name == "read").unwrap();
            for key in ["outline", "symbol"] {
                assert!(read.parameters["properties"].get(key).is_none());
            }
            for name in ["outline", "read_symbol"] {
                assert!(specs.iter().any(|s| s.name == name));
                assert!(tools.needs_approval(access, name, r#"{"path":"../a.rs"}"#));
            }
            let outline = tools
                .run(access, None, "outline", r#"{"path":"a.rs"}"#)
                .await
                .unwrap();
            assert!(outline.starts_with("[outline of "));
            assert!(outline.contains("read_symbol("));
            let source = tools
                .run(access, None, "read_symbol", r#"{"symbol":["f"]}"#)
                .await
                .unwrap();
            assert!(source.contains("fn f() {}"));
            assert!(!tools.needs_approval(access, "read", r#"{"symbol":"f"}"#));
            assert!(tools.needs_approval(access, "read", r#"{"path":"../src","symbol":"f"}"#));
            assert!(
                tools
                    .run(access, None, "read", r#"{"symbol":"f"}"#)
                    .await
                    .unwrap()
                    .contains("fn f()")
            );
            for old in ["read_file", "read_symbol"] {
                let allow = [old.to_owned()];
                let specs = tools.specs(access, Some(&allow));
                assert_eq!(specs.len(), 1);
                assert_eq!(specs[0].name, old);
                assert!(
                    tools
                        .run(access, Some(&allow), "read", r#"{"symbol":"f"}"#)
                        .await
                        .is_err()
                );
                assert!(
                    tools
                        .run(access, Some(&allow), old, r#"{"path":"a.rs"}"#)
                        .await
                        .is_ok()
                );
            }
        }
    }

    #[test]
    fn external_paths_need_approval_for_all_file_tools() {
        let dir = crate::adapters::lsp::tests::Workspace::new();
        let root = &dir.0;
        init_git(root);
        let tools = ToolRegistry::new(root.clone(), Arc::new(Skills::default()))
            .with_lsp(crate::adapters::lsp::tests::manager());
        let outside = root.with_file_name("xarness-outside").join("file.txt");
        for (path, external) in [
            ("file.txt".to_string(), false),
            ("nested/../file.txt".to_string(), false),
            (root.join("file.txt").to_string_lossy().into_owned(), false),
            ("../xarness-outside/file.txt".to_string(), true),
            (outside.to_string_lossy().into_owned(), true),
            ("~/xarness-outside/file.txt".to_string(), true),
        ] {
            let args = json!({"path": path, "content": "hello"}).to_string();
            for name in PATH_TOOLS {
                assert_eq!(
                    tools.needs_approval(Access::Full, name, &args),
                    external,
                    "{name}: {path}"
                );
            }
            for name in [
                "write_file",
                "delete_lines",
                "insert",
                "replace_symbol",
                "replace",
            ] {
                assert!(tools.needs_approval(Access::Plan, name, &args));
            }
        }
    }

    #[tokio::test]
    async fn unread_edit_respects_read_permissions_and_output_limit() {
        let dir = crate::adapters::lsp::tests::Workspace::new();
        let original = format!("secret\n{}\nend\n", "🦀".repeat(MIN_TOOL_OUTPUT));
        let file = dir.file("a.txt", &original);
        let tools = ToolRegistry::new(dir.0.clone(), Arc::new(Skills::default()));
        let args = r#"{"path":"a.txt","start_line":1,"end_line":3}"#;
        for allowed in ["read_symbol", "read", "read_file"] {
            let allow = ["delete_lines".to_owned(), allowed.to_owned()];
            let err = tools
                .run_with_history(
                    Access::Full,
                    Some(&allow),
                    "delete_lines",
                    args,
                    &[],
                    MIN_TOOL_OUTPUT,
                )
                .await
                .unwrap_err();
            let content = format!("error: {err:#}");
            assert_eq!(content.contains("    1\tsecret"), allowed != "read_symbol");
            if allowed != "read_symbol" {
                assert!(content.contains("next offset=2 limit=2"));
            }
            assert!(content.len() <= MIN_TOOL_OUTPUT);
            assert!(!content.contains('🦀'));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn edit_tools_are_independently_granted_and_reject_crossed_arguments() {
        let dir = crate::adapters::lsp::tests::Workspace::new();
        let file = dir.file("a.txt", "before");
        let tools = ToolRegistry::new(dir.0.clone(), Arc::new(Skills::default()));
        let range = r#"{"path":"a.txt","start_line":1,"end_line":1}"#;
        let replace = r#"{"path":"a.txt","old_string":"before","new_string":"after"}"#;
        for (name, other, args) in [
            ("delete_lines", "replace", replace),
            ("replace", "delete_lines", range),
        ] {
            let allow = [name.to_string()];
            for access in [Access::Full, Access::Plan] {
                let specs = tools.specs(access, Some(&allow));
                assert_eq!(specs.len(), 1);
                assert_eq!(specs[0].name, name);
                assert!(
                    tools
                        .run(access, Some(&allow), other, args)
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("not available")
                );
            }
            assert!(tools.specs(Access::ReadOnly, Some(&allow)).is_empty());
            assert!(tools.run(Access::Full, None, name, args).await.is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        }
    }

    #[tokio::test]
    async fn external_write_and_edit_run_after_approval_but_are_unavailable_read_only() {
        let base = std::env::temp_dir().join(format!("xarness-write-{}", std::process::id()));
        let root = base.join("project");
        let target = base.join("outside/nested/file.txt");
        let tools = ToolRegistry::new(root, Arc::new(Skills::default()));
        let args = json!({"path": "../outside/nested/file.txt", "content": "hello"}).to_string();

        assert!(tools.needs_approval(Access::Full, "write_file", &args));
        assert!(
            tools
                .run(Access::ReadOnly, None, "write_file", &args)
                .await
                .is_err()
        );
        assert!(!target.exists());

        // The agent calls run only after the user approves.
        tools
            .run(Access::Full, None, "write_file", &args)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");

        let args = json!({"path": target, "content": "updated"}).to_string();
        assert!(tools.needs_approval(Access::Full, "write_file", &args));
        tools
            .run(Access::Full, None, "write_file", &args)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated");

        for path in [
            "../outside/nested/file.txt".to_string(),
            target.to_string_lossy().into_owned(),
        ] {
            let args =
                json!({"path": path, "old_string": "updated", "new_string": "edited"}).to_string();
            assert!(tools.needs_approval(Access::Full, "replace", &args));
            assert!(
                tools
                    .run(Access::ReadOnly, None, "replace", &args)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated");

            tools
                .run(Access::Full, None, "replace", &args)
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited");
            std::fs::write(&target, "updated").unwrap();
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}
