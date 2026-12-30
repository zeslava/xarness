use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::jobs::Jobs;
use futures::FutureExt;
use futures::future::BoxFuture;

use crate::domain::ports::{Tool, ToolSpec};

pub struct RunCommand {
    pub jobs: Arc<Jobs>,
}

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    pipefail: bool,
}

const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LINES: usize = 60;
const OK_TAIL_LINES: usize = 10;
/// Successful output up to this size is kept whole whatever its line count: a diff or a log is
/// read for its content, while build noise worth cutting is usually longer.
const OK_WHOLE_BYTES: usize = 16_000;
const MAX_LINE_CHARS: usize = 300;

impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run".into(),
            description: "Run a shell command in the working directory (120s timeout). Use dedicated tools for source navigation. Run builds, tests and linters directly in separate calls. If a check needs a pipeline, set pipefail and make that pipeline the last command. Long output is condensed and saved to a named file. Background commands return a job ID and report on exit.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Passed to sh, or Bash with pipefail" },
                    "background": { "type": "boolean", "description": "Start without waiting and return a job id" },
                    "pipefail": { "type": "boolean", "description": "Use Bash so an earlier failure in a pipeline affects its exit status" }
                },
                "required": ["command"]
            }),
        }
    }

    fn mutating(&self) -> bool {
        true
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn run(&self, args: Value, root: &Path) -> BoxFuture<'static, Result<String>> {
        let jobs = Arc::clone(&self.jobs);
        let root = root.to_path_buf();
        async move {
            let a: Args = super::parse(args)?;
            if a.background {
                let id = jobs.start(&a.command, &root, a.pipefail)?;
                return Ok(format!(
                    "started job #{id}. Its result arrives as a new message when it exits. Do not wait or poll for it: continue with work that does not depend on it, or end your turn now."
                ));
            }
            foreground(&a.command, root, TIMEOUT, a.pipefail).await
        }
        .boxed()
    }
}

/// Dropping a cancelled tool future must stop descendants too, including when the shell
/// has already exited but a descendant still owns its output pipe.
struct Foreground {
    child: tokio::process::Child,
    group: Option<u32>,
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            crate::process::kill_process_group(group);
            let _ = self.child.start_kill();
        }
    }
}

async fn foreground(
    command: &str,
    root: PathBuf,
    timeout: Duration,
    pipefail: bool,
) -> Result<String> {
    let child = tokio::process::Command::from(shell(command, &root, pipefail))
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {}", shell_name(pipefail)))?;
    let mut process = Foreground {
        group: child.id(),
        child,
    };
    let mut stdout = process.child.stdout.take().context("no stdout")?;
    let mut bytes = Vec::new();
    // Bound both waiting and draining: a descendant may hold stdout after the shell exits.
    let status = tokio::time::timeout(timeout, async {
        let read = async {
            let mut buffer = [0; 8192];
            loop {
                let n = stdout.read(&mut buffer).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                bytes.extend_from_slice(&buffer[..n]);
            }
        };
        let (status, ()) = tokio::try_join!(process.child.wait(), read)?;
        Ok::<_, std::io::Error>(status)
    })
    .await;

    let status = match status {
        Ok(result) => {
            let status = result.context("waiting for command output")?;
            process.group = None;
            Some(status)
        }
        Err(_) => None,
    };
    drop(process);

    // Condensing and spilling large output performs CPU work and disk I/O.
    tokio::task::spawn_blocking(move || {
        let text = String::from_utf8_lossy(&bytes);
        match status {
            Some(s) if s.success() => Ok(format!("ok\n{}", success_output(&text, &root))),
            Some(s) => bail!(
                "exit {}\n{}",
                s.code().map_or("signal".into(), |c| c.to_string()),
                condense(&text, &root)
            ),
            None => bail!(
                "timed out after {}s\n{}",
                timeout.as_secs(),
                condense(&text, &root)
            ),
        }
    })
    .await?
}

pub(super) fn shell_name(pipefail: bool) -> &'static str {
    if pipefail { "bash" } else { "sh" }
}

pub(super) fn shell(command: &str, root: &Path, pipefail: bool) -> Command {
    let mut cmd = Command::new(shell_name(pipefail));
    if pipefail {
        cmd.env_remove("BASH_ENV").args(["-o", "pipefail"]);
    }
    cmd.arg("-c")
        // Merged in the shell so stdout and stderr keep their relative order.
        .arg(format!("exec 2>&1\n{command}"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Even startup diagnostics must not inherit the TUI's stderr. The shell merges
        // subsequent stderr into stdout before running the user's command.
        .stderr(Stdio::null());
    crate::process::detach_terminal(&mut cmd);
    cmd
}

/// Reads on a thread so a full pipe can't stall the child. Past `cap` bytes the oldest output
/// is dropped.
pub(super) fn collect(
    mut stdout: ChildStdout,
    cap: usize,
) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let output = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let output = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
                out.extend_from_slice(&buf[..n]);
                if out.len() > cap {
                    let excess = out.len() - cap;
                    out.drain(..excess);
                }
            }
        })
    };
    (output, reader)
}

/// Short output is kept whole, blank lines included (a diff or file listing needs them); long
/// output, usually build noise, is cut to its tail and saved whole for reading in parts.
fn success_output(text: &str, root: &Path) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= MAX_LINES || text.len() <= OK_WHOLE_BYTES {
        return clipped(&lines);
    }
    format!(
        "{}[showing last {OK_TAIL_LINES} of {} lines; {}]",
        clipped(&non_blank_tail(text, OK_TAIL_LINES)),
        lines.len(),
        super::command_note(root, text)
    )
}

fn non_blank_tail(text: &str, n: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

/// The last `n` non-blank lines; when that cuts anything, the whole text is saved and the
/// marker says where.
pub(super) fn tail(text: &str, n: usize, root: &Path) -> String {
    let total = text.lines().filter(|l| !l.trim().is_empty()).count();
    let shown = clipped(&non_blank_tail(text, n));
    if total <= n {
        return shown;
    }
    format!(
        "{shown}[showing last {n} of {total} lines; {}]",
        super::command_note(root, text)
    )
}

/// Short output is kept whole; long output is cut to the lines that point at a problem, falling
/// back to the tail when none do, and saved whole.
pub(super) fn condense(text: &str, root: &Path) -> String {
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.dedup();
    if lines.len() <= MAX_LINES {
        return clipped(&lines);
    }
    let re = Regex::new(r"(?i)error|warning|panic|fail|:\d+(:\d+)?\b").expect("valid regex");
    let relevant: Vec<&str> = lines.iter().copied().filter(|l| re.is_match(l)).collect();
    let (shown, total) = if relevant.is_empty() {
        (&lines[lines.len() - MAX_LINES..], lines.len())
    } else {
        (&relevant[..relevant.len().min(MAX_LINES)], lines.len())
    };
    format!(
        "{}[showing {} of {total} lines; {}]",
        clipped(shown),
        shown.len(),
        super::command_note(root, text)
    )
}

fn clipped(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|l| format!("{}\n", super::clip(l, MAX_LINE_CHARS)))
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("xarness-run-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_foreground_yields_and_stops_descendants_but_keeps_background_jobs() {
        let root = temp_root("cancel");
        let jobs = Arc::new(Jobs::default());
        jobs.start("sleep 0.3; printf survived > background", &root, false)
            .unwrap();
        let tool = RunCommand {
            jobs: Arc::clone(&jobs),
        };
        let command_root = root.clone();
        let running = tokio::spawn(async move {
            tool.run(json!({"command": "(sleep 0.3; printf leaked > foreground) & printf ready > ready; wait"}), &command_root).await
        });
        // With a blocking Tool::run this single-thread runtime cannot poll the timer.
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let still_running = !running.is_finished();
        running.abort();
        let cancelled = running.await.unwrap_err().is_cancelled();
        // The background job writes on its own clock; poll for its survival
        // instead of racing a fixed sleep on a loaded runner.
        let survived = tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("background").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        // Give a leaked descendant its full window before asserting its absence.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let leaked = root.join("foreground").exists();
        drop(jobs);
        std::fs::remove_dir_all(root).unwrap();
        ready.unwrap();
        assert!(still_running && cancelled);
        assert!(
            survived,
            "cancelling a foreground command stopped a background job"
        );
        assert!(!leaked, "a cancelled foreground descendant kept running");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timeout_also_covers_stdout_held_by_a_descendant_after_shell_exit() {
        let root = temp_root("held-stdout");
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            foreground(
                "sleep 30 & printf partial",
                root.clone(),
                Duration::from_millis(80),
                false,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(result.to_string().contains("timed out"));
        assert!(result.to_string().contains("partial"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn async_command_preserves_exit_status_and_merged_output() {
        let root = temp_root("output");
        let output = foreground("printf one; printf two >&2", root.clone(), TIMEOUT, false)
            .await
            .unwrap();
        assert_eq!(output, "ok\nonetwo\n");
        let error = foreground("printf failure >&2; exit 7", root.clone(), TIMEOUT, false)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "exit 7\nfailure\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn pipefail_reports_an_upstream_error_through_run() {
        let tool = RunCommand {
            jobs: Arc::new(Jobs::default()),
        };
        let mut args = json!({"command": "(printf failure; exit 7) | cat"});
        let root = Path::new(".");
        assert_eq!(tool.run(args.clone(), root).await.unwrap(), "ok\nfailure\n");
        args["pipefail"] = json!(true);
        assert_eq!(
            tool.run(args, root).await.unwrap_err().to_string(),
            "exit 7\nfailure\n"
        );
    }

    #[test]
    fn commands_cannot_read_input_or_open_the_controlling_terminal() {
        let output = shell(
            "if read -r answer; then exit 11; fi\n\
             if (exec 3<>/dev/tty) 2>/dev/null; then exit 12; fi\n\
             printf 'stdout\\n'; printf 'stderr\\n' >&2",
            Path::new("."),
            false,
        )
        .output()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"stdout\nstderr\n");
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn command_session_and_descendants_are_isolated_and_killed_together() {
        let mut child = shell("sleep 30 & printf ready; wait", Path::new("."), false)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut ready = [0; 5];
        stdout.read_exact(&mut ready).unwrap();
        // SAFETY: these calls only query session/process-group ids, with no pointers.
        let (session, group) = unsafe {
            (
                libc::getsid(child.id() as _),
                libc::getpgid(child.id() as _),
            )
        };
        crate::process::kill_group(&mut child);
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert_eq!(session, child.id() as libc::pid_t);
        assert_eq!(group, child.id() as libc::pid_t);
        // The grandchild must not keep the output pipe open after killing the shell.
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut rest = Vec::new();
            tx.send(stdout.read_to_end(&mut rest)).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        reader.join().unwrap();
    }
}
