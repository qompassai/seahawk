//! Wire-level tests for the XDG config-path resolution
//! (2026-12-15): with no positional config argument and no
//! `$SEAHAWK_CONFIG`, the binary loads
//! `$XDG_CONFIG_HOME/seahawk/seahawk.toml`, falling back to
//! `~/.config/seahawk/seahawk.toml` when `XDG_CONFIG_HOME` is
//! unset. The former working-directory step (`./seahawk.toml`)
//! is removed and must NOT load.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const AGENT_TOKEN: &str = "xdg-test-token";
const EXIT_BOUND: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seahawk-config-resolution-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        Scratch { dir }
    }

    /// Writes a valid config at `path` (creating parents) and
    /// returns the path.
    fn write_config(&self, path: &Path) -> PathBuf {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe listener");
        let dead_port = listener.local_addr().expect("probe addr").port();
        drop(listener);
        let body = format!(
            "[server]\nagent_token = \"{AGENT_TOKEN}\"\n\
             [downstream]\nurl = \"http://127.0.0.1:{dead_port}/mcp\"\ntimeout_secs = 10\n\
             [oplog]\npath = \"{}\"\n",
            self.dir.join("oplog.jsonl").display()
        );
        std::fs::create_dir_all(path.parent().expect("config parent")).expect("mkdir config");
        std::fs::write(path, body).expect("write config");
        path.to_path_buf()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// Spawns the binary with NO positional config argument, in
/// `cwd`, with a fully controlled config-resolution environment
/// (`SEAHAWK_CONFIG` removed unless `seahawk_config` is Some).
fn spawn_no_arg(
    cwd: &Path,
    xdg_config_home: Option<&Path>,
    home: &Path,
    seahawk_config: Option<&Path>,
) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_seahawk"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env_remove("SEAHAWK_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match xdg_config_home {
        Some(dir) => {
            cmd.env("XDG_CONFIG_HOME", dir);
        }
        None => {
            cmd.env_remove("XDG_CONFIG_HOME");
        }
    }
    if let Some(path) = seahawk_config {
        cmd.env("SEAHAWK_CONFIG", path);
    }
    cmd.spawn().expect("spawn seahawk")
}

/// Drives one `server/discover` + `tools/list` round trip on an
/// already-spawned child and asserts both succeed.
fn assert_discovers(child: &mut Child) {
    let mut stdin: ChildStdin = child.stdin.take().expect("stdin");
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
    for (id, method) in [(1, "server/discover"), (2, "tools/list")] {
        let frame = json!({
            "jsonrpc": "2.0", "id": id, "method": method,
            "params": { "_meta": modern_meta() }
        });
        let mut line = serde_json::to_string(&frame).expect("serialize frame");
        line.push('\n');
        stdin.write_all(line.as_bytes()).expect("write frame");
        stdin.flush().expect("flush frame");
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timeout waiting for {method}");
            let raw = rx
                .recv_timeout(remaining)
                .expect("channel closed waiting for response");
            let parsed: Value = serde_json::from_str(&raw)
                .unwrap_or_else(|_| panic!("non-JSON frame from seahawk: {raw}"));
            if parsed.get("id").and_then(Value::as_i64) == Some(id) {
                assert!(parsed.get("result").is_some(), "{method} failed: {parsed}");
                break;
            }
        }
    }
    drop(stdin);
    let deadline = Instant::now() + EXIT_BOUND;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("seahawk did not exit within {EXIT_BOUND:?} of stdin EOF");
            }
            None => std::thread::sleep(POLL_STEP),
        }
    }
}

#[test]
fn xdg_config_home_fallback_loads_without_arg_or_env_config() {
    let scratch = Scratch::new();
    let xdg = scratch.dir.join("xdg");
    scratch.write_config(&xdg.join("seahawk").join("seahawk.toml"));
    let neutral = scratch.dir.join("neutral");
    std::fs::create_dir_all(&neutral).expect("mkdir neutral cwd");
    let empty_home = scratch.dir.join("home");
    std::fs::create_dir_all(&empty_home).expect("mkdir home");
    let mut child = spawn_no_arg(&neutral, Some(&xdg), &empty_home, None);
    assert_discovers(&mut child);
}

#[test]
fn dot_config_fallback_loads_when_xdg_config_home_unset() {
    let scratch = Scratch::new();
    let home = scratch.dir.join("home");
    scratch.write_config(&home.join(".config").join("seahawk").join("seahawk.toml"));
    let neutral = scratch.dir.join("neutral");
    std::fs::create_dir_all(&neutral).expect("mkdir neutral cwd");
    let mut child = spawn_no_arg(&neutral, None, &home, None);
    assert_discovers(&mut child);
}

#[test]
fn cwd_seahawk_toml_is_not_loaded() {
    let scratch = Scratch::new();
    // A perfectly valid config sitting in the working directory:
    // the removed CWD step must not pick it up.
    scratch.write_config(&scratch.dir.join("seahawk.toml"));
    let xdg = scratch.dir.join("xdg-empty");
    std::fs::create_dir_all(&xdg).expect("mkdir empty xdg");
    let empty_home = scratch.dir.join("home");
    std::fs::create_dir_all(&empty_home).expect("mkdir home");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_seahawk"));
    cmd.current_dir(&scratch.dir)
        .env("HOME", &empty_home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("SEAHAWK_CONFIG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn seahawk");
    let deadline = Instant::now() + EXIT_BOUND;
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("seahawk with only a CWD config did not exit within {EXIT_BOUND:?}");
            }
            None => std::thread::sleep(POLL_STEP),
        }
    };
    assert!(
        !status.success(),
        "CWD seahawk.toml must not load: {status}"
    );
    let mut stderr = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        stderr.contains("seahawk/seahawk.toml"),
        "error must name the XDG path, got: {stderr}"
    );
}
