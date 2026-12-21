//! The Owner's policy and reclassification records. Both are written
//! by the Owner, read by the server, and never written by it.
//!
//! Policy file (JSON; default `$XDG_CONFIG_HOME/blender-gate/policy.json`,
//! else `~/.config/blender-gate/policy.json`):
//!
//! ```json
//! {
//!   "version": 1,
//!   "lanes": {
//!     "general": {"execute_code": true},
//!     "restricted": {"execute_code": true, "deny": ["process", "network"],
//!                    "content_labels": ["nsfw"]}
//!   },
//!   "reclassification_dir": "/abs/path"
//! }
//! ```
//!
//! A missing file is a valid policy: no lane may execute code (the
//! gate is default-deny). A malformed file is an error, never a
//! silent fallback.
//!
//! Reclassification record (gated downgrade of a file's content label,
//! PLAN §2.1 / bloch law): `<reclassification_dir>/<sha256>.json`,
//! where `<sha256>` is the .blend's content hash:
//! `{"sha256": "<same>", "from": "nsfw", "to": "sfw", "approved_by": "...", "reason": "..."}`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::decide::{LaneGrant, DEFAULT_DENY};

const POLICY_BYTES_MAX: u64 = 256 * 1024;
const RECORD_BYTES_MAX: u64 = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneFile {
    #[serde(default)]
    execute_code: bool,
    deny: Option<Vec<String>>,
    content_labels: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    version: u32,
    #[serde(default)]
    lanes: BTreeMap<String, LaneFile>,
    reclassification_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub source: Option<PathBuf>,
    pub lanes: BTreeMap<String, LaneGrant>,
    pub reclassification_dir: PathBuf,
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("blender-gate");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".config").join("blender-gate")
}

impl Policy {
    /// The empty policy: default-deny execution.
    pub fn deny_all(reclassification_dir: PathBuf) -> Policy {
        Policy {
            source: None,
            lanes: BTreeMap::new(),
            reclassification_dir,
        }
    }

    /// Load a policy file; a missing file yields [`Policy::deny_all`].
    pub fn load(path: &Path) -> Result<Policy, String> {
        let default_reclass = config_dir().join("reclass");
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Policy::deny_all(default_reclass))
            }
            Err(e) => return Err(format!("policy {}: {e}", path.display())),
        };
        if meta.len() > POLICY_BYTES_MAX {
            return Err(format!(
                "policy {} exceeds {POLICY_BYTES_MAX} bytes",
                path.display()
            ));
        }
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("policy {}: {e}", path.display()))?;
        let file: PolicyFile =
            serde_json::from_str(&text).map_err(|e| format!("policy {}: {e}", path.display()))?;
        if file.version != 1 {
            return Err(format!(
                "policy {}: unsupported version {}",
                path.display(),
                file.version
            ));
        }
        let mut lanes = BTreeMap::new();
        for (lane, l) in file.lanes {
            let deny: BTreeSet<String> = match l.deny {
                Some(list) => list.into_iter().collect(),
                None => DEFAULT_DENY.iter().map(|s| s.to_string()).collect(),
            };
            let content_labels = l.content_labels.map(|v| v.into_iter().collect());
            lanes.insert(
                lane,
                LaneGrant {
                    execute_code: l.execute_code,
                    deny,
                    content_labels,
                },
            );
        }
        let reclassification_dir = match file.reclassification_dir {
            Some(dir) if dir.is_absolute() => dir,
            Some(dir) => {
                return Err(format!(
                    "reclassification_dir must be absolute: {}",
                    dir.display()
                ))
            }
            None => default_reclass,
        };
        Ok(Policy {
            source: Some(path.to_path_buf()),
            lanes,
            reclassification_dir,
        })
    }

    pub fn grant(&self, lane: &str) -> Option<&LaneGrant> {
        self.lanes.get(lane)
    }

    /// Is there a valid Owner record reclassifying the file with this
    /// content hash from `from` to `to`?
    pub fn reclassified(&self, sha256: &str, from: &str, to: &str) -> Result<bool, String> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("sha256 must be 64 hex characters".to_string());
        }
        let path = self.reclassification_dir.join(format!("{sha256}.json"));
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if meta.len() > RECORD_BYTES_MAX {
            return Err(format!(
                "{} exceeds {RECORD_BYTES_MAX} bytes",
                path.display()
            ));
        }
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let record: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let field = |k: &str| record.get(k).and_then(serde_json::Value::as_str);
        Ok(field("sha256") == Some(sha256)
            && field("from") == Some(from)
            && field("to") == Some(to)
            && field("approved_by").is_some_and(|s| !s.trim().is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("blender-gate-policy-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn missing_policy_is_deny_all() {
        let d = dir("missing");
        let p = Policy::load(&d.join("absent.json")).unwrap();
        assert!(p.grant("general").is_none());
        assert!(p.source.is_none());
    }

    #[test]
    fn grants_parse_with_default_deny_list() {
        let d = dir("parse");
        let path = d.join("policy.json");
        std::fs::write(
            &path,
            r#"{"version":1,"lanes":{"general":{"execute_code":true},"restricted":{"execute_code":true,"deny":["network"],"content_labels":["nsfw"]}}}"#,
        )
        .unwrap();
        let p = Policy::load(&path).unwrap();
        let g = p.grant("general").unwrap();
        assert!(g.execute_code && g.deny.contains("process") && !g.deny.contains("file_io"));
        let r = p.grant("restricted").unwrap();
        assert_eq!(r.deny.len(), 1);
        assert!(r.content_labels.as_ref().unwrap().contains("nsfw"));
    }

    #[test]
    fn malformed_policy_is_an_error_not_a_fallback() {
        let d = dir("bad");
        let path = d.join("policy.json");
        for text in [
            "{",
            r#"{"version":2,"lanes":{}}"#,
            r#"{"version":1,"lanes":{"general":{"execute_code":true,"sudo":true}}}"#,
            r#"{"version":1,"reclassification_dir":"relative/dir"}"#,
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(Policy::load(&path).is_err(), "{text}");
        }
    }

    #[test]
    fn reclassification_record_must_match_exactly() {
        let d = dir("reclass");
        let mut p = Policy::deny_all(d.clone());
        p.reclassification_dir = d.clone();
        let sha = "ab".repeat(32);
        assert!(!p.reclassified(&sha, "nsfw", "sfw").unwrap());
        let rec = d.join(format!("{sha}.json"));
        std::fs::write(
            &rec,
            format!(r#"{{"sha256":"{sha}","from":"nsfw","to":"sfw","approved_by":"Owner"}}"#),
        )
        .unwrap();
        assert!(p.reclassified(&sha, "nsfw", "sfw").unwrap());
        std::fs::write(
            &rec,
            format!(r#"{{"sha256":"{sha}","from":"nsfw","to":"sfw","approved_by":"  "}}"#),
        )
        .unwrap();
        assert!(!p.reclassified(&sha, "nsfw", "sfw").unwrap());
        std::fs::write(
            &rec,
            format!(
                r#"{{"sha256":"{}","from":"nsfw","to":"sfw","approved_by":"Owner"}}"#,
                "cd".repeat(32)
            ),
        )
        .unwrap();
        assert!(!p.reclassified(&sha, "nsfw", "sfw").unwrap());
        assert!(p.reclassified("../../etc/passwd", "nsfw", "sfw").is_err());
    }
}
