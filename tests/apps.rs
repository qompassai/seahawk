//! The MCP Apps protocol proof (SEP-1865) for the scene-summary view.
//!
//! A scripted client drives the real binary over stdio through two
//! sessions against a fake add-on (a Rust thread playing the wire
//! protocol, as in tests/fake_addon.rs):
//! - Session A declares `io.modelcontextprotocol/ui`: discover must
//!   advertise the extension back, the view must be listable and
//!   readable as a `ui://` resource with the Apps MIME type, and
//!   `blend_file_summary`'s DEFINITION must carry the
//!   `_meta.ui.resourceUri` link.
//! - Session B withholds the extension: `blend_file_summary` must
//!   still return the complete summary as ordinary text, BYTE-
//!   IDENTICAL to session A's — the App is an enhancement, never
//!   the only path.
//!
//! Plus adversarial reads: an unknown `ui://` URI is a typed
//! refusal, and a URI-less `resources/read` is refused at the guard.
//! (The markup-payload case is the unit test in src/app.rs.)

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;

use common::{temp_dir, write_private};
use serde_json::{json, Value};

const TOKEN: &str = "feedfacefeedfacefeedfacefeedfacefeedfacefeedfacefeedfacefeedface";

// ---------- fake add-on ----------

fn ok(result: Value) -> Option<Value> {
    Some(json!({"ok": true, "result": result}))
}

/// Serve `answers` one connection each (the fake-addon shape from
/// tests/fake_addon.rs).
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

// ---------- fixture data ----------

fn holder() -> Value {
    json!({"session_id": "s-fixture", "owner": "fixture-agent",
           "origin_lane": "general", "content_label": "sfw", "opened_at": 1.0})
}

fn bridge_answer() -> Value {
    json!({"blender_version": "4.5.0", "background": false,
           "filepath": "/tmp/FixtureScene.blend", "pid": 4242,
           "lock": {"holder": holder(), "lease_remaining_s": 500.0,
                    "queue": [], "open_sessions": 1}})
}

fn blend_answer() -> Value {
    json!({"filepath": "/tmp/FixtureScene.blend", "is_dirty": false,
           "is_saved": true, "blender_version": "4.5.0",
           "active_scene": "FixtureScene",
           "datablock_counts": {"objects": 2, "collections": 1},
           "scenes": [{"name": "FixtureScene", "object_count": 2}]})
}

fn collection_answer() -> Value {
    json!({"tree": {"name": "Scene Collection",
                    "objects": ["FixtureCube", "FixtureCam"],
                    "object_count": 2, "hide_viewport": false,
                    "hide_render": false, "children": []},
           "unlinked_collections": []})
}

fn lock_answer() -> Value {
    json!({"holder": holder(), "lease_remaining_s": 500.0,
           "queue": [], "open_sessions": 1})
}

// ---------- scripted client ----------

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

fn meta(client_capabilities: Value) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "apps-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": client_capabilities,
    })
}

impl Session {
    fn spawn(endpoint: &Path) -> Session {
        let dir = endpoint.parent().expect("endpoint dir");
        let mut child = Command::new(env!("CARGO_BIN_EXE_blender-gate"))
            .arg("serve")
            .arg("--endpoint")
            .arg(endpoint)
            .arg("--policy")
            .arg(dir.join("no-policy.json"))
            .arg("--audit")
            .arg(dir.join("audit.jsonl"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn blender-gate");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Session {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_raw(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).expect("write");
        self.stdin.write_all(b"\n").expect("newline");
        self.stdin.flush().expect("flush");
    }

    fn read_frame(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read");
        assert!(n > 0, "server closed stdout");
        serde_json::from_str(&line).expect("frame is JSON")
    }

    fn rpc(&mut self, method: &str, mut params: Value, caps: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        params
            .as_object_mut()
            .expect("params object")
            .insert("_meta".to_string(), meta(caps.clone()));
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_raw(&serde_json::to_string(&frame).unwrap());
        let frame = self.read_frame();
        assert_eq!(frame["id"], json!(id), "{frame}");
        frame
    }

    fn call_text(&mut self, tool: &str, caps: &Value) -> String {
        let frame = self.rpc("tools/call", json!({"name": tool, "arguments": {}}), caps);
        let result = &frame["result"];
        assert!(!result.is_null(), "rpc error: {frame}");
        assert_ne!(
            result["isError"].as_bool(),
            Some(true),
            "{tool} errored: {frame}"
        );
        result["content"][0]["text"]
            .as_str()
            .expect("text content")
            .to_string()
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match self.child.try_wait().expect("wait") {
                Some(status) => {
                    assert!(status.success(), "server exit: {status}");
                    return;
                }
                None => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "server did not exit on EOF"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }
}

// ---------- the proof ----------

#[test]
fn apps_session_negotiates_fetches_and_falls_back() {
    let dir = temp_dir("apps-proto");
    // Answer order follows the snapshot's call order (bridge, file,
    // collections, lock, per-object summaries), then one
    // blend_file_summary per session for the degradation compare.
    let _seen = fake(
        &dir,
        vec![
            ok(bridge_answer()),
            ok(blend_answer()),
            ok(collection_answer()),
            ok(lock_answer()),
            ok(json!({"name": "FixtureCube", "type": "MESH"})),
            ok(json!({"name": "FixtureCam", "type": "CAMERA"})),
            ok(blend_answer()),
            ok(blend_answer()),
        ],
    );
    let ui_caps =
        json!({"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}});
    let no_caps = json!({});

    // Session A — the client declares the Apps extension.
    let mut a = Session::spawn(&dir.join("endpoint.json"));
    let frame = a.rpc("server/discover", json!({}), &ui_caps);
    let discovered = &frame["result"];
    assert_eq!(
        discovered["capabilities"]["extensions"]["io.modelcontextprotocol/ui"]["mimeTypes"],
        json!(["text/html;profile=mcp-app"]),
        "discover advertises the Apps extension: {discovered}"
    );
    assert!(
        discovered["capabilities"]["resources"].is_object(),
        "resources capability advertised: {discovered}"
    );
    assert!(
        discovered["capabilities"]["tools"].is_object(),
        "tools capability kept: {discovered}"
    );

    let frame = a.rpc("resources/list", json!({}), &ui_caps);
    let resources = frame["result"]["resources"]
        .as_array()
        .expect("resources array");
    assert_eq!(resources.len(), 1, "exactly the scene-summary resource");
    let resource = &resources[0];
    assert_eq!(resource["uri"], blender_gate::app::SCENE_URI);
    assert_eq!(resource["mimeType"], blender_gate::app::APP_MIME_TYPE);
    assert_eq!(
        resource["_meta"]["ui"]["csp"]["connectDomains"],
        json!([]),
        "resource _meta.ui carries the no-external-origins CSP"
    );
    assert_eq!(resource["_meta"]["ui"]["permissions"], json!({}));

    let frame = a.rpc(
        "resources/read",
        json!({"uri": blender_gate::app::SCENE_URI}),
        &ui_caps,
    );
    let contents = frame["result"]["contents"]
        .as_array()
        .expect("contents array");
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["mimeType"], blender_gate::app::APP_MIME_TYPE);
    let html = contents[0]["text"].as_str().expect("html text");
    assert!(
        html.contains("FixtureCube"),
        "view is live fixture data: {html}"
    );
    assert!(html.contains("FixtureScene.blend"), "open file in view");
    assert!(html.contains("id=\"scene-data\""), "payload block present");
    // Bloch labels ride the snapshot visibly, lane-scoped.
    assert!(
        html.contains("\"origin_lane\":\"general\""),
        "origin_lane visible: {html}"
    );
    assert!(
        html.contains("\"content_label\":\"sfw\""),
        "content_label visible: {html}"
    );

    let frame = a.rpc("tools/list", json!({}), &ui_caps);
    let tools = frame["result"]["tools"].as_array().expect("tools array");
    let backing = tools
        .iter()
        .find(|t| t["name"] == "blend_file_summary")
        .expect("blend_file_summary listed");
    assert_eq!(
        backing["_meta"]["ui"]["resourceUri"],
        blender_gate::app::SCENE_URI,
        "the backing tool's DEFINITION carries the App link"
    );

    let text_a = a.call_text("blend_file_summary", &ui_caps);
    a.shutdown();

    // Session B — the client withholds the extension.
    let mut b = Session::spawn(&dir.join("endpoint.json"));
    let text_b = b.call_text("blend_file_summary", &no_caps);
    b.shutdown();

    assert_eq!(text_a, text_b, "byte-identical degradation");
    let parsed: Value = serde_json::from_str(&text_b).expect("summary text is JSON");
    assert_eq!(parsed["active_scene"], "FixtureScene");
}

#[test]
fn unknown_resource_read_is_a_typed_refusal() {
    let dir = temp_dir("apps-unknown");
    let mut srv = Session::spawn(&dir.join("endpoint.json"));
    let frame = srv.rpc(
        "resources/read",
        json!({"uri": "ui://blender-gate/nope"}),
        &json!({}),
    );
    assert_eq!(frame["error"]["code"], -32602, "{frame}");
    assert!(
        frame["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ui://blender-gate/nope"),
        "refusal names the URI: {frame}"
    );
    srv.shutdown();
}

#[test]
fn read_without_uri_is_refused_at_the_guard() {
    let dir = temp_dir("apps-nouri");
    let mut srv = Session::spawn(&dir.join("endpoint.json"));
    srv.send_raw(r#"{"jsonrpc":"2.0","id":41,"method":"resources/read","params":{}}"#);
    let frame = srv.read_frame();
    assert_eq!(frame["error"]["code"], -32602, "{frame}");
    assert_eq!(frame["error"]["message"], "resources/read requires a uri");
    srv.shutdown();
}
