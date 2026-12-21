//! Scene-spec files: the scene's blocking-level state as a JSON file in
//! the project tree (PLAN §2.1, "state in the project tree, never in
//! chat"). The schema is defined and documented by the add-on
//! (`addon/blender_gate/ops_spec.py`, `blender-gate/scene-spec/v1`).
//!
//! - `scene_spec_export` (read): fetch the spec, write it to an absolute
//!   `.json` path atomically, return its sha256.
//! - `scene_spec_apply` (write, gated): read the file, enforce lane law
//!   on the stamp it carries (an nsfw-built spec cannot be applied in an
//!   sfw session without an Owner reclassification record for the
//!   file's sha256), audit, then rebuild the scene in replace mode.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::server::{hex, GateServer};

pub const SCHEMA: &str = "blender-gate/scene-spec/v1";
/// Largest spec file read (it travels in one add-on request line).
pub const SPEC_BYTES_MAX: u64 = 3 * 1024 * 1024;

fn spec_path(params: &Map<String, Value>) -> Result<PathBuf, String> {
    let raw = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("bad_params: path must be a string")?;
    let path = PathBuf::from(raw);
    if !path.is_absolute()
        || raw.starts_with('-')
        || path.extension().and_then(|e| e.to_str()) != Some("json")
    {
        return Err("bad_params: path must be an absolute path ending in .json".to_string());
    }
    Ok(path)
}

/// The content label a spec carries; a spec from a never-stamped scene
/// (stamp null) is sfw: no gated session ever wrote to that scene.
pub fn spec_label(spec: &Value) -> String {
    match spec.get("stamp") {
        None | Some(Value::Null) => "sfw".to_string(),
        Some(stamp) => stamp
            .get("content_label")
            .and_then(Value::as_str)
            .unwrap_or("nsfw")
            .to_string(),
    }
}

pub async fn export(server: &GateServer, params: &Map<String, Value>) -> Result<Value, String> {
    let path = spec_path(params)?;
    let parent = path.parent().ok_or("bad_params: path has no directory")?;
    if !parent.is_dir() {
        return Err(format!(
            "not_found: directory {} does not exist",
            parent.display()
        ));
    }
    let spec = server
        .bridge
        .call("scene_spec_get", None, Map::new(), Duration::from_secs(60))
        .await
        .map_err(|e| e.to_string())?;
    if spec.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err("internal: add-on returned an unknown spec schema".to_string());
    }
    let mut bytes = serde_json::to_vec_pretty(&spec).map_err(|e| format!("internal: {e}"))?;
    bytes.push(b'\n');
    write_atomic(&path, &bytes)?;
    Ok(json!({
        "path": path,
        "sha256": hex(&Sha256::digest(&bytes)),
        "objects": spec.get("objects").and_then(Value::as_array).map_or(0, Vec::len),
        "collections": spec.get("collections").and_then(Value::as_array).map_or(0, Vec::len),
        "skipped": spec.get("skipped").cloned().unwrap_or(json!([])),
        "content_label": spec_label(&spec),
    }))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("internal: {}: {e}", path.display()))
}

/// Read and parse a spec file: bounded, schema-checked.
pub fn read_spec(path: &Path) -> Result<(Value, String), String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("not_found: {}: {e}", path.display()))?;
    if meta.len() > SPEC_BYTES_MAX {
        return Err(format!(
            "bad_params: {} exceeds {SPEC_BYTES_MAX} bytes",
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("internal: {}: {e}", path.display()))?;
    let spec: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("bad_params: {} is not JSON: {e}", path.display()))?;
    if spec.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!(
            "bad_params: {} is not a {SCHEMA} file",
            path.display()
        ));
    }
    Ok((spec, hex(&Sha256::digest(&bytes))))
}

pub fn path_for_apply(params: &Map<String, Value>) -> Result<PathBuf, String> {
    spec_path(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_default_by_stamp_presence() {
        assert_eq!(spec_label(&json!({"stamp": null})), "sfw");
        assert_eq!(spec_label(&json!({})), "sfw");
        assert_eq!(
            spec_label(&json!({"stamp": {"content_label": "nsfw"}})),
            "nsfw"
        );
        assert_eq!(
            spec_label(&json!({"stamp": {"content_label": "sfw"}})),
            "sfw"
        );
        // a stamp present but unreadable ranks restrictive
        assert_eq!(spec_label(&json!({"stamp": {}})), "nsfw");
    }

    #[test]
    fn paths_and_files_are_validated() {
        let mut p = Map::new();
        for bad in ["rel.json", "/x/spec.yaml", "-x.json"] {
            p.insert("path".into(), json!(bad));
            assert!(spec_path(&p).is_err(), "{bad}");
        }
        let dir = std::env::temp_dir().join(format!("blender-gate-spec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.json");
        std::fs::write(&f, r#"{"schema":"other"}"#).unwrap();
        assert!(read_spec(&f).unwrap_err().starts_with("bad_params"));
        std::fs::write(&f, "not json").unwrap();
        assert!(read_spec(&f).unwrap_err().starts_with("bad_params"));
        std::fs::write(&f, format!(r#"{{"schema":"{SCHEMA}","objects":[]}}"#)).unwrap();
        let (spec, sha) = read_spec(&f).unwrap();
        assert_eq!(spec["schema"], SCHEMA);
        assert_eq!(sha.len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
