//! The MCP Apps surface (SEP-1865, `io.modelcontextprotocol/ui`),
//! following the gunsmith pilot pattern of record.
//!
//! One read-only App: the broker dashboard. The server advertises
//! the Apps extension in its capabilities, declares the dashboard
//! as an ordinary `ui://` resource carrying the Apps MIME type,
//! and links it from `seahawk_status` via the tool definition's
//! `_meta.ui.resourceUri`. The HTML is a single self-contained
//! file (no external origins — the resource's `_meta.ui.csp`
//! allows none) rendered at read time from a fresh snapshot: the
//! broker status payload (the same value `seahawk_status`
//! returns), a fresh downstream surface census (toolsets with
//! per-class counts, built at read time; when the downstream is
//! unavailable the dashboard says so and still renders the broker
//! half), and the recent op-log entries. When a host's bridge
//! answers, the page can refresh itself by calling
//! `seahawk_status` through the host.
//!
//! Graceful degradation is structural, not a fallback path:
//! `seahawk_status` keeps returning the complete status as its
//! ordinary text result whether or not the client declared the
//! extension — its handler never inspects client capabilities.
//! The App is an enhancement for hosts that render it, never the
//! only path to the data.

use rmcp::model::{MetaObject, Resource};
use serde_json::{Map, Value, json};

/// The Apps extension identifier (SEP-1865).
pub const UI_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";

/// The one Apps resource this server serves.
pub const DASHBOARD_URI: &str = "ui://seahawk/broker-dashboard";

/// The Apps profile MIME type the dashboard is served as.
pub const APP_MIME_TYPE: &str = "text/html;profile=mcp-app";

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

/// The resource-level `_meta` for the dashboard: the Apps `ui`
/// object. The page is fully self-contained, so the CSP allows
/// no external origins of any kind and no host permissions are
/// requested.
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
    meta.insert("ui".to_string(), json!({"resourceUri": DASHBOARD_URI}));
    meta
}

/// The dashboard as a listable resource.
pub fn dashboard_resource() -> Resource {
    let mut resource = Resource::new(DASHBOARD_URI, "broker-dashboard");
    resource.title = Some("Broker status dashboard".to_string());
    resource.description = Some(
        "Seahawk's broker status rendered as an MCP App: downstream reachability \
         and surface census (toolsets with read/write/actuate/execute counts), \
         broker/guard state, and recent op-log entries. The same data is \
         available as ordinary text from the seahawk_status, seahawk_surface, \
         and seahawk_oplog tools."
            .to_string(),
    );
    resource.mime_type = Some(APP_MIME_TYPE.to_string());
    resource.meta = Some(resource_ui_meta());
    resource
}

/// Render the dashboard HTML from a snapshot payload assembled at
/// read time (`{status, surface, oplog, generated_by}`; `surface`
/// is `null` when the downstream census could not be built).
pub fn render_dashboard(payload: &Value) -> String {
    embed_payload(payload)
}

/// Embed a JSON payload in the page. The payload rides in a
/// `application/json` script block; `<` is escaped so a toolset
/// name, tool name, or op-log string can never close the block
/// early.
fn embed_payload(payload: &Value) -> String {
    let raw = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let safe = raw.replace('<', "\\u003c");
    PAGE.replace("__BROKER_PAYLOAD__", &safe)
}

const PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Seahawk — broker dashboard</title>
<style>
  body { font-family: system-ui, sans-serif; margin: 1rem; color: #1a1a1a; }
  h1 { font-size: 1.15rem; margin: 0 0 .25rem; }
  h2 { font-size: 1rem; margin: 1.1rem 0 .4rem; }
  .sub { color: #555; font-size: .85rem; margin-bottom: .75rem; }
  .chips { display: flex; flex-wrap: wrap; gap: .4rem; margin-bottom: .9rem; }
  .chip { border: 1px solid #bbb; border-radius: 999px; padding: .15rem .6rem; font-size: .8rem; }
  table { border-collapse: collapse; width: 100%; font-size: .85rem; }
  th, td { border-bottom: 1px solid #ddd; text-align: left; padding: .3rem .45rem; vertical-align: top; }
  .warn { color: #b3261e; }
  .ok { color: #146c2e; }
  .muted { color: #666; font-size: .8rem; }
  li { font-size: .85rem; margin-bottom: .2rem; }
</style>
</head>
<body>
<h1>Seahawk broker</h1>
<div class="sub" id="sub">Loading broker status…</div>
<div class="chips" id="chips"></div>
<h2>Downstream surface census</h2>
<div id="surface"></div>
<h2>Recent op log</h2>
<div id="oplog"></div>
<script type="application/json" id="broker-data">__BROKER_PAYLOAD__</script>
<script>
"use strict";
function esc(s) {
  return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
    return {"&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;"}[c];
  });
}
function chip(label, value) {
  var span = document.createElement("span");
  span.className = "chip";
  span.textContent = label + ": " + value;
  return span;
}
function render(payload) {
  var status = payload.status || {};
  document.getElementById("sub").textContent =
    "seahawk " + (status.version || "?") + " · downstream " +
    (status.downstream_url || "?") + " · profile " + (status.tool_profile || "?");
  var chips = document.getElementById("chips");
  chips.innerHTML = "";
  chips.appendChild(chip("surface built", status.downstream_surface_built ? "yes" : "no"));
  chips.appendChild(chip("operator token", status.operator_token_configured ? "configured" : "absent"));
  chips.appendChild(chip("execute enabled", (status.execute_enabled || []).length));
  chips.appendChild(chip("actuate enabled", (status.actuate_enabled || []).length));
  chips.appendChild(chip("gui apps", (status.gui_apps || []).length));
  chips.appendChild(chip("oplog write failures", status.oplog_write_failures == null ? "?" : status.oplog_write_failures));
  var surfaceBox = document.getElementById("surface");
  var surface = payload.surface;
  if (!surface) {
    surfaceBox.innerHTML = '<div class="warn">Downstream unavailable at read time — census not built. Broker status above is live.</div>';
  } else {
    var counts = surface.counts || {};
    var html = '<div class="chips">' +
      '<span class="chip">read: ' + esc(counts.read || 0) + "</span>" +
      '<span class="chip">write: ' + esc(counts.write || 0) + "</span>" +
      '<span class="chip">actuate: ' + esc(counts.actuate || 0) + "</span>" +
      '<span class="chip">execute: ' + esc(counts.execute || 0) + "</span></div>";
    html += "<table><thead><tr><th>Toolset</th><th>Tools</th><th>Read</th><th>Write</th><th>Actuate</th><th>Execute</th></tr></thead><tbody>";
    (surface.toolsets || []).forEach(function (t) {
      html += "<tr><td>" + esc(t.name) + "</td><td>" + esc(t.total) + "</td><td>" +
        esc(t.read) + "</td><td>" + esc(t.write) + "</td><td>" + esc(t.actuate) +
        "</td><td>" + esc(t.execute) + "</td></tr>";
    });
    html += "</tbody></table>";
    if ((surface.unclassified_withheld || []).length) {
      html += '<div class="muted">Withheld unclassified: ' + esc(surface.unclassified_withheld.join(", ")) + "</div>";
    }
    if ((surface.skipped_toolsets || []).length) {
      html += '<div class="muted">Skipped toolsets: ' + esc(surface.skipped_toolsets.join(", ")) + "</div>";
    }
    surfaceBox.innerHTML = html;
  }
  var logBox = document.getElementById("oplog");
  var entries = (payload.oplog && payload.oplog.entries) || [];
  if (!entries.length) {
    logBox.innerHTML = '<div class="muted">No op-log entries.</div>';
  } else {
    var ul = document.createElement("ul");
    entries.slice().reverse().forEach(function (e) {
      var li = document.createElement("li");
      li.textContent = "#" + (e.seq == null ? "?" : e.seq) + " " + (e.tool || "?") +
        " [" + (e.class || "-") + "] " + (e.outcome || "?") +
        (e.error ? " — " + e.error : "");
      ul.appendChild(li);
    });
    logBox.innerHTML = "";
    logBox.appendChild(ul);
  }
}
var initial = JSON.parse(document.getElementById("broker-data").textContent);
render(initial);
// MCP Apps bridge (SEP-1865): when a host renders this page, it
// answers ui/initialize over postMessage; the app may then ask
// the host to call seahawk_status and push the fresh result back
// as ui/notifications/tool-result. If no host answers, the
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
            var fresh = initial;
            fresh.status = JSON.parse(content[i].text);
            render(fresh);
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
    appInfo: {name: "seahawk-broker-dashboard", version: "1"},
    appCapabilities: {}
  }).then(function () {
    return send("tools/call", {name: "seahawk_status", arguments: {}});
  }).then(function (result) {
    var content = (result && result.content) || [];
    for (var i = 0; i < content.length; i++) {
      if (content[i].type === "text") {
        try {
          var fresh = initial;
          fresh.status = JSON.parse(content[i].text);
          render(fresh);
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
    fn extension_settings_name_the_apps_mime_type() {
        let settings = extension_settings();
        assert_eq!(
            settings.get("mimeTypes"),
            Some(&json!(["text/html;profile=mcp-app"]))
        );
    }

    #[test]
    fn dashboard_resource_carries_the_apps_shape() {
        let resource = dashboard_resource();
        assert_eq!(resource.uri, DASHBOARD_URI);
        assert_eq!(resource.mime_type.as_deref(), Some(APP_MIME_TYPE));
        let meta = resource.meta.expect("resource meta");
        let ui = meta.get("ui").expect("ui meta");
        for key in [
            "connectDomains",
            "resourceDomains",
            "frameDomains",
            "baseUriDomains",
        ] {
            assert_eq!(
                ui["csp"][key],
                json!([]),
                "CSP {key} must allow no external origins"
            );
        }
        assert_eq!(ui["permissions"], json!({}));
    }

    #[test]
    fn payload_cannot_close_the_script_block() {
        let payload = json!({
            "status": {"version": "</script><script>alert(1)</script>"},
            "surface": null,
            "oplog": {"entries": []},
        });
        let page = render_dashboard(&payload);
        // The template's own two literal closing tags (the JSON
        // block and the bridge script) are the only ones allowed.
        assert_eq!(page.matches("</script>").count(), 2);
        assert!(page.contains("\\u003c/script>"));
    }

    #[test]
    fn dashboard_renders_the_payload() {
        let payload = json!({
            "status": {"server": "seahawk", "version": "0.3.1"},
            "surface": {"counts": {"read": 1, "write": 0, "actuate": 0, "execute": 0},
                        "toolsets": [{"name": "Fixture.Toolset", "total": 1,
                                      "read": 1, "write": 0, "actuate": 0, "execute": 0}],
                        "skipped_toolsets": [], "unclassified_withheld": []},
            "oplog": {"entries": [{"seq": 1, "tool": "seahawk_status", "outcome": "ok"}]},
        });
        let page = render_dashboard(&payload);
        assert!(page.contains("Seahawk — broker dashboard"));
        assert!(page.contains("Fixture.Toolset"));
        assert!(page.contains("id=\"broker-data\""));
    }
}
