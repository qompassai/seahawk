//! Write-class tools (rung 2): execute_code through the decide() gate,
//! and the lane-law file tools blend_open / blend_save.
//!
//! Order of every write call, without exception:
//! 1. fetch the session's stamp from the add-on (the arbiter);
//! 2. decide (execute_code) or check lane law (blend_open);
//! 3. append + sync the audit attempt record — failure refuses the call;
//! 4. only then call the add-on (which re-checks the write lock);
//! 5. append the outcome record.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::decide::{self, Decision, GateInput, Phase};
use crate::server::{hex, GateServer, ToolOutput};
use crate::tools::ToolSpec;

/// A previewed plan stays runnable this long.
pub const PLAN_TTL: Duration = Duration::from_secs(15 * 60);
/// Previewed plans remembered per server process.
pub const PLANS_MAX: usize = 256;
const INFO_DEADLINE: Duration = Duration::from_secs(30);
const SIDECAR_BYTES_MAX: u64 = 64 * 1024;
pub const SIDECAR_SUFFIX: &str = ".gate.json";

static ATTEMPT: AtomicU64 = AtomicU64::new(1);

/// Previewed (session, sha256) pairs: preview-before-run state.
#[derive(Default)]
pub struct Plans {
    entries: Mutex<HashMap<(String, String), Instant>>,
}

impl Plans {
    pub fn record(&self, session: &str, sha: &str) {
        let mut map = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, at| at.elapsed() < PLAN_TTL);
        if map.len() >= PLANS_MAX {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert((session.to_string(), sha.to_string()), Instant::now());
    }

    /// Consume a plan: single use, so every execution was previewed.
    pub fn take(&self, session: &str, sha: &str) -> bool {
        let mut map = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        match map.remove(&(session.to_string(), sha.to_string())) {
            Some(at) => at.elapsed() < PLAN_TTL,
            None => false,
        }
    }

    pub fn contains(&self, session: &str, sha: &str) -> bool {
        let map = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        map.get(&(session.to_string(), sha.to_string()))
            .is_some_and(|at| at.elapsed() < PLAN_TTL)
    }
}

/// The arbiter's view of a session.
struct SessionInfo {
    owner: String,
    origin_lane: String,
    content_label: String,
    holds_lock: bool,
    live_label: Option<String>,
}

async fn session_info(server: &GateServer, session: &str) -> Result<SessionInfo, String> {
    let v = server
        .bridge
        .call("session_info", Some(session), Map::new(), INFO_DEADLINE)
        .await
        .map_err(|e| e.to_string())?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(SessionInfo {
        owner: s("owner").ok_or("internal: session_info lacks owner")?,
        origin_lane: s("origin_lane").ok_or("internal: session_info lacks origin_lane")?,
        content_label: s("content_label").ok_or("internal: session_info lacks content_label")?,
        holds_lock: v
            .get("holds_lock")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        live_label: v
            .get("live_stamp")
            .and_then(|st| st.get("content_label"))
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn attempt_id() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        ATTEMPT.fetch_add(1, Ordering::Relaxed)
    )
}

fn base_record(tool: &str, attempt: &str, session: &str, info: &SessionInfo) -> Value {
    json!({
        "kind": "attempt",
        "attempt": attempt,
        "tool": tool,
        "session_id": session,
        "owner": info.owner,
        "origin_lane": info.origin_lane,
        "content_label": info.content_label,
        "live_label": info.live_label,
    })
}

fn decision_json(d: &Decision) -> Value {
    match d {
        Decision::Allow => json!({"allow": true}),
        Decision::Deny { code, reason } => json!({"allow": false, "code": code, "reason": reason}),
    }
}

fn audit(server: &GateServer, record: Value) -> Result<(), String> {
    server
        .audit
        .append(record)
        .map_err(|e| format!("audit_failed: {e} (the call was refused; nothing reached Blender)"))
}

fn outcome(server: &GateServer, attempt: &str, result: &Result<Value, String>) -> Value {
    let record = match result {
        Ok(v) => {
            json!({"kind": "outcome", "attempt": attempt, "ok": v.get("ok").cloned().unwrap_or(json!(true)),
                        "error": v.get("error").cloned().unwrap_or(Value::Null),
                        "stdout_bytes": v.get("stdout").and_then(Value::as_str).map(str::len),
                        "stderr_bytes": v.get("stderr").and_then(Value::as_str).map(str::len)})
        }
        Err(e) => {
            json!({"kind": "outcome", "attempt": attempt, "ok": false, "refused_or_failed": e})
        }
    };
    match server.audit.append(record) {
        Ok(()) => Value::Null,
        Err(e) => json!(e),
    }
}

pub async fn call(
    server: &GateServer,
    spec: &ToolSpec,
    session: Option<String>,
    params: Map<String, Value>,
) -> Result<ToolOutput, String> {
    let session =
        session.ok_or_else(|| format!("bad_params: {} requires session_id", spec.name))?;
    let value = match spec.name {
        "execute_code" => execute_code(server, &session, &params).await?,
        "blend_open" => blend_open(server, &session, &params).await?,
        "blend_save" => blend_save(server, &session, &params).await?,
        "scene_spec_apply" => scene_spec_apply(server, &session, &params).await?,
        other => return Err(format!("internal: no gated handler for {other}")),
    };
    Ok(ToolOutput {
        value,
        image_base64: None,
    })
}

async fn execute_code(
    server: &GateServer,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let code = params
        .get("code")
        .and_then(Value::as_str)
        .ok_or("bad_params: code must be a string")?;
    let phase = match params.get("mode").and_then(Value::as_str).unwrap_or("plan") {
        "plan" => Phase::Plan,
        "run" => Phase::Run,
        other => {
            return Err(format!(
                "bad_params: mode must be plan or run, got {other:?}"
            ))
        }
    };
    let sha = hex(&Sha256::digest(code.as_bytes()));
    let plan_id = params.get("plan_id").and_then(Value::as_str);
    let findings = decide::scan(code);
    let info = session_info(server, session).await?;
    let previewed = phase == Phase::Run
        && plan_id == Some(sha.as_str())
        && server.plans.contains(session, &sha);
    let grant = server.policy.grant(&info.origin_lane);
    let input = |phase, previewed| GateInput {
        phase,
        code,
        findings: &findings,
        origin_lane: &info.origin_lane,
        content_label: &info.content_label,
        live_label: info.live_label.as_deref(),
        grant,
        holds_lock: info.holds_lock,
        previewed,
    };
    let decision = decide::decide(&input(phase, previewed));
    let attempt = attempt_id();
    let mut record = base_record("execute_code", &attempt, session, &info);
    record["phase"] = json!(if phase == Phase::Plan { "plan" } else { "run" });
    record["code_sha256"] = json!(sha);
    record["code_bytes"] = json!(code.len());
    record["code"] = json!(code);
    record["findings"] = json!(findings);
    record["decision"] = decision_json(&decision);
    audit(server, record)?;

    if phase == Phase::Plan {
        if decision.is_allow() {
            server.plans.record(session, &sha);
        }
        let run_now = decide::decide(&input(Phase::Run, true));
        return Ok(json!({
            "mode": "plan",
            "plan_id": sha,
            "source": code,
            "lines": code.lines().count(),
            "findings": findings,
            "decision": decision_json(&decision),
            "run_now": decision_json(&run_now),
            "attempt": attempt,
            "next": if decision.is_allow() {
                "call execute_code again with mode=run and this plan_id (single use, expires in 15 min)"
            } else {
                "denied: this source will not run in this session"
            },
        }));
    }
    if let Decision::Deny { code: c, reason } = decision {
        return Err(format!("{c}: {reason}"));
    }
    if !server.plans.take(session, &sha) {
        return Err("unpreviewed: the plan expired or was already used; preview again".to_string());
    }
    let mut p = Map::new();
    p.insert("code".into(), json!(code));
    let result = server
        .bridge
        .call("execute_code", Some(session), p, Duration::from_secs(300))
        .await
        .map_err(|e| e.to_string());
    let audit_error = outcome(server, &attempt, &result);
    let mut value = result?;
    value["attempt"] = json!(attempt);
    value["plan_id"] = json!(sha);
    if !audit_error.is_null() {
        value["audit_outcome_error"] = audit_error;
    }
    Ok(value)
}

async fn scene_spec_apply(
    server: &GateServer,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let path = crate::spec::path_for_apply(params)?;
    let (spec, sha) = crate::spec::read_spec(&path)?;
    let label = crate::spec::spec_label(&spec);
    let info = session_info(server, session).await?;
    let session_sfw = info.content_label == "sfw";
    let reclassified =
        session_sfw && label != "sfw" && server.policy.reclassified(&sha, "nsfw", "sfw")?;
    let blocked = session_sfw && label != "sfw" && !reclassified;
    let attempt = attempt_id();
    let mut record = base_record("scene_spec_apply", &attempt, session, &info);
    record["path"] = json!(path);
    record["file_sha256"] = json!(sha);
    record["spec_label"] = json!(label);
    record["reclassified"] = json!(reclassified);
    record["decision"] = if blocked {
        json!({"allow": false, "code": "lane_law"})
    } else {
        json!({"allow": true})
    };
    audit(server, record)?;
    if blocked {
        return Err(format!(
            "lane_law: {} records an {label} scene; an sfw session cannot apply it without an Owner reclassification record for sha256 {sha}",
            path.display()
        ));
    }
    let mut p = Map::new();
    p.insert("spec".into(), spec);
    let result = server
        .bridge
        .call(
            "scene_spec_apply",
            Some(session),
            p,
            Duration::from_secs(300),
        )
        .await
        .map_err(|e| e.to_string());
    let audit_error = outcome(server, &attempt, &result);
    let mut value = result?;
    value["file_sha256"] = json!(sha);
    value["reclassified"] = json!(reclassified);
    if !audit_error.is_null() {
        value["audit_outcome_error"] = audit_error;
    }
    Ok(value)
}

fn blend_path(params: &Map<String, Value>) -> Result<PathBuf, String> {
    let raw = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("bad_params: path must be a string")?;
    let path = PathBuf::from(raw);
    if !path.is_absolute()
        || raw.starts_with('-')
        || path.extension().and_then(|e| e.to_str()) != Some("blend")
    {
        return Err("bad_params: path must be an absolute path ending in .blend".to_string());
    }
    Ok(path)
}

pub fn sidecar_path(blend: &Path) -> PathBuf {
    let mut s = blend.as_os_str().to_owned();
    s.push(SIDECAR_SUFFIX);
    PathBuf::from(s)
}

pub fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("not_found: {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("internal: {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn sidecar_label(blend: &Path) -> Result<Option<String>, String> {
    let path = sidecar_path(blend);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("internal: {}: {e}", path.display())),
    };
    if meta.len() > SIDECAR_BYTES_MAX {
        return Err(format!(
            "internal: {} exceeds {SIDECAR_BYTES_MAX} bytes",
            path.display()
        ));
    }
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("internal: {}: {e}", path.display()))?;
    let v: Value =
        serde_json::from_str(&text).map_err(|e| format!("internal: {}: {e}", path.display()))?;
    // An unreadable label is treated as the restrictive one.
    Ok(Some(
        v.get("content_label")
            .and_then(Value::as_str)
            .unwrap_or("nsfw")
            .to_string(),
    ))
}

async fn blend_open(
    server: &GateServer,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let path = blend_path(params)?;
    if !path.is_file() {
        return Err(format!("not_found: no file {}", path.display()));
    }
    let sha = file_sha256(&path)?;
    let info = session_info(server, session).await?;
    let label = sidecar_label(&path)?;
    let session_sfw = info.content_label == "sfw";
    // A record lets an nsfw-born file into an sfw session; it is the
    // only downgrade path, keyed to these exact bytes.
    let reclassified = session_sfw && server.policy.reclassified(&sha, "nsfw", "sfw")?;
    let blocked = session_sfw && label.as_deref().is_some_and(|l| l != "sfw") && !reclassified;
    let attempt = attempt_id();
    let mut record = base_record("blend_open", &attempt, session, &info);
    record["path"] = json!(path);
    record["file_sha256"] = json!(sha);
    record["sidecar_label"] = json!(label);
    record["reclassified"] = json!(reclassified);
    record["decision"] = if blocked {
        json!({"allow": false, "code": "lane_law"})
    } else {
        json!({"allow": true})
    };
    audit(server, record)?;
    if blocked {
        return Err(format!(
            "lane_law: {} was built under an nsfw session (sidecar); an sfw session cannot open it without an Owner reclassification record for sha256 {sha}",
            path.display()
        ));
    }
    let mut p = Map::new();
    p.insert("path".into(), json!(path));
    p.insert("reclassified".into(), json!(reclassified));
    let result = server
        .bridge
        .call("blend_open", Some(session), p, Duration::from_secs(300))
        .await
        .map_err(|e| e.to_string());
    let audit_error = outcome(server, &attempt, &result);
    let mut value = result?;
    value["file_sha256"] = json!(sha);
    value["reclassified"] = json!(reclassified);
    if !audit_error.is_null() {
        value["audit_outcome_error"] = audit_error;
    }
    Ok(value)
}

async fn blend_save(
    server: &GateServer,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let path = blend_path(params)?;
    let info = session_info(server, session).await?;
    let attempt = attempt_id();
    let mut record = base_record("blend_save", &attempt, session, &info);
    record["path"] = json!(path);
    record["decision"] = json!({"allow": true});
    audit(server, record)?;
    let mut p = Map::new();
    p.insert("path".into(), json!(path));
    let result = server
        .bridge
        .call("blend_save", Some(session), p, Duration::from_secs(300))
        .await
        .map_err(|e| e.to_string());
    let audit_error = outcome(server, &attempt, &result);
    let mut value = result?;
    let sha = file_sha256(&path)?;
    let stamp = value.get("stamp").cloned().unwrap_or(Value::Null);
    let sidecar = json!({
        "schema": "blender-gate/sidecar/v1",
        "file_sha256": sha,
        "content_label": stamp.get("content_label").cloned().unwrap_or(json!("nsfw")),
        "origin_lanes": stamp.get("origin_lanes").cloned().unwrap_or(json!([])),
        "saved_by": info.owner,
        "session_id": session,
    });
    let side = sidecar_path(&path);
    let tmp = sidecar_path(&path.with_extension(format!("blend.{}.tmp", std::process::id())));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&sidecar).unwrap_or_default(),
    )
    .and_then(|()| std::fs::rename(&tmp, &side))
    .map_err(|e| format!("internal: sidecar {}: {e}", side.display()))?;
    value["file_sha256"] = json!(sha);
    value["sidecar"] = json!(side);
    if !audit_error.is_null() {
        value["audit_outcome_error"] = audit_error;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_are_single_use_and_session_scoped() {
        let plans = Plans::default();
        plans.record("s1", "abc");
        assert!(plans.contains("s1", "abc"));
        assert!(!plans.contains("s2", "abc"));
        assert!(!plans.take("s2", "abc"));
        assert!(plans.take("s1", "abc"));
        assert!(!plans.take("s1", "abc"), "a plan runs once");
    }

    #[test]
    fn plans_are_bounded() {
        let plans = Plans::default();
        for i in 0..(PLANS_MAX + 10) {
            plans.record("s", &format!("{i}"));
        }
        let n = plans.entries.lock().unwrap().len();
        assert!(n <= PLANS_MAX, "{n}");
    }

    #[test]
    fn blend_paths_are_absolute_blend_files() {
        let mut p = Map::new();
        for bad in ["rel.blend", "/x/y.txt", "-rf.blend", "/x/blend"] {
            p.insert("path".into(), json!(bad));
            assert!(blend_path(&p).is_err(), "{bad}");
        }
        p.insert("path".into(), json!("/x/scene.blend"));
        assert_eq!(blend_path(&p).unwrap(), PathBuf::from("/x/scene.blend"));
        assert_eq!(
            sidecar_path(Path::new("/x/scene.blend")),
            PathBuf::from("/x/scene.blend.gate.json")
        );
    }
}
