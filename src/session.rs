use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::domain::message::Message;

/// History index → how that user message appeared in the log, where it differs from its content
/// (paste placeholders, `/skill args`).
pub type Shown = HashMap<usize, String>;

/// Append-only conversation messages, displayed user text, diagnostics and compaction boundaries.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line<'a> {
    Shown { shown: std::borrow::Cow<'a, str> },
    Meta { meta: serde_json::Value },
    Checkpoint { checkpoint: Vec<Message> },
    Message(std::borrow::Cow<'a, Message>),
}

/// History persisted as JSONL in `.xarness/sessions/`, one file per session. The file is created
/// on the first save, so empty sessions leave nothing behind.
pub struct Session {
    path: PathBuf,
    /// Messages saved or accepted by the ordered writer in the current checkpoint.
    saved: usize,
}

/// One ordered queue for all session I/O. Only committed message batches cross it;
/// serialization and disk access run on a dedicated thread, never in the UI.
pub struct Writer {
    tx: Option<std::sync::mpsc::Sender<Work>>,
    pub events: mpsc::UnboundedReceiver<Event>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

pub enum Event {
    Failed {
        path: PathBuf,
        error: String,
    },
    Loaded {
        request: u64,
        result: io::Result<(Session, Vec<Message>, Shown)>,
    },
    Listed {
        sessions: Vec<Summary>,
        show: bool,
    },
    Cleaned {
        result: io::Result<(usize, u64)>,
    },
}

enum WriteBatch {
    Append {
        first: usize,
        messages: Vec<Message>,
        shown: Shown,
    },
    Checkpoint(Vec<Message>),
    Meta(serde_json::Value),
}

enum Work {
    Write {
        path: PathBuf,
        write: WriteBatch,
    },
    Resume {
        root: PathBuf,
        index: usize,
        request: u64,
    },
    List {
        root: PathBuf,
        show: bool,
    },
    Clean {
        root: PathBuf,
        days: u64,
    },
    Flush(oneshot::Sender<io::Result<()>>),
}

impl Writer {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (events, receive) = mpsc::unbounded_channel();
        let thread = std::thread::spawn(move || {
            let mut failed = HashSet::new();
            let mut first_error = None;
            for work in rx {
                match work {
                    Work::Write { path, write } => {
                        if failed.contains(&path) {
                            continue;
                        }
                        let mut session = Session {
                            path: path.clone(),
                            saved: 0,
                        };
                        let result = match write {
                            WriteBatch::Append {
                                first,
                                messages,
                                shown,
                            } => session.append_messages(&messages, first, &shown),
                            WriteBatch::Checkpoint(messages) => session.checkpoint(&messages),
                            WriteBatch::Meta(meta) => session.record(meta),
                        };
                        if let Err(error) = result {
                            failed.insert(path.clone());
                            let error = format!("{}: {error}", path.display());
                            first_error.get_or_insert_with(|| error.clone());
                            let _ = events.send(Event::Failed { path, error });
                        }
                    }
                    Work::List { root, show } => {
                        let _ = events.send(Event::Listed {
                            sessions: list(&root),
                            show,
                        });
                    }
                    Work::Clean { root, days } => {
                        let _ = events.send(Event::Cleaned {
                            result: clean(&root, days, &mut failed),
                        });
                    }
                    Work::Resume {
                        root,
                        index,
                        request,
                    } => {
                        let result = list(&root).into_iter().nth(index)
                            .ok_or_else(|| io::Error::other(format!("no session {}; /resume lists them", index + 1)))
                            .and_then(|summary| {
                                if failed.contains(&summary.path) {
                                    Err(io::Error::other("session has failed writes; cannot resume an incomplete history"))
                                } else {
                                    Session::open(summary.path)
                                }
                            });
                        let _ = events.send(Event::Loaded { request, result });
                    }
                    Work::Flush(reply) => {
                        let result = first_error
                            .as_ref()
                            .map_or(Ok(()), |error| Err(io::Error::other(error.clone())));
                        let _ = reply.send(result);
                    }
                }
            }
            first_error.map_or(Ok(()), |error| Err(io::Error::other(error)))
        });
        Self {
            tx: Some(tx),
            events: receive,
            thread: Some(thread),
        }
    }

    fn send(&self, work: Work) -> io::Result<()> {
        self.tx
            .as_ref()
            .ok_or_else(|| io::Error::other("session writer stopped"))?
            .send(work)
            .map_err(|_| io::Error::other("session writer stopped"))
    }

    pub fn save(
        &self,
        session: &mut Session,
        history: &[Message],
        shown: &Shown,
        checkpoint: bool,
    ) -> io::Result<()> {
        let write = if checkpoint {
            WriteBatch::Checkpoint(history.to_vec())
        } else {
            let Some(messages) = history.get(session.saved..).filter(|m| !m.is_empty()) else {
                return Ok(());
            };
            WriteBatch::Append {
                first: session.saved,
                messages: messages.to_vec(),
                shown: shown
                    .iter()
                    .filter(|(i, _)| **i >= session.saved)
                    .map(|(i, text)| (*i, text.clone()))
                    .collect(),
            }
        };
        self.send(Work::Write {
            path: session.path.clone(),
            write,
        })?;
        session.saved = history.len();
        Ok(())
    }

    pub fn record(&self, session: &Session, meta: serde_json::Value) -> io::Result<()> {
        self.send(Work::Write {
            path: session.path.clone(),
            write: WriteBatch::Meta(meta),
        })
    }

    pub fn list(&self, root: &Path, show: bool) -> io::Result<()> {
        self.send(Work::List {
            root: root.to_path_buf(),
            show,
        })
    }

    /// Delete saved sessions older than `days` days. Returns (removed count, bytes freed).
    pub fn clean(&self, root: &Path, days: u64) -> io::Result<()> {
        self.send(Work::Clean {
            root: root.to_path_buf(),
            days,
        })
    }

    /// Wait for all preceding writes, including compaction checkpoints.
    pub async fn flush(&self) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Work::Flush(tx))?;
        rx.await
            .map_err(|_| io::Error::other("session writer stopped"))?
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        let flushed = self.flush().await;
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            tokio::task::spawn_blocking(move || {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("session writer panicked")))
            })
            .await
            .map_err(io::Error::other)??;
        }
        flushed
    }

    pub fn resume(&self, root: &Path, index: usize, request: u64) -> io::Result<()> {
        self.send(Work::Resume {
            root: root.to_path_buf(),
            index,
            request,
        })
    }
}

impl Session {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn saved_empty(&self) -> bool {
        self.saved == 0
    }
}

pub struct Summary {
    pub path: PathBuf,
    pub modified: SystemTime,
    /// First line of the first user message.
    pub title: String,
}

impl Summary {
    pub fn age(&self) -> String {
        let s = self.modified.elapsed().unwrap_or_default().as_secs();
        match s {
            0..60 => "just now".into(),
            60..3600 => format!("{}m ago", s / 60),
            3600..86400 => format!("{}h ago", s / 3600),
            _ => format!("{}d ago", s / 86400),
        }
    }
}

fn dir(root: &Path) -> PathBuf {
    root.join(".xarness").join("sessions")
}

/// Delete session files untouched for more than `days` days; returns (removed count, bytes freed).
/// A session with pending writes is never removed.
fn clean(root: &Path, days: u64, failed: &mut HashSet<PathBuf>) -> io::Result<(usize, u64)> {
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| io::Error::other("clock before the epoch"))?
        .as_secs()
        .saturating_sub(days.saturating_mul(86400));
    let mut removed = 0;
    let mut freed = 0;
    let entries = match fs::read_dir(dir(root)) {
        Ok(entries) => entries,
        // No sessions directory means there is nothing to clean.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "jsonl") || failed.contains(&path) {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let modified = meta.modified().ok();
        let age = modified
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map_or(u64::MAX, |d| d.as_secs());
        if age >= cutoff {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
            freed += meta.len();
        }
    }
    Ok((removed, freed))
}

impl Session {
    pub fn new(root: &Path) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        // Keep ids unique even when `/clear` runs several times within a millisecond.
        static LAST: AtomicU64 = AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let previous = LAST
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                Some(millis.max(last.saturating_add(1)))
            })
            .unwrap();
        let millis = millis.max(previous.saturating_add(1));
        Self {
            path: dir(root).join(format!("{millis}.jsonl")),
            saved: 0,
        }
    }

    pub fn open(path: PathBuf) -> io::Result<(Self, Vec<Message>, Shown)> {
        let mut history = Vec::new();
        let mut shown = Shown::new();
        for line in BufReader::new(File::open(&path)?).lines() {
            match serde_json::from_str(&line?)? {
                Line::Shown { shown: s } => {
                    shown.insert(history.len(), s.into_owned());
                }
                Line::Message(m) => history.push(m.into_owned()),
                Line::Meta { .. } => {}
                Line::Checkpoint { checkpoint } => {
                    history = checkpoint;
                    shown.clear();
                }
            }
        }
        let session = Self {
            path,
            saved: history.len(),
        };
        Ok((session, history, shown))
    }

    /// Appends the messages added to `history` since the last save.
    #[cfg(test)]
    pub fn save(&mut self, history: &[Message], shown: &Shown) -> io::Result<()> {
        let Some(new) = history.get(self.saved..).filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        self.append_messages(new, self.saved, shown)?;
        self.saved = history.len();
        Ok(())
    }

    fn append_messages(&self, messages: &[Message], first: usize, shown: &Shown) -> io::Result<()> {
        self.ensure_dir()?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(&lines(messages, first, shown)?)
    }

    /// Appends a compaction boundary; the original conversation remains available for diagnosis.
    pub fn checkpoint(&mut self, history: &[Message]) -> io::Result<()> {
        self.ensure_dir()?;
        self.append(&Line::Checkpoint {
            checkpoint: history.to_vec(),
        })?;
        self.saved = history.len();
        Ok(())
    }

    /// Diagnostic records are deliberately separate from Message and never loaded into history.
    pub fn record(&mut self, mut meta: serde_json::Value) -> io::Result<()> {
        if let Some(object) = meta.as_object_mut() {
            object.insert(
                "timestamp_ms".into(),
                serde_json::json!(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                ),
            );
            object.insert(
                "version".into(),
                serde_json::json!(env!("CARGO_PKG_VERSION")),
            );
        }
        self.ensure_dir()?;
        self.append(&Line::Meta { meta })
    }

    fn append(&self, line: &Line<'_>) -> io::Result<()> {
        let mut buf = serde_json::to_vec(line)?;
        buf.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(&buf)
    }

    fn ensure_dir(&self) -> io::Result<()> {
        let Some(dir) = self.path.parent() else {
            return Ok(());
        };
        fs::create_dir_all(dir)?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            fs::write(ignore, "*\n")?;
        }
        Ok(())
    }
}

/// `messages` start at history index `first`.
fn lines(messages: &[Message], first: usize, shown: &Shown) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if let Some(s) = shown.get(&(first + i)) {
            serde_json::to_writer(&mut buf, &Line::Shown { shown: s.into() })?;
            buf.push(b'\n');
        }
        serde_json::to_writer(&mut buf, &Line::Message(std::borrow::Cow::Borrowed(m)))?;
        buf.push(b'\n');
    }
    Ok(buf)
}

/// Newest first.
pub fn list(root: &Path) -> Vec<Summary> {
    let Ok(entries) = fs::read_dir(dir(root)) else {
        return Vec::new();
    };
    let mut found: Vec<Summary> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|path| {
            let modified = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
            let title = title(&path).unwrap_or_default();
            Some(Summary {
                path,
                modified,
                title,
            })
        })
        .collect();
    found.sort_by_key(|b| std::cmp::Reverse(b.modified));
    found
}

fn title(path: &Path) -> Option<String> {
    let mut shown = None;
    let text = BufReader::new(File::open(path).ok()?)
        .lines()
        .map_while(Result::ok)
        .find_map(|l| match serde_json::from_str(&l) {
            Ok(Line::Shown { shown: s }) => {
                shown = Some(s.into_owned());
                None
            }
            Ok(Line::Message(m)) => match m.into_owned() {
                Message::User(t) => Some(shown.take().unwrap_or(t)),
                _ => {
                    shown = None;
                    None
                }
            },
            Ok(Line::Meta { .. } | Line::Checkpoint { .. }) => None,
            Err(_) => None,
        })?;
    let line = text.lines().next().unwrap_or_default();
    Some(match line.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("xarness-session-{name}-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn slow_session_file_does_not_block_the_runtime() {
        let root = temp_root("slow-io");
        let mut session = Session::new(&root);
        fs::create_dir_all(session.path.parent().unwrap()).unwrap();
        let path = std::ffi::CString::new(session.path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a valid nul-terminated string for the duration of this call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let reader_path = session.path.clone();
        let (release, wait) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            // The fallback also bounds the test if writes accidentally become synchronous.
            let released = wait.recv_timeout(std::time::Duration::from_secs(1)).is_ok();
            (released, fs::read(reader_path).unwrap())
        });
        let mut writer = Writer::new();
        writer
            .save(
                &mut session,
                &[Message::User("kept".into())],
                &Shown::new(),
                false,
            )
            .unwrap();
        let pending = tokio::time::timeout(std::time::Duration::from_millis(30), writer.flush())
            .await
            .is_err();
        let _ = release.send(());
        let (released, bytes) = tokio::task::spawn_blocking(move || reader.join().unwrap())
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(
            released,
            "writing the session blocked the calling runtime thread"
        );
        assert!(
            pending,
            "flush finished before the slow file could accept data"
        );
        assert!(String::from_utf8(bytes).unwrap().contains("kept"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_batches_metadata_checkpoints_and_resume_keep_their_order() {
        use crate::domain::message::ToolCall;
        let root = temp_root("ordered");
        let mut writer = Writer::new();
        let mut session = Session::new(&root);
        let mut history = vec![Message::User("original".into())];
        let shown = Shown::from([(0, "shown original".into())]);
        writer.save(&mut session, &history, &shown, false).unwrap();
        history.extend([
            Message::Assistant {
                content: String::new(),
                reasoning: "private reasoning".into(),
                tool_calls: vec![ToolCall {
                    id: "call1".into(),
                    name: "run".into(),
                    arguments: "{}".into(),
                }],
            },
            Message::Tool {
                call_id: "call1".into(),
                content: "saved result".into(),
            },
        ]);
        writer.save(&mut session, &history, &shown, false).unwrap();
        writer
            .record(&session, serde_json::json!({"event": "diagnostic_only"}))
            .unwrap();
        writer.resume(&root, 0, 1).unwrap();
        let Event::Loaded { result, request: 1 } = writer.events.recv().await.unwrap() else {
            panic!("missing queued resume")
        };
        let (_, restored, restored_shown) = result.unwrap();
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
        assert_eq!(restored_shown, shown);

        history = vec![Message::User("summary".into())];
        writer
            .save(&mut session, &history, &Shown::new(), true)
            .unwrap();
        history.push(Message::User("continue".into()));
        let shown = Shown::from([(1, "shown continuation".into())]);
        writer.save(&mut session, &history, &shown, false).unwrap();
        writer.shutdown().await.unwrap();
        let (_, restored, restored_shown) = Session::open(session.path.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(history).unwrap()
        );
        assert_eq!(restored_shown, shown);
        let raw = fs::read_to_string(&session.path).unwrap();
        assert!(
            raw.contains("original")
                && raw.contains("saved result")
                && raw.contains("diagnostic_only")
        );
        assert!(!raw.contains("private reasoning"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn writer_reports_disk_failure_to_ui_and_shutdown() {
        let root = temp_root("failure");
        fs::write(root.join(".xarness"), "not a directory").unwrap();
        let mut writer = Writer::new();
        let mut session = Session::new(&root);
        writer
            .save(
                &mut session,
                &[Message::User("must not disappear".into())],
                &Shown::new(),
                false,
            )
            .unwrap();
        assert!(writer.flush().await.is_err());
        let Event::Failed { path, error } = writer.events.recv().await.unwrap() else {
            panic!("write failure not reported")
        };
        assert_eq!(path, session.path);
        assert!(error.contains(&session.path.to_string_lossy().to_string()));
        assert!(writer.shutdown().await.is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_and_checkpoints_preserve_archive_but_never_become_messages() {
        let root = std::env::temp_dir().join(format!(
            "xarness-session-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut session = Session::new(&root);
        let original = vec![Message::User("original task".into())];
        let shown = HashMap::from([(0, "shown original task".into())]);
        session.save(&original, &shown).unwrap();
        session.record(serde_json::json!({"event": "request_finished", "secret_marker": "diagnostics_only"})).unwrap();
        let (mut session, history, restored) = Session::open(session.path.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(history).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert_eq!(restored, shown);

        let compacted = vec![Message::User("summary of approved task".into())];
        session.checkpoint(&compacted).unwrap();
        let mut current = compacted;
        current.push(Message::User("continue".into()));
        session.save(&current, &Shown::new()).unwrap();
        let (mut session, history, shown) = Session::open(session.path.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&history).unwrap(),
            serde_json::to_value(&current).unwrap()
        );
        assert!(shown.is_empty());
        assert!(
            !serde_json::to_string(&history)
                .unwrap()
                .contains("diagnostics_only")
        );
        session
            .checkpoint(&[Message::User("second summary".into())])
            .unwrap();
        let archive = fs::read_to_string(&session.path).unwrap();
        assert!(archive.contains("original task"));
        assert!(archive.contains("summary of approved task"));
        assert!(archive.contains("diagnostics_only"));
        assert!(archive.contains("timestamp_ms"));
        assert_eq!(title(&session.path).unwrap(), "shown original task");
        let (_, history, _) = Session::open(session.path.clone()).unwrap();
        assert!(matches!(&history[..], [Message::User(t)] if t == "second summary"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_deletes_only_sessions_older_than_the_cutoff() {
        let root = temp_root("clean");
        let dir = dir(&root);
        fs::create_dir_all(&dir).unwrap();
        let old_path = dir.join("1.jsonl");
        fs::write(&old_path, "{}\n").unwrap();
        // Backdate the old session past the cutoff.
        let past = UNIX_EPOCH + std::time::Duration::from_secs(40 * 86400);
        #[cfg(unix)]
        {
            use std::fs::FileTimes;
            File::options()
                .write(true)
                .open(&old_path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(past))
                .unwrap();
        }
        let fresh_path = dir.join("2.jsonl");
        fs::write(&fresh_path, "{}\n").unwrap();

        let mut failed = HashSet::new();
        let (removed, freed) = clean(&root, 30, &mut failed).unwrap();
        assert_eq!((removed, freed), (1, 3));
        assert!(!old_path.exists());
        assert!(fresh_path.exists());
        assert!(failed.is_empty());

        // Missing directory is not an error: nothing to clean.
        fs::remove_dir_all(&root).unwrap();
        let (removed, freed) = clean(&root, 30, &mut HashSet::new()).unwrap();
        assert_eq!((removed, freed), (0, 0));
    }
}
