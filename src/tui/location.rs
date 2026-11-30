use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::sync::mpsc;

/// Git status must never run in a frame or a UI event handler.
pub struct Location {
    root: PathBuf,
    value: String,
    generation: u64,
    tx: mpsc::UnboundedSender<(u64, String)>,
    rx: mpsc::UnboundedReceiver<(u64, String)>,
}

impl Location {
    pub fn new(root: &Path) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut location = Self {
            root: root.to_path_buf(),
            value: short_path(root),
            generation: 0,
            tx,
            rx,
        };
        location.refresh();
        location
    }

    pub fn refresh(&mut self) {
        self.generation += 1;
        let generation = self.generation;
        let root = self.root.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send((generation, location(&root).await));
        });
    }

    pub async fn receive(&mut self) {
        while let Some((generation, value)) = self.rx.recv().await {
            if generation == self.generation {
                self.value = value;
                return;
            }
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

/// `root` shortened to `~/…` under home, plus the git branch if it is inside a repository,
/// marked `*` with uncommitted changes (untracked files included) and `✓` without.
async fn location(root: &Path) -> String {
    let path = short_path(root);
    match branch(root) {
        Some(b) => match dirty(root).await {
            Some(true) => format!("{path} · {b} *"),
            Some(false) => format!("{path} · {b} ✓"),
            None => format!("{path} · {b}"),
        },
        None => path,
    }
}

fn short_path(root: &Path) -> String {
    let home = dirs::home_dir();
    match home.as_deref().and_then(|h| root.strip_prefix(h).ok()) {
        Some(rel) if rel.as_os_str().is_empty() => "~".to_string(),
        Some(rel) => format!("~/{}", rel.display()),
        None => root.display().to_string(),
    }
}

/// Read from `HEAD` rather than by running git, so it is cheap enough to refresh every turn.
fn branch(root: &Path) -> Option<String> {
    let dot_git = root
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|p| p.exists())?;
    // Worktrees and submodules have a `.git` file pointing at the real git dir.
    let git_dir = if dot_git.is_file() {
        let s = std::fs::read_to_string(&dot_git).ok()?;
        dot_git.parent()?.join(s.strip_prefix("gitdir:")?.trim())
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: ") {
        Some(r) => r.strip_prefix("refs/heads/").unwrap_or(r).to_string(),
        None => head.get(..7)?.to_string(),
    })
}

/// `None` if git is not installed or fails.
async fn dirty(root: &Path) -> Option<bool> {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::process::detach_terminal(command.as_std_mut());
    let out = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    out.status.success().then_some(!out.stdout.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn old_status_results_cannot_replace_the_current_location() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut location = Location {
            root: PathBuf::new(),
            value: "initial".into(),
            generation: 2,
            tx,
            rx,
        };
        location.tx.send((1, "old branch".into())).unwrap();
        location.tx.send((2, "current branch".into())).unwrap();
        location.receive().await;
        assert_eq!(location.to_string(), "current branch");
    }
}
