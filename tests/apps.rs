//! MCP Apps protocol proof (SEP-1865) against the real `seahawk`
//! binary with the stub Epic downstream, following the gunsmith
//! pilot's `tests/apps.rs` shape.
//!
//! Two sessions over the same fixture: session A declares the
//! `io.modelcontextprotocol/ui` extension in its client
//! capabilities, session B withholds it. The gate assertions:
//! the negotiated session sees the extension advertised, lists
//! exactly the one `ui://seahawk/broker-dashboard` resource with
//! the Apps MIME type and an empty-origin CSP, reads a page
//! rendered from the live fixture census, and finds the
//! `_meta.ui.resourceUri` link on the `seahawk_status` tool
//! definition; session B's `seahawk_status` text result is
//! byte-identical to session A's (structural degradation).
//! Adversarial half: an unknown-URI read is a typed `-32602`
//! refusal naming the URI, a URI-less read is refused at the
//! guard with `-32602`, and an unauthenticated read is refused
//! at the guard with `-32001`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

const AGENT_TOKEN: &str = "apps-test-agent-token";
const READ_TOOL: &str = "EditorToolset.EditorAppToolset.GetSelectedActors";
const DASHBOARD_URI: &str = "ui://seahawk/broker-dashboard";

// ---------------------------------------------------------------------------
// Stub downstream (Epic's editor server, faked at the wire) — the
// list/describe half of tests/wire.rs's stub.
// ---------------------------------------------------------------------------

fn stub_respond(stream: &mut std::net::TcpStream, status: u16, session: bool, body: &str) {
    let mut response = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    if session {
        response.push_str("Mcp-Session-Id: stub-session-1\r\n");
    }
    response.push_str("\r\n");
    response.push_str(body);
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn stub_handle(stream: &mut std::net::TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return;
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "notifications/initialized" {
        stub_respond(stream, 202, false, "");
        return;
    }
    if method == "initialize" {
        let result = json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"protocolVersion": "2025-11-25", "capabilities": {},
                       "serverInfo": {"name": "", "version": ""}}
        });
        stub_respond(stream, 200, true, &result.to_string());
        return;
    }
    if method != "tools/call" {
        let result = json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": "stub: unknown method"}});
        stub_respond(stream, 200, false, &result.to_string());
        return;
    }
    let params = &request["params"];
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let result_body = match name {
        "list_toolsets" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text":
                "Available toolsets:\n  - EditorToolset.EditorAppToolset: app tools\n"}]}
        }),
        "describe_toolset" => {
            let toolset = arguments
                .get("toolset_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if toolset != "EditorToolset.EditorAppToolset" {
                let result = json!({"jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": "error: toolset not found"}], "isError": true}});
                stub_respond(stream, 200, false, &result.to_string());
                return;
            }
            let described = json!({
                "name": "EditorToolset.EditorAppToolset", "version": "1.0",
                "description": "app tools",
                "tools": [
                    {"name": READ_TOOL, "description": "Gets the selected actors",
                     "inputSchema": {"type": "object", "properties": {}}}
                ]
            });
            json!({"jsonrpc": "2.0", "id": id,
                "result": {"content": [{"type": "text", "text": described.to_string()}]}})
        }
        _ => json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32602, "message": "stub: unknown meta-tool"}}),
    };
    stub_respond(stream, 200, false, &result_body.to_string());
}

fn start_stub() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(mut stream) => stub_handle(&mut stream),
                Err(_) => return,
            }
        }
    });
    port
}

// ---------------------------------------------------------------------------
// Session: the real binary + a generated config, in a scratch dir
// ---------------------------------------------------------------------------

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(port: u16) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seahawk-apps-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        let body = format!(
            "[server]\nagent_token = \"{AGENT_TOKEN}\"\n\
             [downstream]\nurl = \"http://127.0.0.1:{port}/mcp\"\ntimeout_secs = 10\n\
             [policy]\n\
             [oplog]\npath = \"{}\"\n",
            dir.join("oplog.jsonl").display()
        );
        std::fs::write(dir.join("seahawk.toml"), body).expect("write config");
        Scratch { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    buffered: Vec<Value>,
    next_id: i64,
    negotiate_apps: bool,
    _scratch: Scratch,
    _port: u16,
}

impl Session {
    fn spawn(negotiate_apps: bool) -> Self {
        let port = start_stub();
        let scratch = Scratch::new(port);
        Self::spawn_with_fixture(negotiate_apps, port, scratch)
    }

    /// A session against a caller-provided fixture (stub port +
    /// scratch config). The two-session proof spawns both of its
    /// sessions against ONE fixture, so the only difference
    /// between them is the client capabilities each declares —
    /// per-session fixtures would legitimately differ in the
    /// status payload's downstream_url / oplog_path fields and
    /// the byte comparison would be testing the fixture, not
    /// the degradation rule.
    fn spawn_with_fixture(negotiate_apps: bool, port: u16, scratch: Scratch) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_seahawk"))
            .arg(scratch.dir.join("seahawk.toml"))
            .env("SEAHAWK_TOOL_PROFILE", "full")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn seahawk");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Session {
            child,
            stdin,
            lines: rx,
            buffered: Vec::new(),
            next_id: 0,
            negotiate_apps,
            _scratch: scratch,
            _port: port,
        }
    }

    fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(frame).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv_for(&mut self, id: i64) -> Value {
        fn matches(frame: &Value, id: i64) -> bool {
            frame.get("id").and_then(Value::as_i64) == Some(id)
                || (id == 0 && frame.get("id").is_some_and(Value::is_null))
        }
        if let Some(pos) = self.buffered.iter().position(|f| matches(f, id)) {
            return self.buffered.remove(pos);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "timeout waiting for id {id}");
            let line = self
                .lines
                .recv_timeout(remaining)
                .expect("channel closed waiting for response");
            let frame: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("non-JSON frame from seahawk: {line}"));
            if matches(&frame, id) {
                return frame;
            }
            self.buffered.push(frame);
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.recv_for(id)
    }

    /// The modern-era `_meta` for this session. Session A declares
    /// the Apps extension inside its client capabilities; session
    /// B's capabilities are empty. `token` adds the agent token.
    fn meta(&self, token: bool) -> Value {
        let capabilities = if self.negotiate_apps {
            json!({"extensions": {"io.modelcontextprotocol/ui":
                {"mimeTypes": ["text/html;profile=mcp-app"]}}})
        } else {
            json!({})
        };
        let mut meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "seahawk-apps-test", "version": "0.1.0"},
            "io.modelcontextprotocol/clientCapabilities": capabilities,
        });
        if token {
            meta.as_object_mut()
                .expect("meta object")
                .insert("seahawk/agent_token".to_string(), json!(AGENT_TOKEN));
        }
        meta
    }

    fn discover(&mut self) -> Value {
        let response = self.rpc("server/discover", json!({"_meta": self.meta(false)}));
        assert!(
            response.get("result").is_some(),
            "discover failed: {response}"
        );
        response
    }

    fn call_status(&mut self) -> Value {
        self.rpc(
            "tools/call",
            json!({"name": "seahawk_status", "arguments": {}, "_meta": self.meta(true)}),
        )
    }

    fn resources(&mut self, method: &str, params: Value) -> Value {
        self.rpc(method, params)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text_of(response: &Value) -> String {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content in {response}"))
        .to_string()
}

#[test]
fn apps_session_negotiates_fetches_and_falls_back() {
    // One shared fixture for both sessions (see spawn_with_fixture):
    // both processes load the same config file, so every field of
    // the status payload is held equal except what the client's
    // declared capabilities could change.
    let port = start_stub();
    let fixture = Scratch::new(port);
    let mut a = Session::spawn_with_fixture(
        true,
        port,
        Scratch {
            dir: fixture.dir.clone(),
        },
    );
    let mut b = Session::spawn_with_fixture(false, port, fixture);

    // Negotiated session: the advertisement is present, with both
    // the tools and resources capabilities.
    let discover = a.discover();
    let capabilities = &discover["result"]["capabilities"];
    assert!(
        capabilities.get("tools").is_some(),
        "tools capability missing: {discover}"
    );
    assert!(
        capabilities.get("resources").is_some(),
        "resources capability missing: {discover}"
    );
    assert_eq!(
        capabilities["extensions"]["io.modelcontextprotocol/ui"],
        json!({"mimeTypes": ["text/html;profile=mcp-app"]}),
        "Apps extension advertisement wrong: {discover}"
    );
    b.discover();

    // Degradation comparison FIRST (before any resource read can
    // build the downstream surface and change a status field):
    // the backing tool's text is byte-identical across sessions.
    let a_status = a.call_status();
    let b_status = b.call_status();
    assert_eq!(
        text_of(&a_status),
        text_of(&b_status),
        "seahawk_status text must be byte-identical with/without the Apps extension"
    );

    // resources/list: exactly the one surface, Apps MIME, empty CSP.
    let list = a.resources("resources/list", json!({"_meta": a.meta(true)}));
    let resources = list["result"]["resources"]
        .as_array()
        .unwrap_or_else(|| panic!("resources/list failed: {list}"));
    assert_eq!(resources.len(), 1, "exactly one surface: {list}");
    assert_eq!(resources[0]["uri"], json!(DASHBOARD_URI));
    assert_eq!(resources[0]["mimeType"], json!("text/html;profile=mcp-app"));
    let csp = &resources[0]["_meta"]["ui"]["csp"];
    for key in [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ] {
        assert_eq!(csp[key], json!([]), "CSP {key} must be empty: {list}");
    }
    assert_eq!(resources[0]["_meta"]["ui"]["permissions"], json!({}));

    // resources/read: the page renders the live fixture census.
    let read = a.resources(
        "resources/read",
        json!({"uri": DASHBOARD_URI, "_meta": a.meta(true)}),
    );
    let contents = read["result"]["contents"]
        .as_array()
        .unwrap_or_else(|| panic!("resources/read failed: {read}"));
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["mimeType"], json!("text/html;profile=mcp-app"));
    let html = contents[0]["text"].as_str().expect("page text");
    assert!(html.contains("Seahawk — broker dashboard"), "page title");
    assert!(
        html.contains("EditorToolset.EditorAppToolset"),
        "fixture toolset must be in the rendered census payload"
    );
    assert!(html.contains("id=\"broker-data\""), "payload block present");

    // tools/list: the backing tool's DEFINITION carries the link.
    let tools = a.rpc("tools/list", json!({"_meta": a.meta(true)}));
    let status_tool = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == json!("seahawk_status"))
        .unwrap_or_else(|| panic!("seahawk_status missing from tools/list: {tools}"))
        .clone();
    assert_eq!(
        status_tool["_meta"]["ui"]["resourceUri"],
        json!(DASHBOARD_URI),
        "backing tool definition must link the dashboard"
    );
}

#[test]
fn unknown_resource_read_is_a_typed_refusal() {
    let mut a = Session::spawn(true);
    a.discover();
    let read = a.resources(
        "resources/read",
        json!({"uri": "ui://seahawk/nope", "_meta": a.meta(true)}),
    );
    assert_eq!(
        read["error"]["code"],
        json!(-32602),
        "unknown URI must be a typed -32602 refusal: {read}"
    );
    assert!(
        read["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("ui://seahawk/nope"),
        "refusal must name the URI: {read}"
    );
}

#[test]
fn read_without_uri_is_refused_at_the_guard() {
    let mut a = Session::spawn(true);
    a.discover();
    let read = a.resources("resources/read", json!({"_meta": a.meta(true)}));
    assert_eq!(
        read["error"]["code"],
        json!(-32602),
        "guard refusal: {read}"
    );
    assert_eq!(
        read["error"]["message"],
        json!("resources/read requires a uri")
    );
}

#[test]
fn read_without_token_is_refused_at_the_guard() {
    let mut a = Session::spawn(true);
    a.discover();
    let read = a.resources(
        "resources/read",
        json!({"uri": DASHBOARD_URI, "_meta": a.meta(false)}),
    );
    assert_eq!(
        read["error"]["code"],
        json!(-32001),
        "unauthenticated read must draw the guard's -32001: {read}"
    );
}
