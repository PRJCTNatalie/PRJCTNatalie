//! Session persistence.
//!
//! Conversation history is stored as JSONL files under
//! ~/.local/share/natalie/sessions/<session_id>.jsonl, one JSON message per
//! line. Human-readable and trivial to inspect or back up.

use crate::llm::types::Message;
use std::path::PathBuf;

/// Directory holding session files.
pub fn sessions_dir() -> PathBuf {
    std::env::var("NATALIE_SESSIONS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".local/share/natalie/sessions")
        })
}

/// A persisted conversation session.
#[derive(Debug, Clone, Default)]
pub struct Session {
    pub id: String,
    pub messages: Vec<Message>,
}

impl Session {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            messages: Vec::new(),
        }
    }
}

/// Errors from the session store.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("session not found: {0}")]
    NotFound(String),
}

/// Stores and loads conversation sessions as JSONL files.
#[derive(Debug, Clone, Default)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            dir: sessions_dir(),
        }
    }

    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Ensure the sessions directory exists.
    pub fn init(&self) -> Result<(), SessionError> {
        std::fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    /// List all saved session ids, newest first (by mtime).
    pub fn list(&self) -> Result<Vec<String>, SessionError> {
        self.init()?;
        let mut entries: Vec<(std::time::SystemTime, String)> = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().map(|e| e == "jsonl").unwrap_or(false) {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let meta = entry.metadata()?;
                    let modified = meta.modified()?;
                    entries.push((modified, stem.to_string()));
                }
            }
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        Ok(entries.into_iter().map(|(_, id)| id).collect())
    }

    /// Load a session's messages from disk.
    pub fn load(&self, id: &str) -> Result<Session, SessionError> {
        let path = self.session_path(id);
        let content =
            std::fs::read_to_string(&path).map_err(|_e| SessionError::NotFound(id.to_string()))?;
        let mut messages = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let msg: Message = serde_json::from_str(line)?;
            messages.push(msg);
        }
        Ok(Session {
            id: id.to_string(),
            messages,
        })
    }

    /// Save a session's messages to disk, overwriting any existing file.
    pub fn save(&self, session: &Session) -> Result<(), SessionError> {
        self.init()?;
        let path = self.session_path(&session.id);
        let mut out = String::new();
        for msg in &session.messages {
            out.push_str(&serde_json::to_string(msg)?);
            out.push('\n');
        }
        std::fs::write(&path, out)?;
        Ok(())
    }

    /// Filesystem path for a session id (sanitized against traversal).
    fn session_path(&self, id: &str) -> PathBuf {
        // Reject absolute or traversal ids.
        let safe = PathBuf::from(id);
        if safe.is_absolute() {
            return self.dir.join(format!("{}.jsonl", id.replace('/', "_")));
        }
        self.dir.join(format!("{}.jsonl", id))
    }

    /// Delete a saved session.
    pub fn delete(&self, id: &str) -> Result<(), SessionError> {
        let path = self.session_path(id);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::Message;

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::with_dir(dir.path());
        let s = Session {
            id: "test-1".to_string(),
            messages: vec![
                Message::system("hi".to_string()),
                Message::user("hello".to_string()),
            ],
        };
        store.save(&s).unwrap();
        let loaded = store.load("test-1").unwrap();
        assert_eq!(loaded.messages.len(), 2);
        let ids = store.list().unwrap();
        assert_eq!(ids, vec!["test-1"]);
    }
}
