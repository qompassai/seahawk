//! Wire-level tests for the `stdio` downstream kind against
//! the real `seahawk` binary, driving the fixture downstream
//! (`tests/fixtures/stdio_fixture.py`) end to end: pack-scoped
//! listing, class-override curation (unclassified tools are
//! withheld), a brokered call, and the stdio census on the
//! surface. The fixture runs at the legacy era 2025-03-26, so
//! every test here also exercises era translation at the seam.
//!
//! The `[downstream]` HTTP side points at a minimal stub
//! (`tests/fixtures/http_stub.py`, empty toolset) because
//! `seahawk_surface` refuses when the HTTP downstream is down;
//! the stub lets the surface succeed so the stdio census riding
//! its payload is asserted on the wire.
//!
//! The client harness mirrors `tests/profile_wire.rs`.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const AGENT_TOKEN: &str = "agent-secret";
const OPERATOR_TOKEN: &str = "operator-secret";

const CORE: [&str; 4] = [
    "seahawk_oplog",
    "seahawk_status",
    "seahawk_surface",
    "target.list",
];

fn fixture_path() -> String {
    format!(
        "{}/tests/fixtures/stdio_fixture.py",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn stub_path() -> String {
    format!("{}/tests/fixtures/http_stub.py", env!("CARGO_MANIFEST_DIR"))
}

/// The config tail: the operator policy (class overrides live
/// in `[policy]`) and one legacy-era fixture downstream. Only
/// `echo` carries a class override; `note` and `crash` stay
/// unclassified and must be withheld.
fn stdio_tail() -> String {
    format!(
        "[policy]\nclass_overrides = {{ \"stdio.fixture.echo\" = \"read\" }}\n\
         [[stdio]]\nid = \"fixture\"\ncommand = \"python3\"\n\
         args = [\"{}\"]\nenv = {{ FIXTURE_ERA = \"2025-03-26\" }}\n\
         timeout_secs = 30\n",
        fixture_path()
    )
}

/// The HTTP downstream stub: spawned on an OS-assigned port,
/// killed with the session.
struct Stub {
    child: Child,
    port: u16,
}

fn spawn_stub() -> Stub {
    let mut child = Command::new("python3")
        .arg(stub_path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn http stub");
    let stdout = child.stdout.take().expect("stub stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("stub banner");
    let port: u16 = line
        .trim()
        .strip_prefix("PORT ")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("stub banner: {line}"));
    std::thread::spawn(move || {
        loop {
            let mut sink = String::new();
            match reader.read_line(&mut sink) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    });
    Stub { child, port }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(server_extra: &str, tail: &str, downstream_url: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seahawk-stdio-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        let body = format!(
            "[server]\nagent_token = \"{AGENT_TOKEN}\"\noperator_token = \"{OPERATOR_TOKEN}\"\n\
             {server_extra}\n\
             [downstream]\nurl = \"{downstream_url}\"\ntimeout_secs = 5\n\
             [oplog]\npath = \"{}\"\n{tail}",
            dir.join("oplog.jsonl").display()
        );
        std::fs::write(dir.join("seahawk.toml"), body).expect("write config");
        Scratch { dir }
    }

    fn config_path(&self) -> PathBuf {
        self.dir.join("seahawk.toml")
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
    _scratch: Scratch,
    _stub: Stub,
}

fn spawn(server_extra: &str, tail: &str, arg_profile: Option<&str>) -> Session {
    let stub = spawn_stub();
    let url = format!("http://127.0.0.1:{}/mcp", stub.port);
    let scratch = Scratch::new(server_extra, tail, &url);
    let mut command = Command::new(env!("CARGO_BIN_EXE_seahawk"));
    command
        .arg(scratch.config_path())
        .env_remove("SEAHAWK_TOOL_PROFILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(spec) = arg_profile {
        command.arg("--profile").arg(spec);
    }
    let mut child = command.spawn().expect("spawn seahawk");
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
    let mut session = Session {
        child,
        stdin,
        lines: rx,
        buffered: Vec::new(),
        next_id: 0,
        _scratch: scratch,
        _stub: stub,
    };
    session.handshake();
    session
}

impl Session {
    fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(frame).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv_for(&mut self, id: i64) -> Value {
        if let Some(pos) = self
            .buffered
            .iter()
            .position(|f| f.get("id").and_then(Value::as_i64) == Some(id))
        {
            return self.buffered.remove(pos);
        }
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timeout waiting for id {id}");
            let line = self
                .lines
                .recv_timeout(remaining)
                .expect("channel closed waiting for response");
            let frame: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("non-JSON frame from seahawk: {line}"));
            if frame.get("id").and_then(Value::as_i64) == Some(id) {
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

    fn handshake(&mut self) {
        let response = self.rpc("server/discover", json!({"_meta": meta()}));
        assert!(
            response.get("result").is_some(),
            "discover failed: {response}"
        );
    }

    fn list_names(&mut self) -> Vec<String> {
        let response = self.rpc("tools/list", json!({"_meta": meta()}));
        let tools = response["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list shape: {response}"));
        let mut names: Vec<String> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name").to_string())
            .collect();
        names.sort();
        names
    }

    fn call(&mut self, name: &str, arguments: Value, token: Option<&str>) -> Value {
        let mut meta_map = meta().as_object().unwrap().clone();
        if let Some(token) = token {
            meta_map.insert("seahawk/agent_token".to_string(), json!(token));
        }
        self.rpc(
            "tools/call",
            json!({"name": name, "arguments": arguments, "_meta": Value::Object(meta_map)}),
        )
    }

    /// The stdio census entry for `id` from `seahawk_surface`.
    fn stdio_census_entry(&mut self, id: &str) -> Value {
        let surface = self.call("seahawk_surface", json!({}), Some(AGENT_TOKEN));
        let structured = &surface["result"]["structuredContent"];
        let census = &structured["stdio"];
        census
            .as_array()
            .and_then(|entries| entries.iter().find(|e| e["id"] == id))
            .cloned()
            .unwrap_or_else(|| panic!("stdio census entry for {id}: {surface}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "seahawk-stdio-test", "version": "0.1.0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

#[test]
fn legacy_stdio_pack_lists_calls_and_censuses() {
    let mut s = spawn("tool_profile = \"full\"", &stdio_tail(), None);
    let names = s.list_names();
    assert!(
        names.iter().any(|n| n == "stdio.fixture.echo"),
        "classified stdio tool served: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "stdio.fixture.note"),
        "unclassified stdio tool withheld: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "stdio.fixture.crash"),
        "unclassified stdio tool withheld: {names:?}"
    );

    // A brokered call end to end, through the era seam.
    let response = s.call(
        "stdio.fixture.echo",
        json!({"text": "hello"}),
        Some(AGENT_TOKEN),
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("echo call shape: {response}"));
    assert_eq!(text, "hello", "echo returns the argument verbatim: {text}");

    // The withheld tool is not callable either.
    let refused = s.call("stdio.fixture.note", json!({}), Some(AGENT_TOKEN));
    assert!(
        refused.get("error").is_some() || refused["result"]["isError"].as_bool() == Some(true),
        "withheld tool call refused: {refused}"
    );

    // The surface census names the downstream, its negotiated
    // legacy era, and the curation split.
    let entry = s.stdio_census_entry("fixture");
    assert_eq!(entry["state"], "running");
    assert_eq!(entry["era"], "2025-03-26");
    let tools = entry["tools"].as_array().expect("census tools");
    assert_eq!(tools.len(), 1, "one classified tool: {entry}");
    assert_eq!(tools[0]["name"], "stdio.fixture.echo");
    assert_eq!(tools[0]["class"], "read");
    let mut withheld: Vec<&str> = entry["unclassified_withheld"]
        .as_array()
        .expect("census withheld")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    withheld.sort();
    assert_eq!(withheld, ["stdio.fixture.crash", "stdio.fixture.note"]);
}

#[test]
fn stdio_pack_alone_serves_core_plus_the_stdio_family() {
    let mut s = spawn("", &stdio_tail(), Some("stdio"));
    let mut expected: Vec<String> = CORE.iter().map(|n| n.to_string()).collect();
    expected.push("stdio.fixture.echo".to_string());
    expected.sort();
    assert_eq!(s.list_names(), expected);
}

#[test]
fn core_profile_never_spawns_the_downstream() {
    let mut s = spawn("", &stdio_tail(), Some("core"));
    let names = s.list_names();
    assert!(
        !names.iter().any(|n| n.starts_with("stdio.")),
        "core serves no stdio tools: {names:?}"
    );
    let entry = s.stdio_census_entry("fixture");
    assert_eq!(
        entry["state"], "not-started",
        "an unserved pack never spawns its downstream"
    );
}
