//! The stdio downstream kind: Seahawk as a client of stdio MCP
//! servers — the commonest downstream shape in the wild, and
//! until now the one shape Seahawk could not broker (the Epic
//! downstream is Streamable HTTP; the target adapters are local
//! programs but not MCP servers).
//!
//! Shape, per the established broker pattern (`downstream.rs`,
//! `tooling.rs`): each configured downstream lives behind a
//! dedicated worker thread that owns the child process and its
//! blocking stdio outright; handlers reach it over mpsc and
//! never perform blocking IO inside the async server context.
//! One worker per downstream also gives the ordering the
//! sequencer discipline wants: calls to one downstream apply
//! strictly in arrival order.
//!
//! Supervision: a downstream spawns lazily, on first surface or
//! call. A child that dies (or a pipe that breaks) ends the
//! session; the next command respawns it — bounded by the
//! operator's `max_restarts` per downstream. Past the bound the
//! downstream is declared down and every surface/call refuses
//! loudly with the reason; a dead downstream never takes the
//! broker (or a sibling downstream) down with it. Shutdown is
//! clean: stdin closes (EOF), a bounded wait, then kill — the
//! same exit discipline Seahawk itself honours north-side.
//!
//! Era: the session's era is negotiated at spawn by `era.rs`.
//! A downstream that cannot settle on a known era fails its
//! surface build with an era refusal (see `StdioError::Era`),
//! serves zero tools, and is reported in the surface census —
//! never silently downgraded, never retried behind the
//! operator's back within a generation.
//!
//! No shell is ever spawned (the `runner.rs` discipline): argv
//! goes to the program as an array, so a config argument can
//! never become shell syntax.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{Config, StdioConfig};
use crate::era;
use crate::model::{Surface, ToolRecord};

/// The stderr tail kept per downstream child, for refusal
/// messages. A chatty child cannot grow broker memory: the
/// drain thread keeps only the last bytes up to this cap.
const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// How long shutdown waits for a child to exit on stdin EOF
/// before killing it.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum StdioError {
    /// Spawn, pipe, or protocol failure — the downstream is
    /// unavailable; the message says why.
    Unavailable(String),
    /// Era negotiation failed: the downstream would not settle
    /// on an era Seahawk can translate. Loud by design.
    Era(era::EraRefusal),
}

impl std::fmt::Display for StdioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "{message}"),
            Self::Era(refusal) => write!(f, "{refusal}"),
        }
    }
}

impl std::error::Error for StdioError {}

type StdResult<T> = Result<T, StdioError>;

fn unavailable<T>(message: impl Into<String>) -> StdResult<T> {
    Err(StdioError::Unavailable(message.into()))
}

/// One downstream's negotiated snapshot: the classified surface
/// plus the era the session settled on.
#[derive(Clone, Debug)]
pub struct StdioSnapshot {
    pub surface: Surface,
    pub era: String,
}

/// A non-blocking status read for one downstream, for the
/// surface census: what the worker currently believes, without
/// spawning or touching the child.
#[derive(Clone, Debug)]
pub struct StdioStatus {
    pub id: String,
    /// "not-started", "running", "down", or "era-refused".
    pub state: String,
    pub era: Option<String>,
    pub restarts_used: u32,
    /// The standing failure, when the downstream is down or
    /// era-refused.
    pub failure: Option<String>,
}

enum StdioCommand {
    Surface {
        config: Arc<Config>,
        reply: Sender<StdResult<StdioSnapshot>>,
    },
    Refresh {
        config: Arc<Config>,
        reply: Sender<StdResult<StdioSnapshot>>,
    },
    CallTool {
        short_name: String,
        arguments: Value,
        reply: Sender<StdResult<Value>>,
    },
}

/// The worker-shared status mirror: state, era, restart count,
/// and the standing failure, readable without touching the
/// worker (the `Downstream` snapshot pattern).
#[derive(Clone, Debug, Default)]
struct StatusMirror {
    state: String,
    era: Option<String>,
    restarts_used: u32,
    failure: Option<String>,
    snapshot: Option<StdioSnapshot>,
}

impl StatusMirror {
    fn new() -> Self {
        Self {
            state: "not-started".to_string(),
            era: None,
            restarts_used: 0,
            failure: None,
            snapshot: None,
        }
    }
}

/// Handle to one stdio downstream's worker thread. Cheap to
/// share; all methods block until the worker answers.
pub struct StdioDownstream {
    entry: StdioConfig,
    commands: Sender<StdioCommand>,
    mirror: Arc<Mutex<StatusMirror>>,
}

impl StdioDownstream {
    fn spawn(entry: StdioConfig) -> StdResult<Self> {
        let (tx, rx) = channel::<StdioCommand>();
        let mirror = Arc::new(Mutex::new(StatusMirror::new()));
        let worker_mirror = mirror.clone();
        let worker_entry = entry.clone();
        std::thread::Builder::new()
            .name(format!("seahawk-stdio-{}", entry.id))
            .spawn(move || {
                let mut worker = Worker {
                    entry: worker_entry,
                    mirror: worker_mirror,
                    session: None,
                    spawns: 0,
                };
                while let Ok(command) = rx.recv() {
                    match command {
                        StdioCommand::Surface { config, reply } => {
                            let _ = reply.send(worker.surface(&config, false));
                        }
                        StdioCommand::Refresh { config, reply } => {
                            let _ = reply.send(worker.surface(&config, true));
                        }
                        StdioCommand::CallTool {
                            short_name,
                            arguments,
                            reply,
                        } => {
                            let _ = reply.send(worker.call_tool(&short_name, &arguments));
                        }
                    }
                }
                // The handle is gone: Seahawk is exiting. Shut
                // the child down cleanly rather than orphaning
                // it (the orphan cure's discipline, applied to
                // the children Seahawk itself spawns).
                worker.shutdown_child();
            })
            .map_err(|e| StdioError::Unavailable(format!("cannot spawn stdio worker: {e}")))?;
        Ok(Self {
            entry,
            commands: tx,
            mirror,
        })
    }

    pub fn id(&self) -> &str {
        &self.entry.id
    }

    /// The current status mirror. Does not touch the child.
    pub fn status(&self) -> StdioStatus {
        let mirror = self.mirror.lock().unwrap_or_else(|p| p.into_inner());
        StdioStatus {
            id: self.entry.id.clone(),
            state: mirror.state.clone(),
            era: mirror.era.clone(),
            restarts_used: mirror.restarts_used,
            failure: mirror.failure.clone(),
        }
    }

    /// The cached surface snapshot, if one has been built.
    /// Does not touch the child: a census read never spawns.
    pub fn peek(&self) -> Option<StdioSnapshot> {
        self.mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
    }

    /// Whether a surface snapshot exists. Does not touch the
    /// child.
    pub fn has_snapshot(&self) -> bool {
        self.mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .is_some()
    }

    /// The current snapshot, spawning the child and building
    /// the surface first if needed.
    pub fn surface(&self, config: &Arc<Config>) -> StdResult<StdioSnapshot> {
        if let Some(snapshot) = self
            .mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
        {
            return Ok(snapshot);
        }
        let (reply, rx) = channel();
        self.commands
            .send(StdioCommand::Surface {
                config: config.clone(),
                reply,
            })
            .map_err(|_| StdioError::Unavailable("stdio worker is gone".to_string()))?;
        rx.recv()
            .map_err(|_| StdioError::Unavailable("stdio worker stopped answering".to_string()))?
    }

    /// Drops the session and snapshot and rebuilds (a respawn;
    /// counts against the restart budget like any respawn).
    pub fn refresh(&self, config: &Arc<Config>) -> StdResult<StdioSnapshot> {
        let (reply, rx) = channel();
        self.commands
            .send(StdioCommand::Refresh {
                config: config.clone(),
                reply,
            })
            .map_err(|_| StdioError::Unavailable("stdio worker is gone".to_string()))?;
        rx.recv()
            .map_err(|_| StdioError::Unavailable("stdio worker stopped answering".to_string()))?
    }

    /// Dispatches one brokered call to the downstream's tool
    /// `short_name` (its own name, without the `stdio.<id>.`
    /// prefix Seahawk serves it under).
    pub fn call_tool(&self, short_name: &str, arguments: &Value) -> StdResult<Value> {
        let (reply, rx) = channel();
        self.commands
            .send(StdioCommand::CallTool {
                short_name: short_name.to_string(),
                arguments: arguments.clone(),
                reply,
            })
            .map_err(|_| StdioError::Unavailable("stdio worker is gone".to_string()))?;
        rx.recv()
            .map_err(|_| StdioError::Unavailable("stdio worker stopped answering".to_string()))?
    }
}

/// The registry of configured stdio downstreams, in config
/// order. Built once at startup from `[[stdio]]` entries;
/// registrations cannot change under a running server (the
/// GUI-app registration discipline).
pub struct StdioRegistry {
    downstreams: Vec<StdioDownstream>,
    by_id: HashMap<String, usize>,
}

impl StdioRegistry {
    /// Builds the registry from config. Worker threads spawn
    /// here; the child processes do NOT (lazy spawn on first
    /// use), so a dead downstream never blocks broker startup.
    pub fn from_config(config: &Config) -> Self {
        let mut downstreams = Vec::new();
        let mut by_id = HashMap::new();
        for entry in &config.stdio {
            match StdioDownstream::spawn(entry.clone()) {
                Ok(handle) => {
                    by_id.insert(entry.id.clone(), downstreams.len());
                    downstreams.push(handle);
                }
                Err(error) => {
                    eprintln!(
                        "seahawk: stdio downstream {:?} worker unavailable: {error}",
                        entry.id
                    );
                }
            }
        }
        Self { downstreams, by_id }
    }

    pub fn is_empty(&self) -> bool {
        self.downstreams.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &StdioDownstream> {
        self.downstreams.iter()
    }

    pub fn get(&self, id: &str) -> Option<&StdioDownstream> {
        self.by_id.get(id).map(|idx| &self.downstreams[*idx])
    }
}

/// The worker-owned session state. All methods run on the
/// worker thread.
struct Worker {
    entry: StdioConfig,
    mirror: Arc<Mutex<StatusMirror>>,
    session: Option<Session>,
    /// Total child spawns this worker has performed; every
    /// spawn past the first is a restart charged to the budget.
    spawns: u32,
}

impl Worker {
    fn set_mirror(&mut self, update: impl FnOnce(&mut StatusMirror)) {
        let mut mirror = self.mirror.lock().unwrap_or_else(|p| p.into_inner());
        update(&mut mirror);
    }

    /// Records a standing failure and returns it as the call's
    /// error: the downstream is down (or era-refused) until a
    /// refresh or a respawn within budget says otherwise.
    fn fail<T>(&mut self, error: StdioError) -> StdResult<T> {
        let era_refused = matches!(error, StdioError::Era(_));
        let message = error.to_string();
        self.set_mirror(|mirror| {
            mirror.state = if era_refused {
                "era-refused".to_string()
            } else {
                "down".to_string()
            };
            mirror.failure = Some(message);
            mirror.snapshot = None;
        });
        Err(error)
    }

    fn surface(&mut self, config: &Config, refresh: bool) -> StdResult<StdioSnapshot> {
        if refresh {
            self.session = None;
            self.set_mirror(|mirror| mirror.snapshot = None);
        } else if let Some(snapshot) = self
            .mirror
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot
            .clone()
        {
            return Ok(snapshot);
        }
        if let Err(error) = self.ensure_session() {
            return self.fail(error);
        }
        let snapshot = match self.build_surface(config) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.fail(error),
        };
        self.set_mirror(|mirror| {
            mirror.state = "running".to_string();
            mirror.failure = None;
            mirror.snapshot = Some(snapshot.clone());
        });
        Ok(snapshot)
    }

    fn call_tool(&mut self, short_name: &str, arguments: &Value) -> StdResult<Value> {
        // A call needs a live session but not a built surface:
        // the handler has already classified the tool against
        // the snapshot it listed.
        if let Err(error) = self.ensure_session() {
            return self.fail(error);
        }
        let session = self.session.as_mut().expect("session ensured");
        let result = session.rpc(
            "tools/call",
            Some(json!({"name": short_name, "arguments": arguments})),
        );
        match result {
            Ok(frame) => Ok(era::translate_call_result(
                frame.get("result").cloned().unwrap_or(Value::Null),
            )),
            Err(error) => {
                // A broken pipe or a dead child ends the
                // session; the next command respawns within
                // budget. This call reports the failure.
                self.session = None;
                self.fail(error)
            }
        }
    }

    /// Ensures a live, era-negotiated session exists, spawning
    /// the child if needed. Every spawn past the first charges
    /// the restart budget; past the budget the downstream is
    /// declared down until the worker is recreated (broker
    /// restart) — restarts are an operator-visible bound, not
    /// an invisible loop.
    fn ensure_session(&mut self) -> StdResult<()> {
        if let Some(session) = &mut self.session {
            if session.alive() {
                return Ok(());
            }
            self.session = None;
        }
        if self.spawns > 0 && self.spawns > self.entry.max_restarts {
            return Err(StdioError::Unavailable(format!(
                "stdio downstream {:?} is down: restart budget exhausted \
                 ({} restarts used of {} allowed); the downstream stays \
                 down until Seahawk restarts",
                self.entry.id,
                self.spawns - 1,
                self.entry.max_restarts
            )));
        }
        let restarts_used = self.spawns;
        let mut session = Session::spawn(&self.entry)?;
        self.spawns += 1;
        let era = match session.negotiate(&self.entry) {
            Ok(era) => era,
            Err(error) => {
                session.shutdown();
                return Err(error);
            }
        };
        self.session = Some(session);
        self.set_mirror(|mirror| {
            mirror.state = "running".to_string();
            mirror.era = Some(era);
            mirror.restarts_used = restarts_used;
            mirror.failure = None;
        });
        Ok(())
    }

    fn build_surface(&mut self, config: &Config) -> StdResult<StdioSnapshot> {
        let session = self.session.as_mut().expect("session ensured");
        let era = session.era.clone().expect("era negotiated");
        let mut surface = Surface::default();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({});
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let frame = session.rpc("tools/list", Some(params))?;
            let result = frame.get("result").cloned().unwrap_or(Value::Null);
            for raw in era::raw_tools(&result) {
                let served_name = format!("stdio.{}.{}", self.entry.id, raw.name);
                let Some(class) = config.stdio_class_of(&served_name) else {
                    surface.unclassified_names.push(served_name);
                    continue;
                };
                surface.tools.push(ToolRecord {
                    name: served_name,
                    toolset: format!("stdio.{}", self.entry.id),
                    short_name: raw.name,
                    description: raw.description,
                    input_schema: raw.input_schema,
                    class,
                });
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(StdioSnapshot { surface, era })
    }

    fn shutdown_child(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.shutdown();
        }
    }
}

/// One child process generation: the process, its pipes, and
/// the negotiated era. Owned by the worker thread; the stdout
/// reader and stderr drain live on their own threads and feed
/// channels, so every read here is a bounded channel wait.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr_tail: Arc<Mutex<String>>,
    timeout: Duration,
    era: Option<String>,
    next_id: u64,
}

impl Session {
    fn spawn(entry: &StdioConfig) -> StdResult<Self> {
        let mut command = Command::new(&entry.command);
        command
            .args(&entry.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &entry.env {
            command.env(key, value);
        }
        if let Some(cwd) = &entry.cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn().map_err(|e| {
            StdioError::Unavailable(format!(
                "stdio downstream {:?}: cannot spawn {:?}: {e}",
                entry.id, entry.command
            ))
        })?;
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let (line_tx, line_rx) = channel::<String>();
        std::thread::Builder::new()
            .name(format!("seahawk-stdio-{}-out", entry.id))
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    match line {
                        Ok(line) => {
                            if line_tx.send(line).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| StdioError::Unavailable(format!("cannot spawn stdout reader: {e}")))?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let drain_tail = stderr_tail.clone();
        std::thread::Builder::new()
            .name(format!("seahawk-stdio-{}-err", entry.id))
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let mut tail = drain_tail.lock().unwrap_or_else(|p| p.into_inner());
                            tail.push_str(&line);
                            if tail.len() > STDERR_TAIL_BYTES {
                                let excess = tail.len() - STDERR_TAIL_BYTES;
                                tail.drain(..excess);
                            }
                        }
                    }
                }
            })
            .map_err(|e| StdioError::Unavailable(format!("cannot spawn stderr drain: {e}")))?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            lines: line_rx,
            stderr_tail,
            timeout: Duration::from_secs(entry.timeout_secs),
            era: None,
            next_id: 1,
        })
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Runs the era negotiation walk: offers each version from
    /// `era::offer_sequence` in order until one settles,
    /// adopting the version the downstream returns (which must
    /// be a known era — `era::adopt` refuses anything else).
    /// A downstream that errors on every offer, or settles on
    /// an unknown era, is an era refusal. The modern offer has
    /// a second settle path: a modern-only downstream refuses
    /// the `initialize` handshake itself with the signature
    /// refusal (`era::is_modern_shape_refusal`), and settles
    /// when a request arrives carrying the era `_meta` — the
    /// modern era has no handshake, so the probe IS the
    /// session establishment.
    fn negotiate(&mut self, entry: &StdioConfig) -> StdResult<String> {
        let offers = era::offer_sequence(entry.era_pin.as_deref());
        if offers.is_empty() {
            return Err(StdioError::Era(era::EraRefusal(format!(
                "stdio downstream {:?}: era pin {:?} is not an era Seahawk \
                 can translate (known: {})",
                entry.id,
                entry.era_pin,
                era::KNOWN_ERAS.join(", ")
            ))));
        }
        let mut refusals: Vec<String> = Vec::new();
        for offer in offers {
            let params = era::initialize_params(offer, env!("CARGO_PKG_VERSION"));
            match self.request("initialize", Some(params)) {
                Ok(frame) => {
                    if let Some(error) = frame.get("error") {
                        // The modern era's signature refusal:
                        // the downstream supports exactly the
                        // offered version but not via
                        // `initialize`. Settle the modern way —
                        // a tools/list carrying the era `_meta`.
                        if era::is_modern_shape_refusal(error, offer) {
                            match self.try_modern_settle() {
                                Ok(adopted) => return Ok(adopted),
                                Err(StdioError::Unavailable(message)) => {
                                    return Err(StdioError::Unavailable(message));
                                }
                                Err(other) => return Err(other),
                            }
                        }
                        // Any other error frame is an offer
                        // refusal: walk to the next known era.
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("downstream error");
                        refusals.push(format!("{offer}: downstream error: {message}"));
                        continue;
                    }
                    let returned = frame
                        .get("result")
                        .and_then(|r| r.get("protocolVersion"))
                        .and_then(Value::as_str);
                    let adopted = era::adopt(offer, returned).map_err(StdioError::Era)?;
                    // notifications/initialized completes the
                    // handshake in every known era.
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
                    self.send_line(&note)?;
                    self.era = Some(adopted.clone());
                    return Ok(adopted);
                }
                Err(StdioError::Unavailable(message)) => {
                    // A transport failure (dead pipe, timeout)
                    // does not walk: retrying a corpse under
                    // another version string is noise, and the
                    // respawn budget is the bound for that
                    // failure class.
                    return Err(StdioError::Unavailable(message));
                }
                Err(other) => return Err(other),
            }
        }
        Err(StdioError::Era(era::EraRefusal(format!(
            "stdio downstream {:?} refused every era Seahawk offered \
             ({}); refusals: {}",
            entry.id,
            era::KNOWN_ERAS.join(", "),
            refusals.join("; ")
        ))))
    }

    /// The modern-era settle probe: a `tools/list` whose
    /// params carry the era `_meta`. A modern-only downstream
    /// answers it with its surface, and the session is the
    /// modern era from that answer on — every later request
    /// carries the same `_meta` (see `request`). An error
    /// frame is an era refusal naming the probe; a transport
    /// failure is an `Unavailable`, as in the offer walk.
    fn try_modern_settle(&mut self) -> StdResult<String> {
        let params = json!({"_meta": era::era_meta(env!("CARGO_PKG_VERSION"))});
        match self.request("tools/list", Some(params)) {
            Ok(frame) => {
                if let Some(error) = frame.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("downstream error");
                    return Err(StdioError::Era(era::EraRefusal(format!(
                        "modern-era settle probe (tools/list with era _meta) \
                         refused: downstream error: {message}"
                    ))));
                }
                if frame.get("result").is_none() {
                    return Err(StdioError::Era(era::EraRefusal(
                        "modern-era settle probe answered with neither result                          nor error; there is no session to adopt"
                            .to_string(),
                    )));
                }
                self.era = Some(era::MODERN_ERA.to_string());
                Ok(era::MODERN_ERA.to_string())
            }
            Err(other) => Err(other),
        }
    }

    /// One JSON-RPC request/response round trip. Returns the
    /// full response frame; an error frame is an `Unavailable`
    /// carrying "downstream error" (the negotiate walk keys on
    /// it), every other failure is an `Unavailable` of its own
    /// shape.
    fn rpc(&mut self, method: &str, params: Option<Value>) -> StdResult<Value> {
        let frame = self.request(method, params)?;
        if let Some(error) = frame.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("downstream error");
            return unavailable(format!("downstream error: {message}"));
        }
        Ok(frame)
    }

    fn request(&mut self, method: &str, params: Option<Value>) -> StdResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut body = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            body["params"] = params;
        }
        // A modern-era session carries its era on every frame:
        // the `_meta` that settled the session rides each
        // request, or the downstream refuses it. Classic-era
        // sessions never gain the meta — their frames stay
        // exactly what their era's shape has always been.
        if self.era.as_deref() == Some(era::MODERN_ERA) {
            if !body["params"].is_object() {
                body["params"] = json!({});
            }
            let params = body["params"].as_object_mut().expect("params object");
            if !params.contains_key("_meta") {
                params.insert(
                    "_meta".to_string(),
                    era::era_meta(env!("CARGO_PKG_VERSION")),
                );
            }
        }
        self.send_line(&body)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return unavailable(format!(
                    "stdio downstream timed out after {}s waiting for {method} \
                     (id {id}); stderr tail: {}",
                    self.timeout.as_secs(),
                    self.stderr_tail()
                ));
            };
            match self.lines.recv_timeout(remaining) {
                Ok(line) => {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else {
                        // Not JSON: a downstream writing logs to
                        // stdout corrupts its own protocol
                        // stream. Skip the line; the response we
                        // await either arrives or the timeout
                        // names the failure.
                        continue;
                    };
                    if value.get("id").and_then(Value::as_u64) == Some(id) {
                        return Ok(value);
                    }
                    // A notification or a stale frame: not ours.
                    // Notifications (e.g. tools/list_changed)
                    // are not acted on mid-request; the surface
                    // refresh path is the operator's remedy,
                    // exactly as with the Epic downstream.
                    continue;
                }
                Err(_) => {
                    return unavailable(format!(
                        "stdio downstream stopped answering {method} (id {id}); \
                         stderr tail: {}",
                        self.stderr_tail()
                    ));
                }
            }
        }
    }

    fn send_line(&mut self, body: &Value) -> StdResult<()> {
        let mut line = body.to_string();
        line.push('\n');
        let stdin = self
            .stdin
            .as_mut()
            .expect("stdin open for the life of the session");
        stdin.write_all(line.as_bytes()).map_err(|e| {
            StdioError::Unavailable(format!("stdio downstream stdin write failed: {e}"))
        })?;
        stdin.flush().map_err(|e| {
            StdioError::Unavailable(format!("stdio downstream stdin flush failed: {e}"))
        })
    }

    fn stderr_tail(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap_or_else(|p| p.into_inner());
        let tail = tail.trim();
        if tail.is_empty() {
            "(empty)".to_string()
        } else {
            tail.chars().take(300).collect()
        }
    }

    /// Clean shutdown: close stdin (EOF), wait bounded, then
    /// kill. Mirrors the exit discipline Seahawk honours
    /// north-side (fc9c266: exit on stdin EOF, never orphan).
    fn shutdown(&mut self) {
        // Taking stdin closes the pipe: EOF is the child's
        // signal to exit.
        drop(self.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    /// The smallest stdio MCP server that proves the seam: one
    /// era per process (env-pinned), an initialize that refuses
    /// every other era, two ordinary tools, and a `crash` tool
    /// that dies mid-call for the supervision tests. The same
    /// source ships as tests/fixtures/stdio_fixture.py for the
    /// wire tests.
    const FIXTURE_PY: &str = r##"import json
import os
import sys

ERA = os.environ.get("FIXTURE_ERA", "2026-07-28")
MODERN_ONLY = os.environ.get("FIXTURE_MODE") == "modern"

TOOLS = [
    {
        "name": "echo",
        "description": "Echoes the text argument back.",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "note",
        "description": "Records a note (write-class in the test config).",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "crash",
        "description": "Dies without answering (supervision fixture).",
        "inputSchema": {"type": "object"},
    },
]


def modern_meta_ok(frame):
    meta = (frame.get("params") or {}).get("_meta") or {}
    return meta.get("io.modelcontextprotocol/protocolVersion") == "2026-07-28"


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    if os.environ.get("FIXTURE_MODE") == "die":
        sys.exit(3)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            frame = json.loads(line)
        except ValueError:
            continue
        method = frame.get("method")
        fid = frame.get("id")
        if method == "initialize":
            offered = (frame.get("params") or {}).get("protocolVersion")
            if MODERN_ONLY:
                # The modern era's signature refusal: the offered
                # version is the sole supported one, yet the
                # handshake itself is refused (the rmcp shape).
                if fid is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {
                            "code": -32022,
                            "message": "Unsupported protocol version",
                            "data": {
                                "requested": offered,
                                "supported": ["2026-07-28"],
                            },
                        },
                    })
                continue
            if offered != ERA:
                if fid is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {
                            "code": -32002,
                            "message": f"unsupported protocol version {offered}",
                        },
                    })
                continue
            if fid is not None:
                send({
                    "jsonrpc": "2.0",
                    "id": fid,
                    "result": {
                        "protocolVersion": ERA,
                        "capabilities": {},
                        "serverInfo": {"name": "stdio-fixture", "version": "1.0.0"},
                    },
                })
        elif method == "tools/list":
            if MODERN_ONLY and not modern_meta_ok(frame):
                if fid is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {
                            "code": -32022,
                            "message": "Unsupported protocol version",
                        },
                    })
                continue
            if fid is not None:
                send({"jsonrpc": "2.0", "id": fid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            if MODERN_ONLY and not modern_meta_ok(frame):
                if fid is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {
                            "code": -32022,
                            "message": "Unsupported protocol version",
                        },
                    })
                continue
            params = frame.get("params") or {}
            name = params.get("name")
            args = params.get("arguments") or {}
            if name == "crash":
                os._exit(4)
            if fid is not None:
                if name == "echo":
                    text = args.get("text", "")
                elif name == "note":
                    text = "noted:" + args.get("text", "")
                else:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {"code": -32601, "message": f"unknown tool {name}"},
                    })
                    continue
                send({
                    "jsonrpc": "2.0",
                    "id": fid,
                    "result": {
                        "content": [{"type": "text", "text": text}],
                        "isError": False,
                    },
                })
        elif method == "ping":
            if fid is not None:
                send({"jsonrpc": "2.0", "id": fid, "result": {}})
        # Notifications (no id) are ignored.


if __name__ == "__main__":
    main()
"##;

    fn fixture_path() -> &'static std::path::PathBuf {
        static PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
        PATH.get_or_init(|| {
            let path = std::env::temp_dir().join("seahawk-stdio-fixture.py");
            std::fs::write(&path, FIXTURE_PY).expect("write fixture");
            path
        })
    }

    fn fx_config(era: &str, pin: Option<&str>, max_restarts: u32) -> Arc<Config> {
        fx_config_env(era, pin, max_restarts, "")
    }

    fn fx_config_env(
        era: &str,
        pin: Option<&str>,
        max_restarts: u32,
        extra_env: &str,
    ) -> Arc<Config> {
        let pin_line = match pin {
            Some(pin) => format!("era = \"{pin}\"\n"),
            None => String::new(),
        };
        let text = format!(
            "[server]\nagent_token = \"agent-secret\"\n\
             [[stdio]]\n\
             id = \"fx\"\n\
             command = \"python3\"\n\
             args = [\"{}\"]\n\
             env = {{ FIXTURE_ERA = \"{era}\"{extra_env} }}\n\
             timeout_secs = 10\n\
             max_restarts = {max_restarts}\n\
             {pin_line}\
             [policy]\n\
             class_overrides = {{ \"stdio.fx.echo\" = \"read\", \"stdio.fx.note\" = \"write\" }}\n",
            fixture_path().display(),
            extra_env = extra_env
        );
        Arc::new(Config::parse(&text).expect("fixture config parses"))
    }

    fn fx_registry(config: &Arc<Config>) -> StdioRegistry {
        StdioRegistry::from_config(config)
    }

    #[test]
    fn modern_surface_classifies_by_operator_override_only() {
        let config = fx_config("2026-07-28", None, 3);
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        let snapshot = handle.surface(&config).expect("surface builds");
        assert_eq!(snapshot.era, "2026-07-28");
        let names: Vec<&str> = snapshot
            .surface
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(names, vec!["stdio.fx.echo", "stdio.fx.note"]);
        // `crash` has no override: withheld and named, never served.
        assert_eq!(
            snapshot.surface.unclassified_names,
            vec!["stdio.fx.crash".to_string()]
        );
        let result = handle
            .call_tool("echo", &json!({"text": "hello"}))
            .expect("echo call");
        assert_eq!(result["content"][0]["text"], "hello");
    }

    #[test]
    fn modern_only_downstream_settles_without_initialize() {
        // The fleet's real modern shape (blender-gate via rmcp):
        // `initialize` is refused with the signature refusal
        // even at the supported version; requests settle and
        // serve only when they carry the era `_meta`. Seahawk
        // must settle the session the modern way and keep the
        // meta on every later frame — the echo call below
        // proves the call path, not just the surface build.
        let config = fx_config_env("2026-07-28", None, 3, ", FIXTURE_MODE = \"modern\"");
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        let snapshot = handle.surface(&config).expect("surface builds");
        assert_eq!(snapshot.era, "2026-07-28");
        let names: Vec<&str> = snapshot
            .surface
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(names, vec!["stdio.fx.echo", "stdio.fx.note"]);
        let result = handle
            .call_tool("echo", &json!({"text": "hello"}))
            .expect("echo call");
        assert_eq!(result["content"][0]["text"], "hello");
    }

    #[test]
    fn legacy_era_is_negotiated_and_translated() {
        let config = fx_config("2025-03-26", None, 3);
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        let snapshot = handle.surface(&config).expect("surface builds");
        assert_eq!(snapshot.era, "2025-03-26");
        let result = handle
            .call_tool("note", &json!({"text": "memo"}))
            .expect("note call");
        assert_eq!(result["content"][0]["text"], "noted:memo");
    }

    #[test]
    fn unknown_era_is_refused_loudly() {
        let config = fx_config("2099-01-01", None, 3);
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        let error = handle.surface(&config).expect_err("unknown era refuses");
        assert!(matches!(error, StdioError::Era(_)), "{error}");
        assert!(error.to_string().contains("refused every era"), "{error}");
        let status = handle.status();
        assert_eq!(status.state, "era-refused");
        assert!(status.failure.is_some());
    }

    #[test]
    fn era_pin_refuses_a_mismatched_downstream() {
        // Pin 2025-03-26 against a modern-only fixture: the pin
        // is the only offer, the fixture refuses it, and the
        // downstream is era-refused rather than renegotiated.
        let config = fx_config("2026-07-28", Some("2025-03-26"), 3);
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        let error = handle.surface(&config).expect_err("pin mismatch refuses");
        assert!(matches!(error, StdioError::Era(_)), "{error}");
        assert_eq!(handle.status().state, "era-refused");
    }

    #[test]
    fn crash_respawns_within_budget_then_the_budget_refuses() {
        let config = fx_config("2026-07-28", None, 1);
        let registry = fx_registry(&config);
        let handle = registry.get("fx").expect("fx registered");
        handle.surface(&config).expect("surface builds");
        // Crash kills the child mid-call: the call fails.
        let crashed = handle.call_tool("crash", &json!({}));
        assert!(crashed.is_err(), "{crashed:?}");
        // The next call respawns (restart 1 of 1) and works.
        let result = handle
            .call_tool("echo", &json!({"text": "back"}))
            .expect("respawned echo");
        assert_eq!(result["content"][0]["text"], "back");
        assert_eq!(handle.status().restarts_used, 1);
        // Crash again; the budget is now exhausted and the next
        // call refuses with the budget named.
        let crashed = handle.call_tool("crash", &json!({}));
        assert!(crashed.is_err());
        let error = handle
            .call_tool("echo", &json!({"text": "nope"}))
            .expect_err("budget exhausted");
        assert!(
            error.to_string().contains("restart budget exhausted"),
            "{error}"
        );
        assert_eq!(handle.status().state, "down");
    }
}
