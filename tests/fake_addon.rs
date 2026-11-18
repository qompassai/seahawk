//! The bridge end to end against a fake add-on (a Rust thread playing
//! the wire protocol): forwarding, token, session lifting, typed
//! errors, image inlining and its confinement. No Blender needed.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use base64::Engine as _;
use common::{audit_lines, temp_dir, write_private, Mcp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TOKEN: &str = "feedfacefeedfacefeedfacefeedfacefeedfacefeedfacefeedfacefeedface";

/// Serve `answers` one connection each; report every request seen.
/// An answer of `None` closes the connection without replying.
fn fake(dir: &Path, answers: Vec<Option<Value>>) -> mpsc::Receiver<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    write_private(
        &dir.join("endpoint.json"),
        &json!({"host": "127.0.0.1", "port": port, "token": TOKEN, "pid": std::process::id()})
            .to_string(),
    );
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for answer in answers {
            let (mut sock, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(sock.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let id = request["id"].clone();
            tx.send(request).unwrap();
            if let Some(mut frame) = answer {
                frame["id"] = id;
                sock.write_all(format!("{frame}\n").as_bytes()).unwrap();
            }
        }
    });
    rx
}

fn ok(result: Value) -> Option<Value> {
    Some(json!({"ok": true, "result": result}))
}

fn png_in(dir: &Path, bytes: &[u8]) -> (PathBuf, String) {
    let renders = dir.join("renders");
    std::fs::create_dir_all(&renders).unwrap();
    let path = renders.join("thumb-1.png");
    std::fs::write(&path, bytes).unwrap();
    let sha: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (path, sha)
}

#[test]
fn read_tool_forwards_with_token_and_no_session() {
    let dir = temp_dir("fake-read");
    let seen = fake(&dir, vec![ok(json!({"name": "Hero", "type": "MESH"}))]);
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, _) = srv.call("object_summary", json!({"name": "Hero"}));
    assert!(!is_error, "{body}");
    assert_eq!(body, json!({"name": "Hero", "type": "MESH"}));
    let request = seen.recv().unwrap();
    assert_eq!(request["token"], TOKEN);
    assert_eq!(request["op"], "object_summary");
    assert_eq!(request["session"], Value::Null);
    assert_eq!(request["params"], json!({"name": "Hero"}));
    srv.shutdown();
}

#[test]
fn session_id_is_lifted_out_of_params() {
    let dir = temp_dir("fake-session");
    let seen = fake(&dir, vec![ok(json!({"you_hold": true}))]);
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, _, _) = srv.call("lock_acquire", json!({"session_id": "s-123"}));
    assert!(!is_error);
    let request = seen.recv().unwrap();
    assert_eq!(request["session"], "s-123");
    assert_eq!(request["params"], json!({}));
    srv.shutdown();
}

#[test]
fn addon_refusals_surface_as_typed_tool_errors() {
    let dir = temp_dir("fake-refuse");
    let _seen = fake(
        &dir,
        vec![
            Some(
                json!({"ok": false, "error": {"code": "lock_held", "message": "write lock held by agent-a"}}),
            ),
            None,
        ],
    );
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, _) = srv.call("lock_status", json!({"session_id": "s"}));
    assert!(is_error);
    assert_eq!(body, "lock_held: write lock held by agent-a");
    // The add-on hangs up without answering: a transport error, and
    // the server keeps serving.
    let (is_error, body, _) = srv.call("bridge_status", json!({}));
    assert!(is_error);
    assert!(body.as_str().unwrap().starts_with("transport:"), "{body}");
    srv.shutdown();
}

#[test]
fn undeclared_arguments_never_reach_the_addon() {
    let dir = temp_dir("fake-undeclared");
    let seen = fake(&dir, vec![ok(json!({}))]);
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, _) = srv.call("blend_file_summary", json!({"code": "import os"}));
    assert!(is_error);
    assert!(body.as_str().unwrap().starts_with("bad_params:"), "{body}");
    let (is_error, body, _) = srv.call("no_such_tool", json!({}));
    assert!(is_error);
    assert!(
        body.as_str().unwrap().starts_with("unknown_tool:"),
        "{body}"
    );
    assert!(
        seen.try_recv().is_err(),
        "a refused call reached the add-on"
    );
    srv.shutdown();
}

#[test]
fn render_inlines_the_verified_png() {
    let dir = temp_dir("fake-image");
    let bytes = b"\x89PNG\r\n\x1a\nfake-png-body";
    let (path, sha) = png_in(&dir, bytes);
    let _seen = fake(
        &dir,
        vec![ok(
            json!({"path": path, "sha256": sha, "width": 4, "height": 2, "mime_type": "image/png"}),
        )],
    );
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, result) = srv.call("render_thumbnail", json!({"size": 64}));
    assert!(!is_error, "{body}");
    let image = &result["content"][1];
    assert_eq!(image["type"], "image");
    assert_eq!(image["mimeType"], "image/png");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, bytes);
    srv.shutdown();
}

#[test]
fn image_outside_runtime_dir_or_tampered_is_refused() {
    let dir = temp_dir("fake-escape");
    let outside_dir = temp_dir("fake-escape-outside");
    let (outside, outside_sha) = png_in(&outside_dir, b"secret");
    let (inside, _) = png_in(&dir, b"real");
    let _seen = fake(
        &dir,
        vec![
            ok(json!({"path": outside, "sha256": outside_sha})),
            ok(json!({"path": inside, "sha256": "00".repeat(32)})),
        ],
    );
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, _) = srv.call("render_viewport", json!({}));
    assert!(is_error);
    assert!(
        body.as_str().unwrap().contains("outside the runtime dir"),
        "{body}"
    );
    let (is_error, body, _) = srv.call("render_viewport", json!({}));
    assert!(is_error);
    assert!(body.as_str().unwrap().contains("sha256 mismatch"), "{body}");
    srv.shutdown();
}

#[test]
fn world_readable_endpoint_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("fake-perms");
    let seen = fake(&dir, vec![ok(json!({}))]);
    let ep = dir.join("endpoint.json");
    std::fs::set_permissions(&ep, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut srv = Mcp::spawn(&ep);
    let (is_error, body, _) = srv.call("bridge_status", json!({}));
    assert!(is_error);
    assert!(
        body.as_str().unwrap().starts_with("endpoint_insecure:"),
        "{body}"
    );
    assert!(seen.try_recv().is_err());
    srv.shutdown();
}

// ---------------------------------------------------------------------
// Rung 2: the execute_code gate and lane-law file tools, hermetic.
// ---------------------------------------------------------------------

fn info(lane: &str, label: &str, holds: bool, live: Option<&str>) -> Option<Value> {
    ok(json!({
        "session_id": "s1", "owner": "model-a", "origin_lane": lane, "content_label": label,
        "holds_lock": holds,
        "live_stamp": live.map(|l| json!({"content_label": l, "origin_lanes": [lane]})),
    }))
}

fn policy(dir: &Path, text: &str) -> PathBuf {
    let p = dir.join("policy.json");
    std::fs::write(&p, text).unwrap();
    p
}

const GRANT_GENERAL: &str = r#"{"version":1,"lanes":{"general":{"execute_code":true}}}"#;

#[test]
fn execute_code_is_default_deny_and_audited() {
    let dir = temp_dir("gate-deny");
    let seen = fake(
        &dir,
        vec![
            info("general", "sfw", true, None),
            info("general", "sfw", true, None),
        ],
    );
    let audit = dir.join("audit.jsonl");
    let mut srv = Mcp::spawn_with(
        &dir.join("endpoint.json"),
        &dir.join("absent-policy.json"),
        &audit,
    );
    let (is_error, plan, _) =
        srv.call("execute_code", json!({"session_id": "s1", "code": "x = 1"}));
    assert!(!is_error, "{plan}");
    assert_eq!(plan["decision"]["allow"], false);
    assert_eq!(plan["decision"]["code"], "policy_denied");
    let sha = plan["plan_id"].as_str().unwrap().to_string();
    let (is_error, body, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": "x = 1", "mode": "run", "plan_id": sha}),
    );
    assert!(is_error);
    assert!(
        body.as_str().unwrap().starts_with("policy_denied:"),
        "{body}"
    );
    let ops: Vec<String> = seen
        .try_iter()
        .map(|r| r["op"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ops,
        vec!["session_info", "session_info"],
        "code reached the add-on"
    );
    let lines = audit_lines(&audit);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["phase"], "plan");
    assert_eq!(lines[1]["phase"], "run");
    assert_eq!(lines[1]["decision"]["allow"], false);
    assert_eq!(lines[1]["code"], "x = 1");
    srv.shutdown();
}

#[test]
fn granted_plan_then_run_once() {
    let dir = temp_dir("gate-run");
    let code = "result = 2 + 2";
    let seen = fake(
        &dir,
        vec![
            info("general", "sfw", true, None),
            info("general", "sfw", true, None),
            ok(json!({"ok": true, "error": null, "stdout": "", "stderr": "", "result": 4})),
            info("general", "sfw", true, None),
        ],
    );
    let audit = dir.join("audit.jsonl");
    let mut srv = Mcp::spawn_with(
        &dir.join("endpoint.json"),
        &policy(&dir, GRANT_GENERAL),
        &audit,
    );
    let (_, plan, _) = srv.call("execute_code", json!({"session_id": "s1", "code": code}));
    assert_eq!(plan["decision"]["allow"], true, "{plan}");
    assert_eq!(plan["source"], code);
    let sha = plan["plan_id"].clone();
    let (is_error, run, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": code, "mode": "run", "plan_id": sha}),
    );
    assert!(!is_error, "{run}");
    assert_eq!(run["result"], 4);
    // single use: the same plan does not run twice
    let (is_error, body, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": code, "mode": "run", "plan_id": sha}),
    );
    assert!(is_error);
    assert!(body.as_str().unwrap().starts_with("unpreviewed:"), "{body}");
    let ops: Vec<String> = seen
        .try_iter()
        .map(|r| r["op"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ops.iter().filter(|o| *o == "execute_code").count(), 1);
    let kinds: Vec<String> = audit_lines(&audit)
        .iter()
        .map(|l| format!("{}:{}", l["kind"], l["phase"]))
        .collect();
    assert_eq!(
        kinds,
        vec![
            r#""attempt":"plan""#,
            r#""attempt":"run""#,
            r#""outcome":null"#,
            r#""attempt":"run""#
        ]
    );
    srv.shutdown();
}

#[test]
fn run_without_matching_plan_or_lock_is_refused() {
    let dir = temp_dir("gate-unplanned");
    let seen = fake(
        &dir,
        vec![
            info("general", "sfw", true, None),
            info("general", "sfw", true, None),
            info("general", "sfw", false, None),
        ],
    );
    let mut srv = Mcp::spawn_with(
        &dir.join("endpoint.json"),
        &policy(&dir, GRANT_GENERAL),
        &dir.join("audit.jsonl"),
    );
    let (_, body, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": "x = 1", "mode": "run", "plan_id": "00"}),
    );
    assert!(body.as_str().unwrap().starts_with("unpreviewed:"), "{body}");
    // a plan for different source does not cover this source
    let (_, plan, _) = srv.call("execute_code", json!({"session_id": "s1", "code": "x = 1"}));
    let (_, body, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": "x = 2", "mode": "run", "plan_id": plan["plan_id"]}),
    );
    assert!(body.as_str().unwrap().starts_with("not_holder:"), "{body}");
    assert!(seen.try_iter().all(|r| r["op"] == "session_info"));
    srv.shutdown();
}

#[test]
fn tripwires_deny_at_plan_and_never_run() {
    let dir = temp_dir("gate-trip");
    let _seen = fake(&dir, vec![info("general", "sfw", true, None)]);
    let mut srv = Mcp::spawn_with(
        &dir.join("endpoint.json"),
        &policy(&dir, GRANT_GENERAL),
        &dir.join("audit.jsonl"),
    );
    let (_, plan, _) = srv.call(
        "execute_code",
        json!({"session_id": "s1", "code": "import subprocess\nsubprocess.run(['rm','-rf','~'])"}),
    );
    assert_eq!(plan["decision"]["code"], "tripwire", "{plan}");
    assert_eq!(plan["findings"][0]["category"], "process");
    srv.shutdown();
}

#[test]
fn audit_failure_refuses_before_blender() {
    let dir = temp_dir("gate-audit");
    let seen = fake(&dir, vec![info("general", "sfw", true, None)]);
    let blocked = PathBuf::from("/proc/blender-gate-no/audit.jsonl");
    let mut srv = Mcp::spawn_with(
        &dir.join("endpoint.json"),
        &policy(&dir, GRANT_GENERAL),
        &blocked,
    );
    let (is_error, body, _) =
        srv.call("execute_code", json!({"session_id": "s1", "code": "x = 1"}));
    assert!(is_error);
    assert!(
        body.as_str().unwrap().starts_with("audit_failed:"),
        "{body}"
    );
    assert!(seen.try_iter().all(|r| r["op"] == "session_info"));
    srv.shutdown();
}

#[test]
fn nsfw_sidecar_blocks_sfw_open_before_loading() {
    let dir = temp_dir("gate-lanelaw");
    let blend = dir.join("scene.blend");
    std::fs::write(&blend, b"BLENDER-fake").unwrap();
    std::fs::write(
        dir.join("scene.blend.gate.json"),
        r#"{"content_label":"nsfw"}"#,
    )
    .unwrap();
    let seen = fake(
        &dir,
        vec![
            info("general", "sfw", true, None),
            info("restricted", "nsfw", true, None),
            ok(json!({"path": blend})),
        ],
    );
    let audit = dir.join("audit.jsonl");
    let mut srv = Mcp::spawn_with(&dir.join("endpoint.json"), &dir.join("absent.json"), &audit);
    let (is_error, body, _) = srv.call("blend_open", json!({"session_id": "s1", "path": blend}));
    assert!(is_error);
    assert!(body.as_str().unwrap().starts_with("lane_law:"), "{body}");
    // the same file opens into an nsfw session
    let (is_error, body, _) = srv.call("blend_open", json!({"session_id": "s1", "path": blend}));
    assert!(!is_error, "{body}");
    let ops: Vec<String> = seen
        .try_iter()
        .map(|r| r["op"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ops, vec!["session_info", "session_info", "blend_open"]);
    assert_eq!(audit_lines(&audit)[0]["decision"]["code"], "lane_law");
    srv.shutdown();
}
