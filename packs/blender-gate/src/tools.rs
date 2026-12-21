//! The served tool surface: one table, from which both `tools/list`
//! and dispatch are derived.
//!
//! Spec of record: PLAN §2.1 (artlist-PLAN.md, 2026-11-17) — the Lab
//! server's capability categories (blend-file / object / collection
//! summaries, screenshots, viewport navigation, thumbnail and viewport
//! renders, API-docs search, code execution), rebuilt clean-room. Tool
//! *names* are ours: the Lab's exact 26 names were not read (no Lab
//! code or page content was consulted), so name-level parity is an
//! open item, not a claim.

use serde_json::{json, Map, Value};

/// How a tool reaches Blender. The add-on enforces the same classes
/// on its side; this table is the server's statement of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Free: no session, no lock (PLAN §2.1 "reads pass freely").
    Read,
    /// Session and write-lock management.
    Lock,
    /// Needs the caller's session to hold the write lock.
    Write,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Read => "read",
            Class::Lock => "lock",
            Class::Write => "write",
        }
    }
}

pub struct ToolSpec {
    pub name: &'static str,
    /// The add-on op this tool calls (same name throughout).
    pub op: &'static str,
    pub class: Class,
    pub description: &'static str,
    /// JSON-Schema `properties` for the arguments.
    pub properties: Value,
    pub required: &'static [&'static str],
    /// Per-call deadline on the bridge.
    pub deadline_secs: u64,
    /// The result names a PNG under the runtime dir to inline.
    pub returns_image: bool,
}

const READ_SECS: u64 = 30;
const RENDER_SECS: u64 = 300;

fn session_prop() -> Value {
    json!({"type": "string", "description": "Session id from session_open."})
}

fn render_props(edge_key: &str, edge_desc: &str) -> Value {
    let mut props = json!({
        "engine": {"type": "string", "enum": ["BLENDER_WORKBENCH", "BLENDER_EEVEE", "CYCLES"],
                   "description": "Render engine. CYCLES renders on the CPU only (no GPU dependency). Default BLENDER_WORKBENCH."},
        "samples": {"type": "integer", "minimum": 1, "maximum": 64, "description": "CYCLES samples (default 8)."}
    });
    if let Some(map) = props.as_object_mut() {
        map.insert(
            edge_key.to_string(),
            json!({"type": "integer", "description": edge_desc}),
        );
    }
    props
}

/// The served surface: read, lock, then the gated write tools.
pub fn specs() -> Vec<ToolSpec> {
    let mut viewport_props = render_props(
        "width",
        "Width in pixels, 16..2048 (default: scene aspect, longest edge capped at 2048).",
    );
    if let Some(map) = viewport_props.as_object_mut() {
        map.insert(
            "height".into(),
            json!({"type": "integer", "description": "Height in pixels, 16..2048."}),
        );
    }
    vec![
        ToolSpec {
            name: "bridge_status",
            op: "bridge_status",
            class: Class::Read,
            description: "Is the live Blender reachable? Returns Blender version, headless or GUI, open file, pid, and the write-lock state (holder, queue, lease).",
            properties: json!({}),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "blend_file_summary",
            op: "blend_file_summary",
            class: Class::Read,
            description: "Summary of the open .blend: path, dirty/saved state, datablock counts by type, and per scene its frame range, fps, resolution, engine, camera, world and units.",
            properties: json!({}),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "list_objects",
            op: "list_objects",
            class: Class::Read,
            description: "List objects in the active scene (or in one collection, recursively) with type, parent, location and collections. Optional type filter (MESH, CAMERA, LIGHT, EMPTY, ARMATURE, ...).",
            properties: json!({
                "type": {"type": "string", "description": "Object type filter, e.g. MESH."},
                "collection": {"type": "string", "description": "Restrict to this collection (recursive)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Row cap (default 200); total is always reported."}
            }),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "object_summary",
            op: "object_summary",
            class: Class::Read,
            description: "Everything about one object: transforms (local and world), dimensions, world bounding box, parent/children, collections, visibility, modifiers, constraints, materials, action, and type-specific data (mesh counts and shape keys, camera lens, light energy, bone count).",
            properties: json!({"name": {"type": "string", "description": "Object name."}}),
            required: &["name"],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "collection_summary",
            op: "collection_summary",
            class: Class::Read,
            description: "The collection tree (from the scene root, or from a named collection) with objects per collection and visibility flags, plus collections not linked into any scene.",
            properties: json!({
                "name": {"type": "string", "description": "Start from this collection instead of the scene root."},
                "objects_per_collection": {"type": "integer", "minimum": 0, "maximum": 1000, "description": "Object names listed per collection (default 50)."}
            }),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "viewport_screenshot",
            op: "viewport_screenshot",
            class: Class::Read,
            description: "Screenshot of the largest open 3D viewport, returned inline as a PNG. GUI sessions only: a headless Blender refuses with unavailable_in_background.",
            properties: json!({}),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: true,
        },
        ToolSpec {
            name: "viewport_navigate",
            op: "viewport_navigate",
            class: Class::Read,
            description: "Move the 3D viewport's view (not the scene): preset view (FRONT/BACK/LEFT/RIGHT/TOP/BOTTOM/CAMERA), frame ALL or SELECTED, or explicit location / rotation quaternion / distance / PERSP-ORTHO. Returns the resulting view state. GUI sessions only. Changes view state, never scene data.",
            properties: json!({
                "view": {"type": "string", "enum": ["FRONT", "BACK", "LEFT", "RIGHT", "TOP", "BOTTOM", "CAMERA"]},
                "frame": {"type": "string", "enum": ["ALL", "SELECTED"]},
                "location": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3},
                "rotation": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Quaternion w, x, y, z."},
                "distance": {"type": "number"},
                "perspective": {"type": "string", "enum": ["PERSP", "ORTHO"]}
            }),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "render_thumbnail",
            op: "render_thumbnail",
            class: Class::Read,
            description: "Small render from the scene camera (longest edge 16..512 px, scene aspect), returned inline as a PNG. Render settings are restored afterwards.",
            properties: render_props("size", "Longest edge in pixels, 16..512 (default 256)."),
            required: &[],
            deadline_secs: RENDER_SECS,
            returns_image: true,
        },
        ToolSpec {
            name: "render_viewport",
            op: "render_viewport",
            class: Class::Read,
            description: "Render the scene camera at up to 2048 px per edge with WORKBENCH (clay/blocking look), EEVEE or CPU CYCLES, returned inline as a PNG with its sha256. Render settings are restored afterwards.",
            properties: viewport_props,
            required: &[],
            deadline_secs: RENDER_SECS,
            returns_image: true,
        },
        ToolSpec {
            name: "api_docs_search",
            op: "api_docs_search",
            class: Class::Read,
            description: "Search the Python API of the running Blender (types, properties, operators) by live RNA introspection, so results always match the installed version. All terms must match; ranked by identifier hits.",
            properties: json!({
                "query": {"type": "string", "description": "Space-separated terms, e.g. 'render resolution'."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Default 20."}
            }),
            required: &["query"],
            deadline_secs: 60,
            returns_image: false,
        },
        ToolSpec {
            name: "session_open",
            op: "session_open",
            class: Class::Lock,
            description: "Open a session as a named scene owner, stamped with origin_lane and content_label (D-1030). Returns the session_id that lock and write tools take. Reads never need a session.",
            properties: json!({
                "owner": {"type": "string", "description": "Who drives this session (model/agent name), 1..64 chars [A-Za-z0-9._@:/-]."},
                "origin_lane": {"type": "string", "description": "Lane token, lowercase [a-z0-9_-], e.g. general, restricted."},
                "content_label": {"type": "string", "enum": ["sfw", "nsfw"]}
            }),
            required: &["owner", "origin_lane", "content_label"],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "session_close",
            op: "session_close",
            class: Class::Lock,
            description: "Close a session; releases the write lock (passing it to the next queued session) or leaves the queue.",
            properties: json!({"session_id": session_prop()}),
            required: &["session_id"],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "lock_acquire",
            op: "lock_acquire",
            class: Class::Lock,
            description: "Take the single write lock, or join the FIFO queue if another session holds it. The lock is a 600 s lease renewed by each write. Check you_hold / your_queue_position in the result.",
            properties: json!({"session_id": session_prop()}),
            required: &["session_id"],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "lock_release",
            op: "lock_release",
            class: Class::Lock,
            description: "Release the write lock (granting it to the next queued session) or leave the queue.",
            properties: json!({"session_id": session_prop()}),
            required: &["session_id"],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "lock_status",
            op: "lock_status",
            class: Class::Lock,
            description: "Who holds the write lock (owner, lane stamp, lease remaining) and who is queued. With session_id, also your own position.",
            properties: json!({"session_id": session_prop()}),
            required: &[],
            deadline_secs: READ_SECS,
            returns_image: false,
        },
        ToolSpec {
            name: "execute_code",
            op: "execute_code",
            class: Class::Write,
            description: "Run bpy Python in the live Blender through the gate. Two steps: mode=plan (default) previews the source, its sha256 plan_id, static tripwire findings and the policy decision, and records the plan; mode=run with that plan_id executes it once (session must hold the write lock). Default-deny: the session's origin_lane needs an execute_code grant in the Owner's policy. Every plan and run is audited. Set a variable named result to return a JSON value; stdout/stderr are captured.",
            properties: json!({
                "session_id": session_prop(),
                "code": {"type": "string", "description": "bpy Python source (bpy is pre-imported), at most 256 KiB."},
                "mode": {"type": "string", "enum": ["plan", "run"], "description": "plan (default) or run."},
                "plan_id": {"type": "string", "description": "For mode=run: the plan_id from the plan step (sha256 of this exact source)."}
            }),
            required: &["session_id", "code"],
            deadline_secs: 300,
            returns_image: false,
        },
        ToolSpec {
            name: "blend_open",
            op: "blend_open",
            class: Class::Write,
            description: "Open a .blend into the live Blender (replaces the open file; save first). Lane law: a file whose sidecar or in-file stamp says nsfw cannot open into an sfw session unless the Owner wrote a reclassification record for its exact sha256. Needs the write lock. Audited.",
            properties: json!({
                "session_id": session_prop(),
                "path": {"type": "string", "description": "Absolute path ending in .blend."}
            }),
            required: &["session_id", "path"],
            deadline_secs: 300,
            returns_image: false,
        },
        ToolSpec {
            name: "blend_save",
            op: "blend_save",
            class: Class::Write,
            description: "Save the live file to a .blend, stamped with the session's lane and label, and write the <file>.gate.json sidecar (label, lanes, sha256, owner) beside it. Needs the write lock. Audited.",
            properties: json!({
                "session_id": session_prop(),
                "path": {"type": "string", "description": "Absolute path ending in .blend; the directory must exist."}
            }),
            required: &["session_id", "path"],
            deadline_secs: 300,
            returns_image: false,
        },
        ToolSpec {
            name: "scene_spec_export",
            op: "scene_spec_get",
            class: Class::Read,
            description: "Write the active scene's blocking-level state to a scene-spec JSON file in the project tree (schema blender-gate/scene-spec/v1): frame range, fps, resolution, camera, collection tree, and per object type, collections, parent, transforms and camera/light/empty data; meshes as proxy bounds. Deterministic: export, apply, export is a fixed point. Carries the live lane stamp.",
            properties: json!({"path": {"type": "string", "description": "Absolute path ending in .json; the directory must exist."}}),
            required: &["path"],
            deadline_secs: 60,
            returns_image: false,
        },
        ToolSpec {
            name: "scene_spec_apply",
            op: "scene_spec_apply",
            class: Class::Write,
            description: "Rebuild the active scene from a scene-spec file (replace mode: removes the scene's objects and collections first; meshes become boxes spanning their proxy bounds). Lane law: a spec recording an nsfw scene cannot be applied in an sfw session without an Owner reclassification record for the file's sha256. Needs the write lock. Audited.",
            properties: json!({
                "session_id": session_prop(),
                "path": {"type": "string", "description": "Absolute path of a scene-spec .json file."}
            }),
            required: &["session_id", "path"],
            deadline_secs: 300,
            returns_image: false,
        },
    ]
}

pub fn find(name: &str) -> Option<ToolSpec> {
    specs().into_iter().find(|s| s.name == name)
}

/// MCP `tools/list` definitions, derived from [`specs`].
pub fn tool_definitions() -> Value {
    let tools: Vec<Value> = specs()
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "inputSchema": {
                    "type": "object",
                    "properties": s.properties,
                    "required": s.required,
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": s.class == Class::Read,
                    "destructiveHint": s.class == Class::Write,
                    "openWorldHint": false
                }
            })
        })
        .collect();
    Value::Array(tools)
}

/// Split and vet tool arguments: only declared keys, required keys
/// present, `session_id` (if declared) lifted out of the params.
pub fn split_args(
    spec: &ToolSpec,
    args: &Map<String, Value>,
) -> Result<(Option<String>, Map<String, Value>), String> {
    let declared = spec.properties.as_object().cloned().unwrap_or_default();
    for key in args.keys() {
        if !declared.contains_key(key) {
            return Err(format!(
                "bad_params: {} takes no argument {key:?}",
                spec.name
            ));
        }
    }
    for key in spec.required {
        if !args.contains_key(*key) {
            return Err(format!("bad_params: {} requires {key:?}", spec.name));
        }
    }
    let mut params = args.clone();
    let session = match params.remove("session_id") {
        None => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => return Err("bad_params: session_id must be a string".to_string()),
    };
    Ok((session, params))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_definitions_parse() {
        let specs = specs();
        let mut names: Vec<&str> = specs.iter().map(|s| s.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), specs.len());
        for def in tool_definitions().as_array().unwrap() {
            let _: rmcp::model::Tool = serde_json::from_value(def.clone()).expect("rmcp Tool");
        }
    }

    #[test]
    fn required_keys_are_declared() {
        for spec in specs() {
            for key in spec.required {
                assert!(spec.properties.get(*key).is_some(), "{}: {key}", spec.name);
            }
        }
    }

    #[test]
    fn split_args_refuses_undeclared_and_missing() {
        let spec = find("object_summary").unwrap();
        let mut args = Map::new();
        assert!(split_args(&spec, &args).unwrap_err().contains("requires"));
        args.insert("name".into(), json!("Hero"));
        args.insert("evil".into(), json!(1));
        assert!(split_args(&spec, &args)
            .unwrap_err()
            .contains("no argument"));
        args.remove("evil");
        let (session, params) = split_args(&spec, &args).unwrap();
        assert_eq!(session, None);
        assert_eq!(params.get("name"), Some(&json!("Hero")));

        let lock = find("lock_acquire").unwrap();
        let mut largs = Map::new();
        largs.insert("session_id".into(), json!("abc"));
        let (session, params) = split_args(&lock, &largs).unwrap();
        assert_eq!(session.as_deref(), Some("abc"));
        assert!(params.is_empty());
        largs.insert("session_id".into(), json!(7));
        assert!(split_args(&lock, &largs).is_err());
    }
}
