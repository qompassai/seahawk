//! The server-side decision point, in the fleet mold: a pure
//! `decide()` over (tool class, policy, operator-token state) that
//! the handler calls for every brokered tool. Guard-level agent
//! authentication happens earlier (guard.rs); this module owns the
//! class gate and the execute gate.

use sha2::{Digest, Sha256};

use std::path::Path;

use serde_json::Value;

use crate::config::Config;
use crate::model::{ToolClass, ToolRecord};

/// Seahawk's typed refusal codes (carried in the `error.code` field
/// of the structured refusal result, fleet mold).
pub mod codes {
    pub const EXECUTE_DISABLED: &str = "seahawk_execute_disabled";
    pub const EXECUTE_NO_OPERATOR_TOKEN_CONFIGURED: &str = "seahawk_execute_no_operator_token";
    pub const ACTUATE_DISABLED: &str = "seahawk_actuate_disabled";
    pub const ACTUATE_NO_OPERATOR_TOKEN_CONFIGURED: &str = "seahawk_actuate_no_operator_token";
    pub const OPERATOR_REQUIRED: &str = "seahawk_operator_required";
    pub const UNCLASSIFIED: &str = "seahawk_unclassified";
    pub const UNKNOWN_TOOL: &str = "seahawk_unknown_tool";
    pub const GUI_UNAVAILABLE: &str = "seahawk_gui_unavailable";
    pub const GUI_NO_WINDOW: &str = "seahawk_gui_no_window";
    pub const GUI_UNKNOWN_ACTION: &str = "seahawk_gui_unknown_action";
    pub const GUI_ACTION_FAILED: &str = "seahawk_gui_action_failed";
    /// S5: the referenced screenshot is not in the broker's frame
    /// store (unknown digest, or evicted).
    pub const GUI_NO_FRAME: &str = "seahawk_gui_no_frame";
    /// S5: the grounder ran and reported no confident location
    /// (not found, or below the configured confidence floor).
    pub const GUI_GROUND_FAILED: &str = "seahawk_gui_ground_failed";
    /// S5: the requested grounding route is not available (no
    /// local vision grounder configured, or it cannot be reached).
    pub const GUI_GROUNDER_UNAVAILABLE: &str = "seahawk_gui_grounder_unavailable";
    /// S5: an actuation happened but the post-action verification
    /// did not observe the expected effect (bounded correction
    /// exhausted). The action is NOT silently retried further.
    pub const GUI_VERIFY_MISMATCH: &str = "seahawk_gui_verify_mismatch";
    /// S5: the requested verification check cannot be evaluated
    /// by the configured grounder route; the call is refused
    /// before acting rather than acting unverified.
    pub const GUI_VERIFY_UNAVAILABLE: &str = "seahawk_gui_verify_unavailable";
    /// S5 curative (C4): a frame captured for verification is
    /// (near-)uniform — an unpainted or crashed window — and so
    /// cannot verify anything; the act is refused rather than
    /// judged against a blank.
    pub const GUI_SUSPECT_BLANK: &str = "seahawk_gui_suspect_blank";
    /// S5 curative (C4): the caller pinned a `window_id` and the
    /// window that resolves now is a different one (or the pin
    /// no longer resolves) — never a silent re-match by title.
    pub const GUI_WINDOW_MISMATCH: &str = "seahawk_gui_window_mismatch";
    /// Stale-frame cure (2026-12-24): a freshness-demanding observe
    /// (`require_fresh` / `must_differ_from`) polled until its
    /// bounded deadline and the screen never changed — the target
    /// app is not presenting new frames. The frozen frame is NOT
    /// served as if current; the caller decides how to proceed.
    pub const STALE_FRAME: &str = "seahawk_stale_frame";
    /// Pool/swallow cure (2026-12-25): an actuation's delivery
    /// could not be assured — after the broker requested input
    /// focus for the target window, the server's focus did not
    /// settle on that window (or a descendant) inside the bounded
    /// verification window, so synthetic key events would have
    /// been delivered to whatever window did hold focus. The
    /// actuation is refused BEFORE any key is sent; it is never
    /// reported ok on spec.
    pub const FOCUS_UNCONFIRMED: &str = "seahawk_focus_unconfirmed";
    /// Wiring (D-230): no configured tooling route can serve a
    /// `code.feedback` check (server unconfigured, unspawned, or
    /// the language unpinned) — feedback reports unavailable,
    /// never an assumed-clean result.
    pub const TOOLING_UNAVAILABLE: &str = "seahawk_tooling_unavailable";
    /// Wiring (D-230): the feedback episode bound (3 calls per
    /// workspace+files window) is exhausted and the last result
    /// was still dirty — the caller must change strategy.
    pub const FEEDBACK_UNRESOLVED: &str = "seahawk_code_feedback_unresolved";
    /// Wiring (D-230): a file changed on disk while its feedback
    /// was being computed, and the re-check still diverges — the
    /// result would describe a file that no longer exists in
    /// that form.
    pub const FEEDBACK_STALE: &str = "seahawk_feedback_stale";
    pub const UNAUTHORIZED: &str = "seahawk_unauthorized";
    pub const DOWNSTREAM_UNAVAILABLE: &str = "seahawk_downstream_unavailable";
    /// Stdio downstreams: the named downstream is down — spawn
    /// failure, dead child, broken pipe, timeout, or an
    /// exhausted restart budget.
    pub const STDIO_UNAVAILABLE: &str = "seahawk_stdio_unavailable";
    /// Stdio downstreams: era negotiation failed — the
    /// downstream would not settle on an era Seahawk can
    /// translate. Refused loudly per-downstream; the session is
    /// never silently downgraded.
    pub const STDIO_ERA_REFUSED: &str = "seahawk_stdio_era_refused";
    pub const BAD_ARGUMENTS: &str = "seahawk_bad_arguments";
    /// Blender provider: the downstream addon is not configured
    /// or cannot be reached / cannot establish a session.
    pub const BLENDER_UNAVAILABLE: &str = "seahawk_blender_unavailable";
    /// Blender provider: the session reports a Blender build
    /// other than the pinned one in policy; write/execute calls
    /// are refused (reads still serve, DESIGN §4).
    pub const BLENDER_BUILD_MISMATCH: &str = "seahawk_blender_build_mismatch";
    /// Blender provider: a file-op path is outside every
    /// policy-listed root for that op — refused before the
    /// downstream is contacted (DESIGN §4).
    pub const BLENDER_PATH_REFUSED: &str = "seahawk_blender_path_refused";
    /// Blender provider: a stroke artifact failed validation
    /// (schema, bounds, exclusion set, or content hash) —
    /// refused before the downstream is contacted (DESIGN §2–3).
    pub const BLENDER_ARTIFACT_INVALID: &str = "seahawk_blender_artifact_invalid";
    /// Blender provider: the addon answered with an error.
    pub const BLENDER_PROVIDER_ERROR: &str = "seahawk_blender_provider_error";
    /// Target adapters (generalization): no adapter is declared
    /// for the named target id.
    pub const TARGET_UNKNOWN: &str = "seahawk_target_unknown";
    /// Target adapters: the named target does not declare the
    /// requested operation in its capability declaration — the
    /// refusal is by declaration, before the target was touched.
    pub const TARGET_CAPABILITY: &str = "seahawk_target_capability";
    /// Target adapters: the target is not configured on this
    /// broker, or its transport cannot be reached.
    pub const TARGET_UNAVAILABLE: &str = "seahawk_target_unavailable";
    /// Target adapters: the adapter ran and the operation
    /// failed; the message carries the target's own report.
    pub const TARGET_FAILED: &str = "seahawk_target_failed";
    /// Write-class gate (E-5 cure): a destructive-subclass
    /// write tool is not enabled in policy
    /// (`policy.write_destructive_enabled`); the subclass is
    /// default-deny like actuate/execute.
    pub const WRITE_DESTRUCTIVE_DISABLED: &str = "seahawk_write_destructive_disabled";
    /// Write-class gate (E-5 cure): a destructive-subclass
    /// write tool is enabled but no operator token is
    /// configured, so the subclass is impossible.
    pub const WRITE_DESTRUCTIVE_NO_OPERATOR_TOKEN_CONFIGURED: &str =
        "seahawk_write_destructive_no_operator_token";
    /// Write-class gate (E-5 cure): a path argument in a
    /// write call is outside the write roots (content or
    /// file), or escapes upward out of them — refused before
    /// the downstream is contacted.
    pub const WRITE_PATH_REFUSED: &str = "seahawk_write_path_refused";
    /// Write-class gate (E-5 cure): a generic property
    /// writer's target is a class/settings object, a
    /// class-default object, a filesystem path, or outside
    /// the write content roots.
    pub const WRITE_TARGET_REFUSED: &str = "seahawk_write_target_refused";
}

#[derive(Debug, Eq, PartialEq)]
pub enum Decision {
    Allow,
    Refuse { code: &'static str, message: String },
}

impl Decision {
    fn refuse(code: &'static str, message: String) -> Self {
        Self::Refuse { code, message }
    }
}

/// What the handler knows about the requested tool.
pub enum ToolKnowledge<'a> {
    /// Present downstream and classified.
    Classified(&'a ToolRecord),
    /// Present downstream but with no class: withheld by default.
    Unclassified,
}

/// Decides one brokered call.
///
/// - read: allowed (agent authentication already happened in
///   the guard).
/// - write: decided per tool, with the call's arguments, by
///   `write_gate` — the class as a whole is no longer allowed
///   (E-5 cure, 2026-12-09).
/// - actuate/execute: allowed only when the operator enabled this
///   tool in policy AND a valid per-call operator token was
///   presented AND an operator token is configured at all. The
///   two classes share the two-key rule; only the enablement list
///   and the refusal codes differ.
/// - unclassified: always refused.
pub fn decide(
    knowledge: &ToolKnowledge<'_>,
    config: &Config,
    operator_token_ok: bool,
    arguments: &Value,
) -> Decision {
    let ToolKnowledge::Classified(record) = knowledge else {
        return Decision::refuse(
            codes::UNCLASSIFIED,
            "tool is not in Seahawk's class table; unclassified tools are \
             withheld by default — an operator can classify it via \
             policy.class_overrides"
                .to_string(),
        );
    };
    match record.class {
        ToolClass::Read => Decision::Allow,
        ToolClass::Write => write_gate(record, arguments, config, operator_token_ok),
        ToolClass::Actuate => two_key_gate(
            config.actuate_is_enabled(&record.name),
            record,
            "actuate",
            "policy.actuate_enabled",
            codes::ACTUATE_DISABLED,
            codes::ACTUATE_NO_OPERATOR_TOKEN_CONFIGURED,
            config,
            operator_token_ok,
        ),
        ToolClass::Execute => two_key_gate(
            config.execute_is_enabled(&record.name),
            record,
            "execute",
            "policy.execute_enabled",
            codes::EXECUTE_DISABLED,
            codes::EXECUTE_NO_OPERATOR_TOKEN_CONFIGURED,
            config,
            operator_token_ok,
        ),
    }
}

/// The default-deny two-key gate shared by the actuate and execute
/// classes: per-tool policy enablement is the first key, a distinct
/// per-call operator token is the second. Neither key alone opens
/// the gate, and with no operator token configured the class is
/// impossible, not merely closed.
#[allow(clippy::too_many_arguments)]
fn two_key_gate(
    enabled: bool,
    record: &ToolRecord,
    class_word: &str,
    enablement_key: &str,
    disabled_code: &'static str,
    no_token_code: &'static str,
    config: &Config,
    operator_token_ok: bool,
) -> Decision {
    if !enabled {
        return Decision::refuse(
            disabled_code,
            format!(
                "{} is {class_word}-class and is not enabled in policy \
                 ({enablement_key}); {class_word}-class calls are default-deny",
                record.name
            ),
        );
    }
    if config.operator_token_digest.is_none() {
        return Decision::refuse(
            no_token_code,
            format!(
                "{} is enabled in policy but no operator token is \
                 configured (server.operator_token); {class_word} is \
                 impossible without one",
                record.name
            ),
        );
    }
    if !operator_token_ok {
        return Decision::refuse(
            codes::OPERATOR_REQUIRED,
            format!(
                "{} is {class_word}-class; the call must carry a valid \
                 operator token in _meta[\"seahawk/operator_token\"], \
                 distinct from the agent token",
                record.name
            ),
        );
    }
    Decision::Allow
}

/// The write-class gate (E-5 cure, 2026-12-09; audit finding
/// E-5: `Read | Write => Allow` over 409 brokered tools,
/// arguments forwarded verbatim). The write class stops being
/// a class here: a brokered write call is decided per tool,
/// with its arguments.
///
/// - The Blender provider's write tools are exempt: they
///   mutate in-memory editor state, their file-touching ops
///   are execute-class, and their argument checks (artifact
///   validation, per-op path roots) run in the provider
///   handler (DESIGN §4).
/// - The destructive subclass (asset/level-object
///   destruction, compiled in at `model::DESTRUCTIVE_WRITE_TOOLS`
///   plus operator additions) is default-deny under the same
///   two-key rule as actuate/execute.
/// - The generic property writers (compiled in at
///   `model::PROPERTY_WRITER_TOOLS` plus operator additions)
///   get a confined target: a content object under the write
///   content roots, never a class/settings object or a
///   class-default object — the census flagged these tools as
///   able to "reach almost any UObject, including settings
///   objects" (SURFACE.md §5).
/// - Every write call's path-shaped string arguments are
///   confined: UE content/object paths under
///   `policy.write_content_roots` (default `/Game`), filesystem
///   paths under `policy.write_file_roots` (default: none, so
///   file-path arguments are refused until the operator names
///   roots). `/Script/...` class references are references,
///   not targets: naming a class does not mutate it, so they
///   pass the generic scan (the property-writer and
///   destructive target checks refuse them as targets).
fn write_gate(
    record: &ToolRecord,
    arguments: &Value,
    config: &Config,
    operator_token_ok: bool,
) -> Decision {
    if crate::model::blender_class(&record.name).is_some() {
        return Decision::Allow;
    }
    if config.write_is_destructive(&record.name) {
        let decision = two_key_gate(
            config.write_destructive_is_enabled(&record.name),
            record,
            "destructive-write",
            "policy.write_destructive_enabled",
            codes::WRITE_DESTRUCTIVE_DISABLED,
            codes::WRITE_DESTRUCTIVE_NO_OPERATOR_TOKEN_CONFIGURED,
            config,
            operator_token_ok,
        );
        if let Decision::Refuse { .. } = decision {
            return decision;
        }
        if let Some(decision) = check_destructive_target(record, arguments) {
            return decision;
        }
    }
    if config.write_is_property_writer(&record.name)
        && let Some(decision) = check_property_target(record, arguments, config)
    {
        return decision;
    }
    match check_write_paths(record, arguments, config) {
        Ok(()) => Decision::Allow,
        Err(message) => Decision::refuse(codes::WRITE_PATH_REFUSED, message),
    }
}

/// Bounds for the argument walk: a write call whose arguments
/// cannot be fully inspected is refused, never partially
/// checked (bounded work, Tiger Style).
const MAX_PATH_SCAN_DEPTH: usize = 24;
const MAX_PATH_SCAN_LEAVES: usize = 8192;

/// Argument keys that carry the object a generic property
/// writer acts on (the downstream toolsets' conventions).
const TARGET_KEYS: [&str; 10] = [
    "object",
    "object_path",
    "object_ref",
    "instance",
    "target",
    "target_object",
    "obj",
    "asset",
    "asset_path",
    "uobject",
];

/// Argument keys that carry a destructive tool's target.
const DESTRUCTIVE_TARGET_KEYS: [&str; 16] = [
    "object",
    "object_path",
    "object_ref",
    "instance",
    "target",
    "target_object",
    "obj",
    "asset",
    "asset_path",
    "uobject",
    "path",
    "paths",
    "level",
    "level_path",
    "source",
    "destination",
];

/// Collects every string leaf under `value` (bounded).
fn collect_strings(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_PATH_SCAN_DEPTH || out.len() > MAX_PATH_SCAN_LEAVES {
        return;
    }
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            for (_, item) in map {
                collect_strings(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// The string leaves sitting under any of `keys` at the top
/// level of the arguments object.
fn target_leaves(arguments: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    if let Value::Object(map) = arguments {
        for (key, value) in map {
            if keys.iter().any(|k| key.eq_ignore_ascii_case(k)) {
                collect_strings(value, &mut out, 0);
            }
        }
    }
    out
}

/// The generic property writers' target check: the target
/// must be a content object under the write content roots.
/// Class references (settings objects live there), class-
/// default objects, filesystem paths, and out-of-root content
/// are refused. When no recognized target key is present, the
/// check fails closed: every path leaf in the call is treated
/// as a potential target.
fn check_property_target(
    record: &ToolRecord,
    arguments: &Value,
    config: &Config,
) -> Option<Decision> {
    let mut targets = target_leaves(arguments, &TARGET_KEYS);
    if targets.is_empty() {
        collect_strings(arguments, &mut targets, 0);
    }
    for leaf in &targets {
        let why = match classify_leaf(leaf) {
            PathLeaf::ClassRef => Some(
                "it names a class object under /Script (the settings-object reach                  the census flagged)",
            ),
            PathLeaf::Content(package) => {
                if is_class_default(leaf) {
                    Some("it is a class-default object")
                } else {
                    match normalize_package(&package) {
                        Some(normalized) if config.write_content_allows(&normalized) => None,
                        _ => Some("it is outside the write content roots"),
                    }
                }
            }
            PathLeaf::File(_) => Some("it is a filesystem path, not an editor object"),
            PathLeaf::NotPath => None,
        };
        if let Some(why) = why {
            return Some(Decision::refuse(
                codes::WRITE_TARGET_REFUSED,
                format!(
                    "{} is a generic property writer and its target {leaf:?} is                      refused: {why}. Property writes are confined to content                      objects under policy.write_content_roots",
                    record.name
                ),
            ));
        }
    }
    None
}

/// A destructive tool's target may not be a class object or a
/// class-default object, even with both keys presented: those
/// are not assets, and deleting one is never the tool's
/// legitimate work. (Content confinement of the target is the
/// generic scan's job, which runs after this check.)
fn check_destructive_target(record: &ToolRecord, arguments: &Value) -> Option<Decision> {
    for leaf in target_leaves(arguments, &DESTRUCTIVE_TARGET_KEYS) {
        if matches!(classify_leaf(&leaf), PathLeaf::ClassRef) || is_class_default(&leaf) {
            return Some(Decision::refuse(
                codes::WRITE_TARGET_REFUSED,
                format!(
                    "{} is a destructive-subclass write and its target {leaf:?}                      names a class or class-default object, not an asset",
                    record.name
                ),
            ));
        }
    }
    None
}

/// Confines every path-shaped string leaf in a write call's
/// arguments (see `classify_leaf` for the shapes).
fn check_write_paths(
    record: &ToolRecord,
    arguments: &Value,
    config: &Config,
) -> Result<(), String> {
    let mut budget = MAX_PATH_SCAN_LEAVES;
    check_value(arguments, config, 0, &mut budget)
        .map_err(|message| format!("{}: {message}", record.name))
}

fn check_value(
    value: &Value,
    config: &Config,
    depth: usize,
    budget: &mut usize,
) -> Result<(), String> {
    if depth > MAX_PATH_SCAN_DEPTH {
        return Err("write arguments nest too deeply to inspect; refused".to_string());
    }
    match value {
        Value::String(s) => {
            if *budget == 0 {
                return Err(
                    "write arguments carry too many string leaves to inspect; refused".to_string(),
                );
            }
            *budget -= 1;
            check_leaf(s, config)
        }
        Value::Array(items) => {
            for item in items {
                check_value(item, config, depth + 1, budget)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (_, item) in map {
                check_value(item, config, depth + 1, budget)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_leaf(raw: &str, config: &Config) -> Result<(), String> {
    let s = unwrap_soft_ref(raw);
    // UE mounts and POSIX paths share the leading-slash shape;
    // a path under a configured file root is confined whatever
    // it is, so the file roots get first say on slash paths.
    if !config.write_file_roots.is_empty()
        && s.starts_with('/')
        && config.write_file_allows(Path::new(s))
    {
        return Ok(());
    }
    match classify_leaf(raw) {
        PathLeaf::NotPath | PathLeaf::ClassRef => Ok(()),
        PathLeaf::Content(package) => {
            let Some(normalized) = normalize_package(&package) else {
                return Err(format!(
                    "write path {raw:?} escapes upward out of its mount; refused                      before the downstream is contacted"
                ));
            };
            if config.write_content_allows(&normalized) {
                Ok(())
            } else {
                Err(write_root_refusal(raw, config))
            }
        }
        PathLeaf::File(path) => Err(write_root_refusal(&path, config)),
    }
}

fn write_root_refusal(raw: &str, config: &Config) -> String {
    format!(
        "write path {raw:?} is outside the write roots (content: [{}]; file: [{}]);          refused before the downstream is contacted — the operator can extend          policy.write_content_roots / policy.write_file_roots",
        config.write_content_roots.join(", "),
        config
            .write_file_roots
            .iter()
            .map(|r| r.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// What a string leaf in a write call's arguments is, for
/// confinement purposes.
enum PathLeaf {
    /// Not a path: names, labels, prose, bare identifiers.
    NotPath,
    /// A UE class reference (`/Script/<Module>.<Class>`, not a
    /// class-default object): names code a write may reference
    /// but does not mutate.
    ClassRef,
    /// A UE content/object path, carried as its package path
    /// (unnormalized).
    Content(String),
    /// A filesystem path: absolute POSIX (decided by the
    /// caller's root checks), a Windows drive path, a
    /// backslash path, or a relative path with a `..` segment
    /// or a file extension.
    File(String),
}

fn classify_leaf(raw: &str) -> PathLeaf {
    let s = unwrap_soft_ref(raw);
    if s.contains('\\') || has_drive_prefix(s) {
        return PathLeaf::File(s.to_string());
    }
    if s.starts_with('/') {
        if s.len() < 2 {
            return PathLeaf::NotPath;
        }
        let package = package_of(s);
        let mount = package.split('/').nth(1).unwrap_or("");
        if mount.eq_ignore_ascii_case("Script") {
            if is_class_default(s) {
                return PathLeaf::Content(package);
            }
            return PathLeaf::ClassRef;
        }
        return PathLeaf::Content(package);
    }
    if s.contains('/') {
        let segments: Vec<&str> = s.split('/').collect();
        if segments.contains(&"..") {
            return PathLeaf::File(s.to_string());
        }
        if segments.last().is_some_and(|last| last.contains('.')) {
            return PathLeaf::File(s.to_string());
        }
    }
    PathLeaf::NotPath
}

/// Unwraps a UE soft-object-path literal (`Class'/Game/X.Y'`)
/// to the path it quotes; anything else is returned as-is.
fn unwrap_soft_ref(s: &str) -> &str {
    if let Some(start) = s.find('\'')
        && s.ends_with('\'')
        && start > 0
        && s.len() > start + 2
    {
        let prefix = &s[..start];
        if prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return &s[start + 1..s.len() - 1];
        }
    }
    s
}

fn has_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// The package part of a UE object path: the text before any
/// `:subobject` suffix, minus the `.ObjectName` tail.
fn package_of(path: &str) -> String {
    let head = path.split(':').next().unwrap_or(path);
    if let Some(slash) = head.rfind('/')
        && let Some(dot) = head.rfind('.')
        && dot > slash
    {
        return head[..dot].to_string();
    }
    head.to_string()
}

/// Whether any dotted/colon-separated component of the path
/// is a class-default object name (`Default__<Class>`).
fn is_class_default(path: &str) -> bool {
    path.split(['.', ':', '/'])
        .any(|part| part.starts_with("Default__"))
}

/// Segment-normalizes a UE package path (`.` drops, `..`
/// pops; `None` when the path escapes upward past its mount).
fn normalize_package(package: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for segment in package.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            _ => out.push(segment),
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(format!("/{}", out.join("/")))
}

/// Unknown-tool refusal (the name is not in the downstream surface
/// snapshot at all — including renamed tools, which are simply
/// unknown names).
pub fn unknown_tool(name: &str) -> Decision {
    Decision::refuse(
        codes::UNKNOWN_TOOL,
        format!("unknown tool {name:?}: not in Seahawk's downstream surface snapshot"),
    )
}

/// Constant-time token check: hashes the presented token and
/// compares digests byte-by-byte without early exit.
pub fn token_matches(presented: &str, expected_digest: &[u8; 32]) -> bool {
    let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= digest[i] ^ expected_digest[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolClass;
    use serde_json::json;

    fn record(name: &str, class: ToolClass) -> ToolRecord {
        let (toolset, short_name) = crate::model::split_name(name);
        ToolRecord {
            name: name.to_string(),
            toolset,
            short_name,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            class,
        }
    }

    fn config(extra: &str) -> Config {
        Config::parse(&format!(
            "[server]\nagent_token = \"agent\"\noperator_token = \"operator\"\n{extra}"
        ))
        .expect("config")
    }

    const SET_PROPS_TOOL: &str = "editor_toolset.toolsets.object.ObjectTools.set_properties";
    const DELETE_TOOL: &str = "editor_toolset.toolsets.asset.AssetTools.delete";
    const EXPORT_FBX_TOOL: &str =
        "animation_toolset.toolsets.import_export.SequencerImportExportTools.export_fbx";
    const SAVE_ASSETS_TOOL: &str = "editor_toolset.toolsets.asset.AssetTools.save_assets";

    fn decide_write(cfg: &Config, name: &str, args: serde_json::Value, token: bool) -> Decision {
        let rec = record(name, ToolClass::Write);
        decide(&ToolKnowledge::Classified(&rec), cfg, token, &args)
    }

    fn refusal_code(decision: &Decision) -> &str {
        match decision {
            Decision::Refuse { code, .. } => code,
            Decision::Allow => panic!("expected a refusal, got Allow"),
        }
    }

    const EXEC_TOOL: &str =
        "editor_toolset.toolsets.programmatic.ProgrammaticToolset.execute_tool_script";

    #[test]
    fn read_and_write_allow() {
        let cfg = config("");
        let read = record("A.B.Get", ToolClass::Read);
        let write = record("A.B.Set", ToolClass::Write);
        assert_eq!(
            decide(&ToolKnowledge::Classified(&read), &cfg, false, &json!({})),
            Decision::Allow
        );
        assert_eq!(
            decide(&ToolKnowledge::Classified(&write), &cfg, false, &json!({})),
            Decision::Allow
        );
    }

    #[test]
    fn unclassified_refuses() {
        let cfg = config("");
        match decide(&ToolKnowledge::Unclassified, &cfg, true, &json!({})) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::UNCLASSIFIED),
            Decision::Allow => panic!("unclassified must refuse"),
        }
    }

    #[test]
    fn execute_default_deny_even_with_operator_token() {
        let cfg = config("");
        let tool = record(EXEC_TOOL, ToolClass::Execute);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, true, &json!({})) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::EXECUTE_DISABLED),
            Decision::Allow => panic!("execute must be default-deny"),
        }
    }

    #[test]
    fn execute_enabled_still_needs_operator_token() {
        let cfg = config(&format!("[policy]\nexecute_enabled = [\"{EXEC_TOOL}\"]\n"));
        let tool = record(EXEC_TOOL, ToolClass::Execute);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, false, &json!({})) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::OPERATOR_REQUIRED),
            Decision::Allow => panic!("enabled execute without operator token must refuse"),
        }
        assert_eq!(
            decide(&ToolKnowledge::Classified(&tool), &cfg, true, &json!({})),
            Decision::Allow
        );
    }

    #[test]
    fn execute_enabled_but_no_operator_token_configured_is_impossible() {
        let cfg = Config::parse(&format!(
            "[server]\nagent_token = \"agent\"\n[policy]\nexecute_enabled = [\"{EXEC_TOOL}\"]\n"
        ))
        .expect("config");
        let tool = record(EXEC_TOOL, ToolClass::Execute);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, false, &json!({})) {
            Decision::Refuse { code, .. } => {
                assert_eq!(code, codes::EXECUTE_NO_OPERATOR_TOKEN_CONFIGURED)
            }
            Decision::Allow => panic!("execute without any operator token configured must refuse"),
        }
    }

    const ACTUATE_TOOL: &str = "gui.blender.actuate";

    #[test]
    fn actuate_default_deny_even_with_operator_token() {
        let cfg = config("");
        let tool = record(ACTUATE_TOOL, ToolClass::Actuate);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, true, &json!({})) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::ACTUATE_DISABLED),
            Decision::Allow => panic!("actuate must be default-deny"),
        }
    }

    #[test]
    fn actuate_enabled_still_needs_operator_token() {
        let cfg = config(&format!(
            "[policy]\nactuate_enabled = [\"{ACTUATE_TOOL}\"]\n"
        ));
        let tool = record(ACTUATE_TOOL, ToolClass::Actuate);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, false, &json!({})) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::OPERATOR_REQUIRED),
            Decision::Allow => panic!("enabled actuate without operator token must refuse"),
        }
        assert_eq!(
            decide(&ToolKnowledge::Classified(&tool), &cfg, true, &json!({})),
            Decision::Allow
        );
    }

    #[test]
    fn actuate_enablement_does_not_cross_classes() {
        // Enabling an actuate tool must not enable an execute tool
        // of a similar name, and vice versa: the enablement lists
        // are per-class keys.
        let cfg = config(&format!(
            "[policy]\nactuate_enabled = [\"{ACTUATE_TOOL}\"]\n"
        ));
        let exec_tool = record(ACTUATE_TOOL, ToolClass::Execute);
        match decide(
            &ToolKnowledge::Classified(&exec_tool),
            &cfg,
            true,
            &json!({}),
        ) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::EXECUTE_DISABLED),
            Decision::Allow => panic!("actuate enablement leaked into execute"),
        }
        let cfg = config(&format!(
            "[policy]\nexecute_enabled = [\"{ACTUATE_TOOL}\"]\n"
        ));
        let actuate_tool = record(ACTUATE_TOOL, ToolClass::Actuate);
        match decide(
            &ToolKnowledge::Classified(&actuate_tool),
            &cfg,
            true,
            &json!({}),
        ) {
            Decision::Refuse { code, .. } => assert_eq!(code, codes::ACTUATE_DISABLED),
            Decision::Allow => panic!("execute enablement leaked into actuate"),
        }
    }

    #[test]
    fn actuate_enabled_but_no_operator_token_configured_is_impossible() {
        let cfg = Config::parse(&format!(
            "[server]\nagent_token = \"agent\"\n[policy]\nactuate_enabled = [\"{ACTUATE_TOOL}\"]\n"
        ))
        .expect("config");
        let tool = record(ACTUATE_TOOL, ToolClass::Actuate);
        match decide(&ToolKnowledge::Classified(&tool), &cfg, false, &json!({})) {
            Decision::Refuse { code, .. } => {
                assert_eq!(code, codes::ACTUATE_NO_OPERATOR_TOKEN_CONFIGURED)
            }
            Decision::Allow => panic!("actuate without any operator token configured must refuse"),
        }
    }

    // -------------------------------------------------------
    // Write-class gate battery (E-5 cure, 2026-12-09). The
    // attack shapes are the reproduction payloads of
    // tests/write_gate_repro.rs, inverted; the legitimate
    // patterns are the estate's proven write flows (wire-test
    // selection, sequencer/actor work in /Game, asset saves).
    // -------------------------------------------------------

    #[test]
    fn write_property_settings_target_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"object": {"ref_path": "/Script/Engine.Default__Engine"},
                   "properties": {"fixed_frame_rate": 30}}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_TARGET_REFUSED);
    }

    #[test]
    fn write_property_cdo_target_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"object": {"ref_path": "/Game/BP/BP_Hero.Default__BP_Hero_C"},
                   "properties": {"health": 3}}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_TARGET_REFUSED);
    }

    #[test]
    fn write_property_traversal_target_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"object": {"ref_path": "/Game/../../Engine/Maps/Entry.Entry"},
                   "properties": {"label": "x"}}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_TARGET_REFUSED);
    }

    #[test]
    fn write_property_hidden_target_refused() {
        // No recognized target key: the check fails closed and
        // treats every path leaf as a potential target.
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"thing": {"ref_path": "/Script/Engine.Default__Engine"},
                   "properties": {}}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_TARGET_REFUSED);
    }

    #[test]
    fn write_property_legit_target_allowed() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"object": {"ref_path": "/Game/Characters/Hero.Hero"},
                   "properties": {"health": 3}}),
            false,
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn write_property_class_value_allowed() {
        // A class reference as a property VALUE names code; it
        // does not mutate it. Only the target is confined.
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SET_PROPS_TOOL,
            json!({"object": {"ref_path": "/Game/Actors/A.A"},
                   "properties": {"component_class": "/Script/Engine.StaticMeshComponent"}}),
            false,
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn write_destructive_default_deny() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            DELETE_TOOL,
            json!({"path": "/Game/Characters/Hero"}),
            true,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_DESTRUCTIVE_DISABLED);
    }

    #[test]
    fn write_destructive_enabled_needs_token() {
        let cfg = config(&format!(
            "[policy]\nwrite_destructive_enabled = [\"{DELETE_TOOL}\"]\n"
        ));
        let d = decide_write(
            &cfg,
            DELETE_TOOL,
            json!({"path": "/Game/Characters/Hero"}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::OPERATOR_REQUIRED);
    }

    #[test]
    fn write_destructive_enabled_with_token_allowed() {
        let cfg = config(&format!(
            "[policy]\nwrite_destructive_enabled = [\"{DELETE_TOOL}\"]\n"
        ));
        let d = decide_write(
            &cfg,
            DELETE_TOOL,
            json!({"path": "/Game/Characters/Hero"}),
            true,
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn write_destructive_no_operator_token_configured() {
        let cfg = Config::parse(&format!(
            "[server]\nagent_token = \"agent\"\n[policy]\nwrite_destructive_enabled = [\"{DELETE_TOOL}\"]\n"
        ))
        .expect("config");
        let d = decide_write(
            &cfg,
            DELETE_TOOL,
            json!({"path": "/Game/Characters/Hero"}),
            false,
        );
        assert_eq!(
            refusal_code(&d),
            codes::WRITE_DESTRUCTIVE_NO_OPERATOR_TOKEN_CONFIGURED
        );
    }

    #[test]
    fn write_destructive_out_of_root_refused_despite_keys() {
        let cfg = config(&format!(
            "[policy]\nwrite_destructive_enabled = [\"{DELETE_TOOL}\"]\n"
        ));
        let d = decide_write(
            &cfg,
            DELETE_TOOL,
            json!({"path": "/Engine/Maps/Entry"}),
            true,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_PATH_REFUSED);
    }

    #[test]
    fn write_engine_content_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            "editor_toolset.toolsets.scene.SceneTools.add_to_scene_from_asset",
            json!({"asset_path": "/Engine/BasicShapes/Cube.Cube"}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_PATH_REFUSED);
    }

    #[test]
    fn write_content_traversal_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            SAVE_ASSETS_TOOL,
            json!({"asset_paths": ["/Game/../Engine/Secret"]}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_PATH_REFUSED);
    }

    #[test]
    fn write_export_outside_file_roots_refused() {
        let cfg = config("");
        let d = decide_write(
            &cfg,
            EXPORT_FBX_TOOL,
            json!({"sequence": {"ref_path": "/Game/Sequences/Shot.Shot"},
                   "file_path": "/etc/cron.d/evil.fbx"}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_PATH_REFUSED);
    }

    #[test]
    fn write_export_inside_file_roots_allowed() {
        let cfg = config("[policy]\nwrite_file_roots = [\"/tmp/seahawk-export\"]\n");
        let d = decide_write(
            &cfg,
            EXPORT_FBX_TOOL,
            json!({"sequence": {"ref_path": "/Game/Sequences/Shot.Shot"},
                   "file_path": "/tmp/seahawk-export/shot.fbx"}),
            false,
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn write_file_traversal_refused() {
        let cfg = config("[policy]\nwrite_file_roots = [\"/tmp/seahawk-export\"]\n");
        let d = decide_write(
            &cfg,
            EXPORT_FBX_TOOL,
            json!({"file_path": "/tmp/seahawk-export/../../etc/evil.fbx"}),
            false,
        );
        assert_eq!(refusal_code(&d), codes::WRITE_PATH_REFUSED);
    }

    #[test]
    fn write_legit_patterns_allowed() {
        let cfg = config("");
        // The wire-test selection pattern (names, not paths).
        assert_eq!(
            decide_write(
                &cfg,
                "EditorToolset.EditorAppToolset.SelectActors",
                json!({"actors": ["Actor1"]}),
                false,
            ),
            Decision::Allow
        );
        // Asset saves under /Game.
        assert_eq!(
            decide_write(
                &cfg,
                SAVE_ASSETS_TOOL,
                json!({"asset_paths": ["/Game/Sequences/Shot", "/Game/Characters/Hero"]}),
                false,
            ),
            Decision::Allow
        );
        // Actor work against a level object (subobject ref).
        assert_eq!(
            decide_write(
                &cfg,
                "editor_toolset.toolsets.actor.ActorTools.set_actor_transform",
                json!({"actor": {"ref_path": "/Game/Maps/Lvl.Lvl:PersistentLevel.Hero"},
                       "transform": {"location": {"x": 1.0, "y": 2.0, "z": 3.0}}}),
                false,
            ),
            Decision::Allow
        );
        // A class reference as an argument (component class).
        assert_eq!(
            decide_write(
                &cfg,
                "editor_toolset.toolsets.actor.ActorTools.add_component",
                json!({"actor": {"ref_path": "/Game/Maps/Lvl.Lvl:PersistentLevel.Hero"},
                       "component_class": "/Script/Engine.StaticMeshComponent"}),
                false,
            ),
            Decision::Allow
        );
    }

    #[test]
    fn write_blender_tools_keep_provider_gate() {
        // Blender write tools mutate in-memory state; their
        // checks live in the provider handler (DESIGN §4), not
        // in this gate.
        let cfg = config("");
        let rec = record("blender.pose_apply", ToolClass::Write);
        let d = decide(
            &ToolKnowledge::Classified(&rec),
            &cfg,
            false,
            &json!({"anything": "/Script/Engine.Default__Engine"}),
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn read_class_arguments_uninspected() {
        let cfg = config("");
        let rec = record("A.B.Get", ToolClass::Read);
        let d = decide(
            &ToolKnowledge::Classified(&rec),
            &cfg,
            false,
            &json!({"path": "/Engine/Maps/Entry"}),
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn token_matches_is_exact() {
        let cfg = config("");
        assert!(token_matches("agent", &cfg.agent_token_digest));
        assert!(!token_matches("Agent", &cfg.agent_token_digest));
        assert!(!token_matches("agent ", &cfg.agent_token_digest));
        assert!(!token_matches("", &cfg.agent_token_digest));
    }
}
