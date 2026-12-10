//! The MCP Apps surface (SEP-1865, `io.modelcontextprotocol/ui`).
//!
//! One read-only App: the scene summary view. The server advertises
//! the Apps extension in its capabilities, declares the view as an
//! ordinary `ui://` resource carrying the Apps MIME type, and links
//! it from `blend_file_summary` via the tool's `_meta.ui.resourceUri`.
//! The HTML is a single self-contained file (no external origins —
//! the resource's `_meta.ui.csp` allows none) rendered at read time
//! from a fresh snapshot taken through the ordinary read tools
//! (`bridge_status`, `blend_file_summary`, `collection_summary`,
//! `lock_status`, plus `object_summary` for the first few objects
//! the collection tree names — the read's deliberate cost bound).
//! The view renders SUMMARY DATA only, never viewport pixels.
//!
//! Bloch note: the snapshot carries the tools' `content_label` /
//! `origin_lane` fields verbatim (lock holder / session stamps);
//! the page renders those labels explicitly and lane-scoped —
//! they are part of the view, not stripped metadata.
//!
//! Graceful degradation is structural, not a fallback path:
//! `blend_file_summary` keeps returning the complete summary as
//! its ordinary text result whether or not the client declared
//! the extension. The App is an enhancement for hosts that render
//! it, never the only path to the data.

use rmcp::model::{MetaObject, Resource};
use serde_json::{json, Map, Value};

/// The Apps extension identifier (SEP-1865).
pub const UI_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";

/// The one Apps resource this server serves.
pub const SCENE_URI: &str = "ui://blender-gate/scene-summary";

/// The Apps profile MIME type the view is served as.
pub const APP_MIME_TYPE: &str = "text/html;profile=mcp-app";

/// How many objects the read-time snapshot details via
/// `object_summary` (the read's cost bound, named per the pilot
/// pattern: a resource read stays a bounded summary, not a census).
pub const OBJECT_DETAIL_MAX: usize = 3;

/// The settings object advertised for the extension: the MIME
/// types this server can serve as Apps.
pub fn extension_settings() -> Map<String, Value> {
    let mut settings = Map::new();
    settings.insert(
        "mimeTypes".to_string(),
        json!(["text/html;profile=mcp-app"]),
    );
    settings
}

/// The resource-level `_meta` for the view: CSP with no external
/// origins of any kind, and no host permissions requested.
pub fn resource_ui_meta() -> MetaObject {
    let mut meta = MetaObject::new();
    meta.insert(
        "ui".to_string(),
        json!({
            "csp": {
                "connectDomains": [],
                "resourceDomains": [],
                "frameDomains": [],
                "baseUriDomains": [],
            },
            "permissions": {},
        }),
    );
    meta
}

/// The tool-level `_meta` linking a tool to its App resource.
pub fn tool_ui_meta() -> MetaObject {
    let mut meta = MetaObject::new();
    meta.insert("ui".to_string(), json!({"resourceUri": SCENE_URI}));
    meta
}

/// The scene summary view as a listable resource.
pub fn scene_resource() -> Resource {
    let mut resource = Resource::new(SCENE_URI, "scene-summary");
    resource.title = Some("Scene summary".to_string());
    resource.description = Some(
        "Blender-Gate's open-file scene summary rendered as an MCP App: \
         collections and objects, bridge state, and the write-lock / \
         session state with its origin_lane and content_label stamps. \
         The same summary is available as ordinary text from the \
         blend_file_summary, collection_summary, object_summary and \
         bridge_status tools."
            .to_string(),
    );
    resource.mime_type = Some(APP_MIME_TYPE.to_string());
    resource.meta = Some(resource_ui_meta());
    resource
}

/// Object names named by a `collection_summary` value, in tree
/// order, deduplicated. Nodes carry `objects` as name strings
/// (add-on shape); object-shaped entries with a `name` are also
/// accepted so the bound survives shape drift.
pub fn object_names_from_collections(value: &Value) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(objects) = map.get("objects").and_then(Value::as_array) {
                    for entry in objects {
                        let name = match entry {
                            Value::String(s) => Some(s.clone()),
                            other => other
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        };
                        if let Some(name) = name {
                            if !out.contains(&name) {
                                out.push(name);
                            }
                        }
                    }
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out.truncate(OBJECT_DETAIL_MAX);
    out
}

/// Render the scene summary page from a snapshot payload (the
/// JSON assembled at read time from the backing tools' results,
/// or their typed error strings under an `error` key).
pub fn render_scene_summary(payload: &Value) -> String {
    embed_payload(payload)
}

/// Embed a JSON payload in the page. The payload rides in a
/// `application/json` script block; `<` is escaped so a file
/// path, object name or reason string can never close the
/// block early.
fn embed_payload(payload: &Value) -> String {
    let raw = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let safe = raw.replace('<', "\\u003c");
    PAGE.replace("__SCENE_PAYLOAD__", &safe)
}

const PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Blender-Gate — scene summary</title>
<style>
  body { font-family: system-ui, sans-serif; margin: 1rem; color: #1a1a1a; }
  h1 { font-size: 1.15rem; margin: 0 0 .25rem; }
  h2 { font-size: 1rem; margin: 1.1rem 0 .4rem; }
  .sub { color: #555; font-size: .85rem; margin-bottom: .75rem; }
  .chips { display: flex; flex-wrap: wrap; gap: .4rem; margin-bottom: .9rem; }
  .chip { border: 1px solid #bbb; border-radius: 999px; padding: .15rem .6rem; font-size: .8rem; }
  .lane { border-color: #7a5af8; }
  table { border-collapse: collapse; width: 100%; font-size: .85rem; }
  th, td { border-bottom: 1px solid #ddd; text-align: left; padding: .3rem .45rem; vertical-align: top; }
  .err { color: #b3261e; font-size: .85rem; }
  .empty { color: #555; font-size: .85rem; }
  pre { font-size: .78rem; white-space: pre-wrap; }
</style>
</head>
<body>
<h1>Scene summary</h1>
<div class="sub" id="sub">Loading scene…</div>
<div class="chips" id="labels"></div>
<h2>Bridge + lock / session</h2>
<div id="bridge"></div>
<h2>Collections</h2>
<div id="collections"></div>
<h2>Objects (first detailed)</h2>
<div id="objects"></div>
<h2>Snapshot</h2>
<pre id="raw"></pre>
<script type="application/json" id="scene-data">__SCENE_PAYLOAD__</script>
<script>
"use strict";
function esc(s) {
  return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
    return {"&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;"}[c];
  });
}
function sectionError(v) {
  return v && v.error ? '<div class="err">' + esc(v.error) + "</div>" : "";
}
function render(payload) {
  var file = payload.blend_file_summary || {};
  var bridge = payload.bridge_status || {};
  var lock = payload.lock_status || (bridge.lock || {});
  document.getElementById("sub").textContent =
    (file.filepath || "(unsaved / no file open)") +
    (file.is_dirty ? " · dirty" : " · saved") +
    " · Blender " + (file.blender_version || bridge.blender_version || "?") +
    " · scene " + (file.active_scene || "?");
  // Bloch labels: the lock holder's lane stamp, visible and
  // lane-scoped exactly as the tools reported it.
  var holder = lock.holder || null;
  var labels = document.getElementById("labels");
  labels.innerHTML = "";
  [["origin_lane", holder && holder.origin_lane],
   ["content_label", holder && holder.content_label],
   ["owner", holder && holder.owner]].forEach(function (pair) {
    var span = document.createElement("span");
    span.className = "chip lane";
    span.textContent = pair[0] + ": " + (pair[1] == null ? "(no holder)" : pair[1]);
    labels.appendChild(span);
  });
  var b = document.getElementById("bridge");
  b.innerHTML = sectionError(bridge) + sectionError(payload.lock_status) +
    "<div>pid " + esc(bridge.pid == null ? "?" : bridge.pid) +
    " · background " + esc(bridge.background == null ? "?" : bridge.background) +
    " · open sessions " + esc(lock.open_sessions == null ? "?" : lock.open_sessions) +
    " · lease remaining " + esc(lock.lease_remaining_s == null ? "?" : lock.lease_remaining_s) + "s" +
    " · queue: " + esc((lock.queue || []).join(", ") || "(empty)") + "</div>";
  var tree = (payload.collection_summary || {}).tree || null;
  var cols = document.getElementById("collections");
  if (!tree) {
    cols.innerHTML = sectionError(payload.collection_summary) || '<div class="empty">No collection tree.</div>';
  } else {
    var rows = [];
    (function walk(node, depth) {
      rows.push("<tr><td>" + esc("  ".repeat(depth) + (node.name || "?")) + "</td><td>" +
        esc(node.object_count == null ? "" : node.object_count) + "</td><td>" +
        esc((node.objects || []).join(", ")) + "</td></tr>");
      (node.children || []).forEach(function (c) { walk(c, depth + 1); });
    })(tree, 0);
    cols.innerHTML = "<table><thead><tr><th>Collection</th><th>Objects</th><th>Names</th></tr></thead><tbody>" +
      rows.join("") + "</tbody></table>";
  }
  var objs = document.getElementById("objects");
  var details = payload.object_summaries || [];
  if (!details.length) {
    objs.innerHTML = '<div class="empty">No objects detailed.</div>';
  } else {
    objs.innerHTML = details.map(function (d) {
      var s = d.summary || {};
      return "<div>" + esc(d.name) + " — " + esc(s.type || "?") +
        (s.error ? ' <span class="err">' + esc(s.error) + "</span>" : "") + "</div>";
    }).join("");
  }
  document.getElementById("raw").textContent = JSON.stringify(payload, null, 2);
}
var initial = JSON.parse(document.getElementById("scene-data").textContent);
render(initial);
// MCP Apps bridge (SEP-1865): when a host renders this page, it
// answers ui/initialize over postMessage; the app may then ask
// the host to call blend_file_summary and push the fresh result
// back as ui/notifications/tool-result. If no host answers, the
// embedded snapshot above stands — degradation is the default.
(function () {
  if (window.parent === window) return;
  var nextId = 1;
  var pending = {};
  window.addEventListener("message", function (ev) {
    var msg = ev.data;
    if (!msg || msg.jsonrpc !== "2.0") return;
    if (msg.id != null && pending[msg.id]) {
      var done = pending[msg.id];
      delete pending[msg.id];
      done(msg.result);
    } else if (msg.method === "ui/notifications/tool-result") {
      var content = (msg.params && msg.params.content) || [];
      for (var i = 0; i < content.length; i++) {
        if (content[i].type === "text") {
          try {
            var fresh = JSON.parse(content[i].text);
            var merged = Object.assign({}, initial, {blend_file_summary: fresh});
            render(merged);
          } catch (e) { /* keep the embedded snapshot */ }
        }
      }
    }
  });
  function send(method, params) {
    return new Promise(function (resolve) {
      var id = nextId++;
      pending[id] = resolve;
      window.parent.postMessage({jsonrpc: "2.0", id: id, method: method, params: params}, "*");
    });
  }
  send("ui/initialize", {
    protocolVersion: "2026-01-26",
    appInfo: {name: "blender-gate-scene-summary", version: "1"},
    appCapabilities: {}
  }).then(function () {
    return send("tools/call", {name: "blend_file_summary", arguments: {}});
  }).then(function (result) {
    var content = (result && result.content) || [];
    for (var i = 0; i < content.length; i++) {
      if (content[i].type === "text") {
        try {
          var fresh = JSON.parse(content[i].text);
          render(Object.assign({}, initial, {blend_file_summary: fresh}));
        } catch (e) { /* keep the embedded snapshot */ }
      }
    }
  }).catch(function () { /* embedded snapshot stands */ });
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_cannot_close_the_script_block() {
        let payload = json!({"x": "</script><script>alert(1)</script>"});
        let page = render_scene_summary(&payload);
        // The only literal closing script tags are the template's own two.
        assert_eq!(page.matches("</script>").count(), 2);
        assert!(page.contains("\\u003c/script>"));
    }

    #[test]
    fn scene_resource_carries_the_apps_shape() {
        let resource = scene_resource();
        assert_eq!(resource.uri, SCENE_URI);
        assert_eq!(resource.mime_type.as_deref(), Some(APP_MIME_TYPE));
        let meta = resource.meta.expect("resource _meta");
        let ui = meta.get("ui").expect("ui object");
        assert_eq!(ui["csp"]["connectDomains"], json!([]));
        assert_eq!(ui["csp"]["resourceDomains"], json!([]));
        assert_eq!(ui["csp"]["frameDomains"], json!([]));
        assert_eq!(ui["csp"]["baseUriDomains"], json!([]));
        assert_eq!(ui["permissions"], json!({}));
    }

    #[test]
    fn extension_settings_name_the_apps_mime_type() {
        let settings = extension_settings();
        assert_eq!(settings["mimeTypes"], json!([APP_MIME_TYPE]));
    }

    #[test]
    fn object_names_walk_the_collection_tree_bounded() {
        let value = json!({"tree": {"name": "Scene", "objects": ["A", "B"],
            "children": [{"name": "C1", "objects": ["B", "C", "D"], "children": []}]},
            "unlinked_collections": []});
        assert_eq!(object_names_from_collections(&value), vec!["A", "B", "C"]);
    }
}
