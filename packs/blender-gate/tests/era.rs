//! Era posture (D-113): modern era only; legacy contact refused with
//! the designed typed error; the server survives; notifications are
//! never executed. No Blender needed: the endpoint is absent.

mod common;
use common::{temp_dir, Mcp};
use serde_json::json;

#[test]
fn discover_advertises_only_the_modern_era() {
    let dir = temp_dir("era-discover");
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let frame = srv.request("server/discover", "");
    assert_eq!(frame["result"]["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(
        frame["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "blender-gate"
    );
    srv.shutdown();
}

#[test]
fn legacy_initialize_is_refused_and_the_server_survives() {
    let dir = temp_dir("era-init");
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    srv.send_raw(r#"{"jsonrpc":"2.0","id":90,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"x","version":"0"}}}"#);
    let frame = srv.read_frame();
    assert_eq!(frame["error"]["code"], -32022);
    assert_eq!(frame["error"]["data"]["supported"], json!(["2026-07-28"]));
    let frame = srv.request("server/discover", "");
    assert_eq!(frame["result"]["supportedVersions"], json!(["2026-07-28"]));
    srv.shutdown();
}

#[test]
fn tools_list_is_the_declared_surface() {
    let dir = temp_dir("era-list");
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let names = srv.tool_names();
    let expected: Vec<String> = blender_gate::tools::specs()
        .iter()
        .map(|s| s.name.to_string())
        .collect();
    assert_eq!(names, expected);
    srv.shutdown();
}

#[test]
fn framing_errors_and_notifications() {
    let dir = temp_dir("era-framing");
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    srv.send_raw("not json");
    assert_eq!(srv.read_frame()["error"]["code"], -32700);
    srv.send_raw("[1,2]");
    assert_eq!(srv.read_frame()["error"]["code"], -32600);
    // A notification-shaped tools/call is dropped unexecuted: the next
    // frame back is the discover answer, nothing else.
    srv.send_raw(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"lock_acquire","arguments":{"session_id":"x"}}}"#);
    let frame = srv.request("server/discover", "");
    assert_eq!(frame["result"]["supportedVersions"], json!(["2026-07-28"]));
    srv.shutdown();
}

#[test]
fn no_listener_is_a_typed_tool_error() {
    let dir = temp_dir("era-absent");
    let mut srv = Mcp::spawn(&dir.join("endpoint.json"));
    let (is_error, body, _) = srv.call("bridge_status", json!({}));
    assert!(is_error);
    assert!(body.as_str().unwrap().starts_with("not_running:"), "{body}");
    srv.shutdown();
}
