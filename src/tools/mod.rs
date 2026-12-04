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

use anyhow::{Result, anyhow};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::domain::message::Access;
use crate::domain::ports::{Tool, ToolSpec};
use crate::skills::Skills;

pub(crate) use skill::NAME as SKILL_TOOL;

/// Tools whose `path` may leave the working directory after approval.
const PATH_TOOLS: [&str; 8] = [
    "read_file",
    "read_symbol",
    "list_dir",
    "grep",
    "write_file",
    "edit_file",
    "find_usages",
    "goto_definition",
];

pub struct ToolRegistry {
    root: PathBuf,
    tools: Vec<Arc<dyn Tool>>,
    jobs: Arc<jobs::Jobs>,
    /// Added once MCP servers connect, after startup.
    mcp: RwLock<Vec<Arc<dyn Tool>>>,
    lsp: Option<Arc<crate::adapters::lsp::Manager>>,
}

impl ToolRegistry {
    pub fn new(root: PathBuf, skills: Arc<Skills>) -> Self {
        let jobs = Arc::new(jobs::Jobs::default());
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(read::ReadFile),
            Arc::new(symbol::ReadSymbol),
            Arc::new(ls::ListDir),
            Arc::new(grep::Grep),
            Arc::new(write::WriteFile),
            Arc::new(edit::EditFile),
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
        self.tools
            .iter()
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
                && args
                    .get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !lexical(&self.root, p).starts_with(&self.root)))
    }

    pub async fn run(
        &self,
        access: Access,
        allow: Option<&[String]>,
        name: &str,
        arguments: &str,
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
        let args: Value = if arguments.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_str(&arguments).map_err(|e| anyhow!("invalid arguments: {e}"))?
        };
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
        "full output saved to {path}: read it in parts with read_file or search it with grep \
         instead of repeating the call"
    )
}

/// Where a command's output that was shown cut can be read whole.
fn command_note(root: &Path, text: &str) -> String {
    match spill(root, text) {
        Some(p) => spilled_note(&p),
        None => "to read it all, redirect the command to a file and read that with read_file \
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

    #[test]
    fn external_paths_need_approval_for_all_file_tools() {
        let root = std::env::temp_dir().join("xarness-approval");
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
            for name in ["write_file", "edit_file"] {
                assert!(tools.needs_approval(Access::Plan, name, &args));
            }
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
            assert!(tools.needs_approval(Access::Full, "edit_file", &args));
            assert!(
                tools
                    .run(Access::ReadOnly, None, "edit_file", &args)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated");

            tools
                .run(Access::Full, None, "edit_file", &args)
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited");
            std::fs::write(&target, "updated").unwrap();
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}
