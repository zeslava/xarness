use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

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
    /// How many messages of the current checkpoint's history are already saved.
    saved: usize,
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

impl Session {
    pub fn new(root: &Path) -> Self {
        // Millis, since `/clear` can start several sessions within a second.
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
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
    pub fn save(&mut self, history: &[Message], shown: &Shown) -> io::Result<()> {
        let Some(new) = history.get(self.saved..).filter(|m| !m.is_empty()) else {
            return Ok(());
        };
        self.ensure_dir()?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(&lines(new, self.saved, shown)?)?;
        self.saved = history.len();
        Ok(())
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
}
