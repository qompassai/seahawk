//! Append-only audit log: one JSON line per gated attempt and per
//! outcome. Records are never rewritten; an attempt and its outcome
//! are two lines sharing `attempt`.
//!
//! Fail closed: the attempt record is written and synced BEFORE the
//! add-on is called. If it cannot be written, the call is refused.
//!
//! Default location: `$XDG_STATE_HOME/blender-gate/audit.jsonl`, else
//! `~/.local/state/blender-gate/audit.jsonl` (dir 0700, file 0600).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".local")
                .join("state")
        });
    base.join("blender-gate").join("audit.jsonl")
}

pub struct Audit {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Audit {
    pub fn new(path: PathBuf) -> Audit {
        Audit {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record (stamped with `ts` and the server pid),
    /// flushed and synced before returning.
    pub fn append(&self, mut record: Value) -> Result<(), String> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if let Some(map) = record.as_object_mut() {
            map.insert("ts".into(), json!(ts));
            map.insert("server_pid".into(), json!(std::process::id()));
        }
        let mut line = serde_json::to_vec(&record).map_err(|e| format!("audit encode: {e}"))?;
        line.push(b'\n');
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("audit dir {}: {e}", parent.display()))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|e| format!("audit {}: {e}", self.path.display()))?;
        file.write_all(&line)
            .and_then(|()| file.sync_data())
            .map_err(|e| format!("audit {}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_lines_and_fails_closed_on_unwritable_path() {
        let dir = std::env::temp_dir().join(format!("blender-gate-audit-{}", std::process::id()));
        let audit = Audit::new(dir.join("a").join("audit.jsonl"));
        audit.append(json!({"n": 1})).unwrap();
        audit.append(json!({"n": 2})).unwrap();
        let text = std::fs::read_to_string(audit.path()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["n"], 2);
        assert!(lines[0]["ts"].as_f64().unwrap() > 0.0);
        let blocked = Audit::new(PathBuf::from("/proc/blender-gate-cannot/audit.jsonl"));
        assert!(blocked.append(json!({})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
