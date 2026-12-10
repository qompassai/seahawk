//! Wire-level tests for the ping cure (Owner ruling 2026-12-09):
//! a modern-era `ping` is answered at the guard only after the
//! agent token authenticates — Seahawk stays fully behind auth,
//! unlike the fleet's public-liveness ping arm. An unauthenticated
//! modern ping draws the same typed `-32001` refusal as any other
//! unauthenticated call; non-modern pings forward untouched, so
//! the SDK's era refusals are preserved exactly.
//!
//! Half validation / half adversarial, per the estate split.
//! Validation: the authenticated modern ping answers `{}`; the
//! legacy-era and no-`_meta` pings keep their SDK refusals.
//! Adversarial: a modern ping with no token, and one with a wrong
//! token, are refused at the guard; a tokenless `tools/call`
//! (the control) is refused exactly as before the cure.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

const AGENT_TOKEN: &str = "ping-wire-agent-token";
const OPERATOR_TOKEN: &str = "ping-wire-operator-token";

// ---------------------------------------------------------------------------
// Session: the real binary + a generated config, in a scratch dir.
// The downstream URL points at a dead port: nothing in this suite
// forwards an authenticated tools/call, so it is never contacted.
// ---------------------------------------------------------------------------

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seahawk-ping-wire-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe listener");
        let dead_port = listener.local_addr().expect("probe addr").port();
        drop(listener);
        let body = format!(
            "[server]\nagent_token = \"{AGENT_TOKEN}\"\noperator_token = \"{OPERATOR_TOKEN}\"\n\
             [downstream]\nurl = \"http://127.0.0.1:{dead_port}/mcp\"\ntimeout_secs = 10\n\
             [oplog]\npath = \"{}\"\n",
            dir.join("oplog.jsonl").display()
        );
        std::fs::write(dir.join("seahawk.toml"), body).expect("write config");
        Scratch { dir }
    }

    fn oplog_text(&self) -> String {
        std::fs::read_to_string(self.dir.join("oplog.jsonl")).unwrap_or_default()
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
    scratch: Scratch,
}

impl Session {
    fn spawn() -> Self {
        let scratch = Scratch::new();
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
            scratch,
        }
    }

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

    /// A session that has discovered and listed tools — the state
    /// in which the census verdict ping is taken (a pre-bootstrap
    /// ping can draw a spurious answer from the SDK's start-up).
    fn listed() -> Self {
        let mut session = Session::spawn();
        let discovered = session.rpc("server/discover", json!({"_meta": modern_meta()}));
        assert!(
            discovered.get("result").is_some(),
            "discover failed: {discovered}"
        );
        let listed = session.rpc("tools/list", json!({"_meta": modern_meta()}));
        let tools = listed
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .expect("tools/list result");
        assert!(!tools.is_empty(), "tools/list returned no tools");
        session
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn modern_meta_with_token(token: &str) -> Value {
    let mut meta = modern_meta();
    meta["seahawk/agent_token"] = json!(token);
    meta
}

fn error_code(frame: &Value) -> Option<i64> {
    frame.pointer("/error/code").and_then(Value::as_i64)
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

#[test]
fn authenticated_modern_ping_answers_empty_at_the_guard() {
    let mut session = Session::listed();
    let pong = session.rpc(
        "ping",
        json!({"_meta": modern_meta_with_token(AGENT_TOKEN)}),
    );
    assert_eq!(pong.get("result"), Some(&json!({})), "ping answer: {pong}");
    assert!(pong.get("error").is_none(), "ping errored: {pong}");
}

#[test]
fn legacy_ping_keeps_the_sdk_era_refusal() {
    let mut session = Session::listed();
    let pong = session.rpc(
        "ping",
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2025-06-18",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}),
    );
    assert_eq!(error_code(&pong), Some(-32022), "legacy ping: {pong}");
}

#[test]
fn no_meta_ping_keeps_the_sdk_era_refusal() {
    let mut session = Session::listed();
    let pong = session.rpc("ping", json!({}));
    assert_eq!(error_code(&pong), Some(-32602), "no-meta ping: {pong}");
}

// ---------------------------------------------------------------------------
// Adversarial
// ---------------------------------------------------------------------------

#[test]
fn modern_ping_without_token_is_refused_like_any_other_call() {
    let mut session = Session::listed();
    let pong = session.rpc("ping", json!({"_meta": modern_meta()}));
    assert_eq!(
        error_code(&pong),
        Some(-32001),
        "unauthenticated ping: {pong}"
    );
    assert_eq!(
        pong.pointer("/error/data/code").and_then(Value::as_str),
        Some("seahawk_unauthorized")
    );
    assert_eq!(
        pong.pointer("/error/data/reason").and_then(Value::as_str),
        Some("missing_token")
    );
    assert!(
        session
            .scratch
            .oplog_text()
            .contains("refused:seahawk_unauthorized"),
        "refusal was not op-logged"
    );
}

#[test]
fn modern_ping_with_wrong_token_is_refused() {
    let mut session = Session::listed();
    let pong = session.rpc(
        "ping",
        json!({"_meta": modern_meta_with_token("wrong-token")}),
    );
    assert_eq!(error_code(&pong), Some(-32001), "bad-token ping: {pong}");
    assert_eq!(
        pong.pointer("/error/data/reason").and_then(Value::as_str),
        Some("bad_token")
    );
}

#[test]
fn tools_call_without_token_still_refused_control() {
    // Control: the cure touches only the ping arm. A tokenless
    // tools/call draws exactly the refusal it drew before.
    let mut session = Session::listed();
    let call = session.rpc(
        "tools/call",
        json!({"name": "anything", "arguments": {}, "_meta": modern_meta()}),
    );
    assert_eq!(error_code(&call), Some(-32001), "control call: {call}");
    assert_eq!(
        call.pointer("/error/data/reason").and_then(Value::as_str),
        Some("missing_token")
    );
}
