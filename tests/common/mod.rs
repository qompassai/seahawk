//! Shared test client: spawn `blender-gate serve`, speak raw modern
//! frames over stdio, correlate responses by id.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

pub const META: &str = r#""_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientInfo": {"name": "gate-test", "version": "0"}, "io.modelcontextprotocol/clientCapabilities": {}}"#;

pub fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("blender-gate-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

pub struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    /// Spawn with an explicit (absent) policy and a throwaway audit log,
    /// so tests never read the Owner's real policy or write the real log.
    pub fn spawn(endpoint: &Path) -> Mcp {
        let dir = endpoint.parent().expect("endpoint dir");
        Mcp::spawn_with(
            endpoint,
            &dir.join("no-policy.json"),
            &dir.join("audit.jsonl"),
        )
    }

    pub fn spawn_with(endpoint: &Path, policy: &Path, audit: &Path) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_blender-gate"))
            .arg("serve")
            .arg("--endpoint")
            .arg(endpoint)
            .arg("--policy")
            .arg(policy)
            .arg("--audit")
            .arg(audit)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn blender-gate");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    pub fn send_raw(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).expect("write");
        self.stdin.write_all(b"\n").expect("newline");
        self.stdin.flush().expect("flush");
    }

    pub fn read_frame(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read");
        assert!(n > 0, "server closed stdout");
        serde_json::from_str(&line).expect("frame is JSON")
    }

    pub fn request(&mut self, method: &str, params: &str) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let inner = if params.is_empty() {
            META.to_string()
        } else {
            format!("{params}, {META}")
        };
        self.send_raw(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{{inner}}}}}"#
        ));
        let frame = self.read_frame();
        assert_eq!(frame["id"], json!(id), "{frame}");
        frame
    }

    /// tools/call; returns (is_error, structured-or-text, full result).
    pub fn call(&mut self, tool: &str, args: Value) -> (bool, Value, Value) {
        let frame = self.request(
            "tools/call",
            &format!(r#""name":"{tool}","arguments":{args}"#),
        );
        let result = frame["result"].clone();
        assert!(!result.is_null(), "rpc error: {frame}");
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let body = if is_error {
            result["content"][0]["text"].clone()
        } else {
            result["structuredContent"].clone()
        };
        (is_error, body, result)
    }

    pub fn tool_names(&mut self) -> Vec<String> {
        let frame = self.request("tools/list", "");
        frame["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    pub fn shutdown(mut self) {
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

pub fn write_private(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).expect("write");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
}

pub fn audit_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).expect("audit line is JSON"))
        .collect()
}
