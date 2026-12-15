//! Wire-level regression tests for the orphan flaw (2026-12-14):
//! seahawk used to hang forever after stdin EOF and after parent
//! death, because the guard never shut the duplex down and no
//! parent watchdog existed. These tests pin the cure:
//! - Validation: a session that completed `server/discover` and
//!   `tools/list` exits promptly when stdin closes.
//! - Adversarial: a session whose parent dies while stdin is
//!   held open by an unrelated holder process (so EOF never
//!   fires) still exits, via the parent-death watchdog.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const AGENT_TOKEN: &str = "lifecycle-agent-token";
/// Bounded exit expectation for both lifecycle tests: the cure's
/// poll interval (500 ms) plus shutdown deadline (5 s) fit well
/// inside this; the pre-cure binary never exited at all.
const EXIT_BOUND: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Scratch config: same shape as the ping wire suite. The
// downstream URL points at a dead port; nothing here forwards an
// authenticated tools/call, so it is never contacted.
// ---------------------------------------------------------------------------

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seahawk-lifecycle-wire-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir scratch");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe listener");
        let dead_port = listener.local_addr().expect("probe addr").port();
        drop(listener);
        let body = format!(
            "[server]\nagent_token = \"{AGENT_TOKEN}\"\noperator_token = \"lifecycle-operator-token\"\n\
             [downstream]\nurl = \"http://127.0.0.1:{dead_port}/mcp\"\ntimeout_secs = 10\n\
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

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// Waits (bounded by `EXIT_BOUND`) for `child` to exit; returns
/// true if it did. Polls instead of a bare `wait()` so a hanging
/// child fails the test instead of hanging the suite.
fn exits_within_bound(child: &mut Child) -> bool {
    let deadline = Instant::now() + EXIT_BOUND;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => return true,
            None if Instant::now() >= deadline => return false,
            None => std::thread::sleep(POLL_STEP),
        }
    }
}

// ---------------------------------------------------------------------------
// Validation: EOF after a completed handshake ends the process.
// ---------------------------------------------------------------------------

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    next_id: i64,
    _scratch: Scratch,
}

impl Session {
    fn spawn_discovered() -> Self {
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
        let mut session = Session {
            child,
            stdin: Some(stdin),
            lines: rx,
            next_id: 0,
            _scratch: scratch,
        };
        let discovered = session.rpc("server/discover", json!({ "_meta": modern_meta() }));
        assert!(
            discovered.get("result").is_some(),
            "discover failed: {discovered}"
        );
        let listed = session.rpc("tools/list", json!({ "_meta": modern_meta() }));
        let tools = listed
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .expect("tools/list result");
        assert!(!tools.is_empty(), "tools/list returned no tools");
        session
    }

    fn send(&mut self, frame: &Value) {
        let mut line = serde_json::to_string(frame).expect("serialize frame");
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(line.as_bytes()).expect("write frame");
        stdin.flush().expect("flush frame");
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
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
        }
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn stdin_eof_after_discover_exits_within_bound() {
    let mut session = Session::spawn_discovered();
    session.close_stdin();
    assert!(
        exits_within_bound(&mut session.child),
        "seahawk did not exit within {EXIT_BOUND:?} of stdin EOF"
    );
}

#[test]
fn stdin_devnull_from_start_exits_within_bound() {
    let scratch = Scratch::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_seahawk"))
        .arg(scratch.dir.join("seahawk.toml"))
        .env("SEAHAWK_TOOL_PROFILE", "full")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn seahawk");
    let exited = exits_within_bound(&mut child);
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        exited,
        "seahawk with /dev/null stdin did not exit within {EXIT_BOUND:?}"
    );
}

// ---------------------------------------------------------------------------
// Adversarial: parent death with stdin held open (no EOF) must
// still end the process, via the parent-death watchdog. A short-
// lived Python launcher spawns the server, hands the pipe's write
// end to a detached `sleep` holder (so the pipe never EOFs), then
// exits; the server reparents and the watchdog must fire.
// ---------------------------------------------------------------------------

#[test]
fn parent_death_with_stdin_held_open_exits_within_bound() {
    let scratch = Scratch::new();
    let launcher = scratch.dir.join("launcher.py");
    let server_pid_file = scratch.dir.join("server.pid");
    let holder_pid_file = scratch.dir.join("holder.pid");
    let script = format!(
        "import os, subprocess, sys, time\n\
         read_end, write_end = os.pipe()\n\
         holder = subprocess.Popen(['sleep', '120'], pass_fds=(write_end,),\n\
         \x20                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n\
         log = open({log:?}, 'wb')\n\
         server = subprocess.Popen([{bin:?}, {cfg:?}], stdin=read_end,\n\
         \x20                          stdout=log, stderr=log,\n\
         \x20                          env={{**os.environ, 'SEAHAWK_TOOL_PROFILE': 'full'}})\n\
         open({spid:?}, 'w').write(str(server.pid))\n\
         open({hpid:?}, 'w').write(str(holder.pid))\n\
         time.sleep(0.5)\n\
         os._exit(0)\n",
        log = scratch.dir.join("server.log").display().to_string(),
        bin = env!("CARGO_BIN_EXE_seahawk"),
        cfg = scratch.dir.join("seahawk.toml").display().to_string(),
        spid = server_pid_file.display().to_string(),
        hpid = holder_pid_file.display().to_string(),
    );
    std::fs::write(&launcher, script).expect("write launcher");
    let status = Command::new("python3")
        .arg(&launcher)
        .status()
        .expect("run launcher (python3 required for this test)");
    assert!(status.success(), "launcher failed: {status}");
    let server_pid: u32 = std::fs::read_to_string(&server_pid_file)
        .expect("server pid file")
        .trim()
        .parse()
        .expect("server pid");
    let holder_pid: u32 = std::fs::read_to_string(&holder_pid_file)
        .expect("holder pid file")
        .trim()
        .parse()
        .expect("holder pid");

    // The launcher is dead; the server must follow within the
    // bound even though its stdin pipe is still held open.
    let proc_dir = PathBuf::from(format!("/proc/{server_pid}"));
    let deadline = Instant::now() + EXIT_BOUND;
    let mut exited = !proc_dir.exists();
    while !exited && Instant::now() < deadline {
        std::thread::sleep(POLL_STEP);
        exited = !proc_dir.exists();
    }
    // Cleanup regardless of verdict: kill holder, and the server
    // too if the cure regressed (so a failure cannot leak it).
    let _ = Command::new("kill").arg(holder_pid.to_string()).status();
    if !exited {
        let _ = Command::new("kill")
            .args(["-9", &server_pid.to_string()])
            .status();
    }
    assert!(
        exited,
        "seahawk (pid {server_pid}) survived parent death with stdin held open"
    );
}
