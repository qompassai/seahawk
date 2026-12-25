//! The rmcp agent-facing surface (protocol 2026-07-28 era only).
//!
//! Tools = three broker-native tools (`seahawk_status`,
//! `seahawk_surface`, `seahawk_oplog`) plus the brokered Unreal
//! tools from the downstream surface snapshot: classified read and
//! write tools, and execute-class tools listed with destructive
//! annotations but refused by default (policy::decide). Domain
//! refusals are typed `is_error` results with a structured
//! `{"error": {"code", "message"}}` body, fleet mold; argument shape
//! failures answer -32602. Synchronous downstream work runs on
//! `spawn_blocking`.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ExtensionCapabilities,
    Implementation, InitializeResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    ResourceContents, ServerCapabilities, Tool, ToolAnnotations,
};
use rmcp::{ErrorData as McpError, RoleServer};
use serde_json::{Map, Value, json};

use crate::acquisition::{self, Mode, Transport, WorkRecord};
use crate::app;
use crate::blender::BlenderClient;
use crate::config::{BlenderRoot, Config, ToolingId, VisionRoute};
use crate::downstream::Downstream;
use crate::floor::GuiFloorAdapter;
use crate::godot::GodotAdapter;
use crate::gui::WindowInfo;
use crate::gui::{ActuateOutcome, Capture, Frame, Gui, GuiError, ObserveOutcome, SequenceOutcome};
use crate::model::{GuiApp, Surface, ToolClass, ToolRecord};
use crate::oplog::{LogExtra, OpLog};
use crate::policy::{self, Decision, ToolKnowledge, codes, token_matches};
use crate::target::{
    BlenderAdapter, TargetAdapter, TargetError, TargetRegistry, TargetResult, UnrealAdapter,
};
use crate::tooling::{self, CheckKind, Route, ToolingPool};
use crate::unity::UnityAdapter;
use crate::vision::{
    self, CheckOutcome, Expectation, FrameStore, GroundHit, Grounder, OllamaGrounder, RawGrounding,
    StoredFrame,
};

pub const META_OPERATOR_TOKEN: &str = "seahawk/operator_token";

const NATIVE_STATUS: &str = "seahawk_status";
const NATIVE_SURFACE: &str = "seahawk_surface";
const NATIVE_OPLOG: &str = "seahawk_oplog";
/// Acquisition lane verb (D-246/D-248): one tool, action-selected,
/// so the lane fits the D-247 native token cap.
const ACQUIRE_TOOL: &str = "seahawk_acquire";

/// Target-adapter declarations (generalization, 2026-11-24):
/// every adapter's identity, depth, and capability declaration,
/// with last-known attach states. Broker core like the other
/// `seahawk_*` natives (see `profile::CORE_TOOLS`).
const TARGET_LIST: &str = "target.list";

/// S5 broker-level vision tools (the `gui.` namespace, but not
/// per-app: the app is an argument, validated against the same
/// policy registrations).
const VISION_OBSERVE: &str = "gui.observe";
const VISION_GROUND: &str = "gui.ground";
const VISION_ACT_VERIFIED: &str = "gui.act_verified";

/// D-230 wiring: the one new broker tool. Read-class; the
/// tooling client behind it is in the `tooling` module.
const CODE_FEEDBACK: &str = "code.feedback";

/// One row of the `blender_tools` constructor table: (name,
/// description, input schema).
type BlenderToolSpec = (&'static str, &'static str, Arc<Map<String, Value>>);

/// One `code.feedback` episode (SPEC §3.2): calls sharing a
/// (workspace, file-set) key inside the configured window.
/// The bound exists so a fix-and-recheck loop cannot grind
/// through the broker; the 4th call is refused with the last
/// result's counts and the episode closes.
struct FeedbackEpisode {
    window_start: Instant,
    count: usize,
    last_dirty: bool,
    last_counts: String,
}

/// Mutable wiring state: feedback episodes + the periscope
/// catalog snapshot (SPEC §3.2 / §1.4 — the snapshot is taken
/// once per broker run, refreshed only at restart, and its
/// provenance id rides in feedback results and the op log).
#[derive(Default)]
struct FeedbackState {
    episodes: std::collections::HashMap<String, FeedbackEpisode>,
    catalog: Option<(String, Value)>,
}

/// S5 vision state: the bounded frame store frames are referenced
/// by, and the configured local grounder (None unless policy
/// selects the ollama route).
struct VisionState {
    frames: Mutex<FrameStore>,
    grounder: Option<Arc<GrounderClient>>,
}

impl VisionState {
    fn lock_frames(&self) -> std::sync::MutexGuard<'_, FrameStore> {
        self.frames.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn has_local_grounder(&self) -> bool {
        self.grounder.is_some()
    }

    fn grounder_ready(&self) -> bool {
        self.grounder
            .as_ref()
            .is_some_and(|client| client.ready.load(std::sync::atomic::Ordering::Relaxed))
    }
}

/// One request to the grounder worker thread.
enum GrounderCommand {
    Ground {
        frame: Frame,
        target: String,
        reply: std::sync::mpsc::Sender<Result<RawGrounding, GuiError>>,
    },
    Present {
        frame: Frame,
        text: String,
        reply: std::sync::mpsc::Sender<Result<bool, GuiError>>,
    },
}

/// The handle handlers use to reach the local grounder. The
/// blocking HTTP client lives on a dedicated worker thread —
/// the downstream client's pattern (downstream.rs): a
/// reqwest::blocking client must never be built, used, or
/// dropped inside the tokio runtime (its internal runtime
/// panics on drop in an async context), so the broker sends
/// grounding requests over a channel and the worker answers.
/// Calls block the calling (blocking-pool) thread until the
/// worker replies; the HTTP timeout bounds the wait.
struct GrounderClient {
    commands: std::sync::mpsc::Sender<GrounderCommand>,
    ready: Arc<std::sync::atomic::AtomicBool>,
}

impl GrounderClient {
    fn call<T>(
        &self,
        command: impl FnOnce(std::sync::mpsc::Sender<Result<T, GuiError>>) -> GrounderCommand,
    ) -> Result<T, GuiError> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.commands.send(command(reply_tx)).map_err(|_| {
            GuiError::new(
                codes::GUI_GROUNDER_UNAVAILABLE,
                "the local vision grounder worker is not running (its client \
                 failed to build or the worker exited)",
            )
        })?;
        reply_rx.recv().map_err(|_| {
            GuiError::new(
                codes::GUI_GROUNDER_UNAVAILABLE,
                "the local vision grounder worker exited without answering",
            )
        })?
    }
}

impl Grounder for GrounderClient {
    fn route_name(&self) -> &'static str {
        "ollama"
    }

    fn ground(&self, frame: &Frame, target: &str) -> Result<RawGrounding, GuiError> {
        let frame = frame.clone();
        let target = target.to_string();
        self.call(|reply| GrounderCommand::Ground {
            frame,
            target,
            reply,
        })
    }

    fn text_present(&self, frame: &Frame, text: &str) -> Result<bool, GuiError> {
        let frame = frame.clone();
        let text = text.to_string();
        self.call(|reply| GrounderCommand::Present { frame, text, reply })
    }
}

/// Spawns the grounder worker thread for the ollama route. The
/// thread owns the OllamaGrounder for its whole life; a client
/// build failure is reported on stderr, leaves `ready` false,
/// and makes every call answer grounder-unavailable.
fn spawn_grounder_worker(url: &str, model: &str, timeout_secs: u64) -> GrounderClient {
    let (tx, rx) = std::sync::mpsc::channel::<GrounderCommand>();
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_ready = ready.clone();
    let (url, model) = (url.to_string(), model.to_string());
    let spawned = std::thread::Builder::new()
        .name("seahawk-grounder".to_string())
        .spawn(move || {
            let grounder = match OllamaGrounder::new(&url, &model, timeout_secs) {
                Ok(grounder) => grounder,
                Err(error) => {
                    eprintln!("seahawk: local vision grounder unavailable: {error}");
                    return;
                }
            };
            worker_ready.store(true, std::sync::atomic::Ordering::Relaxed);
            while let Ok(command) = rx.recv() {
                match command {
                    GrounderCommand::Ground {
                        frame,
                        target,
                        reply,
                    } => {
                        let _ = reply.send(grounder.ground(&frame, &target));
                    }
                    GrounderCommand::Present { frame, text, reply } => {
                        let _ = reply.send(grounder.text_present(&frame, &text));
                    }
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("seahawk: cannot spawn the grounder worker thread: {error}");
    }
    GrounderClient {
        commands: tx,
        ready,
    }
}

#[derive(Clone)]
pub struct SeahawkServer {
    config: Arc<Config>,
    downstream: Arc<Downstream>,
    oplog: Arc<OpLog>,
    gui: Arc<Gui>,
    /// Stale-frame cure: the per-app capture freshness ledger.
    /// Every served capture registers here; freshness-demanding
    /// observes consult it for their baseline.
    freshness: Arc<crate::freshness::CaptureLedger>,
    vision: Arc<VisionState>,
    /// Lowercased GUI tool name → (registered app, is_actuate).
    /// Built once from policy at startup; registrations cannot
    /// change under a running server.
    gui_targets: Arc<std::collections::HashMap<String, (GuiApp, GuiToolKind)>>,
    /// The Blender stroke provider's downstream client, when a
    /// `[blender]` section is configured (DESIGN §1).
    blender: Option<Arc<BlenderClient>>,
    /// The declared target adapters (generalization,
    /// 2026-11-24): Unreal and Blender refit onto the core,
    /// plus Unity, Godot, and the generic-GUI floor when
    /// configured. `target.list` reports this registry.
    targets: Arc<TargetRegistry>,
    /// The Unity adapter, when a `[unity]` section is
    /// configured.
    unity: Option<Arc<UnityAdapter>>,
    /// The Godot adapter, when a `[godot]` section is
    /// configured.
    godot: Option<Arc<GodotAdapter>>,
    /// The generic-GUI floor adapter, when a `[floor]` section
    /// is configured.
    floor: Option<Arc<GuiFloorAdapter>>,
    /// D-230 wiring: the tooling clients (worker-thread owned).
    tooling: Arc<ToolingPool>,
    /// D-230 wiring: feedback episodes + catalog snapshot.
    feedback_state: Arc<Mutex<FeedbackState>>,
    /// Stdio downstreams (`[[stdio]]`): worker-thread-owned
    /// child MCP servers, brokered under the `stdio` pack.
    stdio: Arc<crate::stddown::StdioRegistry>,
}

impl SeahawkServer {
    pub fn new(config: Arc<Config>, downstream: Arc<Downstream>, oplog: Arc<OpLog>) -> Self {
        let mut gui_targets = std::collections::HashMap::new();
        for app in &config.gui_apps {
            gui_targets.insert(app.observe_tool(), (app.clone(), GuiToolKind::Observe));
            gui_targets.insert(app.actuate_tool(), (app.clone(), GuiToolKind::Actuate));
            gui_targets.insert(app.sequence_tool(), (app.clone(), GuiToolKind::Sequence));
        }
        let grounder = match config.vision.route {
            VisionRoute::Ollama => Some(Arc::new(spawn_grounder_worker(
                &config.vision.ollama_url,
                &config.vision.ollama_model,
                config.vision.timeout_secs,
            ))),
            VisionRoute::Agent | VisionRoute::None => None,
        };
        let tooling = Arc::new(ToolingPool::from_config(&config.tooling));
        let blender = config.blender.as_ref().and_then(|blender_config| {
            match BlenderClient::new(blender_config) {
                Ok(client) => Some(Arc::new(client)),
                Err(error) => {
                    eprintln!("seahawk: blender provider client unavailable: {error}");
                    None
                }
            }
        });
        // Target adapters (generalization): Unreal is always
        // declared (it is the downstream itself); Blender joins
        // when its provider client exists; Unity, Godot, and
        // the floor join when configured.
        let unity = config
            .unity
            .clone()
            .map(|unity_config| Arc::new(UnityAdapter::new(unity_config)));
        let godot = config
            .godot
            .clone()
            .map(|godot_config| Arc::new(GodotAdapter::new(godot_config)));
        let floor = config
            .floor
            .clone()
            .map(|floor_config| Arc::new(GuiFloorAdapter::new(floor_config)));
        let mut adapters: Vec<Arc<dyn TargetAdapter>> = vec![Arc::new(UnrealAdapter::new(
            downstream.clone(),
            config.clone(),
        ))];
        if let Some(client) = &blender {
            adapters.push(Arc::new(BlenderAdapter::new(client.clone())));
        }
        if let Some(adapter) = &unity {
            adapters.push(adapter.clone() as Arc<dyn TargetAdapter>);
        }
        if let Some(adapter) = &godot {
            adapters.push(adapter.clone() as Arc<dyn TargetAdapter>);
        }
        if let Some(adapter) = &floor {
            adapters.push(adapter.clone() as Arc<dyn TargetAdapter>);
        }
        let targets = Arc::new(TargetRegistry::new(adapters));
        let stdio = Arc::new(crate::stddown::StdioRegistry::from_config(&config));
        Self {
            config,
            downstream,
            oplog,
            blender,
            targets,
            unity,
            godot,
            floor,
            gui: Arc::new(Gui::x11()),
            freshness: Arc::new(crate::freshness::CaptureLedger::new()),
            vision: Arc::new(VisionState {
                frames: Mutex::new(FrameStore::new()),
                grounder,
            }),
            gui_targets: Arc::new(gui_targets),
            tooling,
            feedback_state: Arc::new(Mutex::new(FeedbackState::default())),
            stdio,
        }
    }

    fn native_tools() -> Vec<Tool> {
        let mut surface_props = Map::new();
        surface_props.insert(
            "refresh".to_string(),
            json!({"type": "boolean", "description": "Rebuild the surface snapshot, dropping the cached downstream session (toolsets can register late)."}),
        );
        let mut surface_schema = Map::new();
        surface_schema.insert("type".to_string(), json!("object"));
        surface_schema.insert("properties".to_string(), Value::Object(surface_props));
        let mut oplog_props = Map::new();
        oplog_props.insert(
            "limit".to_string(),
            json!({"type": "integer", "description": "Entries to return (default 50, max 500)."}),
        );
        let mut oplog_schema = Map::new();
        oplog_schema.insert("type".to_string(), json!("object"));
        oplog_schema.insert("properties".to_string(), Value::Object(oplog_props));
        let annotations = ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false);
        // The MCP Apps link (SEP-1865): seahawk_status is the
        // dashboard's backing tool, so its DEFINITION carries
        // `_meta.ui.resourceUri` (hosts read the link from
        // tools/list). The tool's results are untouched — the
        // degradation rule is structural.
        let mut status_tool = Tool::new(
            NATIVE_STATUS,
            "Broker status (read-class): downstream reachability, surface counts, execute policy, op-log health. Does not connect downstream.",
            Arc::new({
                let mut status_schema = Map::new();
                status_schema.insert("type".to_string(), json!("object"));
                status_schema.insert("properties".to_string(), Value::Object(Map::new()));
                status_schema
            }),
        )
        .with_annotations(annotations.clone());
        status_tool.meta = Some(app::tool_ui_meta());
        vec![
            status_tool,
            Tool::new(
                NATIVE_SURFACE,
                "Brokered tool surface (read-class): every downstream tool exposed, with its class, plus withheld unclassified tools and skipped toolsets. Connects downstream if needed.",
                Arc::new(surface_schema),
            )
            .with_annotations(annotations.clone()),
            Tool::new(
                NATIVE_OPLOG,
                "Recent op-log entries (read-class): tool, class, args digest, outcome, latency. Digests only — raw argument values are never logged.",
                Arc::new(oplog_schema),
            )
            .with_annotations(annotations.clone()),
            Tool::new(
                TARGET_LIST,
                "Target adapter declarations (read-class): every automation target this broker can drive — Unreal, Blender, Unity, Godot, and the generic-GUI floor when configured — with its depth (scripted-deep vs generic-floor), its declared capabilities, and its last-known attach state (null = never probed; listing never probes). An operation outside a target's declaration refuses seahawk_target_capability before the target is touched.",
                Arc::new({
                    let mut schema = Map::new();
                    schema.insert("type".to_string(), json!("object"));
                    schema.insert("properties".to_string(), Value::Object(Map::new()));
                    schema
                }),
            )
            .with_annotations(annotations),
            Tool::new(
                ACQUIRE_TOOL,
                "[acquisition lane, D-246/D-248: decide()-gated, op-logged] Corpus acquisition, one verb. plan: typed plan for a CLEARED work — refuses UNDETERMINED/EXCLUDE/no-record works, non-allowlisted domains, unattended mode, seahawk_gui (last two until the S5 benchmark re-passes). manifest: census a work's quarantine media dir into manifest.json (SHA-256, sizes, sniffed types, capture methods; screenshot_derived is never original media). verify: re-hash the media dir against the manifest. ingest: verify, then write the neemu ingest packet. fetch: seahawk_fetch only, supervised (kinds + chain rule in the kind/url properties). lifecycle: record extraction state, evidence, or a named hold. delete_verified: dry_run default true; real deletion only for verified_complete unheld works after full re-verification. sweep: orphan report over the quarantine root. [acquisition] policy required except verify/sweep. Work fields in the work property (determination = {status, record}); bare slug accepted for manifest/ingest/fetch/lifecycle.",
                Arc::new(acquire_schema()),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .idempotent(false)
                    .open_world(false),
            ),
        ]
    }

    /// The three S5 vision tools. Contracts are written for a
    /// caller that never reads this source (the D-207 loop is the
    /// first consumer): each description states its inputs, its
    /// outputs, and its refusal behaviour.
    fn vision_tools() -> Vec<Tool> {
        let read_annotations = ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false);
        let mut observe_props = Map::new();
        observe_props.insert(
            "app".to_string(),
            json!({"type": "string", "description": "Registered app name (see seahawk_status gui_apps, e.g. \"blender\"); unregistered refused seahawk_unknown_tool."}),
        );
        observe_props.insert(
            "require_fresh".to_string(),
            json!({"type": "boolean", "description": "Freshness demand: poll captures until the frame differs from the last frame the broker served for this app, or fail seahawk_stale_frame at the fresh_deadline_ms deadline. The result always carries freshness evidence (capture sequence, timestamp, repeat linkage)."}),
        );
        observe_props.insert(
            "must_differ_from".to_string(),
            json!({"type": "string", "description": "Freshness demand: like require_fresh, but the served frame must differ from this digest."}),
        );
        observe_props.insert(
            "fresh_deadline_ms".to_string(),
            json!({"type": "integer", "description": "Bound for a freshness demand, 0..=10000 ms (default 2000)."}),
        );
        let mut observe_schema = Map::new();
        observe_schema.insert("type".to_string(), json!("object"));
        observe_schema.insert("properties".to_string(), Value::Object(observe_props));
        observe_schema.insert("required".to_string(), json!(["app"]));

        let mut ground_props = Map::new();
        ground_props.insert(
            "frame_sha256".to_string(),
            json!({"type": "string", "description": "Frame digest from gui.observe / gui.act_verified; unknown or evicted refused seahawk_gui_no_frame."}),
        );
        ground_props.insert(
            "target".to_string(),
            json!({"type": "string", "description": "UI element to locate, in natural language."}),
        );
        ground_props.insert(
            "route".to_string(),
            json!({"type": "string", "enum": ["local", "agent"], "description": "Route: local (broker's vision model) or agent (first call returns awaiting_agent_answer + the frame; re-call with agent_answer). Default: configured."}),
        );
        ground_props.insert(
            "agent_answer".to_string(),
            json!({"type": "object", "description": "Agent-route answer: element center (window-relative px) + confidence; optional bbox {x_min, y_min, x_max, y_max} — broker acts on its centre.", "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}, "confidence": {"type": "number"}, "bbox": {"type": "object", "properties": {"x_min": {"type": "integer"}, "y_min": {"type": "integer"}, "x_max": {"type": "integer"}, "y_max": {"type": "integer"}}, "required": ["x_min", "y_min", "x_max", "y_max"]}}, "required": ["x", "y", "confidence"]}),
        );
        let mut ground_schema = Map::new();
        ground_schema.insert("type".to_string(), json!("object"));
        ground_schema.insert("properties".to_string(), Value::Object(ground_props));
        ground_schema.insert("required".to_string(), json!(["frame_sha256", "target"]));

        let mut act_props = Map::new();
        act_props.insert(
            "app".to_string(),
            json!({"type": "string", "description": "Registered app name (see seahawk_status gui_apps); unregistered refused seahawk_unknown_tool."}),
        );
        act_props.insert(
            "action".to_string(),
            json!({"type": "string", "enum": ["focus", "click", "double_click", "key", "type", "scroll", "drag"], "description": "Input action (gui.<app>.actuate vocabulary; no run/execute)."}),
        );
        act_props.insert(
            "target".to_string(),
            json!({"type": "string", "description": "Element to act on (natural language); grounded on a fresh capture per attempt. Exclusive with raw x/y (drag needs raw)."}),
        );
        act_props.insert(
            "x".to_string(),
            json!({"type": "integer", "description": "Raw window-relative x."}),
        );
        act_props.insert(
            "y".to_string(),
            json!({"type": "integer", "description": "Raw window-relative y."}),
        );
        act_props.insert(
            "button".to_string(),
            json!({"type": "integer", "enum": [1, 2, 3], "description": "Mouse button (default 1)."}),
        );
        act_props.insert(
            "keys".to_string(),
            json!({"type": "string", "description": "Key spec, e.g. \"Return\", \"ctrl+s\"."}),
        );
        act_props.insert(
            "text".to_string(),
            json!({"type": "string", "description": "Text to type (max 512 chars)."}),
        );
        act_props.insert(
            "dx".to_string(),
            json!({"type": "integer", "description": "Scroll dx (default 0)."}),
        );
        act_props.insert(
            "dy".to_string(),
            json!({"type": "integer", "description": "Scroll dy (default 0; + = down)."}),
        );
        for field in ["from_x", "from_y", "to_x", "to_y"] {
            act_props.insert(
                field.to_string(),
                json!({"type": "integer", "description": "Drag endpoint, window-relative (raw only)."}),
            );
        }
        act_props.insert(
            "route".to_string(),
            json!({"type": "string", "enum": ["local", "agent"], "description": "Grounding route for target. agent without agent_answer returns an awaiting_agent_answer ticket (no action); re-call with it."}),
        );
        act_props.insert(
            "agent_answer".to_string(),
            json!({"type": "object", "description": "Agent-route answer: element center (window-relative px) + confidence; optional bbox {x_min, y_min, x_max, y_max} — broker acts on its centre.", "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}, "confidence": {"type": "number"}, "bbox": {"type": "object", "properties": {"x_min": {"type": "integer"}, "y_min": {"type": "integer"}, "x_max": {"type": "integer"}, "y_max": {"type": "integer"}}, "required": ["x_min", "y_min", "x_max", "y_max"]}}, "required": ["x", "y", "confidence"]}),
        );
        act_props.insert(
            "window_id".to_string(),
            json!({"type": "integer", "description": "Window pin (C4): X window id from gui.observe; a different resolved window is refused seahawk_gui_window_mismatch."}),
        );
        act_props.insert(
            "expect".to_string(),
            json!({"type": "object", "description": "Expected effect, verified on a fresh capture after acting; at least one check required (see properties).", "properties": {"changed": {"type": "boolean"}, "changed_around": {"type": "object", "description": "Anchor the changed diff here (for effects away from the action point).", "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}}, "required": ["x", "y"]}, "full_frame": {"type": "boolean", "description": "changed: diff the whole frame."}, "title_contains": {"type": "string"}, "focused": {"type": "boolean"}, "text_visible": {"type": "string"}, "description": {"type": "string"}}}),
        );
        let mut act_schema = Map::new();
        act_schema.insert("type".to_string(), json!("object"));
        act_schema.insert("properties".to_string(), Value::Object(act_props));
        act_schema.insert("required".to_string(), json!(["app", "action", "expect"]));

        vec![
            Tool::new(
                VISION_OBSERVE,
                "Observe a registered GUI app WITH display geometry (read-class): window screenshot + rectangle + display geometry (root resolution, scale factor, virtual-vs-live). Frame stored by the broker; the result's frame_sha256 ties later coordinates to those pixels.",
                Arc::new(observe_schema),
            )
            .with_annotations(read_annotations.clone()),
            Tool::new(
                VISION_GROUND,
                "[grounding-class: default-deny — requires policy enablement] Ground a natural-language target in a frame from gui.observe (read-class): window-relative + display-absolute coordinates, confidence, evidence crop. Routes: local (vision model) or agent (answer with agent_answer). Perception only; below the confidence floor refused seahawk_gui_ground_failed.",
                Arc::new(ground_schema),
            )
            .with_annotations(read_annotations),
            Tool::new(
                VISION_ACT_VERIFIED,
                "[actuate-class: default-deny — requires gui.<app>.actuate policy + per-call operator token] Act on a GUI target and VERIFY the effect. Target by description (grounded on a fresh capture per attempt) or raw window-relative coordinates; same decide() gate and window confinement as gui.<app>.actuate. expect is checked on a fresh capture; on mismatch, re-ground + retry (max 2), then refuse seahawk_gui_verify_mismatch — the action HAS been performed then (both screenshot hashes in the op log + refusal evidence).",
                Arc::new(act_schema),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(true)
                    .idempotent(false)
                    .open_world(false),
            ),
        ]
    }

    /// The `code.feedback` tool definition (D-230 wiring,
    /// SPEC §3.2). Read-class: diagnostics/lint/format only,
    /// never a write — the dispatch table in `tooling.rs` is
    /// the enforcement, this description is the contract.
    fn feedback_tool() -> Tool {
        let mut props = Map::new();
        props.insert(
            "workspace".to_string(),
            json!({"type": "string", "description": "Engine workspace (absolute); must be inside a [feedback] project_roots policy entry, else refused."}),
        );
        props.insert(
            "files".to_string(),
            json!({"type": "array", "items": {"type": "string"}, "description": "Workspace-relative files (1..=16, per [feedback] max_files); parent-escaping or absolute refused."}),
        );
        props.insert(
            "checks".to_string(),
            json!({"type": "array", "items": {"type": "string", "enum": ["diagnostics", "lint", "format"]}, "description": "Checks to run (default: all). Diagnostics: theodolite headless (GDScript: periscope). Lint/format: periscope diver pipelines."}),
        );
        props.insert(
            "route".to_string(),
            json!({"type": "string", "enum": ["auto", "theodolite", "periscope"], "description": "Force a route (default auto); an unservable forced route is refused seahawk_tooling_unavailable, never rerouted."}),
        );
        props.insert(
            "include_text".to_string(),
            json!({"type": "boolean", "description": "Also return formatter text for changed files (bounded). Default false: changed booleans + steps run."}),
        );
        let mut schema = Map::new();
        schema.insert("type".to_string(), json!("object"));
        schema.insert("properties".to_string(), Value::Object(props));
        schema.insert("required".to_string(), json!(["workspace", "files"]));
        Tool::new(
            CODE_FEEDBACK,
            "Code feedback for brokered engine work (read-class, D-230): per file — LSP diagnostics, lint verdicts, format changed flags (routes in the checks property), sha256, route provenance. Max 3 calls per (workspace, file set) per policy window; the 4th is refused seahawk_code_feedback_unresolved, answering with the last counts. A route that cannot serve a check answers seahawk_tooling_unavailable; never assumed clean, never writes.",
            Arc::new(schema),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        )
    }

    fn brokered_tool(record: &ToolRecord) -> Tool {
        let schema_map = match &record.input_schema {
            Value::Object(map) => map.clone(),
            _ => {
                let mut map = Map::new();
                map.insert("type".to_string(), json!("object"));
                map
            }
        };
        let (read_only, destructive, idempotent) = match record.class {
            ToolClass::Read => (true, false, true),
            ToolClass::Write => (false, true, false),
            ToolClass::Actuate => (false, true, false),
            ToolClass::Execute => (false, true, false),
        };
        let annotations = ToolAnnotations::new()
            .read_only(read_only)
            .destructive(destructive)
            .idempotent(idempotent)
            .open_world(false);
        let description = if record.class == ToolClass::Execute {
            format!(
                "[execute-class: default-deny — requires policy enablement and a per-call operator token] {}",
                record.description
            )
        } else if record.class == ToolClass::Actuate {
            format!(
                "[actuate-class: default-deny — requires policy enablement and a per-call operator token] {}",
                record.description
            )
        } else if record.description.is_empty() {
            format!(
                "Brokered Unreal editor tool ({}-class).",
                record.class.as_str()
            )
        } else {
            record.description.clone()
        };
        Tool::new(record.name.clone(), description, Arc::new(schema_map))
            .with_annotations(annotations)
    }

    /// The twenty-five Blender provider tools (DESIGN §1 +
    /// DESIGN-ANIM §2). Built from the same compiled-in table
    /// that classifies
    /// them (`model::BLENDER_CLASSES`), so the served surface
    /// and the class table cannot drift. Listed only when a
    /// `[blender]` section is configured (see `list_tools`):
    /// the provider is a deployment, not a default.
    fn blender_tools() -> Vec<Tool> {
        fn schema(props: Vec<(&str, Value)>, required: &[&str]) -> Arc<Map<String, Value>> {
            let mut map = Map::new();
            map.insert("type".to_string(), json!("object"));
            let mut properties = Map::new();
            for (name, spec) in props {
                properties.insert(name.to_string(), spec);
            }
            map.insert("properties".to_string(), Value::Object(properties));
            if !required.is_empty() {
                map.insert("required".to_string(), json!(required));
            }
            Arc::new(map)
        }
        let artifact_prop = json!({"type": "object", "description": "seahawk.stroke/v1 artifact (DESIGN §2): canonical-JSON envelope, embedded SHA-256. Validated broker-side before downstream contact; invalid refuses seahawk_blender_artifact_invalid."});
        let params_prop = json!({"type": "object", "description": "Shell parameters (DESIGN §2): width_root, width_tip, thickness (metres, decimal strings), segments_per_point (int), atlas_tile {atlas_image, uv_rect [u0, v0, u1, v1]}, chain (vertex-group name), mirror_of (optional shell object)."});
        let take_prop = json!({"type": "object", "description": "seahawk.take/v2 artifact (DESIGN-ANIM §1): canonical-JSON envelope, embedded SHA-256, bound to one scene by hash. Validated broker-side before downstream contact; invalid refuses seahawk_blender_artifact_invalid."});
        let rigbuild_prop = json!({"type": "object", "description": "seahawk.rigbuild/v1 artifact: declarative rig construction (bones, pose-bone constraints, vertex-group weights) as data, embedded SHA-256, bound to one scene by hash. Validated broker-side before downstream contact."});
        let pose_prop = json!({"type": "object", "description": "seahawk.pose/v2 artifact (DESIGN-ANIM §1.4): single-frame channel-value slice, embedded SHA-256. Validated broker-side before downstream contact."});
        let artifacts_prop = json!({"type": "object", "description": "GP stroke artifacts keyed by content hash, supplying the take's GP track references (DESIGN-ANIM §1.3); each validated broker-side, must hash to its key."});
        let path_prop = |what: &str| json!({"type": "string", "description": what});
        let specs: Vec<BlenderToolSpec> = vec![
            (
                "blender.session_status",
                "Provider session status: Blender build string (the pinned-build gate reads it), provider version, scene open or not. Read-class.",
                schema(vec![], &[]),
            ),
            (
                "blender.scene_census",
                "Mesh census of the open scene: per-object vertex/face counts + estate content digest over vertex data. Read-class.",
                schema(vec![], &[]),
            ),
            (
                "blender.gp_capture",
                "Capture a Grease Pencil object's strokes as a seahawk.stroke/v1 gp_strokes artifact (object-local metres, 6-decimal strings, content hash). Read-class.",
                schema(
                    vec![(
                        "object",
                        json!({"type": "string", "description": "Grease Pencil object name."}),
                    )],
                    &["object"],
                ),
            ),
            (
                "blender.artifact_validate",
                "Validate a stroke artifact broker-side (schema, bounds, exclusion set, content hash); never touches the provider. Read-class.",
                schema(vec![("artifact", artifact_prop.clone())], &["artifact"]),
            ),
            (
                "blender.gp_replay",
                "Replay a gp_strokes artifact into the scene as the Grease Pencil object its target names. Deterministic: same artifact, same strokes. Write-class (in-memory).",
                schema(vec![("artifact", artifact_prop.clone())], &["artifact"]),
            ),
            (
                "blender.paint_apply",
                "Apply a paint_batch artifact to the target image with the provider's rasterizer (round dabs, fixed spacing — same batch, same pixels). Write-class (in-memory; persist with blender.image_export_png).",
                schema(vec![("artifact", artifact_prop.clone())], &["artifact"]),
            ),
            (
                "blender.stroke_to_shell",
                "Convert each stroke of a flow_curves artifact into one closed hair-shell mesh (fixed arc-length resample, parallel-transport frames, UVs on the atlas tile). Write-class (in-memory).",
                schema(
                    vec![
                        ("artifact", artifact_prop.clone()),
                        ("params", params_prop.clone()),
                    ],
                    &["artifact", "params"],
                ),
            ),
            (
                "blender.shells_along_flow",
                "Place shells along each flow curve of a flow_curves artifact: roots spaced along the curve, shells following its sub-arcs. Write-class (in-memory).",
                schema(
                    vec![("artifact", artifact_prop.clone()), ("params", params_prop)],
                    &["artifact", "params"],
                ),
            ),
            (
                "blender.image_export_png",
                "Export a named image datablock to a PNG under a policy export root. Execute-class.",
                schema(
                    vec![
                        (
                            "image",
                            json!({"type": "string", "description": "Image datablock name."}),
                        ),
                        (
                            "path",
                            path_prop("Absolute PNG path under a [blender.paths] export root."),
                        ),
                    ],
                    &["image", "path"],
                ),
            ),
            (
                "blender.proof_render",
                "Render the open scene to a PNG under a policy render root (fixed engine settings from the scene). Execute-class.",
                schema(
                    vec![
                        (
                            "path",
                            path_prop("Absolute PNG path under a [blender.paths] render root."),
                        ),
                        (
                            "width",
                            json!({"type": "integer", "description": "Render width px (default: scene setting)."}),
                        ),
                        (
                            "height",
                            json!({"type": "integer", "description": "Render height px (default: scene setting)."}),
                        ),
                        (
                            "camera",
                            json!({"type": "string", "description": "Camera object name (default: scene camera)."}),
                        ),
                    ],
                    &["path"],
                ),
            ),
            (
                "blender.blend_save",
                "Save the working scene to an explicit .blend path under a policy save root. No save-in-place: the opened file is a save target only if policy lists its directory and the caller names it. Execute-class.",
                schema(
                    vec![(
                        "path",
                        path_prop("Absolute .blend path under a [blender.paths] save root."),
                    )],
                    &["path"],
                ),
            ),
            (
                "blender.scene_open",
                "Open a .blend under a policy open root as the provider's working scene (a load; execute per the UE census precedent). Execute-class.",
                schema(
                    vec![(
                        "path",
                        path_prop("Absolute .blend path under a [blender.paths] open root."),
                    )],
                    &["path"],
                ),
            ),
            (
                "blender.pose_capture",
                "Capture a pose at one frame: each bound action's channels, F-curves evaluated mathematically at that frame (the scene's current frame never moves). Returns a seahawk.pose/v2 artifact. Read-class.",
                schema(
                    vec![(
                        "frame",
                        json!({"type": "integer", "description": "Frame to evaluate."}),
                    )],
                    &["frame"],
                ),
            ),
            (
                "blender.pose_apply",
                "Write a pose artifact's values into the live scene as keys at the pose's frame (scene-hash binding checked before mutation). Write-class (in-memory).",
                schema(vec![("pose", pose_prop.clone())], &["pose"]),
            ),
            (
                "blender.rig_apply",
                "Build rig structure from a rigbuild artifact: create bones (hierarchy as data), pose-bone constraints, and vertex-group weights on the armature of the bound scene (scene-hash binding checked before mutation; creates, never overwrites existing bones). Write-class (in-memory).",
                schema(vec![("rigbuild", rigbuild_prop.clone())], &["rigbuild"]),
            ),
            (
                "blender.curve_capture",
                "Transcribe one channel in full — keys, handles, handle types, easing, extrapolation — into the DESIGN-ANIM §1.2 channel form. Read-class.",
                schema(
                    vec![
                        (
                            "id_type",
                            json!({"type": "string", "description": "Channel id type (OBJECT | KEY | GREASE_PENCIL | ...)."}),
                        ),
                        (
                            "id_name",
                            json!({"type": "string", "description": "Channel id name (the datablock the action binds)."}),
                        ),
                        (
                            "slot",
                            json!({"type": "string", "description": "Action slot identifier (optional)."}),
                        ),
                        (
                            "path",
                            json!({"type": "string", "description": "RNA data path, verbatim (pose.bones[\"...\"].rotation_quaternion, key_blocks[\"...\"].value, location, ...)."}),
                        ),
                        (
                            "index",
                            json!({"type": "integer", "description": "Array component, 0..=3."}),
                        ),
                    ],
                    &["id_type", "id_name", "path", "index"],
                ),
            ),
            (
                "blender.curve_apply",
                "Replace one channel's keys with an artifact channel's, verbatim: keyframe points are constructed from the data, never through Blender's keying operators. Write-class (in-memory).",
                schema(
                    vec![
                        (
                            "channel",
                            json!({"type": "object", "description": "One DESIGN-ANIM §1.2 channel (id, slot, path, index, extrapolation, keys)."}),
                        ),
                        (
                            "scene_sha256",
                            json!({"type": "string", "description": "Open scene's content hash; apply refuses on mismatch, before mutation."}),
                        ),
                    ],
                    &["channel", "scene_sha256"],
                ),
            ),
            (
                "blender.take_capture",
                "Transcribe the bound scene's authored animation into a seahawk.take/v2 artifact: every channel of every in-scope action/slot + GP tracks. All-or-named-refusal: motion the schema cannot carry (driver, NLA strip, curve modifier) refuses the capture and is named. Read-class.",
                schema(
                    vec![(
                        "id",
                        json!({"type": "string", "description": "Take id (default: capture-<rig>)."}),
                    )],
                    &[],
                ),
            ),
            (
                "blender.take_apply",
                "Apply a take to its bound scene (hash checked first): construct/replace the actions' channel data, replay the GP tracks. Write-class (in-memory; persist with blender.blend_save).",
                schema(
                    vec![
                        ("take", take_prop.clone()),
                        ("artifacts", artifacts_prop.clone()),
                    ],
                    &["take"],
                ),
            ),
            (
                "blender.take_validate",
                "Validate a take or pose artifact broker-side (schema, bounds, exclusion set, channel grammar, content hash); never touches the provider. Read-class.",
                schema(
                    vec![("take", take_prop.clone()), ("pose", pose_prop.clone())],
                    &[],
                ),
            ),
            (
                "blender.gp_capture_range",
                "Capture every drawing of a named GP (object, layer) over a frame range into a take GP track, emitting the per-frame seahawk.stroke/v1 gp_strokes artifacts alongside. Read-class.",
                schema(
                    vec![
                        (
                            "object",
                            json!({"type": "string", "description": "Grease Pencil object name."}),
                        ),
                        (
                            "layer",
                            json!({"type": "string", "description": "GP layer name."}),
                        ),
                        (
                            "start",
                            json!({"type": "integer", "description": "First frame (inclusive)."}),
                        ),
                        (
                            "end",
                            json!({"type": "integer", "description": "Last frame (inclusive)."}),
                        ),
                    ],
                    &["object", "layer", "start", "end"],
                ),
            ),
            (
                "blender.gp_replay_range",
                "Replay a take GP track: place each referenced drawing at its frame via the v1 replay path. Write-class (in-memory).",
                schema(
                    vec![
                        (
                            "track",
                            json!({"type": "object", "description": "One DESIGN-ANIM §1.3 GP track (object, layer, frames[{frame, artifact}])."}),
                        ),
                        ("artifacts", artifacts_prop.clone()),
                    ],
                    &["track", "artifacts"],
                ),
            ),
            (
                "blender.take_render",
                "Apply a take (hash-checked) and render its full frame range as a PNG sequence under a policy render root — one gated op, so the frames an eye gate judges are provably the artifact's motion. Execute-class.",
                schema(
                    vec![
                        ("take", take_prop.clone()),
                        ("artifacts", artifacts_prop.clone()),
                        (
                            "path",
                            path_prop(
                                "Frame-path prefix under a [blender.paths] render root; frames are written as <path><frame:04>.png.",
                            ),
                        ),
                        (
                            "width",
                            json!({"type": "integer", "description": "Render width px (default: scene setting)."}),
                        ),
                        (
                            "height",
                            json!({"type": "integer", "description": "Render height px (default: scene setting)."}),
                        ),
                    ],
                    &["take", "path"],
                ),
            ),
            (
                "blender.contact_sheet",
                "Composite rendered frames (a take_render output set, each under a policy render root) onto one sheet image under a policy export root — the eye-gate surface for motion. Execute-class.",
                schema(
                    vec![
                        (
                            "frames",
                            json!({"type": "array", "items": {"type": "string"}, "description": "PNG paths under a [blender.paths] render root, in sheet order (max 64)."}),
                        ),
                        (
                            "path",
                            path_prop("Absolute PNG path under a [blender.paths] export root."),
                        ),
                        (
                            "columns",
                            json!({"type": "integer", "description": "Sheet columns (default: ceil(sqrt(frames)))."}),
                        ),
                    ],
                    &["frames", "path"],
                ),
            ),
            (
                "blender.sim_bake",
                "Bake the named objects' evaluated motion over a frame range into per-frame keys, returned in DESIGN-ANIM §1.2 channel form with the §4.2 bake header. Admission is per (system, scene, settings): run it twice; the channel-set hashes must agree (§4.3). Execute-class.",
                schema(
                    vec![
                        (
                            "system",
                            json!({"type": "string", "description": "What is baked (sim system / object-set label recorded in the bake header)."}),
                        ),
                        (
                            "objects",
                            json!({"type": "array", "items": {"type": "string"}, "description": "Object names whose evaluated transforms are baked."}),
                        ),
                        (
                            "start",
                            json!({"type": "integer", "description": "First frame (inclusive)."}),
                        ),
                        (
                            "end",
                            json!({"type": "integer", "description": "Last frame (inclusive)."}),
                        ),
                    ],
                    &["system", "objects", "start", "end"],
                ),
            ),
            (
                "blender.take_export",
                "Transform a take into the D-1397 timeline compiler's input form (lossless: handles and easing carried in full), written under a policy export root. Transform computed broker-side; the provider writes the exact document. Execute-class.",
                schema(
                    vec![
                        ("take", take_prop.clone()),
                        (
                            "path",
                            path_prop("Absolute JSON path under a [blender.paths] export root."),
                        ),
                    ],
                    &["take", "path"],
                ),
            ),
        ];
        specs
            .into_iter()
            .map(|(name, description, schema)| {
                let class = crate::model::blender_class(name)
                    .expect("blender_tools spec names come from the class table");
                let (read_only, destructive, idempotent) = match class {
                    ToolClass::Read => (true, false, true),
                    _ => (false, true, false),
                };
                let annotations = ToolAnnotations::new()
                    .read_only(read_only)
                    .destructive(destructive)
                    .idempotent(idempotent)
                    .open_world(false);
                let description = if class == ToolClass::Execute {
                    format!(
                        "[execute-class: default-deny — requires policy enablement and a per-call operator token] {description}"
                    )
                } else {
                    description.to_string()
                };
                Tool::new(name, description, schema).with_annotations(annotations)
            })
            .collect()
    }

    /// Runs one `blender.*` call: classifies from the compiled-in
    /// table, passes the shared `decide()` gate, runs the
    /// broker-side pre-checks (artifact validity, path roots —
    /// both refuse *before* the downstream is contacted, DESIGN
    /// §4), then dispatches to the provider worker. Every
    /// outcome, allowed and refused alike, lands in the op log
    /// with the arguments digest — which transitively pins each
    /// artifact's own content hash (DESIGN §5).
    async fn blender_call(
        &self,
        name: &str,
        args: &Value,
        meta: &Map<String, Value>,
    ) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let refuse = |code: &str, message: &str, class: Option<ToolClass>| {
            self.oplog.record_with(
                name,
                class.map(|c| c.as_str()),
                Some(args),
                &format!("refused:{code}"),
                Some(elapsed()),
                None,
                LogExtra::default(),
            );
            typed_refusal(code, message)
        };
        // Unknown provider names refuse without downstream
        // contact (the gui_call discipline).
        let Some(canonical) = crate::model::blender_tool_names()
            .into_iter()
            .find(|tool| tool.eq_ignore_ascii_case(name))
        else {
            return Ok(refuse(
                codes::UNKNOWN_TOOL,
                &format!("unknown blender tool {name:?}"),
                None,
            ));
        };
        let class = self
            .config
            .blender_class_of(canonical)
            .expect("table names always classify");
        let (toolset, short_name) = crate::model::split_name(canonical);
        let record = ToolRecord {
            name: canonical.to_string(),
            toolset,
            short_name,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            class,
        };
        let operator_token_ok = self.config.operator_token_digest.as_ref().is_some_and(|d| {
            meta.get(META_OPERATOR_TOKEN)
                .and_then(Value::as_str)
                .is_some_and(|token| token_matches(token, d))
        });
        if let Decision::Refuse { code, message } = policy::decide(
            &ToolKnowledge::Classified(&record),
            &self.config,
            operator_token_ok,
            args,
        ) {
            return Ok(refuse(code, &message, Some(class)));
        }
        // Broker-side pre-checks, before any downstream contact.
        let artifact_ops = [
            "blender.gp_replay",
            "blender.paint_apply",
            "blender.stroke_to_shell",
            "blender.shells_along_flow",
            "blender.artifact_validate",
        ];
        if artifact_ops.contains(&canonical) {
            let Some(artifact) = args.get("artifact").filter(|a| a.is_object()) else {
                return Err(McpError::invalid_params(
                    format!("{canonical} requires an \"artifact\" object argument"),
                    None,
                ));
            };
            let info = match crate::stroke::validate_artifact(artifact) {
                Ok(info) => info,
                Err(message) => {
                    return Ok(refuse(
                        codes::BLENDER_ARTIFACT_INVALID,
                        &message,
                        Some(class),
                    ));
                }
            };
            if canonical == "blender.artifact_validate" {
                // Pure and broker-local by definition (DESIGN §1):
                // the report never leaves the broker.
                let report = json!({
                    "valid": true,
                    "kind": info.kind.as_str(),
                    "id": info.id,
                    "sha256": info.sha256,
                    "strokes": info.strokes,
                    "points": info.points,
                });
                self.oplog.record_with(
                    canonical,
                    Some(class.as_str()),
                    Some(args),
                    "ok",
                    Some(elapsed()),
                    None,
                    LogExtra::default(),
                );
                return Ok(json_result(&report));
            }
        }
        // Animation-surface pre-checks (DESIGN-ANIM §2): take
        // and pose artifacts validate broker-side before any
        // downstream contact, exactly like stroke artifacts.
        // `take_validate` is broker-local by definition, and
        // `take_export`'s transform is computed here — the
        // provider only writes the finished document.
        let mut dispatch_params: Option<Value> = None;
        let take_carrying = matches!(
            canonical,
            "blender.take_apply" | "blender.take_render" | "blender.take_export"
        );
        if take_carrying && args.get("take").and_then(Value::as_object).is_none() {
            return Err(McpError::invalid_params(
                format!("{canonical} requires a \"take\" object argument"),
                None,
            ));
        }
        if let Some(take) = args.get("take").filter(|t| t.is_object())
            && (take_carrying || canonical == "blender.take_validate")
        {
            let info = match crate::take::validate_take(take) {
                Ok(info) => info,
                Err(message) => {
                    return Ok(refuse(
                        codes::BLENDER_ARTIFACT_INVALID,
                        &message,
                        Some(class),
                    ));
                }
            };
            if canonical == "blender.take_validate" {
                let report = json!({
                    "valid": true,
                    "kind": "take",
                    "id": info.id,
                    "sha256": info.sha256,
                    "channels": info.channels,
                    "keys": info.keys,
                    "gp_tracks": info.gp_tracks,
                    "gp_refs": info.gp_refs,
                    "baked": info.baked,
                    "action_digest": crate::take::action_digest(take)
                        .expect("a validated take digests"),
                });
                self.oplog.record_with(
                    canonical,
                    Some(class.as_str()),
                    Some(args),
                    "ok",
                    Some(elapsed()),
                    None,
                    LogExtra::default(),
                );
                return Ok(json_result(&report));
            }
            if canonical == "blender.take_export" {
                let export = match crate::take::export_take(take) {
                    Ok(export) => export,
                    Err(message) => {
                        return Ok(refuse(
                            codes::BLENDER_ARTIFACT_INVALID,
                            &message,
                            Some(class),
                        ));
                    }
                };
                dispatch_params = Some(json!({
                    "export": export,
                    "path": args.get("path").cloned().unwrap_or(Value::Null),
                }));
            }
        }
        if matches!(canonical, "blender.pose_apply" | "blender.take_validate") {
            match args.get("pose").filter(|p| p.is_object()) {
                Some(pose) => {
                    let info = match crate::take::validate_pose(pose) {
                        Ok(info) => info,
                        Err(message) => {
                            return Ok(refuse(
                                codes::BLENDER_ARTIFACT_INVALID,
                                &message,
                                Some(class),
                            ));
                        }
                    };
                    if canonical == "blender.take_validate" {
                        let report = json!({
                            "valid": true,
                            "kind": "pose",
                            "id": info.id,
                            "sha256": info.sha256,
                            "channels": info.channels,
                        });
                        self.oplog.record_with(
                            canonical,
                            Some(class.as_str()),
                            Some(args),
                            "ok",
                            Some(elapsed()),
                            None,
                            LogExtra::default(),
                        );
                        return Ok(json_result(&report));
                    }
                }
                None => {
                    if canonical == "blender.pose_apply" {
                        return Err(McpError::invalid_params(
                            "blender.pose_apply requires a \"pose\" object argument".to_string(),
                            None,
                        ));
                    }
                    if args.get("take").filter(|t| t.is_object()).is_none() {
                        return Err(McpError::invalid_params(
                            "blender.take_validate requires a \"take\" or \"pose\"                              object argument"
                                .to_string(),
                            None,
                        ));
                    }
                }
            }
        }
        if canonical == "blender.rig_apply" {
            match args.get("rigbuild").filter(|r| r.is_object()) {
                Some(doc) => {
                    if let Err(message) = crate::take::validate_rigbuild(doc) {
                        return Ok(refuse(
                            codes::BLENDER_ARTIFACT_INVALID,
                            &message,
                            Some(class),
                        ));
                    }
                }
                None => {
                    return Err(McpError::invalid_params(
                        "blender.rig_apply requires a \"rigbuild\" object argument".to_string(),
                        None,
                    ));
                }
            }
        }
        if canonical == "blender.gp_replay_range" {
            // Every referenced drawing must resolve to a
            // validated artifact whose own hash is its key —
            // an unresolvable reference refuses before the
            // downstream is contacted (DESIGN-ANIM §1.3).
            let (Some(track), Some(artifacts)) = (
                args.get("track").filter(|t| t.is_object()),
                args.get("artifacts").filter(|a| a.is_object()),
            ) else {
                return Err(McpError::invalid_params(
                    "blender.gp_replay_range requires \"track\" and \"artifacts\"                      object arguments"
                        .to_string(),
                    None,
                ));
            };
            let Some(track_frames) = track.get("frames").and_then(Value::as_array) else {
                return Err(McpError::invalid_params(
                    "blender.gp_replay_range track requires a \"frames\" array".to_string(),
                    None,
                ));
            };
            for entry in track_frames {
                let Some(hash) = entry.get("artifact").and_then(Value::as_str) else {
                    return Err(McpError::invalid_params(
                        "blender.gp_replay_range track frames require an \"artifact\"                          hash"
                            .to_string(),
                        None,
                    ));
                };
                let Some(artifact) = artifacts.get(hash) else {
                    return Ok(refuse(
                        codes::BLENDER_ARTIFACT_INVALID,
                        &format!(
                            "GP track references artifact {hash}, which was not supplied (refused before downstream contact, DESIGN-ANIM §1.3)"
                        ),
                        Some(class),
                    ));
                };
                match crate::stroke::validate_artifact(artifact) {
                    Ok(info) if info.sha256 == hash => {}
                    Ok(info) => {
                        return Ok(refuse(
                            codes::BLENDER_ARTIFACT_INVALID,
                            &format!(
                                "supplied artifact hashes to {}, not to its key {hash}",
                                info.sha256
                            ),
                            Some(class),
                        ));
                    }
                    Err(message) => {
                        return Ok(refuse(
                            codes::BLENDER_ARTIFACT_INVALID,
                            &message,
                            Some(class),
                        ));
                    }
                }
            }
        }
        let path_gate: Option<(&str, BlenderRoot)> = match canonical {
            "blender.scene_open" => Some(("path", BlenderRoot::Open)),
            "blender.blend_save" => Some(("path", BlenderRoot::Save)),
            "blender.image_export_png" => Some(("path", BlenderRoot::Export)),
            "blender.proof_render" => Some(("path", BlenderRoot::Render)),
            "blender.take_render" => Some(("path", BlenderRoot::Render)),
            "blender.contact_sheet" => Some(("path", BlenderRoot::Export)),
            "blender.take_export" => Some(("path", BlenderRoot::Export)),
            _ => None,
        };
        if let Some((field, root)) = path_gate {
            let Some(path_text) = args.get(field).and_then(Value::as_str) else {
                return Err(McpError::invalid_params(
                    format!("{canonical} requires a string \"{field}\" argument"),
                    None,
                ));
            };
            let allowed = self
                .config
                .blender
                .as_ref()
                .is_some_and(|b| b.path_allowed(root, std::path::Path::new(path_text)));
            if !allowed {
                return Ok(refuse(
                    codes::BLENDER_PATH_REFUSED,
                    &format!(
                        "{canonical} path {path_text:?} is outside every policy root \
                         for this op (refused before downstream contact, DESIGN §4)"
                    ),
                    Some(class),
                ));
            }
        }
        if canonical == "blender.contact_sheet" {
            // Every sheet frame must sit under a render root:
            // the sheet composites provider-rendered frames,
            // not arbitrary files (DESIGN-ANIM §2 op 23).
            let Some(frames) = args.get("frames").and_then(Value::as_array) else {
                return Err(McpError::invalid_params(
                    "blender.contact_sheet requires a \"frames\" array argument".to_string(),
                    None,
                ));
            };
            if frames.is_empty() || frames.len() > 64 {
                return Err(McpError::invalid_params(
                    "blender.contact_sheet frames must hold 1..=64 paths".to_string(),
                    None,
                ));
            }
            for frame in frames {
                let Some(frame_path) = frame.as_str() else {
                    return Err(McpError::invalid_params(
                        "blender.contact_sheet frames must be path strings".to_string(),
                        None,
                    ));
                };
                let allowed = self.config.blender.as_ref().is_some_and(|b| {
                    b.path_allowed(BlenderRoot::Render, std::path::Path::new(frame_path))
                });
                if !allowed {
                    return Ok(refuse(
                        codes::BLENDER_PATH_REFUSED,
                        &format!(
                            "blender.contact_sheet frame {frame_path:?} is outside                              every policy render root (refused before downstream                              contact)"
                        ),
                        Some(class),
                    ));
                }
            }
        }
        let Some(client) = self.blender.clone() else {
            return Ok(refuse(
                codes::BLENDER_UNAVAILABLE,
                "no [blender] provider is configured on this broker",
                Some(class),
            ));
        };
        let method = canonical
            .strip_prefix("blender.")
            .expect("canonical names carry the prefix")
            .to_string();
        let params = dispatch_params.unwrap_or_else(|| args.clone());
        let outcome = tokio::task::spawn_blocking(move || client.call(&method, &params, class))
            .await
            .map_err(|e| McpError::internal_error(format!("blender worker join: {e}"), None))?;
        match outcome {
            Ok(result) => {
                self.oplog.record_with(
                    canonical,
                    Some(class.as_str()),
                    Some(args),
                    "ok",
                    Some(elapsed()),
                    None,
                    LogExtra::default(),
                );
                Ok(json_result(&result))
            }
            Err(error) => Ok(refuse(error.code, &error.message, Some(class))),
        }
    }

    /// The Unity adapter's tools (generalization, 2026-11-24),
    /// listed only when a `[unity]` section is configured — an
    /// adapter is a deployment, not a default (the Blender
    /// precedent).
    fn unity_tools() -> Vec<Tool> {
        let project_prop = json!({"type": "string", "description": "Absolute Unity project path."});
        adapter_toolset(
            vec![
                (
                    "unity.status",
                    "Unity adapter status (read-class): unity CLI version, installed Editor versions, connected Editors.",
                    object_schema(vec![], &[]),
                ),
                (
                    "unity.projects",
                    "The Unity Hub project list, as the unity CLI reports it (read-class).",
                    object_schema(vec![], &[]),
                ),
                (
                    "unity.inspect",
                    "Inspect one Unity project (read-class): its declared Editor version, the Editor binary that serves it, and the scene census under Assets.",
                    object_schema(vec![("project", project_prop.clone())], &["project"]),
                ),
                (
                    "unity.run_method",
                    "Run one public static Editor method in batchmode and return the Editor log tail with the exit code. Judge the run by its log and declared outputs first: on this host an Editor that finished its work can still crash in its own shutdown path. The CLI's command/eval verbs are deliberately not wrapped.",
                    object_schema(
                        vec![
                            ("project", project_prop),
                            (
                                "method",
                                json!({"type": "string", "description": "Dotted method path (Class.Method); identifier characters and dots only — anything else refuses before an Editor starts."}),
                            ),
                            (
                                "log_file",
                                json!({"type": "string", "description": "Optional Editor log path (default: <project>/seahawk-run.log)."}),
                            ),
                        ],
                        &["project", "method"],
                    ),
                ),
            ],
            crate::model::unity_class,
        )
    }

    /// The Godot adapter's tools (generalization, 2026-11-24),
    /// listed only when a `[godot]` section is configured.
    fn godot_tools() -> Vec<Tool> {
        let project_prop = json!({"type": "string", "description": "Absolute Godot project path (the directory holding project.godot)."});
        adapter_toolset(
            vec![
                (
                    "godot.status",
                    "Godot adapter status (read-class): the configured binary and the engine version it reports.",
                    object_schema(vec![], &[]),
                ),
                (
                    "godot.inspect",
                    "Inspect one Godot project (read-class): name, main scene, and feature set from project.godot, plus a bounded scene/script census. Without a project argument, answers godot.status.",
                    object_schema(vec![("project", project_prop.clone())], &[]),
                ),
                (
                    "godot.run_script",
                    "Run one GDScript (extends SceneTree or MainLoop) headless inside its project and return its stdout/stderr tails with the exit code. The script must live inside the project: a path escaping the project refuses before the engine starts.",
                    object_schema(
                        vec![
                            ("project", project_prop),
                            (
                                "script",
                                json!({"type": "string", "description": "The .gd script to run, absolute or project-relative."}),
                            ),
                        ],
                        &["project", "script"],
                    ),
                ),
            ],
            crate::model::godot_class,
        )
    }

    /// The generic-GUI floor's tools (generalization,
    /// 2026-11-24), listed only when a `[floor]` section is
    /// configured. The floor serves applications with no
    /// scripting API; its declaration (target.list) states its
    /// limits: no execution, no state beyond what the window
    /// list and screenshots show.
    fn floor_tools() -> Vec<Tool> {
        adapter_toolset(
            vec![
                (
                    "gui.floor_windows",
                    "Generic-GUI floor: the Wayland session's window list (read-class) — address, class, title, workspace, geometry, focus, from hyprctl. For applications with no scripting API.",
                    object_schema(vec![], &[]),
                ),
                (
                    "gui.floor_screenshot",
                    "Generic-GUI floor: a screenshot of the whole session, or of one window's rectangle when address is given (read-class). Returns the PNG as an image block with its SHA-256.",
                    object_schema(
                        vec![(
                            "address",
                            json!({"type": "string", "description": "Optional window address from gui.floor_windows."}),
                        )],
                        &[],
                    ),
                ),
                (
                    "gui.floor_act",
                    "Generic-GUI floor: inject one input action with ydotool. Vocabulary: focus (click a window's centre by address), click / double_click (absolute x/y), key (ydotool key tokens), type (text). No scroll and no drag at the floor, by declaration.",
                    object_schema(
                        vec![
                            (
                                "action",
                                json!({"type": "string", "enum": ["focus", "click", "double_click", "key", "type"], "description": "The input action."}),
                            ),
                            (
                                "address",
                                json!({"type": "string", "description": "Window address (focus)."}),
                            ),
                            (
                                "x",
                                json!({"type": "integer", "description": "Absolute session x (click, double_click)."}),
                            ),
                            (
                                "y",
                                json!({"type": "integer", "description": "Absolute session y (click, double_click)."}),
                            ),
                            (
                                "keys",
                                json!({"type": "string", "description": "ydotool keycodes in <keycode>:<pressed> form, whitespace-separated (key). Raw keycodes only: this ydotool build silently ignores symbolic names, so they refuse seahawk_bad_arguments. Example: \"28:1 28:0\" is Enter."}),
                            ),
                            (
                                "text",
                                json!({"type": "string", "description": "Text to type (type)."}),
                            ),
                        ],
                        &["action"],
                    ),
                ),
            ],
            crate::model::floor_class,
        )
    }

    /// Runs one Unity/Godot/floor call: the `blender_call`
    /// skeleton (canonical lookup, compiled-in class, the
    /// shared `decide()` gate, op-logged refusals) over the
    /// target adapters. `family` is "unity", "godot", or
    /// "floor" and selects the name table, the class lookup,
    /// and the configured adapter.
    async fn adapter_call(
        &self,
        family: &str,
        name: &str,
        args: &Value,
        meta: &Map<String, Value>,
    ) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let refuse = |code: &str, message: &str, class: Option<ToolClass>| {
            self.oplog.record_with(
                name,
                class.map(|c| c.as_str()),
                Some(args),
                &format!("refused:{code}"),
                Some(elapsed()),
                None,
                LogExtra::default(),
            );
            typed_refusal(code, message)
        };
        let names: Vec<&'static str> = match family {
            "unity" => crate::model::unity_tool_names(),
            "godot" => crate::model::godot_tool_names(),
            _ => crate::model::floor_tool_names(),
        };
        let Some(canonical) = names
            .into_iter()
            .find(|tool| tool.eq_ignore_ascii_case(name))
        else {
            return Ok(refuse(
                codes::UNKNOWN_TOOL,
                &format!("unknown {family} tool {name:?}"),
                None,
            ));
        };
        let class = match family {
            "unity" => self.config.unity_class_of(canonical),
            "godot" => self.config.godot_class_of(canonical),
            _ => self.config.floor_class_of(canonical),
        }
        .expect("adapter table names always classify");
        let (toolset, short_name) = crate::model::split_name(canonical);
        let record = ToolRecord {
            name: canonical.to_string(),
            toolset,
            short_name,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            class,
        };
        let operator_token_ok = self.config.operator_token_digest.as_ref().is_some_and(|d| {
            meta.get(META_OPERATOR_TOKEN)
                .and_then(Value::as_str)
                .is_some_and(|token| token_matches(token, d))
        });
        if let Decision::Refuse { code, message } = policy::decide(
            &ToolKnowledge::Classified(&record),
            &self.config,
            operator_token_ok,
            args,
        ) {
            return Ok(refuse(code, &message, Some(class)));
        }
        let configured = match family {
            "unity" => self.unity.is_some(),
            "godot" => self.godot.is_some(),
            _ => self.floor.is_some(),
        };
        if !configured {
            return Ok(refuse(
                codes::TARGET_UNAVAILABLE,
                &format!(
                    "the {family} adapter is not configured on this broker \
                     (no [{family}] section)"
                ),
                Some(class),
            ));
        }
        let unity = self.unity.clone();
        let godot = self.godot.clone();
        let floor = self.floor.clone();
        let args_owned = args.clone();
        let outcome = tokio::task::spawn_blocking(move || -> TargetResult<Value> {
            let missing = || {
                TargetError::unavailable(format!(
                    "{canonical} adapter missing (the handler checked configuration)"
                ))
            };
            match canonical {
                "unity.status" => unity.as_deref().ok_or_else(missing)?.attach(),
                "unity.projects" => unity.as_deref().ok_or_else(missing)?.projects(),
                "unity.inspect" => unity.as_deref().ok_or_else(missing)?.inspect(&args_owned),
                "unity.run_method" => unity
                    .as_deref()
                    .ok_or_else(missing)?
                    .execute("run_method", &args_owned),
                "godot.status" => godot.as_deref().ok_or_else(missing)?.attach(),
                "godot.inspect" => godot.as_deref().ok_or_else(missing)?.inspect(&args_owned),
                "godot.run_script" => godot
                    .as_deref()
                    .ok_or_else(missing)?
                    .execute("run_script", &args_owned),
                "gui.floor_windows" => floor.as_deref().ok_or_else(missing)?.inspect(&args_owned),
                "gui.floor_screenshot" => {
                    floor.as_deref().ok_or_else(missing)?.observe(&args_owned)
                }
                "gui.floor_act" => floor.as_deref().ok_or_else(missing)?.actuate(&args_owned),
                _ => Err(TargetError::new(
                    codes::UNKNOWN_TOOL,
                    format!("no adapter dispatch for {canonical}"),
                )),
            }
        })
        .await
        .map_err(|e| McpError::internal_error(format!("adapter worker join: {e}"), None))?;
        match outcome {
            Ok(result) => {
                self.oplog.record_with(
                    canonical,
                    Some(class.as_str()),
                    Some(args),
                    "ok",
                    Some(elapsed()),
                    None,
                    LogExtra::default(),
                );
                if canonical == "gui.floor_screenshot" {
                    // The frame rides as an image content block;
                    // the JSON payload keeps its digest and
                    // geometry (the vision tools' shape).
                    let image = result
                        .get("image_base64")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(image) = image {
                        let mut payload = result;
                        if let Some(object) = payload.as_object_mut() {
                            object.remove("image_base64");
                        }
                        let mut result = CallToolResult::success(vec![
                            ContentBlock::image(image, "image/png"),
                            ContentBlock::text(
                                serde_json::to_string(&payload)
                                    .unwrap_or_else(|_| payload.to_string()),
                            ),
                        ]);
                        result.structured_content = Some(payload);
                        return Ok(result);
                    }
                }
                Ok(json_result(&result))
            }
            Err(error) => Ok(refuse(error.code, &error.message, Some(class))),
        }
    }

    async fn surface_snapshot(&self) -> Option<Surface> {
        let downstream = self.downstream.clone();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || downstream.surface(&config).ok())
            .await
            .ok()
            .flatten()
    }

    /// Snapshots of every stdio downstream that currently
    /// answers, building surfaces on first use. Downstreams
    /// that refuse (down / era-refused) are skipped here and
    /// reported by the surface census.
    async fn stdio_snapshots(&self) -> Vec<crate::stddown::StdioSnapshot> {
        let registry = self.stdio.clone();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            registry
                .iter()
                .filter_map(|downstream| downstream.surface(&config).ok())
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// The stdio section of the surface census: per-downstream
    /// state, negotiated era, classified tools, and withheld
    /// (unclassified) names — or the standing failure, named.
    /// `None` when no `[[stdio]]` downstream is configured, so
    /// the census payload is byte-identical for deployments
    /// without the kind.
    async fn stdio_census(&self, refresh: bool) -> Option<Value> {
        if self.stdio.is_empty() {
            return None;
        }
        let registry = self.stdio.clone();
        let config = self.config.clone();
        let entries = tokio::task::spawn_blocking(move || {
            registry
                .iter()
                .map(|downstream| {
                    let status = downstream.status();
                    // A plain census read never spawns: with
                    // refresh unset it reports the cached
                    // surface when one exists and the standing
                    // status otherwise. Only an explicit
                    // refresh (or a serving list/call) builds.
                    let built = if refresh {
                        downstream.refresh(&config)
                    } else {
                        match downstream.peek() {
                            Some(snapshot) => Ok(snapshot),
                            None => {
                                let mut entry = json!({
                                    "id": status.id,
                                    "state": status.state,
                                    "era": status.era,
                                    "restarts_used": status.restarts_used,
                                    "tools": [],
                                    "unclassified_withheld": [],
                                });
                                if let Some(failure) = status.failure {
                                    entry["failure"] = json!(failure);
                                }
                                return entry;
                            }
                        }
                    };
                    match built {
                        Ok(snapshot) => json!({
                            "id": status.id,
                            "state": status.state,
                            "era": snapshot.era,
                            "restarts_used": status.restarts_used,
                            "tools": snapshot.surface.tools.iter().map(|t| {
                                json!({"name": t.name, "class": t.class.as_str()})
                            }).collect::<Vec<_>>(),
                            "unclassified_withheld": snapshot.surface.unclassified_names,
                        }),
                        Err(error) => json!({
                            "id": status.id,
                            "state": status.state,
                            "era": status.era,
                            "restarts_used": status.restarts_used,
                            "tools": [],
                            "unclassified_withheld": [],
                            "failure": error.to_string(),
                        }),
                    }
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        Some(Value::Array(entries))
    }

    /// Assemble the dashboard payload at resource-read time:
    /// the broker status (the exact value `seahawk_status`
    /// returns as its structured content), a fresh downstream
    /// surface census grouped by toolset with per-class counts,
    /// and the recent op-log entries. The census attempt is the
    /// read's deliberate bound: one downstream surface build
    /// (cached by the downstream client after the first build);
    /// when the downstream is unavailable the surface is `null`
    /// and the dashboard renders the broker half with the
    /// outage stated, never a partial or stale census.
    async fn dashboard_payload(&self) -> Value {
        let status = self
            .status_result()
            .structured_content
            .unwrap_or_else(|| json!({}));
        let surface = match self.surface_snapshot().await {
            Some(surface) => {
                let mut toolsets: Vec<Value> = Vec::new();
                for tool in &surface.tools {
                    let entry = toolsets.iter_mut().find(|entry: &&mut Value| {
                        entry["name"].as_str() == Some(tool.toolset.as_str())
                    });
                    let entry = match entry {
                        Some(entry) => entry,
                        None => {
                            toolsets.push(json!({
                                "name": tool.toolset,
                                "total": 0,
                                "read": 0,
                                "write": 0,
                                "actuate": 0,
                                "execute": 0,
                            }));
                            toolsets.last_mut().expect("just pushed")
                        }
                    };
                    entry["total"] = json!(entry["total"].as_u64().unwrap_or(0) + 1);
                    entry[tool.class.as_str()] =
                        json!(entry[tool.class.as_str()].as_u64().unwrap_or(0) + 1);
                }
                toolsets.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                json!({
                    "counts": {
                        "read": surface.count(ToolClass::Read),
                        "write": surface.count(ToolClass::Write),
                        "actuate": surface.count(ToolClass::Actuate),
                        "execute": surface.count(ToolClass::Execute),
                    },
                    "toolsets": toolsets,
                    "skipped_toolsets": surface.skipped_toolsets,
                    "unclassified_withheld": surface.unclassified_names,
                })
            }
            None => Value::Null,
        };
        let entries = self.oplog.read_recent(20);
        json!({
            "status": status,
            "surface": surface,
            "oplog": {"entries": entries},
            "generated_by": "seahawk broker-dashboard (MCP Apps)",
        })
    }

    fn status_result(&self) -> CallToolResult {
        let gui_apps: Vec<Value> = self
            .config
            .gui_apps
            .iter()
            .map(|app| {
                json!({
                    "name": app.name,
                    "display_name": app.display_name,
                    "observe_tool": app.observe_tool(),
                    "actuate_tool": app.actuate_tool(),
                    "actuate_enabled": self.config.actuate_is_enabled(&app.actuate_tool()),
                })
            })
            .collect();
        let payload = json!({
            "server": "seahawk",
            "version": env!("CARGO_PKG_VERSION"),
            "downstream_url": self.downstream.url(),
            "downstream_surface_built": self.downstream.has_surface(),
            "operator_token_configured": self.config.operator_token_digest.is_some(),
            "execute_enabled": self.config.execute_enabled.iter().collect::<Vec<_>>(),
            "actuate_enabled": self.config.actuate_enabled.iter().collect::<Vec<_>>(),
            "gui_apps": gui_apps,
            "vision": {
                "grounder": match self.config.vision.route {
                    VisionRoute::Ollama => "ollama",
                    VisionRoute::Agent => "agent",
                    VisionRoute::None => "none",
                },
                "ollama_url": (self.config.vision.route == VisionRoute::Ollama)
                    .then(|| self.config.vision.ollama_url.clone()),
                "ollama_model": (self.config.vision.route == VisionRoute::Ollama)
                    .then(|| self.config.vision.ollama_model.clone()),
                "grounder_ready": self.vision.grounder_ready(),
                "min_confidence": self.config.vision.min_confidence,
                "frames_stored": self.vision.lock_frames().len(),
            },
            "tooling": self.config.tooling.iter().map(|entry| json!({
                "id": entry.id.as_str(),
                "command": entry.command,
            })).collect::<Vec<_>>(),
            "feedback": {
                "max_files": self.config.feedback.max_files,
                "max_iterations_per_episode": self.config.feedback.max_iterations_per_episode,
                "episode_window_secs": self.config.feedback.episode_window_secs,
                "project_roots": self.config.feedback.project_roots.iter()
                    .map(|root| root.display().to_string()).collect::<Vec<_>>(),
            },
            "blender_provider": {
                "configured": self.config.blender.is_some(),
                "url": self.config.blender.as_ref().map(|b| b.url.clone()),
                "expected_blender": self.config.blender.as_ref()
                    .map(|b| b.expected_blender.clone()),
                "reported_version": self.blender.as_ref()
                    .and_then(|client| client.reported_version()),
            },
            "targets": self.targets.declarations(),
            "class_overrides": self.config.class_overrides.len(),
            "oplog_path": self.oplog.path().display().to_string(),
            "tool_profile": self.config.tool_profile.spec_string(),
            "oplog_write_failures": self.oplog.write_failures(),
        });
        json_result(&payload)
    }

    async fn surface_result(&self, refresh: bool) -> CallToolResult {
        let downstream = self.downstream.clone();
        let config = self.config.clone();
        let built = tokio::task::spawn_blocking(move || {
            if refresh {
                downstream.refresh(&config)
            } else {
                downstream.surface(&config)
            }
        })
        .await;
        match built {
            Ok(Ok(surface)) => {
                let tools: Vec<Value> = surface
                    .tools
                    .iter()
                    .map(|t| json!({"name": t.name, "class": t.class.as_str()}))
                    .collect();
                let mut payload = json!({
                    "tools": tools,
                    "counts": {
                        "read": surface.count(ToolClass::Read),
                        "write": surface.count(ToolClass::Write),
                        "actuate": surface.count(ToolClass::Actuate),
                        "execute": surface.count(ToolClass::Execute),
                    },
                    "skipped_toolsets": surface.skipped_toolsets,
                    "unclassified_withheld": surface.unclassified_names,
                });
                if let Some(stdio) = self.stdio_census(refresh).await {
                    payload["stdio"] = stdio;
                }
                json_result(&payload)
            }
            Ok(Err(error)) => typed_refusal(
                codes::DOWNSTREAM_UNAVAILABLE,
                &format!(
                    "downstream editor server at {} is unavailable: {error}",
                    self.downstream.url()
                ),
            ),
            Err(join) => typed_refusal(
                codes::DOWNSTREAM_UNAVAILABLE,
                &format!("surface build task failed: {join}"),
            ),
        }
    }

    fn brokered_call(
        &self,
        name: &str,
        arguments: Value,
        operator_token: Option<String>,
    ) -> CallToolResult {
        let surface = match self.downstream.surface(&self.config) {
            Ok(surface) => surface,
            Err(error) => {
                self.oplog.record(
                    name,
                    None,
                    Some(&arguments),
                    &format!("refused:{}", codes::DOWNSTREAM_UNAVAILABLE),
                    None,
                    Some(&error.to_string()),
                );
                return typed_refusal(
                    codes::DOWNSTREAM_UNAVAILABLE,
                    &format!(
                        "downstream editor server at {} is unavailable: {error}",
                        self.downstream.url()
                    ),
                );
            }
        };
        let knowledge;
        let record = surface.find(name);
        match record {
            Some(record) => knowledge = ToolKnowledge::Classified(record),
            None => {
                if surface
                    .unclassified_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(name))
                {
                    knowledge = ToolKnowledge::Unclassified;
                } else {
                    let Decision::Refuse { code, message } = policy::unknown_tool(name) else {
                        unreachable!()
                    };
                    self.oplog.record(
                        name,
                        None,
                        Some(&arguments),
                        &format!("refused:{code}"),
                        None,
                        None,
                    );
                    return typed_refusal(code, &message);
                }
            }
        }
        let operator_ok = match (&operator_token, &self.config.operator_token_digest) {
            (Some(token), Some(digest)) => token_matches(token, digest),
            _ => false,
        };
        match policy::decide(&knowledge, &self.config, operator_ok, &arguments) {
            Decision::Refuse { code, message } => {
                let class = match &knowledge {
                    ToolKnowledge::Classified(record) => Some(record.class.as_str()),
                    ToolKnowledge::Unclassified => None,
                };
                self.oplog.record(
                    name,
                    class,
                    Some(&arguments),
                    &format!("refused:{code}"),
                    None,
                    None,
                );
                typed_refusal(code, &message)
            }
            Decision::Allow => {
                let ToolKnowledge::Classified(record) = knowledge else {
                    unreachable!("decide allows only classified tools")
                };
                let (toolset, short_name, class) = (
                    record.toolset.clone(),
                    record.short_name.clone(),
                    record.class.as_str(),
                );
                let started = Instant::now();
                match self.downstream.call_tool(&toolset, &short_name, &arguments) {
                    Ok(value) => {
                        let downstream_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let is_error = value
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        self.oplog.record(
                            name,
                            Some(class),
                            Some(&arguments),
                            if is_error { "error" } else { "ok" },
                            Some(downstream_ms),
                            None,
                        );
                        convert_downstream_result(value)
                    }
                    Err(error) => {
                        let downstream_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        self.oplog.record(
                            name,
                            Some(class),
                            Some(&arguments),
                            "error",
                            Some(downstream_ms),
                            Some(&error.to_string()),
                        );
                        typed_refusal(
                            codes::DOWNSTREAM_UNAVAILABLE,
                            &format!("downstream call failed: {error}"),
                        )
                    }
                }
            }
        }
    }

    /// One call to a stdio downstream tool. The gate is
    /// decide(), exactly as for brokered (Epic) tools: the
    /// record comes from the downstream's own discovered
    /// surface, classified by operator policy only; unclassified
    /// names refuse as unclassified; execute/actuate run the
    /// two-key rule. Every outcome lands in the one op log.
    fn stdio_call(
        &self,
        name: &str,
        arguments: Value,
        operator_token: Option<String>,
    ) -> CallToolResult {
        // The id is the single segment after the `stdio.`
        // prefix (ids are identifier-safe, never dotted); the
        // tool's own name may carry further dots and is matched
        // against the discovered surface whole.
        let lower = name.to_lowercase();
        let id = lower
            .strip_prefix("stdio.")
            .and_then(|rest| rest.split('.').next())
            .unwrap_or("");
        let Some(handle) = self.stdio.get(id) else {
            let Decision::Refuse { code, message } = policy::unknown_tool(name) else {
                unreachable!()
            };
            self.oplog.record(
                name,
                None,
                Some(&arguments),
                &format!("refused:{code}"),
                None,
                None,
            );
            return typed_refusal(code, &message);
        };
        let snapshot = match handle.surface(&self.config) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let code = stdio_error_code(&error);
                self.oplog.record(
                    name,
                    None,
                    Some(&arguments),
                    &format!("refused:{code}"),
                    None,
                    Some(&error.to_string()),
                );
                return typed_refusal(
                    code,
                    &format!("stdio downstream {id:?} is unavailable: {error}"),
                );
            }
        };
        let knowledge;
        let record = snapshot.surface.find(name);
        match record {
            Some(record) => knowledge = ToolKnowledge::Classified(record),
            None => {
                if snapshot
                    .surface
                    .unclassified_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(name))
                {
                    knowledge = ToolKnowledge::Unclassified;
                } else {
                    let Decision::Refuse { code, message } = policy::unknown_tool(name) else {
                        unreachable!()
                    };
                    self.oplog.record(
                        name,
                        None,
                        Some(&arguments),
                        &format!("refused:{code}"),
                        None,
                        None,
                    );
                    return typed_refusal(code, &message);
                }
            }
        }
        let operator_ok = match (&operator_token, &self.config.operator_token_digest) {
            (Some(token), Some(digest)) => token_matches(token, digest),
            _ => false,
        };
        match policy::decide(&knowledge, &self.config, operator_ok, &arguments) {
            Decision::Refuse { code, message } => {
                let class = match &knowledge {
                    ToolKnowledge::Classified(record) => Some(record.class.as_str()),
                    ToolKnowledge::Unclassified => None,
                };
                self.oplog.record(
                    name,
                    class,
                    Some(&arguments),
                    &format!("refused:{code}"),
                    None,
                    None,
                );
                typed_refusal(code, &message)
            }
            Decision::Allow => {
                let ToolKnowledge::Classified(record) = knowledge else {
                    unreachable!("decide allows only classified tools")
                };
                let (short_name, class) = (record.short_name.clone(), record.class.as_str());
                let started = Instant::now();
                match handle.call_tool(&short_name, &arguments) {
                    Ok(value) => {
                        let downstream_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let is_error = value
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        self.oplog.record(
                            name,
                            Some(class),
                            Some(&arguments),
                            if is_error { "error" } else { "ok" },
                            Some(downstream_ms),
                            None,
                        );
                        convert_downstream_result(value)
                    }
                    Err(error) => {
                        let downstream_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let code = stdio_error_code(&error);
                        self.oplog.record(
                            name,
                            Some(class),
                            Some(&arguments),
                            &format!("refused:{code}"),
                            Some(downstream_ms),
                            Some(&error.to_string()),
                        );
                        typed_refusal(
                            code,
                            &format!("stdio downstream {id:?} call failed: {error}"),
                        )
                    }
                }
            }
        }
    }

    /// One S4 observe under a freshness demand (stale-frame cure):
    /// captures until the served frame's digest satisfies the
    /// demand or the deadline passes, then fails with
    /// `seahawk_stale_frame`. Frame-less outcomes (windows/state)
    /// carry nothing freshness can judge and are served as-is.
    async fn observe_fresh(
        &self,
        app: &GuiApp,
        args: &Value,
        req: &crate::freshness::FreshnessRequest,
    ) -> Result<(ObserveOutcome, Option<crate::freshness::FreshnessReport>), GuiError> {
        let deadline = Instant::now() + Duration::from_millis(req.deadline_ms);
        loop {
            let gui = self.gui.clone();
            let capture_app = app.clone();
            let backend_args = args.clone();
            let outcome =
                tokio::task::spawn_blocking(move || gui.observe(&capture_app, &backend_args))
                    .await
                    .map_err(|j| GuiError::failed(format!("observe task failed: {j}")))??;
            let Some(frame) = &outcome.frame else {
                return Ok((outcome, None));
            };
            let digest = frame.digest();
            let report = self.freshness.register(&app.name, &digest);
            if req.satisfied_by(&digest) {
                return Ok((outcome, Some(report)));
            }
            if Instant::now() >= deadline {
                return Err(req.stale_error(&app.name, &digest));
            }
            tokio::time::sleep(Duration::from_millis(crate::freshness::FRESH_POLL_MS)).await;
        }
    }

    /// One call to a registered GUI application (S4). The class
    /// gate is decide(), exactly as for brokered tools: observe is
    /// read (agent token suffices — the guard already checked it),
    /// actuate and sequence run the actuate two-key rule. Backend
    /// work is blocking X11 I/O and runs on `spawn_blocking`.
    async fn gui_call(
        &self,
        app: &GuiApp,
        kind: GuiToolKind,
        arguments: Value,
        operator_token: Option<String>,
    ) -> CallToolResult {
        let tool_name = match kind {
            GuiToolKind::Observe => app.observe_tool(),
            GuiToolKind::Actuate => app.actuate_tool(),
            GuiToolKind::Sequence => app.sequence_tool(),
        };
        // Actuate-class covers both actuate and sequence: the
        // two-key rule (policy enablement + operator token)
        // governs any call that delivers input.
        let actuate = kind != GuiToolKind::Observe;
        let (toolset, short_name) = crate::model::split_name(&tool_name);
        let class = if actuate {
            ToolClass::Actuate
        } else {
            ToolClass::Read
        };
        let record = ToolRecord {
            name: tool_name.clone(),
            toolset,
            short_name,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            class,
        };
        let operator_ok = match (&operator_token, &self.config.operator_token_digest) {
            (Some(token), Some(digest)) => token_matches(token, digest),
            _ => false,
        };
        if let Decision::Refuse { code, message } = policy::decide(
            &ToolKnowledge::Classified(&record),
            &self.config,
            operator_ok,
            &arguments,
        ) {
            self.oplog.record(
                &tool_name,
                Some(class.as_str()),
                Some(&arguments),
                &format!("refused:{code}"),
                None,
                None,
            );
            return typed_refusal(code, &message);
        }
        let gui = self.gui.clone();
        let app_name_owned = app.name.clone();
        let app = app.clone();
        let backend_args = arguments.clone();
        let started = Instant::now();
        // Stale-frame cure: a freshness demand applies to observe
        // calls only. Actuate and sequence ignore the freshness
        // arguments; their frames (pre/post, and for a sequence
        // every checkpoint) register in the ledger below, which
        // is the evidence its callers (and later observes) build on.
        let mut freq = if actuate {
            None
        } else {
            match crate::freshness::FreshnessRequest::parse(&arguments) {
                Ok(r) => r,
                Err(e) => {
                    return self.error_logged(
                        &tool_name,
                        Some(class.as_str()),
                        &arguments,
                        Some(elapsed_ms(started)),
                        &e,
                    );
                }
            }
        };
        if let Some(req) = &mut freq {
            let baseline = self.freshness.last_digest(&app.name);
            req.resolve_baseline(baseline);
        }
        let mut freshness_report: Option<crate::freshness::FreshnessReport> = None;
        let joined = if let (false, Some(req)) = (actuate, &freq) {
            match self.observe_fresh(&app, &arguments, req).await {
                Ok((outcome, report)) => {
                    freshness_report = report;
                    Ok(Ok(GuiOutcome::Observed(outcome)))
                }
                Err(e) => Ok(Err(e)),
            }
        } else {
            tokio::task::spawn_blocking(move || match kind {
                GuiToolKind::Actuate => gui.actuate(&app, &backend_args).map(GuiOutcome::Actuated),
                GuiToolKind::Sequence => {
                    gui.sequence(&app, &backend_args).map(GuiOutcome::Sequenced)
                }
                GuiToolKind::Observe => gui.observe(&app, &backend_args).map(GuiOutcome::Observed),
            })
            .await
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match joined {
            Ok(Ok(GuiOutcome::Observed(outcome))) => {
                let ObserveOutcome {
                    frame,
                    mut payload,
                    target,
                } = outcome;
                let (log_extra, result) = match frame {
                    Some(frame) => {
                        use base64::Engine as _;
                        // Stale-frame cure: register the served
                        // frame (a freshness-demanding call already
                        // registered its own) and attach the
                        // freshness evidence to the payload, so a
                        // repeat is visible as a repeat.
                        let report = match freshness_report {
                            Some(r) => r,
                            None => self.freshness.register(&app_name_owned, &frame.digest()),
                        };
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("freshness".to_string(), report.to_json());
                        }
                        let extra = LogExtra {
                            frame_sha256: Some(frame.digest()),
                            frame_width: Some(frame.width),
                            frame_height: Some(frame.height),
                            target,
                            ..Default::default()
                        };
                        let summary = format!(
                            "screenshot of {} ({}x{}, sha256 {}): see image content",
                            payload
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                            frame.width,
                            frame.height,
                            frame.digest(),
                        );
                        let mut result = CallToolResult::success(vec![
                            ContentBlock::image(
                                base64::engine::general_purpose::STANDARD.encode(&frame.png),
                                "image/png",
                            ),
                            ContentBlock::text(summary),
                        ]);
                        result.structured_content = Some(payload);
                        (extra, result)
                    }
                    None => (
                        LogExtra {
                            target,
                            ..Default::default()
                        },
                        json_result(&payload),
                    ),
                };
                self.oplog.record_with(
                    &tool_name,
                    Some(class.as_str()),
                    Some(&arguments),
                    "ok",
                    Some(elapsed_ms),
                    None,
                    log_extra,
                );
                result
            }
            Ok(Ok(GuiOutcome::Actuated(outcome))) => {
                let ActuateOutcome {
                    pre,
                    post,
                    target,
                    detail,
                } = outcome;
                // Stale-frame cure: actuation frames register too,
                // so a later observe's freshness baseline and
                // repeat linkage cover the whole session.
                // Pool/swallow cure: the reports are also surfaced
                // in the result payload, so a caller can see the
                // bracket frames' repeat linkage (capture sequence,
                // first-seen, same-digest count) without waiting
                // for the next observe to reveal it.
                let pre_report = self.freshness.register(&app_name_owned, &pre.digest());
                let post_report = post.as_ref().map(|post_frame| {
                    self.freshness
                        .register(&app_name_owned, &post_frame.digest())
                });
                let mut payload = detail;
                if let Some(object) = payload.as_object_mut() {
                    object.insert("app".to_string(), json!(app_name_owned));
                    object.insert("pre_sha256".to_string(), json!(pre.digest()));
                    object.insert("pre_freshness".to_string(), pre_report.to_json());
                    object.insert(
                        "post_sha256".to_string(),
                        json!(post.as_ref().map(Frame::digest)),
                    );
                    if let Some(post_report) = post_report {
                        object.insert("post_freshness".to_string(), post_report.to_json());
                    }
                    if post.is_none() {
                        object.insert("post_screenshot_failed".to_string(), json!(true));
                    }
                }
                self.oplog.record_with(
                    &tool_name,
                    Some(class.as_str()),
                    Some(&arguments),
                    "ok",
                    Some(elapsed_ms),
                    None,
                    LogExtra {
                        pre_sha256: Some(pre.digest()),
                        post_sha256: post.as_ref().map(Frame::digest),
                        target: Some(target),
                        ..Default::default()
                    },
                );
                json_result(&payload)
            }
            Ok(Ok(GuiOutcome::Sequenced(outcome))) => {
                let SequenceOutcome {
                    pre,
                    post,
                    target,
                    mut detail,
                    checkpoints,
                } = outcome;
                // Freshness: the bracketing frames and every
                // checkpoint frame register in order, so the
                // ledger covers the checkpoints exactly as it
                // covers any served capture — a repeated
                // checkpoint frame is visible as a repeat, with
                // its evidence attached to its report entry.
                self.freshness.register(&app_name_owned, &pre.digest());
                let mut checkpoint_reports: Vec<Option<crate::freshness::FreshnessReport>> =
                    Vec::with_capacity(checkpoints.len());
                for checkpoint in &checkpoints {
                    checkpoint_reports.push(
                        checkpoint
                            .frame
                            .as_ref()
                            .map(|frame| self.freshness.register(&app_name_owned, &frame.digest())),
                    );
                }
                if let Some(post_frame) = &post {
                    self.freshness
                        .register(&app_name_owned, &post_frame.digest());
                }
                if let Some(entries) = detail.get_mut("checkpoints").and_then(Value::as_array_mut) {
                    for (entry, report) in entries.iter_mut().zip(checkpoint_reports.iter()) {
                        if let (Some(entry), Some(report)) = (entry.as_object_mut(), report) {
                            entry.insert("freshness".to_string(), report.to_json());
                        }
                    }
                }
                let mut payload = detail;
                if let Some(object) = payload.as_object_mut() {
                    object.insert("app".to_string(), json!(app_name_owned));
                    object.insert("pre_sha256".to_string(), json!(pre.digest()));
                    object.insert(
                        "post_sha256".to_string(),
                        json!(post.as_ref().map(Frame::digest)),
                    );
                    if post.is_none() {
                        object.insert("post_screenshot_failed".to_string(), json!(true));
                    }
                }
                self.oplog.record_with(
                    &tool_name,
                    Some(class.as_str()),
                    Some(&arguments),
                    "ok",
                    Some(elapsed_ms),
                    None,
                    LogExtra {
                        pre_sha256: Some(pre.digest()),
                        post_sha256: post.as_ref().map(Frame::digest),
                        target: Some(target),
                        ..Default::default()
                    },
                );
                json_result(&payload)
            }
            Ok(Err(error)) => {
                self.oplog.record(
                    &tool_name,
                    Some(class.as_str()),
                    Some(&arguments),
                    "error",
                    Some(elapsed_ms),
                    Some(&error.message),
                );
                typed_refusal(error.code, &error.message)
            }
            Err(join) => {
                self.oplog.record(
                    &tool_name,
                    Some(class.as_str()),
                    Some(&arguments),
                    "error",
                    Some(elapsed_ms),
                    Some(&format!("gui task failed: {join}")),
                );
                typed_refusal(
                    codes::GUI_ACTION_FAILED,
                    &format!("gui task failed: {join}"),
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// S5 vision handlers
// ---------------------------------------------------------------------------

/// Which grounding route a call uses: the broker's local vision
/// model, or the calling agent answering through the ticket
/// protocol.
#[derive(Clone, Copy, Eq, PartialEq)]
enum GroundRoute {
    Local,
    Agent,
}

impl GroundRoute {
    fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Agent => "agent",
        }
    }
}

/// One completed act-verified attempt (actuation + verification),
/// for the result payload and the mismatch evidence.
struct AttemptRecord {
    attempt: u32,
    point: (i32, i32),
    confidence: Option<f64>,
    route: Option<&'static str>,
    /// C1: the grounded element bounds for this attempt, when
    /// the grounder supplied them.
    bbox: Option<vision::PixelBBox>,
    /// C4: the window this attempt resolved, recorded BEFORE
    /// the action's effects are judged — a retarget (a spawned
    /// render window, a focus change) is visible in the record.
    window_id: u32,
    window_title: String,
    pre_sha256: String,
    post_sha256: String,
    checks: Vec<CheckOutcome>,
}

impl AttemptRecord {
    fn to_json(&self) -> Value {
        json!({
            "attempt": self.attempt,
            "point": {"x": self.point.0, "y": self.point.1},
            "confidence": self.confidence,
            "route": self.route,
            "bbox": self.bbox.map(|bbox| bbox.to_json()),
            "window_id": self.window_id,
            "window_title": self.window_title,
            "pre_sha256": self.pre_sha256,
            "post_sha256": self.post_sha256,
            "checks": self.checks,
        })
    }
}

/// How an act-verified run ended.
enum ActVerifiedEnd {
    Verified {
        attempts: Vec<AttemptRecord>,
        post_frame: Frame,
        window: WindowInfo,
    },
    Mismatch {
        attempts: Vec<AttemptRecord>,
    },
    Failed(GuiError),
}

fn window_json(window: &WindowInfo) -> Value {
    json!({
        "id": window.id,
        "title": window.title,
        "x": window.x,
        "y": window.y,
        "width": window.width,
        "height": window.height,
        "focused": window.focused,
    })
}

/// A success result carrying a frame: image block + text summary,
/// structured payload attached (the gui_call screenshot shape).
/// Builds an object input schema from (name, spec) pairs and
/// a required list — the shape the estate-authored adapter
/// tool constructors (Unity, Godot, the floor) share.
fn object_schema(props: Vec<(&str, Value)>, required: &[&str]) -> Arc<Map<String, Value>> {
    let mut map = Map::new();
    map.insert("type".to_string(), json!("object"));
    let mut properties = Map::new();
    for (name, spec) in props {
        properties.insert(name.to_string(), spec);
    }
    map.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        map.insert("required".to_string(), json!(required));
    }
    Arc::new(map)
}

/// One adapter tool spec: (name, description, input schema).
type AdapterToolSpec = (&'static str, &'static str, Arc<Map<String, Value>>);

/// Maps adapter (name, description, schema) specs to tools
/// with class-derived annotations — the `blender_tools`
/// discipline, shared by the Unity, Godot, and floor
/// constructors: reads are read-only/idempotent, everything
/// else is destructive, and execute/actuate descriptions
/// carry the default-deny banner.
fn adapter_toolset(
    specs: Vec<AdapterToolSpec>,
    class_of: fn(&str) -> Option<ToolClass>,
) -> Vec<Tool> {
    specs
        .into_iter()
        .map(|(name, description, schema)| {
            let class = class_of(name).expect("adapter spec names come from the class table");
            let (read_only, destructive, idempotent) = match class {
                ToolClass::Read => (true, false, true),
                _ => (false, true, false),
            };
            let annotations = ToolAnnotations::new()
                .read_only(read_only)
                .destructive(destructive)
                .idempotent(idempotent)
                .open_world(false);
            let description = match class {
                ToolClass::Execute => format!(
                    "[execute-class: default-deny — requires policy enablement and a per-call operator token] {description}"
                ),
                ToolClass::Actuate => format!(
                    "[actuate-class: default-deny — requires policy enablement and a per-call operator token] {description}"
                ),
                _ => description.to_string(),
            };
            Tool::new(name, description, schema).with_annotations(annotations)
        })
        .collect()
}

fn image_result(payload: &Value, frame: &Frame, summary: String) -> CallToolResult {
    use base64::Engine as _;
    let mut result = CallToolResult::success(vec![
        ContentBlock::image(
            base64::engine::general_purpose::STANDARD.encode(&frame.png),
            "image/png",
        ),
        ContentBlock::text(summary),
    ]);
    result.structured_content = Some(payload.clone());
    result
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl SeahawkServer {
    /// Logs a pre-action refusal (`refused:<code>`) and renders it.
    fn refuse_logged(
        &self,
        tool: &str,
        class: Option<&str>,
        args: &Value,
        error: &GuiError,
    ) -> CallToolResult {
        self.oplog.record(
            tool,
            class,
            Some(args),
            &format!("refused:{}", error.code),
            None,
            None,
        );
        typed_refusal(error.code, &error.message)
    }

    /// Logs a failure (`error`) and renders it as a typed refusal.
    fn error_logged(
        &self,
        tool: &str,
        class: Option<&str>,
        args: &Value,
        ms: Option<u64>,
        error: &GuiError,
    ) -> CallToolResult {
        self.oplog
            .record(tool, class, Some(args), "error", ms, Some(&error.message));
        typed_refusal(error.code, &error.message)
    }

    /// Resolves the `app` argument of an S5 call against the
    /// policy registrations. An unregistered app is refused with
    /// the unknown-tool code — grounding grants no new surface.
    fn gui_app_for(&self, tool: &str, args: &Value) -> Result<GuiApp, CallToolResult> {
        let Some(name) = args.get("app").and_then(Value::as_str) else {
            return Err(self.refuse_logged(
                tool,
                None,
                args,
                &GuiError::bad_arguments(
                    "argument \"app\" is required (a registered GUI application name)",
                ),
            ));
        };
        match self
            .config
            .gui_apps
            .iter()
            .find(|app| app.name.eq_ignore_ascii_case(name))
        {
            Some(app) => Ok(app.clone()),
            None => Err(self.refuse_logged(
                tool,
                None,
                args,
                &GuiError::new(
                    codes::UNKNOWN_TOOL,
                    format!(
                        "app {name:?} is not a registered GUI application: registrations \
                         are policy data ([[gui.apps]] in the config); the registered \
                         names are listed by seahawk_status"
                    ),
                ),
            )),
        }
    }

    /// decide() for one S5 call, against a synthetic record named
    /// exactly like the equivalent per-app tool — `gui.observe`
    /// gates as `gui.<app>.observe` (read), `gui.act_verified` as
    /// `gui.<app>.actuate` (actuate) — so S4's enablement policy
    /// covers S5 verbatim and grounding grants no permission.
    fn gate(
        &self,
        log_tool: &str,
        app: &GuiApp,
        actuate: bool,
        args: &Value,
        operator_token: &Option<String>,
    ) -> Result<(), CallToolResult> {
        let tool_name = if actuate {
            app.actuate_tool()
        } else {
            app.observe_tool()
        };
        let (toolset, short_name) = crate::model::split_name(&tool_name);
        let class = if actuate {
            ToolClass::Actuate
        } else {
            ToolClass::Read
        };
        let record = ToolRecord {
            name: tool_name,
            toolset,
            short_name,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            class,
        };
        let operator_ok = match (operator_token, &self.config.operator_token_digest) {
            (Some(token), Some(digest)) => token_matches(token, digest),
            _ => false,
        };
        match policy::decide(
            &ToolKnowledge::Classified(&record),
            &self.config,
            operator_ok,
            args,
        ) {
            Decision::Allow => Ok(()),
            Decision::Refuse { code, message } => {
                self.oplog.record(
                    log_tool,
                    Some(class.as_str()),
                    Some(args),
                    &format!("refused:{code}"),
                    None,
                    None,
                );
                Err(typed_refusal(code, &message))
            }
        }
    }

    fn ground_route(&self, args: &Value) -> Result<GroundRoute, GuiError> {
        match args.get("route").and_then(Value::as_str) {
            None => match self.config.vision.route {
                VisionRoute::Ollama => Ok(GroundRoute::Local),
                VisionRoute::Agent => Ok(GroundRoute::Agent),
                VisionRoute::None => Err(GuiError::new(
                    codes::GUI_GROUNDER_UNAVAILABLE,
                    "grounding is disabled by policy (vision.grounder = \"none\")",
                )),
            },
            Some("local") => Ok(GroundRoute::Local),
            Some("agent") => Ok(GroundRoute::Agent),
            Some(other) => Err(GuiError::bad_arguments(format!(
                "argument \"route\" must be \"local\" or \"agent\" (got {other:?})"
            ))),
        }
    }

    fn store_capture(&self, app: &GuiApp, capture: &Capture) -> String {
        self.vision.lock_frames().put(
            capture.frame.clone(),
            app,
            capture.window.clone(),
            capture.geometry.clone(),
        )
    }

    /// The local grounder's raw answer for a frame. Runs on a
    /// blocking thread (HTTP to the loopback model server).
    fn ground_locally_raw(&self, frame: &Frame, target: &str) -> Result<RawGrounding, GuiError> {
        let Some(grounder) = &self.vision.grounder else {
            return Err(GuiError::new(
                codes::GUI_GROUNDER_UNAVAILABLE,
                "no local vision grounder is available: policy must set \
                 [vision] grounder = \"ollama\" with a served model, or the \
                 caller uses route \"agent\"",
            ));
        };
        grounder.ground(frame, target)
    }

    /// The agent-route ticket: a successful result carrying the
    /// frame and the protocol for answering it. Nothing is
    /// grounded and nothing is actuated by a ticket.
    fn ground_ticket(&self, stored: &StoredFrame, target: &str, for_tool: &str) -> CallToolResult {
        let payload = json!({
            "status": "awaiting_agent_answer",
            "frame_sha256": stored.frame.digest(),
            "app": stored.app,
            "target": target,
            "width": stored.frame.width,
            "height": stored.frame.height,
            "window": window_json(&stored.window),
            "display": stored.geometry.to_json(),
            "how_to_answer": format!(
                "Look at the attached frame and call {for_tool} again with the same \
                 arguments plus agent_answer {{\"x\": <window-relative pixel x>, \
                 \"y\": <window-relative pixel y>, \"confidence\": <0..1>, \
                 \"bbox\": {{\"x_min\": <int>, \"y_min\": <int>, \"x_max\": <int>, \
                 \"y_max\": <int>}} (optional)}} — the center of the target element \
                 in the frame's pixel coordinates; when bbox is given, the broker \
                 acts on its centre instead."
            ),
        });
        image_result(
            &payload,
            &stored.frame,
            format!(
                "grounding ticket for {target:?} in {} (frame {}): see image content",
                stored.app,
                stored.frame.digest()
            ),
        )
    }

    /// A completed grounding: evidence crop + structured hit,
    /// op-logged with the ground evidence fields.
    fn ground_hit_result(
        &self,
        args: &Value,
        stored: &StoredFrame,
        target: &str,
        hit: GroundHit,
        route_name: &str,
        started: Instant,
    ) -> CallToolResult {
        let crop = match vision::evidence_crop(&stored.frame, hit.x, hit.y) {
            Ok(crop) => crop,
            Err(error) => {
                return self.error_logged(VISION_GROUND, Some("read"), args, None, &error);
            }
        };
        let crop_sha = crop.digest();
        // The crop is itself a frame reference: stored under the
        // same app/window/geometry so a caller can ground inside
        // it or hand it to a reviewer as a first-class frame.
        if let Some(app) = self
            .config
            .gui_apps
            .iter()
            .find(|app| app.name == stored.app)
        {
            self.vision.lock_frames().put(
                crop.clone(),
                app,
                stored.window.clone(),
                stored.geometry.clone(),
            );
        }
        let payload = json!({
            "status": "grounded",
            "app": stored.app,
            "frame_sha256": stored.frame.digest(),
            "target": target,
            "route": route_name,
            "x": hit.x,
            "y": hit.y,
            "display_x": stored.window.x + hit.x,
            "display_y": stored.window.y + hit.y,
            "confidence": hit.confidence,
            "bbox": hit.bbox.map(|bbox| bbox.to_json()),
            "bbox_source": if hit.bbox.is_some() { "grounder" } else { "point_only" },
            "window": window_json(&stored.window),
            "display": stored.geometry.to_json(),
            "evidence_crop_sha256": crop_sha,
            "evidence_crop": {"width": crop.width, "height": crop.height},
        });
        self.oplog.record_with(
            VISION_GROUND,
            Some("read"),
            Some(args),
            "ok",
            Some(elapsed_ms(started)),
            None,
            LogExtra {
                frame_sha256: Some(stored.frame.digest()),
                frame_width: Some(stored.frame.width),
                frame_height: Some(stored.frame.height),
                ground_x: Some(i64::from(hit.x)),
                ground_y: Some(i64::from(hit.y)),
                ground_confidence: Some(hit.confidence),
                target: Some(target.to_string()),
                ..Default::default()
            },
        );
        image_result(
            &payload,
            &crop,
            format!(
                "grounded {target:?} in {} at window-relative {},{} (confidence {:.2}); \
                 image content is the evidence crop around the point",
                stored.app, hit.x, hit.y, hit.confidence
            ),
        )
    }

    /// `gui.observe`: capture + geometry, frame stored by digest.
    async fn vision_observe(&self, args: Value) -> CallToolResult {
        let started = Instant::now();
        let app = match self.gui_app_for(VISION_OBSERVE, &args) {
            Ok(app) => app,
            Err(result) => return result,
        };
        if let Err(result) = self.gate(VISION_OBSERVE, &app, false, &args, &None) {
            return result;
        }
        // Stale-frame cure: parse any freshness demand before the
        // first capture. A bare require_fresh compares against the
        // last digest the broker served for this app.
        let mut freq = match crate::freshness::FreshnessRequest::parse(&args) {
            Ok(r) => r,
            Err(e) => {
                return self.error_logged(
                    VISION_OBSERVE,
                    Some("read"),
                    &args,
                    Some(elapsed_ms(started)),
                    &e,
                );
            }
        };
        if let Some(req) = &mut freq {
            let baseline = self.freshness.last_digest(&app.name);
            req.resolve_baseline(baseline);
        }
        let deadline = freq
            .as_ref()
            .map(|r| started + Duration::from_millis(r.deadline_ms));
        // Capture loop: without a freshness demand this is exactly
        // one capture, as before. With one, captures poll until the
        // digest satisfies the demand or the deadline passes, and
        // the call fails loudly (seahawk_stale_frame) rather than
        // serving a repeat of the previously served frame. Every
        // capture registers in the freshness ledger; only the
        // served capture reaches the frame store.
        let (joined, report) = loop {
            let gui = self.gui.clone();
            let capture_app = app.clone();
            let joined = tokio::task::spawn_blocking(move || gui.capture(&capture_app)).await;
            let digest = match &joined {
                Ok(Ok(capture)) => Some(capture.frame.digest()),
                _ => None,
            };
            let Some(digest) = digest else {
                break (joined, None);
            };
            let report = self.freshness.register(&app.name, &digest);
            match (&freq, deadline) {
                (Some(req), Some(dl)) if !req.satisfied_by(&digest) => {
                    if Instant::now() < dl {
                        tokio::time::sleep(Duration::from_millis(crate::freshness::FRESH_POLL_MS))
                            .await;
                        continue;
                    }
                    return self.error_logged(
                        VISION_OBSERVE,
                        Some("read"),
                        &args,
                        Some(elapsed_ms(started)),
                        &req.stale_error(&app.name, &digest),
                    );
                }
                _ => break (joined, Some(report)),
            }
        };
        match joined {
            Ok(Ok(capture)) => {
                let sha = self.store_capture(&app, &capture);
                let content = match vision::frame_content(&capture.frame) {
                    Ok(vision::FrameContent::SuspectBlank) => "suspect_blank",
                    Ok(vision::FrameContent::Content) => "content",
                    Err(_) => "content",
                };
                let payload = json!({
                    "app": app.name,
                    "frame_sha256": sha,
                    "freshness": report.map(|r| r.to_json()),
                    "width": capture.frame.width,
                    "height": capture.frame.height,
                    "window_id": capture.window.id,
                    "content": content,
                    "window": window_json(&capture.window),
                    "display": capture.geometry.to_json(),
                    "next": "pass frame_sha256 and a target description to gui.ground",
                });
                self.oplog.record_with(
                    VISION_OBSERVE,
                    Some("read"),
                    Some(&args),
                    "ok",
                    Some(elapsed_ms(started)),
                    None,
                    LogExtra {
                        frame_sha256: Some(sha.clone()),
                        frame_width: Some(capture.frame.width),
                        frame_height: Some(capture.frame.height),
                        target: Some(format!(
                            "window {} {:?}",
                            capture.window.id, capture.window.title
                        )),
                        ..Default::default()
                    },
                );
                image_result(
                    &payload,
                    &capture.frame,
                    format!(
                        "screenshot of {} window {:?} ({}x{}, sha256 {}): see image content",
                        app.name,
                        capture.window.title,
                        capture.frame.width,
                        capture.frame.height,
                        sha
                    ),
                )
            }
            Ok(Err(error)) => self.error_logged(
                VISION_OBSERVE,
                Some("read"),
                &args,
                Some(elapsed_ms(started)),
                &error,
            ),
            Err(join) => self.error_logged(
                VISION_OBSERVE,
                Some("read"),
                &args,
                Some(elapsed_ms(started)),
                &GuiError::failed(format!("capture task failed: {join}")),
            ),
        }
    }

    /// `gui.ground`: description → coordinates in a stored frame.
    async fn vision_ground(&self, args: Value) -> CallToolResult {
        let started = Instant::now();
        let Some(frame_sha) = args
            .get("frame_sha256")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return self.refuse_logged(
                VISION_GROUND,
                Some("read"),
                &args,
                &GuiError::bad_arguments(
                    "argument \"frame_sha256\" is required (a digest returned by gui.observe)",
                ),
            );
        };
        let target = match parse_target_arg(&args, true) {
            Ok(Some(target)) => target,
            Ok(None) => unreachable!("required target parse yields a value or an error"),
            Err(error) => return self.refuse_logged(VISION_GROUND, Some("read"), &args, &error),
        };
        let route = match self.ground_route(&args) {
            Ok(route) => route,
            Err(error) => return self.refuse_logged(VISION_GROUND, Some("read"), &args, &error),
        };
        let Some(stored) = self.vision.lock_frames().get(&frame_sha).cloned() else {
            return self.refuse_logged(
                VISION_GROUND,
                Some("read"),
                &args,
                &GuiError::new(
                    codes::GUI_NO_FRAME,
                    format!(
                        "frame {frame_sha} is not in the broker's frame store (unknown \
                         digest, or evicted after {} stored captures): call gui.observe \
                         to take a fresh frame",
                        vision::MAX_STORED_FRAMES
                    ),
                ),
            );
        };
        match route {
            GroundRoute::Agent => match parse_agent_answer(&args) {
                None => {
                    self.oplog.record_with(
                        VISION_GROUND,
                        Some("read"),
                        Some(&args),
                        "ticket",
                        Some(elapsed_ms(started)),
                        None,
                        LogExtra {
                            frame_sha256: Some(stored.frame.digest()),
                            frame_width: Some(stored.frame.width),
                            frame_height: Some(stored.frame.height),
                            target: Some(target.clone()),
                            ..Default::default()
                        },
                    );
                    self.ground_ticket(&stored, &target, VISION_GROUND)
                }
                Some(Err(error)) => self.refuse_logged(VISION_GROUND, Some("read"), &args, &error),
                Some(Ok((x, y, confidence, bbox))) => {
                    match vision::hit_from_agent_answer(&stored.frame, x, y, confidence, bbox) {
                        Ok(hit) => {
                            self.ground_hit_result(&args, &stored, &target, hit, "agent", started)
                        }
                        Err(error) => {
                            self.refuse_logged(VISION_GROUND, Some("read"), &args, &error)
                        }
                    }
                }
            },
            GroundRoute::Local => {
                let Some(grounder) = self.vision.grounder.clone() else {
                    return self.refuse_logged(
                        VISION_GROUND,
                        Some("read"),
                        &args,
                        &GuiError::new(
                            codes::GUI_GROUNDER_UNAVAILABLE,
                            "no local vision grounder is available: policy must set \
                             [vision] grounder = \"ollama\" with a served model, or \
                             the caller uses route \"agent\"",
                        ),
                    );
                };
                let frame = stored.frame.clone();
                let ground_target = target.clone();
                let joined =
                    tokio::task::spawn_blocking(move || grounder.ground(&frame, &ground_target))
                        .await;
                match joined {
                    Ok(Ok(raw)) => {
                        let hit = vision::hit_from_raw(raw, &stored.frame);
                        if hit.confidence < self.config.vision.min_confidence {
                            let error = GuiError::new(
                                codes::GUI_GROUND_FAILED,
                                format!(
                                    "grounder confidence {:.2} for {target:?} is below \
                                     the configured floor {:.2}: refusing to return a \
                                     point the grounder itself does not stand behind",
                                    hit.confidence, self.config.vision.min_confidence
                                ),
                            );
                            self.oplog.record_with(
                                VISION_GROUND,
                                Some("read"),
                                Some(&args),
                                "error",
                                Some(elapsed_ms(started)),
                                Some(&error.message),
                                LogExtra {
                                    frame_sha256: Some(stored.frame.digest()),
                                    frame_width: Some(stored.frame.width),
                                    frame_height: Some(stored.frame.height),
                                    ground_x: Some(i64::from(hit.x)),
                                    ground_y: Some(i64::from(hit.y)),
                                    ground_confidence: Some(hit.confidence),
                                    target: Some(target.clone()),
                                    ..Default::default()
                                },
                            );
                            return typed_refusal(error.code, &error.message);
                        }
                        self.ground_hit_result(&args, &stored, &target, hit, "ollama", started)
                    }
                    Ok(Err(error)) => self.error_logged(
                        VISION_GROUND,
                        Some("read"),
                        &args,
                        Some(elapsed_ms(started)),
                        &error,
                    ),
                    Err(join) => self.error_logged(
                        VISION_GROUND,
                        Some("read"),
                        &args,
                        Some(elapsed_ms(started)),
                        &GuiError::failed(format!("grounder task failed: {join}")),
                    ),
                }
            }
        }
    }

    /// `gui.act_verified`: decide() first, then the bounded
    /// ground → act → verify loop (the loop itself is blocking
    /// and runs in `act_verified_run` on a blocking thread).
    async fn vision_act_verified(
        &self,
        args: Value,
        operator_token: Option<String>,
    ) -> CallToolResult {
        let started = Instant::now();
        let app = match self.gui_app_for(VISION_ACT_VERIFIED, &args) {
            Ok(app) => app,
            Err(result) => return result,
        };
        // The gate runs before any argument interpretation beyond
        // the app name: an unenabled actuation is refused exactly
        // as S4 refuses it, whatever else the call carries.
        if let Err(result) = self.gate(VISION_ACT_VERIFIED, &app, true, &args, &operator_token) {
            return result;
        }
        let expect = match Expectation::parse(&args) {
            Ok(expect) => expect,
            Err(error) => {
                return self.refuse_logged(VISION_ACT_VERIFIED, Some("actuate"), &args, &error);
            }
        };
        // A check the configured route cannot evaluate refuses
        // the call BEFORE acting — never act unverified.
        if expect.text_visible.is_some() && !self.vision.has_local_grounder() {
            return self.refuse_logged(
                VISION_ACT_VERIFIED,
                Some("actuate"),
                &args,
                &GuiError::new(
                    codes::GUI_VERIFY_UNAVAILABLE,
                    "expect.text_visible needs the local vision grounder to evaluate, \
                     and none is configured (vision.grounder): refusing before \
                     acting rather than acting unverified",
                ),
            );
        }
        let target = match parse_target_arg(&args, false) {
            Ok(target) => target,
            Err(error) => {
                return self.refuse_logged(VISION_ACT_VERIFIED, Some("actuate"), &args, &error);
            }
        };
        let route = match self.ground_route(&args) {
            Ok(route) => route,
            Err(error) => {
                return self.refuse_logged(VISION_ACT_VERIFIED, Some("actuate"), &args, &error);
            }
        };
        let agent_answer = match parse_agent_answer(&args) {
            Some(Ok(answer)) => Some(answer),
            Some(Err(error)) => {
                return self.refuse_logged(VISION_ACT_VERIFIED, Some("actuate"), &args, &error);
            }
            None => None,
        };
        if let Some(target_text) = &target {
            let action_name = args.get("action").and_then(Value::as_str).unwrap_or("");
            if action_name == "drag" {
                return self.refuse_logged(
                    VISION_ACT_VERIFIED,
                    Some("actuate"),
                    &args,
                    &GuiError::bad_arguments(
                        "drag takes raw from_x/from_y/to_x/to_y coordinates; a single \
                         grounded point cannot describe it",
                    ),
                );
            }
            // Agent-route grounding is a conversation, not a
            // mid-call blocking wait: hand back a ticket and let
            // the caller re-call with its answer. No action taken.
            if route == GroundRoute::Agent && agent_answer.is_none() {
                let gui = self.gui.clone();
                let capture_app = app.clone();
                let joined = tokio::task::spawn_blocking(move || gui.capture(&capture_app)).await;
                return match joined {
                    Ok(Ok(capture)) => {
                        self.store_capture(&app, &capture);
                        let stored = StoredFrame {
                            frame: capture.frame,
                            app: app.name.clone(),
                            window: capture.window,
                            geometry: capture.geometry,
                        };
                        self.oplog.record_with(
                            VISION_ACT_VERIFIED,
                            Some("actuate"),
                            Some(&args),
                            "ticket",
                            Some(elapsed_ms(started)),
                            None,
                            LogExtra {
                                frame_sha256: Some(stored.frame.digest()),
                                frame_width: Some(stored.frame.width),
                                frame_height: Some(stored.frame.height),
                                target: Some(target_text.clone()),
                                ..Default::default()
                            },
                        );
                        self.ground_ticket(&stored, target_text, VISION_ACT_VERIFIED)
                    }
                    Ok(Err(error)) => self.error_logged(
                        VISION_ACT_VERIFIED,
                        Some("actuate"),
                        &args,
                        Some(elapsed_ms(started)),
                        &error,
                    ),
                    Err(join) => self.error_logged(
                        VISION_ACT_VERIFIED,
                        Some("actuate"),
                        &args,
                        Some(elapsed_ms(started)),
                        &GuiError::failed(format!("capture task failed: {join}")),
                    ),
                };
            }
        }
        let window_pin = match args.get("window_id") {
            None => None,
            Some(value) => match value.as_u64().and_then(|n| u32::try_from(n).ok()) {
                Some(id) => Some(id),
                None => {
                    return self.refuse_logged(
                        VISION_ACT_VERIFIED,
                        Some("actuate"),
                        &args,
                        &GuiError::bad_arguments(
                            "argument \"window_id\" must be a non-negative integer \
                             (an X window id from a gui.observe result)",
                        ),
                    );
                }
            },
        };
        let expect_description = expect.description.clone();
        let this = self.clone();
        let run_app = app.clone();
        let run_args = args.clone();
        let joined = tokio::task::spawn_blocking(move || {
            this.act_verified_run(
                &run_app,
                &run_args,
                &expect,
                target.as_deref(),
                route,
                agent_answer,
                window_pin,
            )
        })
        .await;
        match joined {
            Ok(ActVerifiedEnd::Verified {
                attempts,
                post_frame,
                window,
            }) => {
                let last = attempts.last();
                let payload = json!({
                    "status": "verified",
                    "app": app.name,
                    "action": args.get("action").and_then(Value::as_str),
                    "attempts": attempts.len(),
                    "point": last.map(|a| json!({"x": a.point.0, "y": a.point.1})),
                    "bbox": last.and_then(|a| a.bbox).map(|bbox| bbox.to_json()),
                    "confidence": last.and_then(|a| a.confidence),
                    "route": last.and_then(|a| a.route),
                    "checks": last.map(|a| a.checks.clone()).unwrap_or_default(),
                    "history": attempts.iter().map(AttemptRecord::to_json).collect::<Vec<_>>(),
                    "pre_sha256": attempts.first().map(|a| a.pre_sha256.clone()),
                    "post_sha256": last.map(|a| a.post_sha256.clone()),
                    "window": window_json(&window),
                    "expect_description": expect_description,
                });
                image_result(
                    &payload,
                    &post_frame,
                    format!(
                        "verified: {} on {} produced the expected effect after {} \
                         attempt(s); image content is the post-action frame",
                        args.get("action")
                            .and_then(Value::as_str)
                            .unwrap_or("action"),
                        app.name,
                        attempts.len()
                    ),
                )
            }
            Ok(ActVerifiedEnd::Mismatch { attempts }) => {
                let last_failed = attempts
                    .last()
                    .and_then(|a| a.checks.iter().find(|c| !c.passed))
                    .map(|c| c.check)
                    .unwrap_or("unknown");
                let message = format!(
                    "the action was performed {} time(s) on {} but the expected effect \
                     was not observed (last failed check: {last_failed}); bounded \
                     correction is exhausted after {} re-ground+retry cycle(s) and \
                     the broker stops here rather than acting blind — both sides' \
                     screenshot hashes are in the evidence and the op log",
                    attempts.len(),
                    app.name,
                    vision::MAX_VERIFY_RETRIES
                );
                let evidence = json!({
                    "attempts": attempts.iter().map(AttemptRecord::to_json).collect::<Vec<_>>(),
                    "pre_sha256": attempts.first().map(|a| a.pre_sha256.clone()),
                    "post_sha256": attempts.last().map(|a| a.post_sha256.clone()),
                    "action_performed": !attempts.is_empty(),
                });
                let mut result = CallToolResult::error(vec![ContentBlock::text(format!(
                    "{}: {message}",
                    codes::GUI_VERIFY_MISMATCH
                ))]);
                result.structured_content = Some(json!({
                    "error": {"code": codes::GUI_VERIFY_MISMATCH, "message": message},
                    "evidence": evidence,
                }));
                result
            }
            Ok(ActVerifiedEnd::Failed(error)) => self.error_logged(
                VISION_ACT_VERIFIED,
                Some("actuate"),
                &args,
                Some(elapsed_ms(started)),
                &error,
            ),
            Err(join) => self.error_logged(
                VISION_ACT_VERIFIED,
                Some("actuate"),
                &args,
                Some(elapsed_ms(started)),
                &GuiError::failed(format!("act-verified task failed: {join}")),
            ),
        }
    }

    /// Captures a frame that passes the C4 blank-frame screen:
    /// a suspect-blank capture polls (up to 5 further captures
    /// over ~10 s — an app still painting its first frame is the
    /// ComfyUI-on-Xvfb shape) and only then refuses with
    /// `seahawk_gui_suspect_blank`. A blank frame never verifies
    /// anything and never grounds an act.
    fn capture_contentful(&self, app: &GuiApp) -> Result<crate::gui::Capture, GuiError> {
        let mut last_sha = String::new();
        for poll in 0..=5 {
            let capture = self.gui.capture(app)?;
            last_sha = capture.frame.digest();
            match vision::frame_content(&capture.frame) {
                Ok(vision::FrameContent::Content) => {
                    // Pool/swallow cure: captures served through
                    // gui.act_verified register in the freshness
                    // ledger like every other served capture (the
                    // pre-0.7.0 path bypassed registration, so the
                    // ledger understated what the broker had
                    // served). Poll captures that are discarded as
                    // suspect-blank are not served and do not
                    // register.
                    self.freshness.register(&app.name, &capture.frame.digest());
                    return Ok(capture);
                }
                Ok(vision::FrameContent::SuspectBlank) => {
                    if poll < 5 {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(GuiError::new(
            codes::GUI_SUSPECT_BLANK,
            format!(
                "frames of {} stayed suspect-blank (>99% one colour) through the                  content poll (last frame sha256 {last_sha}): the window is not                  presenting content, so nothing on it can be verified",
                app.name
            ),
        ))
    }

    /// C2 crop escalation: ground `target` inside the evidence
    /// crop around the previous attempt's point (a zoomed second
    /// look), then map the hit back into frame coordinates.
    fn ground_in_crop(
        &self,
        frame: &Frame,
        target: &str,
        prev: (i32, i32),
    ) -> Result<GroundHit, GuiError> {
        let crop = vision::evidence_crop(frame, prev.0, prev.1)?;
        let x0 = (prev.0 - vision::EVIDENCE_CROP_HALF).clamp(0, frame.width as i32);
        let y0 = (prev.1 - vision::EVIDENCE_CROP_HALF).clamp(0, frame.height as i32);
        let raw = self.ground_locally_raw(&crop, target)?;
        let inner = vision::hit_from_raw(raw, &crop);
        Ok(GroundHit {
            x: inner.x + x0,
            y: inner.y + y0,
            confidence: inner.confidence,
            bbox: inner.bbox.map(|bbox| vision::PixelBBox {
                x_min: bbox.x_min + x0,
                y_min: bbox.y_min + y0,
                x_max: bbox.x_max + x0,
                y_max: bbox.y_max + y0,
            }),
        })
    }

    /// The act-verified loop, blocking. Every completed attempt
    /// appends its own op-log entries (a `gui.ground` entry when
    /// the attempt grounded, then the `gui.act_verified` entry
    /// with bracket hashes, ground fields, and the verify
    /// outcome). decide() has already run in the handler — this
    /// loop is one authorized call, retries included.
    ///
    /// Curative round (C2/C3/C4): retries CHANGE STRATEGY —
    /// attempt 2 re-grounds with the prior attempt's outcome in
    /// the description, attempt 3 escalates (local: crop-zoom
    /// grounding; agent: the local grounder where configured) —
    /// and an identical re-ground is a strategy failure that
    /// stops early instead of repeating an act that already
    /// failed to verify. Every frame the loop judges passes the
    /// blank-frame screen first, a caller `window_id` pin is
    /// checked against the resolved window before acting, and a
    /// point-less action's `changed` check diffs the full frame
    /// (G-1: there is no region "around the point" when there is
    /// no point; the S5 window-centre fallback verified nothing).
    #[allow(clippy::too_many_arguments)]
    fn act_verified_run(
        &self,
        app: &GuiApp,
        args: &Value,
        expect: &Expectation,
        target: Option<&str>,
        route: GroundRoute,
        agent_answer: Option<AgentAnswer>,
        window_pin: Option<u32>,
    ) -> ActVerifiedEnd {
        let grounder_ref: Option<&dyn Grounder> = self
            .vision
            .grounder
            .as_deref()
            .map(|grounder| grounder as &dyn Grounder);
        let mut attempts: Vec<AttemptRecord> = Vec::new();
        // The previous attempt's (point, first failed check) —
        // the strategy loop's memory.
        let mut prev: Option<((i32, i32), String)> = None;
        for attempt in 0..=vision::MAX_VERIFY_RETRIES {
            let attempt_started = Instant::now();
            // A raw-coordinate action is vocabulary-checked
            // BEFORE any backend contact (the S4 ordering: an
            // execute-shaped action dies in the vocabulary, not
            // at the display). Grounded actions parse after
            // grounding inserts the point, below.
            if target.is_none()
                && let Err(error) = crate::gui::parse_actuate(args)
            {
                return ActVerifiedEnd::Failed(error);
            }
            // --- C4: a contentful capture before anything is
            // acted on; the window pin is checked against it.
            let capture = match self.capture_contentful(app) {
                Ok(capture) => capture,
                Err(error) => return ActVerifiedEnd::Failed(error),
            };
            if let Some(pin) = window_pin
                && capture.window.id != pin
            {
                return ActVerifiedEnd::Failed(GuiError::new(
                    codes::GUI_WINDOW_MISMATCH,
                    format!(
                        "window_id pin {pin} does not match the window that                          resolves for {} now (id {} {:?}): refusing rather than                          silently re-matching by title",
                        app.name, capture.window.id, capture.window.title
                    ),
                ));
            }
            // --- Targeting: ground on the fresh capture, or take
            // the caller's raw point from the action's own fields.
            let mut act_args = args.clone();
            let (ground_point, confidence, route_label, ground_bbox) = match target {
                Some(target_text) => {
                    let frame_sha = self.store_capture(app, &capture);
                    // C2: the description this attempt grounds
                    // with — refined by the prior outcome from
                    // attempt 2 on.
                    let refined = prev.as_ref().map(|((px, py), check)| {
                        format!(
                            "{target_text} — a previous attempt grounded at {px},{py}                              but the expected effect was not observed (failed check:                              {check}); locate the element precisely by its visible                              label and its full widget bounds"
                        )
                    });
                    let ground_desc: &str = refined.as_deref().unwrap_or(target_text);
                    let (hit, route_label) = if attempt == vision::MAX_VERIFY_RETRIES
                        && route == GroundRoute::Local
                        && prev.is_some()
                    {
                        // Final attempt, local route: escalate to
                        // a crop-zoom ground around the prior point.
                        match self.ground_in_crop(
                            &capture.frame,
                            ground_desc,
                            prev.as_ref().map(|(point, _)| *point).unwrap_or((0, 0)),
                        ) {
                            Ok(hit) => (hit, "local-crop"),
                            Err(error) => return ActVerifiedEnd::Failed(error),
                        }
                    } else if attempt == vision::MAX_VERIFY_RETRIES
                        && route == GroundRoute::Agent
                        && self.vision.grounder.is_some()
                    {
                        // Final attempt, agent route with a local
                        // grounder configured: escalate routes.
                        let raw = match self.ground_locally_raw(&capture.frame, ground_desc) {
                            Ok(raw) => raw,
                            Err(error) => return ActVerifiedEnd::Failed(error),
                        };
                        (
                            vision::hit_from_raw(raw, &capture.frame),
                            "ollama-escalated",
                        )
                    } else {
                        match route {
                            GroundRoute::Agent => {
                                // The handler only reaches the loop
                                // with an answer in hand for this route.
                                let Some((ax, ay, ac, abbox)) = agent_answer else {
                                    return ActVerifiedEnd::Failed(GuiError::new(
                                        codes::GUI_GROUNDER_UNAVAILABLE,
                                        "agent-route grounding inside gui.act_verified \
                                         requires agent_answer in the call",
                                    ));
                                };
                                match vision::hit_from_agent_answer(
                                    &capture.frame,
                                    ax,
                                    ay,
                                    ac,
                                    abbox,
                                ) {
                                    Ok(hit) => (hit, route.label()),
                                    Err(error) => return ActVerifiedEnd::Failed(error),
                                }
                            }
                            GroundRoute::Local => {
                                let raw = match self.ground_locally_raw(&capture.frame, ground_desc)
                                {
                                    Ok(raw) => raw,
                                    Err(error) => return ActVerifiedEnd::Failed(error),
                                };
                                (vision::hit_from_raw(raw, &capture.frame), route.label())
                            }
                        }
                    };
                    if hit.confidence < self.config.vision.min_confidence {
                        self.oplog.record_with(
                            VISION_GROUND,
                            Some("read"),
                            Some(args),
                            "error",
                            None,
                            Some("grounder confidence below the configured floor"),
                            LogExtra {
                                frame_sha256: Some(frame_sha),
                                frame_width: Some(capture.frame.width),
                                frame_height: Some(capture.frame.height),
                                ground_x: Some(i64::from(hit.x)),
                                ground_y: Some(i64::from(hit.y)),
                                ground_confidence: Some(hit.confidence),
                                target: Some(target_text.to_string()),
                                ..Default::default()
                            },
                        );
                        return ActVerifiedEnd::Failed(GuiError::new(
                            codes::GUI_GROUND_FAILED,
                            format!(
                                "grounder confidence {:.2} for {target_text:?} \
                                 is below the configured floor {:.2} (bbox {:?})",
                                hit.confidence,
                                self.config.vision.min_confidence,
                                hit.bbox.map(|bbox| bbox.to_json())
                            ),
                        ));
                    }
                    // C2: an identical re-ground after a failed
                    // attempt is a strategy failure — stop early
                    // rather than repeat the same act.
                    if let Some(((px, py), _)) = prev
                        && (hit.x - px).abs() <= 2
                        && (hit.y - py).abs() <= 2
                    {
                        self.oplog.record_with(
                            VISION_ACT_VERIFIED,
                            Some("actuate"),
                            Some(args),
                            "error",
                            Some(elapsed_ms(attempt_started)),
                            Some("correction re-grounded the identical point; strategy failure"),
                            LogExtra {
                                ground_x: Some(i64::from(hit.x)),
                                ground_y: Some(i64::from(hit.y)),
                                ground_confidence: Some(hit.confidence),
                                target: Some(target_text.to_string()),
                                verify: Some("mismatch:strategy".to_string()),
                                ..Default::default()
                            },
                        );
                        return ActVerifiedEnd::Mismatch { attempts };
                    }
                    self.oplog.record_with(
                        VISION_GROUND,
                        Some("read"),
                        Some(args),
                        "ok",
                        None,
                        None,
                        LogExtra {
                            frame_sha256: Some(frame_sha),
                            frame_width: Some(capture.frame.width),
                            frame_height: Some(capture.frame.height),
                            ground_x: Some(i64::from(hit.x)),
                            ground_y: Some(i64::from(hit.y)),
                            ground_confidence: Some(hit.confidence),
                            target: Some(target_text.to_string()),
                            ..Default::default()
                        },
                    );
                    if let Some(object) = act_args.as_object_mut() {
                        object.insert("x".to_string(), json!(hit.x));
                        object.insert("y".to_string(), json!(hit.y));
                    }
                    (
                        Some((hit.x, hit.y)),
                        Some(hit.confidence),
                        Some(route_label),
                        hit.bbox,
                    )
                }
                None => (None, None, None, None),
            };
            // --- Act (through the S4 surface: parse, confine,
            // bracket — unchanged).
            let action = match crate::gui::parse_actuate(&act_args) {
                Ok(action) => action,
                Err(error) => return ActVerifiedEnd::Failed(error),
            };
            let outcome = match self.gui.actuate(app, &act_args) {
                Ok(outcome) => outcome,
                Err(error) => return ActVerifiedEnd::Failed(error),
            };
            // Pool/swallow cure: the inner actuation's bracket
            // frames register in the freshness ledger too (the
            // pre-0.7.0 act_verified path bypassed the gui_call
            // registration, so these captures were served but
            // uncounted).
            self.freshness.register(&app.name, &outcome.pre.digest());
            if let Some(post_frame) = &outcome.post {
                self.freshness.register(&app.name, &post_frame.digest());
            }
            // --- Verify against a fresh, content-screened capture.
            let post_capture = match self.capture_contentful(app) {
                Ok(capture) => capture,
                Err(error) => {
                    if error.code == codes::GUI_SUSPECT_BLANK {
                        return ActVerifiedEnd::Failed(GuiError::new(
                            codes::GUI_SUSPECT_BLANK,
                            format!(
                                "the action was performed on {} but the post-action \
                                 frame stayed suspect-blank, so the effect cannot be \
                                 verified: {}",
                                app.name, error.message
                            ),
                        ));
                    }
                    return ActVerifiedEnd::Failed(GuiError::new(
                        codes::GUI_ACTION_FAILED,
                        format!(
                            "the action was performed on {} but the post-action \
                             capture failed, so the effect cannot be verified: {}",
                            app.name, error.message
                        ),
                    ));
                }
            };
            let post_sha = self.store_capture(app, &post_capture);
            let diff_frame = outcome
                .post
                .clone()
                .unwrap_or_else(|| post_capture.frame.clone());
            let verify_point = ground_point
                .or_else(|| action.points().first().copied())
                .unwrap_or((
                    i32::try_from(outcome.pre.width / 2).unwrap_or(0),
                    i32::try_from(outcome.pre.height / 2).unwrap_or(0),
                ));
            // C3/G-1: a point-less action (a key press) has no
            // region to centre on; its `changed` check diffs the
            // full frame unless the caller anchored it.
            let mut effective_expect = expect.clone();
            if effective_expect.changed.is_some()
                && effective_expect.changed_around.is_none()
                && !effective_expect.full_frame
                && ground_point.is_none()
                && action.points().is_empty()
            {
                effective_expect.full_frame = true;
            }
            let checks = vision::evaluate_checks(
                &effective_expect,
                &outcome.pre,
                &diff_frame,
                &post_capture.window,
                verify_point,
                grounder_ref,
            );
            let passed = checks.iter().all(|check| check.passed);
            let first_failed = checks
                .iter()
                .find(|check| !check.passed)
                .map(|check| check.check);
            self.oplog.record_with(
                VISION_ACT_VERIFIED,
                Some("actuate"),
                Some(args),
                if passed { "ok" } else { "error" },
                Some(elapsed_ms(attempt_started)),
                if passed {
                    None
                } else {
                    Some("expected effect not observed")
                },
                LogExtra {
                    pre_sha256: Some(outcome.pre.digest()),
                    post_sha256: Some(post_sha.clone()),
                    ground_x: ground_point.map(|(x, _)| i64::from(x)),
                    ground_y: ground_point.map(|(_, y)| i64::from(y)),
                    ground_confidence: confidence,
                    target: Some(outcome.target.clone()),
                    verify: Some(if passed {
                        "verified".to_string()
                    } else {
                        format!("mismatch:{}", first_failed.unwrap_or("unknown"))
                    }),
                    ..Default::default()
                },
            );
            attempts.push(AttemptRecord {
                attempt: attempt + 1,
                point: verify_point,
                confidence,
                route: route_label,
                bbox: ground_bbox,
                window_id: post_capture.window.id,
                window_title: post_capture.window.title.clone(),
                pre_sha256: outcome.pre.digest(),
                post_sha256: post_sha,
                checks,
            });
            if passed {
                return ActVerifiedEnd::Verified {
                    attempts,
                    post_frame: post_capture.frame,
                    window: post_capture.window,
                };
            }
            prev = Some((verify_point, first_failed.unwrap_or("unknown").to_string()));
        }
        ActVerifiedEnd::Mismatch { attempts }
    }

    /// `code.feedback` (D-230 wiring): async shell — the work
    /// blocks on tooling stdio, so it runs on a blocking thread.
    async fn code_feedback(&self, args: Value) -> CallToolResult {
        let this = self.clone();
        let run_args = args.clone();
        let joined = tokio::task::spawn_blocking(move || this.code_feedback_run(&run_args)).await;
        match joined {
            Ok(result) => result,
            Err(join) => self.error_logged(
                CODE_FEEDBACK,
                Some("read"),
                &args,
                None,
                &GuiError::failed(format!("feedback task failed: {join}")),
            ),
        }
    }

    /// The blocking feedback run: parse + workspace gate,
    /// episode bound, catalog snapshot, per-file checks over
    /// the tooling routes, staleness re-check, op-log summary.
    /// Every refusal is typed; an unserved check is reported
    /// per file, and a call where NOTHING could be served is a
    /// `seahawk_tooling_unavailable` refusal — feedback never
    /// reports an assumed-clean result (SPEC §5).
    fn code_feedback_run(&self, args: &Value) -> CallToolResult {
        let started = Instant::now();
        // ---- Parse -------------------------------------------------
        let Some(workspace_raw) = args.get("workspace").and_then(Value::as_str) else {
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::bad_arguments("argument \"workspace\" is required (absolute path)"),
            );
        };
        let workspace_path = std::path::PathBuf::from(workspace_raw);
        let Ok(workspace) = workspace_path.canonicalize() else {
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::bad_arguments(format!(
                    "workspace {workspace_raw:?} does not exist or cannot be resolved"
                )),
            );
        };
        let roots: Vec<std::path::PathBuf> = self
            .config
            .feedback
            .project_roots
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .collect();
        if !roots.iter().any(|root| workspace.starts_with(root)) {
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::bad_arguments(format!(
                    "workspace {} is not inside a registered engine project root \
                     ([feedback] project_roots in policy): feedback serves \
                     registered workspaces only",
                    workspace.display()
                )),
            );
        }
        let Some(files_value) = args.get("files").and_then(Value::as_array) else {
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::bad_arguments(
                    "argument \"files\" is required (an array of workspace-relative paths)",
                ),
            );
        };
        if files_value.is_empty() || files_value.len() > self.config.feedback.max_files {
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::bad_arguments(format!(
                    "argument \"files\" must name 1..={} files",
                    self.config.feedback.max_files
                )),
            );
        }
        let mut files: Vec<String> = Vec::with_capacity(files_value.len());
        for entry in files_value {
            let Some(rel) = entry.as_str() else {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::bad_arguments("\"files\" entries must be strings"),
                );
            };
            let rel_path = std::path::Path::new(rel);
            let escapes = rel_path.is_absolute()
                || rel_path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir));
            if escapes {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::bad_arguments(format!(
                        "file {rel:?} is absolute or escapes the workspace: \
                         files are workspace-relative paths"
                    )),
                );
            }
            if !workspace.join(rel_path).is_file() {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::bad_arguments(format!(
                        "file {rel:?} does not exist inside the workspace"
                    )),
                );
            }
            files.push(rel.to_string());
        }
        let mut checks: Vec<CheckKind> = Vec::new();
        match args.get("checks") {
            None => checks.extend([CheckKind::Diagnostics, CheckKind::Lint, CheckKind::Format]),
            Some(Value::Array(items)) => {
                for item in items {
                    let Some(name) = item.as_str() else {
                        return self.refuse_logged(
                            CODE_FEEDBACK,
                            Some("read"),
                            args,
                            &GuiError::bad_arguments("\"checks\" entries must be strings"),
                        );
                    };
                    let Some(kind) = CheckKind::parse(name) else {
                        return self.refuse_logged(
                            CODE_FEEDBACK,
                            Some("read"),
                            args,
                            &GuiError::bad_arguments(format!(
                                "unknown check {name:?}: diagnostics | lint | format"
                            )),
                        );
                    };
                    if !checks.contains(&kind) {
                        checks.push(kind);
                    }
                }
                if checks.is_empty() {
                    return self.refuse_logged(
                        CODE_FEEDBACK,
                        Some("read"),
                        args,
                        &GuiError::bad_arguments("\"checks\" must name at least one check"),
                    );
                }
            }
            Some(_) => {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::bad_arguments("\"checks\" must be an array"),
                );
            }
        }
        let forced: Option<Route> = match args.get("route").and_then(Value::as_str) {
            None | Some("auto") => None,
            Some("theodolite") => Some(Route::Theodolite),
            Some("periscope") => Some(Route::Periscope),
            Some(other) => {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::bad_arguments(format!(
                        "argument \"route\" must be auto | theodolite | periscope (got {other:?})"
                    )),
                );
            }
        };
        let include_text = args
            .get("include_text")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // ---- Episode bound (SPEC §3.2) ------------------------------
        let episode_key = crate::oplog::args_digest(&json!({
            "workspace": workspace.display().to_string(),
            "files": files,
        }));
        let max_iterations = self.config.feedback.max_iterations_per_episode;
        let window = std::time::Duration::from_secs(self.config.feedback.episode_window_secs);
        let iteration = {
            let mut state = self
                .feedback_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let episode = state
                .episodes
                .entry(episode_key.clone())
                .or_insert_with(|| FeedbackEpisode {
                    window_start: Instant::now(),
                    count: 0,
                    last_dirty: false,
                    last_counts: String::new(),
                });
            if episode.window_start.elapsed() > window {
                episode.window_start = Instant::now();
                episode.count = 0;
            }
            episode.count += 1;
            if episode.count > max_iterations {
                let message = format!(
                    "feedback episode bound reached: {max_iterations} calls for this \
                     workspace + file set inside the window and the last result was \
                     still dirty ({}); the episode is closed — change strategy \
                     (a different fix, a human, or the Owner) rather than grinding",
                    episode.last_counts
                );
                drop(state);
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::new(codes::FEEDBACK_UNRESOLVED, message),
                );
            }
            episode.count
        };

        // ---- Catalog snapshot (once per broker run) -----------------
        let catalog = self.catalog_snapshot();

        // ---- Check passes with a staleness re-check -----------------
        let hashes_before = hash_files(&workspace, &files);
        let mut outcome = self.feedback_pass(&workspace, &files, &checks, forced, include_text);
        let hashes_after = hash_files(&workspace, &files);
        if hashes_after != hashes_before {
            // A file changed while it was being checked: re-run
            // once against the new bytes; still moving → stale.
            outcome = self.feedback_pass(&workspace, &files, &checks, forced, include_text);
            let hashes_final = hash_files(&workspace, &files);
            if hashes_final != hashes_after {
                return self.refuse_logged(
                    CODE_FEEDBACK,
                    Some("read"),
                    args,
                    &GuiError::new(
                        codes::FEEDBACK_STALE,
                        "files changed on disk again while feedback was re-checked: \
                         the result would describe bytes that no longer exist in \
                         that form (seahawk_feedback_stale)",
                    ),
                );
            }
            outcome.stale_suspect = true;
        }

        if !outcome.any_served {
            let reason = outcome
                .first_unavailable_reason
                .clone()
                .unwrap_or_else(|| "no tooling route served any check".to_string());
            return self.refuse_logged(
                CODE_FEEDBACK,
                Some("read"),
                args,
                &GuiError::new(
                    codes::TOOLING_UNAVAILABLE,
                    format!(
                        "code.feedback could not serve any check: {reason}. \
                         Feedback reports unavailable, never an assumed-clean result"
                    ),
                ),
            );
        }

        let counts = json!({
            "errors": outcome.errors,
            "warnings": outcome.warnings,
            "lint_diagnostics": outcome.lint_diagnostics,
            "format_changed": outcome.format_changed,
        });
        let dirty = outcome.errors + outcome.warnings + outcome.lint_diagnostics > 0
            || outcome.format_changed > 0;
        {
            let mut state = self
                .feedback_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(episode) = state.episodes.get_mut(&episode_key) {
                episode.last_dirty = dirty;
                episode.last_counts = counts.to_string();
            }
        }
        let summary = json!({
            "checks": checks.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            "counts": counts,
            "iteration": iteration,
            "routes": outcome.routes_used,
            "stale_suspect": outcome.stale_suspect,
        });
        self.oplog.record_with(
            CODE_FEEDBACK,
            Some("read"),
            Some(args),
            "ok",
            Some(elapsed_ms(started)),
            None,
            LogExtra {
                feedback: Some(summary.to_string()),
                ..Default::default()
            },
        );
        let payload = json!({
            "workspace": workspace.display().to_string(),
            "iteration": iteration,
            "max_iterations": max_iterations,
            "dirty": dirty,
            "counts": counts,
            "stale_suspect": outcome.stale_suspect,
            "catalog": catalog,
            "files": outcome.files,
        });
        json_result(&payload)
    }

    /// The periscope catalog snapshot (SPEC §1.4): taken once,
    /// on the first feedback call that can reach periscope;
    /// provenance is the sha256 of the canonical snapshot. A
    /// failed snapshot is reported in the result, never faked.
    fn catalog_snapshot(&self) -> Value {
        {
            let state = self
                .feedback_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some((provenance, counts)) = &state.catalog {
                return json!({"provenance": provenance, "counts": counts});
            }
        }
        let Some(client) = self.tooling.get(ToolingId::Periscope) else {
            return json!(null);
        };
        let mut snapshot = serde_json::Map::new();
        for tool in [
            "list_servers",
            "list_formatters",
            "list_linters",
            "broker_status",
        ] {
            match client.call(tool, json!({})) {
                Ok(value) => {
                    snapshot.insert(tool.to_string(), value);
                }
                Err(error) => {
                    return json!({"unavailable": error.message});
                }
            }
        }
        let snapshot = Value::Object(snapshot);
        let provenance = crate::oplog::args_digest(&snapshot);
        let counts = json!({
            "servers": array_len_any(&snapshot, &["servers", "tools"]),
            "formatters": array_len_any(&snapshot, &["formatters"]),
            "linters": array_len_any(&snapshot, &["linters"]),
        });
        let mut state = self
            .feedback_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        state.catalog = Some((provenance.clone(), counts.clone()));
        json!({"provenance": provenance, "counts": counts})
    }

    /// One full pass of checks over the file set.
    fn feedback_pass(
        &self,
        workspace: &std::path::Path,
        files: &[String],
        checks: &[CheckKind],
        forced: Option<Route>,
        include_text: bool,
    ) -> FeedbackPass {
        let have_theodolite = self.tooling.has(ToolingId::Theodolite);
        let have_periscope = self.tooling.has(ToolingId::Periscope);
        let mut pass = FeedbackPass::default();
        for rel in files {
            let abs = workspace.join(rel);
            let abs_str = abs.display().to_string();
            let ext = abs
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let sha = std::fs::read(&abs)
                .map(|bytes| crate::oplog::bytes_digest(&bytes))
                .unwrap_or_default();
            let mut file_json = json!({"path": rel, "file_sha256": sha});
            for check in checks {
                let route =
                    match tooling::route_for(*check, forced, &ext, have_theodolite, have_periscope)
                    {
                        Ok(route) => route,
                        Err(reason) => {
                            pass.note_unavailable(&reason);
                            file_json[check.as_str()] =
                                json!({"status": "unavailable", "reason": reason});
                            continue;
                        }
                    };
                pass.routes_used
                    .insert(format!("{}:{}", check.as_str(), route.as_str()));
                let Some(client) = self.tooling.get(route.id()) else {
                    let reason = format!("{} is not configured", route.as_str());
                    pass.note_unavailable(&reason);
                    file_json[check.as_str()] = json!({"status": "unavailable", "reason": reason});
                    continue;
                };
                match (check, route) {
                    (CheckKind::Diagnostics, Route::Theodolite) => {
                        let server = self
                            .config
                            .tooling_entry(ToolingId::Theodolite)
                            .and_then(|entry| entry.diagnostics_servers.get(&ext))
                            .cloned();
                        let Some(server) = server else {
                            let reason = format!(
                                "no theodolite server is pinned for extension {ext:?} \
                                 ([[tooling]] diagnostics_servers): the pin mirrors \
                                 diver's lsp choice for the language (SPEC REQ-8)"
                            );
                            pass.note_unavailable(&reason);
                            file_json["diagnostics"] =
                                json!({"status": "unavailable", "reason": reason});
                            continue;
                        };
                        match client.call(
                            "diagnostics",
                            json!({"workspace": workspace.display().to_string(), "server": server, "path": rel}),
                        ) {
                            Ok(result) => {
                                let mapped = map_diagnostics(&result, Some(&server));
                                pass.errors += mapped.1;
                                pass.warnings += mapped.2;
                                pass.any_served = true;
                                file_json["diagnostics"] = mapped.0;
                            }
                            Err(error) => {
                                pass.note_unavailable(&error.message);
                                file_json["diagnostics"] = json!({
                                    "status": "unavailable", "code": error.code,
                                    "reason": error.message,
                                });
                            }
                        }
                    }
                    (CheckKind::Diagnostics, Route::Periscope) => {
                        match client.call("get_diagnostics", json!({"path": abs_str})) {
                            Ok(result) => {
                                let mapped = map_diagnostics(&result, None);
                                pass.errors += mapped.1;
                                pass.warnings += mapped.2;
                                pass.any_served = true;
                                file_json["diagnostics"] = mapped.0;
                            }
                            Err(error) => {
                                pass.note_unavailable(&error.message);
                                file_json["diagnostics"] = json!({
                                    "status": "unavailable", "code": error.code,
                                    "reason": error.message,
                                });
                            }
                        }
                    }
                    (CheckKind::Lint, _) => match client.call("run_lint", json!({"path": abs_str}))
                    {
                        Ok(result) => {
                            let (lint_json, diagnostics) = map_lint(&result);
                            pass.lint_diagnostics += diagnostics;
                            pass.any_served = true;
                            file_json["lint"] = lint_json;
                        }
                        Err(error) => {
                            pass.note_unavailable(&error.message);
                            file_json["lint"] = json!({
                                "status": "unavailable", "code": error.code,
                                "reason": error.message,
                            });
                        }
                    },
                    (CheckKind::Format, _) => {
                        match client.call("run_format", json!({"path": abs_str})) {
                            Ok(result) => {
                                let changed = result
                                    .get("changed")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if changed {
                                    pass.format_changed += 1;
                                }
                                pass.any_served = true;
                                let mut format_json = json!({
                                    "changed": changed,
                                    "steps": result.get("steps").cloned().unwrap_or(json!([])),
                                    "written": false,
                                });
                                if include_text
                                    && changed
                                    && let Some(text) = result.get("text").and_then(Value::as_str)
                                {
                                    format_json["text"] = json!(truncate_chars(text, 4000));
                                }
                                file_json["format"] = format_json;
                            }
                            Err(error) => {
                                pass.note_unavailable(&error.message);
                                file_json["format"] = json!({
                                    "status": "unavailable", "code": error.code,
                                    "reason": error.message,
                                });
                            }
                        }
                    }
                }
            }
            pass.files.push(file_json);
        }
        pass
    }
}

/// The accumulated result of one `code.feedback` pass.
#[derive(Default)]
struct FeedbackPass {
    files: Vec<Value>,
    errors: usize,
    warnings: usize,
    lint_diagnostics: usize,
    format_changed: usize,
    any_served: bool,
    stale_suspect: bool,
    routes_used: std::collections::BTreeSet<String>,
    first_unavailable_reason: Option<String>,
}

impl FeedbackPass {
    fn note_unavailable(&mut self, reason: &str) {
        if self.first_unavailable_reason.is_none() {
            self.first_unavailable_reason = Some(reason.to_string());
        }
    }
}

/// sha256 of each file's current bytes, keyed by relative path.
fn hash_files(
    workspace: &std::path::Path,
    files: &[String],
) -> std::collections::HashMap<String, String> {
    files
        .iter()
        .map(|rel| {
            let digest = std::fs::read(workspace.join(rel))
                .map(|bytes| crate::oplog::bytes_digest(&bytes))
                .unwrap_or_default();
            (rel.clone(), digest)
        })
        .collect()
}

/// Truncates to at most `max` characters (char-boundary safe).
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("…[truncated]");
    out
}

/// Normalizes a diagnostic severity (LSP number 1..=4, or a
/// string label from either tooling server) to a label.
fn severity_label(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(number)) => match number.as_i64() {
            Some(1) => "error".to_string(),
            Some(2) => "warning".to_string(),
            Some(3) => "information".to_string(),
            Some(4) => "hint".to_string(),
            _ => "unknown".to_string(),
        },
        Some(Value::String(text)) => text.to_lowercase(),
        _ => "unknown".to_string(),
    }
}

/// Maps a tooling diagnostics result (theodolite's shape, or
/// periscope's buffer-diagnostics shape) into the feedback
/// per-file form: bounded item list (first 20) + honest total +
/// error/warning counts. Returns (json, errors, warnings).
fn map_diagnostics(result: &Value, pinned_server: Option<&str>) -> (Value, usize, usize) {
    let items = result
        .get("diagnostics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = result
        .get("count")
        .and_then(Value::as_u64)
        .map(|count| count as usize)
        .unwrap_or(items.len());
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut mapped: Vec<Value> = Vec::new();
    for item in &items {
        let severity = severity_label(item.get("severity"));
        match severity.as_str() {
            "error" => errors += 1,
            "warning" => warnings += 1,
            _ => {}
        }
        if mapped.len() < 20 {
            mapped.push(json!({
                "severity": severity,
                "source": item.get("source").and_then(Value::as_str).unwrap_or(""),
                "message": truncate_chars(
                    item.get("message").and_then(Value::as_str).unwrap_or(""), 300),
                "range": item.get("range").cloned().unwrap_or(Value::Null),
                "path": item.get("uri").and_then(Value::as_str)
                    .or_else(|| item.get("path").and_then(Value::as_str)).unwrap_or(""),
            }));
        }
    }
    let server = result
        .get("server")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| pinned_server.map(str::to_string));
    (
        json!({
            "status": "ok",
            "server": server,
            "count": total,
            "overflow": total.saturating_sub(mapped.len()),
            "diagnostics": mapped,
        }),
        errors,
        warnings,
    )
}

/// Maps a periscope `run_lint` result into the feedback form:
/// per-linter status + diagnostic counts.
fn map_lint(result: &Value) -> (Value, usize) {
    if let Some(linters) = result.get("linters").and_then(Value::as_array) {
        let mut total = 0usize;
        let mapped: Vec<Value> = linters
            .iter()
            .map(|linter| {
                let diagnostics = linter
                    .get("diagnostics")
                    .and_then(Value::as_array)
                    .map(|items| items.len())
                    .unwrap_or(0);
                total += diagnostics;
                json!({
                    "name": linter.get("name").and_then(Value::as_str)
                        .or_else(|| linter.get("linter").and_then(Value::as_str)).unwrap_or(""),
                    "status": linter.get("status").and_then(Value::as_str).unwrap_or(""),
                    "diagnostics": diagnostics,
                })
            })
            .collect();
        return (json!({"status": "ok", "linters": mapped}), total);
    }
    let diagnostics = result
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);
    (
        json!({
            "status": result.get("status").and_then(Value::as_str).unwrap_or("ok"),
            "linters": [],
            "diagnostics": diagnostics,
        }),
        diagnostics,
    )
}

/// The length of the first array found under any of `keys` in
/// any of the snapshot's tool results (catalog counts are
/// defensive: server payload shapes vary by tool).
fn array_len_any(snapshot: &Value, keys: &[&str]) -> Value {
    if let Some(object) = snapshot.as_object() {
        for result in object.values() {
            for key in keys {
                if let Some(array) = result.get(key).and_then(Value::as_array) {
                    return json!(array.len());
                }
            }
            if let Some(array) = result.as_array() {
                return json!(array.len());
            }
        }
    }
    Value::Null
}

/// Parses the optional `target` argument (bounded like all
/// external input).
fn parse_target_arg(args: &Value, required: bool) -> Result<Option<String>, GuiError> {
    match args.get("target") {
        None if !required => Ok(None),
        None => Err(GuiError::bad_arguments(
            "argument \"target\" is required (a natural-language description of the \
             UI element to locate)",
        )),
        Some(value) => {
            let Some(text) = value.as_str() else {
                return Err(GuiError::bad_arguments(
                    "argument \"target\" must be a string",
                ));
            };
            if text.is_empty() || text.chars().count() > vision::MAX_TARGET_CHARS {
                return Err(GuiError::bad_arguments(format!(
                    "argument \"target\" must be 1..={} characters",
                    vision::MAX_TARGET_CHARS
                )));
            }
            Ok(Some(text.to_string()))
        }
    }
}

/// An agent-route grounding answer: window-relative point,
/// confidence, and the optional C1 bbox.
type AgentAnswer = (i64, i64, f64, Option<vision::PixelBBox>);

/// Parses the optional `agent_answer` argument: absent → None;
/// present but malformed → an argument error (never silently
/// ignored — a caller who thinks it answered must learn it did
/// not). The C1 curative shape adds an optional pixel `bbox`
/// ({x_min, y_min, x_max, y_max}); when present, the act point
/// is derived as its centre by `hit_from_agent_answer`.
fn parse_agent_answer(args: &Value) -> Option<Result<AgentAnswer, GuiError>> {
    let answer = args.get("agent_answer")?;
    let parsed = (|| {
        let x = answer
            .get("x")
            .and_then(Value::as_i64)
            .ok_or_else(|| GuiError::bad_arguments("agent_answer.x must be an integer"))?;
        let y = answer
            .get("y")
            .and_then(Value::as_i64)
            .ok_or_else(|| GuiError::bad_arguments("agent_answer.y must be an integer"))?;
        let confidence = answer
            .get("confidence")
            .and_then(Value::as_f64)
            .ok_or_else(|| GuiError::bad_arguments("agent_answer.confidence must be a number"))?;
        let bbox = match answer.get("bbox") {
            None => None,
            Some(bbox) => {
                let field = |key: &str| {
                    bbox.get(key)
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            GuiError::bad_arguments(format!(
                                "agent_answer.bbox.{key} must be an integer"
                            ))
                        })
                        .and_then(|v| {
                            i32::try_from(v).map_err(|_| {
                                GuiError::bad_arguments(format!(
                                    "agent_answer.bbox.{key} is out of range"
                                ))
                            })
                        })
                };
                Some(vision::PixelBBox {
                    x_min: field("x_min")?,
                    y_min: field("y_min")?,
                    x_max: field("x_max")?,
                    y_max: field("y_max")?,
                })
            }
        };
        Ok((x, y, confidence, bbox))
    })();
    Some(parsed)
}

enum GuiOutcome {
    Observed(ObserveOutcome),
    Actuated(ActuateOutcome),
    Sequenced(SequenceOutcome),
}

/// Which per-app GUI tool a name denotes. The class gate and
/// the backend verb both follow from it: observe is read;
/// actuate and sequence are actuate-class.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuiToolKind {
    Observe,
    Actuate,
    Sequence,
}

/// Converts Epic's CallToolResult-shaped JSON into an rmcp result,
/// preserving content blocks and structured content. Unparseable
/// content degrades to a single text block rather than failing.
/// The refusal code a stdio downstream failure carries: era
/// refusals are their own code (the downstream is reachable but
/// speaks an era Seahawk cannot translate); everything else is
/// unavailability.
fn stdio_error_code(error: &crate::stddown::StdioError) -> &'static str {
    match error {
        crate::stddown::StdioError::Era(_) => codes::STDIO_ERA_REFUSED,
        crate::stddown::StdioError::Unavailable(_) => codes::STDIO_UNAVAILABLE,
    }
}

fn convert_downstream_result(value: Value) -> CallToolResult {
    let blocks: Vec<ContentBlock> = value
        .get("content")
        .and_then(|c| serde_json::from_value(c.clone()).ok())
        .unwrap_or_else(|| {
            vec![ContentBlock::text(
                value
                    .get("content")
                    .map(Value::to_string)
                    .unwrap_or_default(),
            )]
        });
    let is_error = value
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut result = if is_error {
        CallToolResult::error(blocks)
    } else {
        CallToolResult::success(blocks)
    };
    if let Some(structured) = value.get("structuredContent") {
        result.structured_content = Some(structured.clone());
    }
    result
}

/// The `seahawk_acquire` input schema (D-246/D-248 lane verb).
fn acquire_schema() -> Map<String, Value> {
    let mut props = Map::new();
    props.insert(
        "action".to_string(),
        json!({"type": "string", "enum": ["plan", "manifest", "verify", "ingest", "lifecycle", "delete_verified", "sweep", "fetch"], "description": "The lane action to run."}),
    );
    props.insert(
        "work".to_string(),
        json!({"type": "object", "description": "Work record (fields in properties). Required for plan/manifest/ingest.", "properties": {"slug": {"type": "string"}, "title": {"type": "string"}, "series": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}, "source_url": {"type": "string"}, "determination": {"type": "object"}, "tier_claim": {"type": "string"}}, "required": ["slug", "title", "source_url", "determination"]}),
    );
    props.insert(
        "slug".to_string(),
        json!({"type": "string", "description": "Work slug (verify / lifecycle / delete_verified)."}),
    );
    props.insert(
        "transport".to_string(),
        json!({"type": "string", "enum": ["browser_harness", "seahawk_fetch", "seahawk_gui"], "description": "Transport (default browser_harness). seahawk_gui refuses until S5 green. seahawk_fetch (D-503): the broker fetches HTTPS itself."}),
    );
    props.insert(
        "kind".to_string(),
        json!({"type": "string", "enum": ["file", "page"], "description": "Fetch kind. page: page.html evidence in the work dir (outside the media census). file: stream into the media dir under the final URL's name, caps enforced mid-stream, partials deleted on breach."}),
    );
    props.insert(
        "url".to_string(),
        json!({"type": "string", "description": "Fetch URL (HTTPS, allowlisted host). Required for kind=file; page defaults to source_url. Chain (D-504): page chains never leave the allowlist; a file chain may complete on the first site-designated foreign host (recorded site_designated_host + fetch_provenance); second foreign hop or cold foreign start refused. Max 5 hops."}),
    );
    props.insert(
        "mode".to_string(),
        json!({"type": "string", "enum": ["supervised", "unattended"], "description": "Session mode (default supervised); unattended refuses until S5 green."}),
    );
    props.insert(
        "capture_methods".to_string(),
        json!({"type": "object", "description": "Manifest: per-file capture overrides, name -> download|save_as_original|screenshot_derived (default download)."}),
    );
    props.insert(
        "state".to_string(),
        json!({"type": "string", "description": "Lifecycle: extraction state to record (e.g. registered, extracted_unverified, verified_complete, failed)."}),
    );
    props.insert(
        "extraction".to_string(),
        json!({"type": "object", "description": "Lifecycle: extraction evidence {record_count, output_hashes[]}; re-verified at deletion."}),
    );
    props.insert(
        "hold".to_string(),
        json!({"type": "string", "description": "Lifecycle: named hold; held media is never auto-deleted."}),
    );
    props.insert(
        "dry_run".to_string(),
        json!({"type": "boolean", "description": "delete_verified: report only (default true); false deletes after re-verification."}),
    );
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    schema.insert("required".to_string(), json!(["action"]));
    schema
}

fn typed_refusal(code: &str, message: &str) -> CallToolResult {
    let mut result = CallToolResult::error(vec![ContentBlock::text(format!("{code}: {message}"))]);
    result.structured_content = Some(json!({"error": {"code": code, "message": message}}));
    result
}

fn json_result(payload: &Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(payload).unwrap_or_default(),
    )]);
    result.structured_content = Some(payload.clone());
    result
}

impl SeahawkServer {
    /// Runs one `seahawk_acquire` action and records it in the
    /// op log (allowed and refused alike — D-246 evidence rule).
    fn acquire_call(&self, args: &Value) -> CallToolResult {
        let started = Instant::now();
        let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match self.acquire_inner(args) {
            Ok(payload) => {
                self.oplog.record(
                    ACQUIRE_TOOL,
                    Some("acquire"),
                    Some(args),
                    "ok",
                    Some(elapsed()),
                    None,
                );
                json_result(&payload)
            }
            Err(refusal) => {
                self.oplog.record(
                    ACQUIRE_TOOL,
                    Some("acquire"),
                    Some(args),
                    &format!("refused:{}", refusal.code),
                    Some(elapsed()),
                    Some(&refusal.message),
                );
                typed_refusal(refusal.code, &refusal.message)
            }
        }
    }

    /// Parses the work record + transport + mode and runs the
    /// acquisition `decide()` gate over them.
    fn acquire_gate(&self, args: &Value) -> Result<WorkRecord, acquisition::Refusal> {
        let work = WorkRecord::from_json(args.get("work").unwrap_or(&Value::Null))?;
        let transport = args
            .get("transport")
            .and_then(Value::as_str)
            .map(|raw| {
                Transport::parse(raw).ok_or_else(|| acquisition::Refusal {
                    code: acquisition::codes::BAD_RECORD,
                    message: format!("unknown transport {raw:?}"),
                })
            })
            .transpose()?
            .unwrap_or(Transport::BrowserHarness);
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .map(|raw| {
                Mode::parse(raw).ok_or_else(|| acquisition::Refusal {
                    code: acquisition::codes::BAD_RECORD,
                    message: format!("unknown mode {raw:?}"),
                })
            })
            .transpose()?
            .unwrap_or(Mode::Supervised);
        acquisition::decide_acquire(&work, transport, mode, self.config.acquisition.enabled)?;
        Ok(work)
    }

    fn acquire_slug(&self, args: &Value) -> Result<String, acquisition::Refusal> {
        args.get("slug")
            .and_then(Value::as_str)
            .or_else(|| {
                args.get("work")
                    .and_then(|w| w.get("slug"))
                    .and_then(Value::as_str)
            })
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
            .map(str::to_string)
            .ok_or_else(|| acquisition::Refusal {
                code: acquisition::codes::BAD_RECORD,
                message: "a work slug is required for this action".to_string(),
            })
    }

    /// The action dispatcher for the acquisition verb. All
    /// filesystem work is bounded by the lane's named limits in
    /// `acquisition.rs`; this function only routes and shapes
    /// results.
    fn acquire_inner(&self, args: &Value) -> Result<Value, acquisition::Refusal> {
        let root = self.config.acquisition.quarantine_dir.clone();
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match action {
            "plan" => {
                let work = self.acquire_gate(args)?;
                let dir = acquisition::work_dir(&root, &work.slug);
                std::fs::create_dir_all(acquisition::media_dir(&dir)).map_err(|e| {
                    acquisition::Refusal {
                        code: acquisition::codes::MANIFEST_INVALID,
                        message: format!("cannot create quarantine dirs: {e}"),
                    }
                })?;
                let transport = args
                    .get("transport")
                    .and_then(Value::as_str)
                    .and_then(Transport::parse)
                    .unwrap_or(Transport::BrowserHarness);
                let mode = args
                    .get("mode")
                    .and_then(Value::as_str)
                    .and_then(Mode::parse)
                    .unwrap_or(Mode::Supervised);
                Ok(acquisition::plan(&work, transport, mode, &root))
            }
            "manifest" => {
                let work = self.acquire_gate(args)?;
                let dir = acquisition::work_dir(&root, &work.slug);
                let methods = acquisition::parse_methods(args)?;
                let entries = acquisition::census_media(&acquisition::media_dir(&dir), &methods)?;
                let mut manifest =
                    acquisition::build_manifest(&work, &entries, acquisition::unix_now());
                // D-504: a work whose files arrived over a
                // site-designated host carries that host in the
                // manifest, via the fetch history the fetch
                // action wrote.
                acquisition::attach_fetch_provenance(&mut manifest, &dir);
                acquisition::write_json_atomic(&dir.join("manifest.json"), &manifest)?;
                Ok(manifest)
            }
            "verify" => {
                let slug = self.acquire_slug(args)?;
                let dir = acquisition::work_dir(&root, &slug);
                let manifest = acquisition::load_manifest(&dir.join("manifest.json"))?;
                acquisition::verify_manifest(&manifest, &acquisition::media_dir(&dir))
            }
            "ingest" => {
                let work = self.acquire_gate(args)?;
                let dir = acquisition::work_dir(&root, &work.slug);
                let manifest_path = dir.join("manifest.json");
                let manifest = acquisition::load_manifest(&manifest_path)?;
                acquisition::verify_manifest(&manifest, &acquisition::media_dir(&dir))?;
                if !acquisition::manifest_has_ingestible_original(&manifest) {
                    return Err(acquisition::Refusal {
                        code: acquisition::codes::NO_MEDIA,
                        message: "manifest holds no ingestible original media (a ZIP must \
                                  be unpacked to media files before neemu ingest)"
                            .to_string(),
                    });
                }
                let packet =
                    acquisition::ingest_packet(&work, &manifest, &acquisition::media_dir(&dir));
                acquisition::write_json_atomic(&dir.join("ingest-packet.json"), &packet)?;
                acquisition::record_lifecycle(&manifest_path, "ingest_prepared", None, None)?;
                Ok(packet)
            }
            "fetch" => {
                // D-503: the broker process itself fetches, and
                // only under the seahawk_fetch transport. The
                // transport requirement is checked before the
                // decide() gate so a fetch attempted under any
                // other transport refuses as the caller error it
                // is; decide() then applies unchanged (lane
                // enabled, CLEARED determination, allowlisted
                // source host, supervised-only under the S5 gate).
                let transport = args
                    .get("transport")
                    .and_then(Value::as_str)
                    .map(|raw| {
                        Transport::parse(raw).ok_or_else(|| acquisition::Refusal {
                            code: acquisition::codes::BAD_RECORD,
                            message: format!("unknown transport {raw:?}"),
                        })
                    })
                    .transpose()?
                    .unwrap_or(Transport::BrowserHarness);
                if transport != Transport::SeahawkFetch {
                    return Err(acquisition::Refusal {
                        code: acquisition::codes::BAD_RECORD,
                        message: format!(
                            "action fetch requires transport \"seahawk_fetch\" (got {:?}); \
                             the other transports place files themselves",
                            transport.as_str()
                        ),
                    });
                }
                let work = WorkRecord::from_json(args.get("work").unwrap_or(&Value::Null))?;
                let mode = args
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(|raw| {
                        Mode::parse(raw).ok_or_else(|| acquisition::Refusal {
                            code: acquisition::codes::BAD_RECORD,
                            message: format!("unknown mode {raw:?}"),
                        })
                    })
                    .transpose()?
                    .unwrap_or(Mode::Supervised);
                acquisition::decide_acquire(
                    &work,
                    transport,
                    mode,
                    self.config.acquisition.enabled,
                )?;
                let kind = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .filter(|k| *k == "page" || *k == "file")
                    .ok_or_else(|| acquisition::Refusal {
                        code: acquisition::codes::BAD_RECORD,
                        message: "action fetch requires kind \"page\" or \"file\"".to_string(),
                    })?;
                let url = match kind {
                    "page" => args
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())
                        .unwrap_or(&work.source_url)
                        .to_string(),
                    _ => args
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())
                        .ok_or_else(|| acquisition::Refusal {
                            code: acquisition::codes::BAD_RECORD,
                            message: "action fetch kind=file requires a url".to_string(),
                        })?
                        .to_string(),
                };
                acquisition::check_fetch_target(&url, &acquisition::ALLOWED_DOMAINS)?;
                let client = acquisition::build_fetch_client()?;
                let limits = acquisition::FetchLimits::lane();
                match kind {
                    "page" => acquisition::fetch_page(
                        &client,
                        &work,
                        &url,
                        &root,
                        &acquisition::ALLOWED_DOMAINS,
                        &limits,
                    ),
                    _ => acquisition::fetch_file(
                        &client,
                        &work,
                        &url,
                        &root,
                        &acquisition::ALLOWED_DOMAINS,
                        &limits,
                    ),
                }
            }
            "lifecycle" => {
                if !self.config.acquisition.enabled {
                    return Err(acquisition::Refusal {
                        code: acquisition::codes::DISABLED,
                        message: "the acquisition lane is not enabled in policy".to_string(),
                    });
                }
                let slug = self.acquire_slug(args)?;
                let dir = acquisition::work_dir(&root, &slug);
                let state = args
                    .get("state")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| acquisition::Refusal {
                        code: acquisition::codes::BAD_RECORD,
                        message: "lifecycle requires a non-empty state".to_string(),
                    })?;
                let extraction = args.get("extraction").cloned();
                let hold = args.get("hold").and_then(Value::as_str).map(str::to_string);
                acquisition::record_lifecycle(&dir.join("manifest.json"), state, extraction, hold)
            }
            "delete_verified" => {
                if !self.config.acquisition.enabled {
                    return Err(acquisition::Refusal {
                        code: acquisition::codes::DISABLED,
                        message: "the acquisition lane is not enabled in policy".to_string(),
                    });
                }
                let slug = self.acquire_slug(args)?;
                let dir = acquisition::work_dir(&root, &slug);
                let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
                acquisition::execute_deletion(&dir, dry_run, acquisition::unix_now())
            }
            "sweep" => Ok(acquisition::sweep_report(&root)),
            other => Err(acquisition::Refusal {
                code: acquisition::codes::BAD_RECORD,
                message: format!(
                    "unknown acquisition action {other:?}; expected plan | manifest | \
                     verify | ingest | fetch | lifecycle | delete_verified | sweep"
                ),
            }),
        }
    }
}

impl ServerHandler for SeahawkServer {
    fn get_info(&self) -> InitializeResult {
        let mut server_info = Implementation::default();
        server_info.name = "seahawk".to_string();
        server_info.version = env!("CARGO_PKG_VERSION").to_string();
        let mut info = InitializeResult::default();
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        let mut extensions = ExtensionCapabilities::new();
        extensions.insert(app::UI_EXTENSION_ID.to_string(), app::extension_settings());
        capabilities.extensions = Some(extensions);
        info.capabilities = capabilities;
        info.server_info = server_info;
        info.instructions = Some(
            "Seahawk brokers Unreal Engine's editor MCP server. Every tools/call must \
             carry the agent token in _meta[\"seahawk/agent_token\"] (enforced by the \
             wire guard). Execute-class tools are default-deny: they additionally \
             require policy enablement and a per-call operator token in \
             _meta[\"seahawk/operator_token\"]. Registered GUI applications appear \
             as gui.<app>.observe (read) and gui.<app>.actuate (actuate-class: the \
             same default-deny two-key rule, enabled via policy.actuate_enabled). \
             Vision grounding (S5): gui.observe captures a registered app's window \
             WITH display geometry and stores the frame under its sha256; \
             gui.ground turns a target description into coordinates in that frame \
             (the broker's local vision model, or answer the broker's ticket \
             yourself with agent_answer); gui.act_verified actuates through the \
             same actuate gate and verifies the expected effect against a fresh \
             capture, re-grounding and retrying at most twice before refusing. \
             Target adapters (generalization): target.list declares every \
             automation target — Unreal and Blender (scripted-deep), Unity and \
             Godot when configured (scripted-deep: unity.run_method and \
             godot.run_script are execute-class under the same two-key rule), \
             and a generic-GUI floor for applications with no scripting API \
             (gui.floor_windows / gui.floor_screenshot read-class, \
             gui.floor_act actuate-class; the floor declares no execution and \
             no state beyond what its window list and screenshots show). \
             Stdio downstreams (operator-registered [[stdio]] servers) appear as \
             stdio.<id>.<tool> under the stdio profile pack: discovered from each \
             server's own tools/list, era-negotiated at the seam (legacy eras \
             translated; an era Seahawk cannot translate is refused loudly), and \
             classified only by operator policy — an unclassified stdio tool is \
             withheld, never served."
                .to_string(),
        );
        info
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    async fn list_tools(
        &self,
        _params: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = Self::native_tools();
        // GUI tools come from policy registrations, not from the
        // downstream: they are listed whether or not an editor is
        // running.
        tools.extend(self.config.gui_apps.iter().flat_map(crate::gui::gui_tools));
        // S5 vision tools are broker-level (the app is an
        // argument), likewise independent of the downstream.
        tools.extend(Self::vision_tools());
        // D-230 wiring: the read-class feedback tool, likewise
        // independent of the downstream and of tooling config
        // (an unconfigured deployment refuses its calls typed).
        tools.push(Self::feedback_tool());
        // The Blender provider's tools, listed only when a
        // `[blender]` downstream is configured — the provider is
        // a deployment, not a default (DESIGN §1).
        if self.config.blender.is_some() {
            tools.extend(Self::blender_tools());
        }
        // The target adapters' tools (generalization,
        // 2026-11-24), each listed only when its section is
        // configured — adapters are deployments, not defaults.
        if self.config.unity.is_some() {
            tools.extend(Self::unity_tools());
        }
        if self.config.godot.is_some() {
            tools.extend(Self::godot_tools());
        }
        if self.config.floor.is_some() {
            tools.extend(Self::floor_tools());
        }
        if let Some(surface) = self.surface_snapshot().await {
            tools.extend(surface.tools.iter().map(Self::brokered_tool));
        }
        // Stdio downstreams ([[stdio]]): tools discovered from
        // each live downstream's own tools/list, classified by
        // operator policy only. A downstream that is down or
        // era-refused contributes no tools here; the surface
        // census (seahawk_surface) reports it by name. The pack
        // is trigger-scoped: a profile that does not serve it
        // never spawns its downstreams.
        if self
            .config
            .tool_profile
            .serves_pack(crate::profile::Pack::Stdio)
        {
            for snapshot in self.stdio_snapshots().await {
                tools.extend(snapshot.surface.tools.iter().map(Self::brokered_tool));
            }
        }
        // D-934: the launch profile scopes the served surface.
        // `full` retains everything, so its list is the
        // unfiltered surface by construction.
        let profile = &self.config.tool_profile;
        tools.retain(|tool| profile.serves_tool(&tool.name));
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn list_resources(
        &self,
        _params: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult {
            resources: vec![app::dashboard_resource()],
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if request.uri != app::DASHBOARD_URI {
            return Err(McpError::invalid_params(
                format!("unknown resource: {}", request.uri),
                None,
            ));
        }
        let payload = self.dashboard_payload().await;
        let html = app::render_dashboard(&payload);
        Ok(
            ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
                uri: app::DASHBOARD_URI.to_string(),
                mime_type: Some(app::APP_MIME_TYPE.to_string()),
                text: html,
                meta: Some(app::resource_ui_meta()),
            }])
            .into(),
        )
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.as_ref();
        if name.is_empty() {
            return Err(McpError::invalid_params(
                "tool name must be non-empty",
                None,
            ));
        }
        let arguments = request
            .arguments
            .as_ref()
            .map(|m| Value::Object(m.clone()))
            .unwrap_or_else(|| json!({}));
        // D-934: the profile scopes the callable surface exactly
        // as it scopes tools/list — a tool the launch profile
        // does not serve is unknown to this process and refused
        // with the same typed refusal as a name outside the
        // downstream surface. This gate only ever narrows:
        // decide()/policy still govern every served tool.
        if !self.config.tool_profile.serves_tool(name) {
            let Decision::Refuse { code, message } = policy::unknown_tool(name) else {
                unreachable!()
            };
            self.oplog.record(
                name,
                None,
                Some(&arguments),
                &format!("refused:{code}"),
                None,
                None,
            );
            return Ok(typed_refusal(code, &message).into());
        }
        // GUI tools dispatch before the brokered surface: their
        // names are Seahawk's own (policy-built), matched
        // case-insensitively so a case variant hits the same
        // decide() gate as the canonical name.
        if let Some((app, kind)) = self
            .gui_targets
            .get(&name.to_lowercase())
            .map(|(app, kind)| (app.clone(), *kind))
        {
            let operator_token = context
                .meta
                .get(META_OPERATOR_TOKEN)
                .and_then(Value::as_str)
                .map(str::to_string);
            let result = self.gui_call(&app, kind, arguments, operator_token).await;
            return Ok(result.into());
        }
        // S5 vision tools: broker-level names in the same `gui.`
        // namespace, matched before the unknown-name refusal
        // below. The app is an argument, validated against the
        // same registrations inside the handlers.
        if name.eq_ignore_ascii_case(VISION_OBSERVE) {
            return Ok(self.vision_observe(arguments).await.into());
        }
        if name.eq_ignore_ascii_case(VISION_GROUND) {
            return Ok(self.vision_ground(arguments).await.into());
        }
        if name.eq_ignore_ascii_case(CODE_FEEDBACK) {
            return Ok(self.code_feedback(arguments).await.into());
        }
        if name.eq_ignore_ascii_case(VISION_ACT_VERIFIED) {
            let operator_token = context
                .meta
                .get(META_OPERATOR_TOKEN)
                .and_then(Value::as_str)
                .map(str::to_string);
            return Ok(self
                .vision_act_verified(arguments, operator_token)
                .await
                .into());
        }
        // The Blender provider's tools: Seahawk's own namespace,
        // dispatched to the provider client (never to the UE
        // downstream). Unknown `blender.` names refuse inside
        // the handler without downstream contact.
        if name.to_lowercase().starts_with("blender.") {
            return Ok(self
                .blender_call(name, &arguments, &context.meta.0)
                .await?
                .into());
        }
        // The target adapters' namespaces (generalization,
        // 2026-11-24): Seahawk's own, dispatched to the
        // adapters — never to the UE downstream. Unknown names
        // refuse inside the handler. The floor's tools ride the
        // `gui.` namespace but are exact names, matched here
        // before the unknown-`gui.` refusal below.
        if name.to_lowercase().starts_with("unity.") {
            return Ok(self
                .adapter_call("unity", name, &arguments, &context.meta.0)
                .await?
                .into());
        }
        if name.to_lowercase().starts_with("godot.") {
            return Ok(self
                .adapter_call("godot", name, &arguments, &context.meta.0)
                .await?
                .into());
        }
        if crate::model::floor_tool_names()
            .iter()
            .any(|tool| tool.eq_ignore_ascii_case(name))
        {
            return Ok(self
                .adapter_call("floor", name, &arguments, &context.meta.0)
                .await?
                .into());
        }
        // Stdio downstreams: Seahawk's own namespace, dispatched
        // to the supervisor — never to the UE downstream. Unknown
        // ids and unknown tools refuse inside the handler.
        if name.to_lowercase().starts_with("stdio.") {
            let operator_token = context
                .meta
                .0
                .get(META_OPERATOR_TOKEN)
                .and_then(Value::as_str)
                .map(str::to_string);
            let this = self.clone();
            let name = name.to_string();
            return Ok(tokio::task::spawn_blocking(move || {
                this.stdio_call(&name, arguments, operator_token)
            })
            .await
            .map_err(|e| McpError::internal_error(format!("stdio task failed: {e}"), None))?
            .into());
        }
        // The `gui.` prefix is Seahawk's own namespace: a name in
        // it that policy did not register is unknown, full stop —
        // it is never forwarded downstream (where it would blur
        // provenance) and its refusal does not depend on whether
        // an editor happens to be running.
        if name.to_lowercase().starts_with("gui.") {
            let Decision::Refuse { code, message } = policy::unknown_tool(name) else {
                unreachable!()
            };
            self.oplog.record(
                name,
                None,
                Some(&arguments),
                &format!("refused:{code}"),
                None,
                None,
            );
            return Ok(typed_refusal(code, &message).into());
        }
        let result = match name {
            NATIVE_STATUS => self.status_result(),
            TARGET_LIST => json_result(&json!({"targets": self.targets.declarations()})),
            NATIVE_SURFACE => {
                let refresh = arguments
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.surface_result(refresh).await
            }
            NATIVE_OPLOG => {
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 500);
                let entries = self.oplog.read_recent(usize::try_from(limit).unwrap_or(50));
                json_result(&json!({"entries": entries}))
            }
            ACQUIRE_TOOL => {
                let this = self.clone();
                tokio::task::spawn_blocking(move || this.acquire_call(&arguments))
                    .await
                    .map_err(|e| {
                        McpError::internal_error(format!("acquire task failed: {e}"), None)
                    })?
            }
            _ => {
                let operator_token = context
                    .meta
                    .get(META_OPERATOR_TOKEN)
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let this = self.clone();
                let name = name.to_string();
                tokio::task::spawn_blocking(move || {
                    this.brokered_call(&name, arguments, operator_token)
                })
                .await
                .map_err(|e| McpError::internal_error(format!("broker task failed: {e}"), None))?
            }
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{GuiApp, ToolClass, ToolRecord};
    use crate::profile::{Pack, ToolProfile};

    fn sample_record(name: &str) -> ToolRecord {
        let (toolset, short) = name.rsplit_once('.').expect("dotted name");
        ToolRecord {
            name: name.to_string(),
            toolset: toolset.to_string(),
            short_name: short.to_string(),
            description: "sample".to_string(),
            input_schema: json!({"type": "object"}),
            class: ToolClass::Read,
        }
    }

    /// The coverage law (D-934): every tool the server builds
    /// belongs to exactly one pack or to the always-served
    /// core, and profile classification agrees with the real
    /// constructors — a future tool added to any constructor
    /// lands in this census and needs its pack pinned here.
    #[test]
    fn coverage_law_over_real_surface_constructors() {
        let mut census: Vec<(String, Option<Pack>)> = Vec::new();
        for tool in SeahawkServer::native_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        for tool in SeahawkServer::vision_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        for tool in SeahawkServer::blender_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        for tool in SeahawkServer::unity_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        for tool in SeahawkServer::godot_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        for tool in SeahawkServer::floor_tools() {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        let feedback = SeahawkServer::feedback_tool();
        census.push((
            feedback.name.to_string(),
            ToolProfile::pack_of(&feedback.name),
        ));
        let app = GuiApp {
            name: "blender".to_string(),
            display_name: "Blender".to_string(),
            window_match: vec!["Blender".to_string()],
        };
        for tool in crate::gui::gui_tools(&app) {
            census.push((tool.name.to_string(), ToolProfile::pack_of(&tool.name)));
        }
        let brokered = SeahawkServer::brokered_tool(&sample_record(
            "EditorToolset.EditorAppToolset.GetSelectedActors",
        ));
        census.push((
            brokered.name.to_string(),
            ToolProfile::pack_of(&brokered.name),
        ));
        // Stdio tools are dynamic (per-[[stdio]] discovery), so
        // the census pins one sample served name, as it does for
        // the brokered surface.
        let stdio_sample = SeahawkServer::brokered_tool(&sample_record("stdio.fixture.echo"));
        census.push((
            stdio_sample.name.to_string(),
            ToolProfile::pack_of(&stdio_sample.name),
        ));

        let expected: Vec<(&str, Option<Pack>)> = vec![
            ("seahawk_status", None),
            ("seahawk_surface", None),
            ("seahawk_oplog", None),
            ("target.list", None),
            ("seahawk_acquire", Some(Pack::Acquire)),
            ("gui.observe", Some(Pack::Vision)),
            ("gui.ground", Some(Pack::Vision)),
            ("gui.act_verified", Some(Pack::Vision)),
            ("blender.session_status", Some(Pack::Blender)),
            ("blender.scene_census", Some(Pack::Blender)),
            ("blender.gp_capture", Some(Pack::Blender)),
            ("blender.artifact_validate", Some(Pack::Blender)),
            ("blender.gp_replay", Some(Pack::Blender)),
            ("blender.paint_apply", Some(Pack::Blender)),
            ("blender.stroke_to_shell", Some(Pack::Blender)),
            ("blender.shells_along_flow", Some(Pack::Blender)),
            ("blender.image_export_png", Some(Pack::Blender)),
            ("blender.proof_render", Some(Pack::Blender)),
            ("blender.blend_save", Some(Pack::Blender)),
            ("blender.scene_open", Some(Pack::Blender)),
            ("blender.pose_capture", Some(Pack::Blender)),
            ("blender.pose_apply", Some(Pack::Blender)),
            ("blender.curve_capture", Some(Pack::Blender)),
            ("blender.curve_apply", Some(Pack::Blender)),
            ("blender.take_capture", Some(Pack::Blender)),
            ("blender.take_apply", Some(Pack::Blender)),
            ("blender.rig_apply", Some(Pack::Blender)),
            ("blender.take_validate", Some(Pack::Blender)),
            ("blender.gp_capture_range", Some(Pack::Blender)),
            ("blender.gp_replay_range", Some(Pack::Blender)),
            ("blender.take_render", Some(Pack::Blender)),
            ("blender.contact_sheet", Some(Pack::Blender)),
            ("blender.sim_bake", Some(Pack::Blender)),
            ("blender.take_export", Some(Pack::Blender)),
            ("unity.status", Some(Pack::Unity)),
            ("unity.projects", Some(Pack::Unity)),
            ("unity.inspect", Some(Pack::Unity)),
            ("unity.run_method", Some(Pack::Unity)),
            ("godot.status", Some(Pack::Godot)),
            ("godot.inspect", Some(Pack::Godot)),
            ("godot.run_script", Some(Pack::Godot)),
            ("gui.floor_windows", Some(Pack::Gui)),
            ("gui.floor_screenshot", Some(Pack::Gui)),
            ("gui.floor_act", Some(Pack::Gui)),
            ("code.feedback", Some(Pack::Feedback)),
            ("gui.blender.observe", Some(Pack::Gui)),
            ("gui.blender.actuate", Some(Pack::Gui)),
            ("gui.blender.sequence", Some(Pack::Gui)),
            (
                "EditorToolset.EditorAppToolset.GetSelectedActors",
                Some(Pack::Broker),
            ),
            ("stdio.fixture.echo", Some(Pack::Stdio)),
        ];
        assert_eq!(census.len(), expected.len());
        for (name, pack) in &census {
            let want = expected
                .iter()
                .find(|(pinned, _)| pinned == name)
                .map(|(_, pack)| *pack);
            assert_eq!(*pack, want.expect("census name is pinned"), "{name}");
            // Each tool is served by its home profile and — for
            // pack tools — withheld by core alone.
            match pack {
                None => assert!(ToolProfile::core().serves_tool(name), "{name}"),
                Some(pack) => {
                    assert!(!ToolProfile::core().serves_tool(name), "{name}");
                    let home = ToolProfile::parse(pack.name()).expect("pack word");
                    assert!(home.serves_tool(name), "{name}");
                }
            }
            assert!(ToolProfile::full().serves_tool(name), "{name}");
        }
    }
}
