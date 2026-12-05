//! Append-only JSONL audit log of every gated command and task lifecycle event.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub struct Audit {
    f: Mutex<Option<File>>,
}

impl Audit {
    pub fn open(path: &Path) -> Audit {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let f = OpenOptions::new().create(true).append(true).open(path).ok();
        Audit { f: Mutex::new(f) }
    }

    pub fn log(&self, mut v: serde_json::Value) {
        if let Some(obj) = v.as_object_mut() {
            obj.insert("ts".into(), chrono::Utc::now().to_rfc3339().into());
        }
        if let Some(f) = self.f.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{v}");
        }
    }
}

/// The last `limit` messages between agents in the log, oldest first. Only
/// the end of the file is read: the log keeps every command too, and grows.
pub fn messages(path: &Path, limit: usize) -> Vec<pitwall_core::proto::AgentMessage> {
    const TAIL: u64 = 8 << 20;
    let Ok(mut f) = File::open(path) else {
        return vec![];
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return vec![];
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        // Starts partway through a line.
        lines.next();
    }
    let mut out: Vec<_> = lines.filter_map(message).collect();
    let skip = out.len().saturating_sub(limit.max(1));
    out.drain(..skip);
    out
}

fn message(line: &str) -> Option<pitwall_core::proto::AgentMessage> {
    if !line.contains("\"message\"") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v["event"] != "message" {
        return None;
    }
    let s = |k: &str| v[k].as_str().map(str::to_string);
    Some(pitwall_core::proto::AgentMessage {
        at_unix: s("ts")
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
            .map(|t| t.timestamp())
            .unwrap_or(0),
        from: s("from"),
        to: s("to")?,
        text: s("text")?,
        from_dir: s("from_dir"),
        to_dir: s("to_dir"),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn messages_come_back_from_the_log_oldest_first() {
        let dir = std::env::temp_dir().join(format!("pitwall-audit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audit.jsonl");
        let _ = std::fs::remove_file(&path);
        let a = super::Audit::open(&path);
        a.log(serde_json::json!({"source": "hook", "event": "decision", "command": "ls"}));
        for n in 1..=3 {
            a.log(serde_json::json!({
                "source": "agent", "event": "message", "from": "builder", "to": "reviewer",
                "text": format!("note {n}"), "to_dir": "/src/app",
            }));
        }
        let m = super::messages(&path, 2);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].text, "note 2");
        assert_eq!(m[1].text, "note 3");
        assert_eq!(m[1].from.as_deref(), Some("builder"));
        assert_eq!(m[1].to_dir.as_deref(), Some("/src/app"));
        assert_eq!(m[1].from_dir, None);
        assert!(m[1].at_unix > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
