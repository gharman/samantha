//! Human-readable resident state in the home directory: journal, theory, ledger.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::util::{compact_now, iso_now, lock};

fn redactions() -> &'static [Regex; 4] {
    static PATTERNS: OnceLock<[Regex; 4]> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)(api[_-]?key|token|secret|passw(?:or)?d)\s*[:=]\s*\S+",
            r"sk-[A-Za-z0-9]{8,}",
            r"AKIA[0-9A-Z]{16}",
            r"(?i)Bearer\s+\S+",
        ]
        .map(|pattern| Regex::new(pattern).expect("valid pattern"))
    })
}

pub(crate) fn redact_text(text: &str) -> String {
    let [named, rest @ ..] = redactions();
    let mut text = named.replace_all(text, "${1}=[REDACTED]").into_owned();
    for pattern in rest {
        if pattern.is_match(&text) {
            text = pattern.replace_all(&text, "[REDACTED]").into_owned();
        }
    }
    text
}

pub(crate) fn redact(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact).collect()),
        Value::Object(fields) => {
            Value::Object(fields.into_iter().map(|(k, v)| (k, redact(v))).collect())
        }
        other => other,
    }
}

pub(crate) fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into())
}

/// `~/.samantha/<project key>`, or the same under `override_dir`.
pub(crate) fn state_root(key: &str, override_dir: Option<&str>) -> std::io::Result<PathBuf> {
    let base = override_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".samantha"));
    let path = base.join(key);
    std::fs::create_dir_all(&path)?;
    if override_dir.is_none() {
        for folder in [&base, &path] {
            let _ = set_mode(folder, 0o700);
        }
    }
    Ok(path)
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Append-only JSON lines, plus the recent rows in memory.
pub(crate) struct Journal {
    pub(crate) run_id: String,
    pub(crate) path: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    seq: u64,
    stream: Option<File>,
    // Readers need recent context on every chat round; serve it from memory. Chat
    // keeps its own buffer so that bursts of metric rows cannot evict it.
    recent: VecDeque<Value>,
    chat: VecDeque<Value>,
}

impl Journal {
    pub(crate) fn new(root: &Path, run_id: Option<String>) -> Self {
        let run_id =
            run_id.unwrap_or_else(|| format!("{}-{}", compact_now(), std::process::id()));
        Self {
            path: root.join(format!("journal-{run_id}.jsonl")),
            run_id,
            inner: Mutex::new(Inner {
                seq: 0,
                stream: None,
                recent: VecDeque::new(),
                chat: VecDeque::new(),
            }),
        }
    }

    /// Write one row. `fields` is a JSON object. A full disk loses rows, never the host.
    pub(crate) fn write(&self, event_type: &str, fields: Value) -> Value {
        let mut inner = lock(&self.inner);
        inner.seq += 1;
        let mut row = Map::new();
        row.insert("ts".into(), json!(iso_now()));
        row.insert("run_id".into(), json!(self.run_id));
        row.insert("seq".into(), json!(inner.seq));
        row.insert("type".into(), json!(event_type));
        if let Value::Object(fields) = fields {
            row.extend(fields);
        }
        let row = redact(Value::Object(row));
        if inner.stream.is_none() {
            inner.stream = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok();
        }
        if let Some(stream) = inner.stream.as_mut() {
            let _ = stream.write_all(format!("{row}\n").as_bytes());
        }
        push_bounded(&mut inner.recent, row.clone(), 200);
        if event_type == "chat" {
            push_bounded(&mut inner.chat, row.clone(), 100);
        }
        row
    }

    pub(crate) fn chat(&self, direction: &str, text: &str) {
        self.write("chat", json!({"direction": direction, "text": text}));
    }

    pub(crate) fn recent(&self, limit: usize) -> Vec<Value> {
        tail(&lock(&self.inner).recent, limit)
    }

    pub(crate) fn recent_chat(&self, limit: usize) -> Vec<Value> {
        tail(&lock(&self.inner).chat, limit)
    }

    pub(crate) fn close(&self) {
        lock(&self.inner).stream = None;
    }
}

pub(crate) fn push_bounded<T>(rows: &mut VecDeque<T>, row: T, limit: usize) {
    if rows.len() == limit {
        rows.pop_front();
    }
    rows.push_back(row);
}

pub(crate) fn tail<T: Clone>(rows: &VecDeque<T>, limit: usize) -> Vec<T> {
    let skipped = rows.len().saturating_sub(limit);
    rows.iter().skip(skipped).cloned().collect()
}

pub(crate) fn load_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// Replace `path` atomically with indented JSON with sorted keys.
pub(crate) fn save_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&sorted(redact(value.clone())))?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let temporary = path.with_file_name(name);
    std::fs::write(&temporary, text + "\n")?;
    std::fs::rename(temporary, path)
}

fn sorted(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let ordered: BTreeMap<String, Value> =
                fields.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(ordered.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// The text of a file, or an empty string.
pub(crate) fn read_text(path: &Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn redaction_and_journal() {
        let dir = TempDir::new();
        let journal = Journal::new(dir.path(), None);
        journal.write(
            "chat",
            json!({"direction": "in", "text": "api_key=abc123 ok"}),
        );
        journal.write(
            "observation",
            json!({"payload": {"text": ["sk-abcdefghijkl", "Bearer xyz", "AKIAABCDEFGHIJKLMNOP"]}}),
        );
        let text = read_text(&journal.path);
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["text"], "api_key=[REDACTED] ok");
        assert_eq!(
            rows[1]["payload"]["text"],
            json!(["[REDACTED]", "[REDACTED]", "[REDACTED]"])
        );
        let keys: Vec<_> = rows[0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["ts", "run_id", "seq", "type", "direction", "text"]);
        assert_eq!((&rows[0]["seq"], &rows[1]["seq"]), (&json!(1), &json!(2)));
    }

    #[test]
    fn metric_rows_do_not_evict_the_chat() {
        let dir = TempDir::new();
        let journal = Journal::new(dir.path(), None);
        journal.chat("in", "hello");
        for index in 0..300 {
            journal.write("observation", json!({ "payload": index }));
        }
        assert_eq!(journal.recent(500).len(), 200);
        assert_eq!(journal.recent(1)[0]["payload"], 299);
        assert_eq!(journal.recent_chat(5)[0]["text"], "hello");
    }

    #[test]
    fn json_is_saved_sorted_and_missing_files_load_empty() {
        let dir = TempDir::new();
        let path = dir.path().join("ledger.json");
        assert_eq!(load_json(&path), json!({}));
        save_json(&path, &json!({"b": 1, "a": {"d": 1, "c": "token: abc"}})).unwrap();
        let text = read_text(&path);
        assert!(text.find("\"a\"") < text.find("\"b\""));
        assert!(text.contains("token=[REDACTED]") && text.ends_with("}\n"));
        assert!(!dir.path().join("ledger.json.tmp").exists());
    }
}
