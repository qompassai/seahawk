//! The MCP server: rmcp handler over the bridge.
//!
//! Transport: stdio JSON-RPC on the rmcp SDK behind the era guard
//! ([`crate::guard`]), modern era only (2026-07-28, D-113). Tool
//! failures are MCP `isError` results carrying `code: message`; RPC
//! errors are reserved for protocol faults.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ExtensionCapabilities,
    Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResult, ResourceContents, ServerCapabilities,
    ServerConfig as RmcpServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::app;
use crate::audit::Audit;
use crate::bridge::Bridge;
use crate::gated::Plans;
use crate::policy::Policy;
use crate::tools::{self, Class, ToolSpec};

/// Largest image inlined into a tool result.
pub const IMAGE_BYTES_MAX: u64 = 8 * 1024 * 1024;
/// Largest tool-argument object accepted, serialized.
pub const ARGS_BYTES_MAX: usize = 512 * 1024;

pub struct ServerConfig {
    pub endpoint_path: PathBuf,
    pub policy: Policy,
    pub audit_path: PathBuf,
}

/// A tool's successful output: JSON, plus an optional inline image.
pub struct ToolOutput {
    pub value: Value,
    pub image_base64: Option<String>,
}

/// The domain server. The session lock lives in the add-on (the one
/// place every server instance and every client must pass through);
/// this process holds policy, the audit log, and its previewed plans.
pub struct GateServer {
    pub(crate) bridge: Bridge,
    pub(crate) policy: Policy,
    pub(crate) audit: Audit,
    pub(crate) plans: Plans,
}

impl GateServer {
    pub fn new(config: ServerConfig) -> GateServer {
        GateServer {
            bridge: Bridge::new(config.endpoint_path),
            policy: config.policy,
            audit: Audit::new(config.audit_path),
            plans: Plans::default(),
        }
    }

    pub async fn call_tool(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<ToolOutput, String> {
        let spec = tools::find(name).ok_or_else(|| format!("unknown_tool: {name}"))?;
        let size = serde_json::to_vec(args)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if size > ARGS_BYTES_MAX {
            return Err(format!(
                "bad_params: arguments exceed {ARGS_BYTES_MAX} bytes"
            ));
        }
        let (session, params) = tools::split_args(&spec, args)?;
        if spec.class == Class::Write {
            return crate::gated::call(self, &spec, session, params).await;
        }
        if spec.name == "scene_spec_export" {
            let value = crate::spec::export(self, &params).await?;
            return Ok(ToolOutput {
                value,
                image_base64: None,
            });
        }
        self.forward(&spec, session.as_deref(), params).await
    }

    async fn forward(
        &self,
        spec: &ToolSpec,
        session: Option<&str>,
        params: Map<String, Value>,
    ) -> Result<ToolOutput, String> {
        let value = self
            .bridge
            .call(
                spec.op,
                session,
                params,
                Duration::from_secs(spec.deadline_secs),
            )
            .await
            .map_err(|e| e.to_string())?;
        let image_base64 = if spec.returns_image {
            Some(self.load_image(&value)?)
        } else {
            None
        };
        Ok(ToolOutput {
            value,
            image_base64,
        })
    }

    /// Read a PNG the add-on reported, refusing any path outside the
    /// runtime dir and any file whose sha256 differs from the report.
    fn load_image(&self, result: &Value) -> Result<String, String> {
        let path = result
            .get("path")
            .and_then(Value::as_str)
            .ok_or("internal: image result lacks path")?;
        let expected = result
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or("internal: image result lacks sha256")?;
        let root = self
            .bridge
            .runtime_dir()
            .ok_or("internal: endpoint path has no parent dir")?;
        let bytes = read_confined(root, Path::new(path), IMAGE_BYTES_MAX)?;
        let actual = hex(&Sha256::digest(&bytes));
        if actual != expected {
            return Err(format!(
                "internal: image sha256 mismatch ({actual} != {expected})"
            ));
        }
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read `path` only if it resolves under `root` and is at most `cap`
/// bytes.
pub fn read_confined(root: &Path, path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("internal: runtime dir {}: {e}", root.display()))?;
    let real = path
        .canonicalize()
        .map_err(|e| format!("internal: {}: {e}", path.display()))?;
    if !real.starts_with(&root) {
        return Err(format!(
            "internal: refusing to read {} outside the runtime dir",
            real.display()
        ));
    }
    let len = std::fs::metadata(&real).map_err(|e| e.to_string())?.len();
    if len > cap {
        return Err(format!(
            "internal: {} is {len} bytes, cap {cap}",
            real.display()
        ));
    }
    std::fs::read(&real).map_err(|e| format!("internal: {}: {e}", real.display()))
}

// ---------------------------------------------------------------------------
// rmcp handler
// ---------------------------------------------------------------------------

pub struct GateHandler {
    server: Arc<GateServer>,
}

impl GateHandler {
    pub fn new(server: GateServer) -> GateHandler {
        GateHandler {
            server: Arc::new(server),
        }
    }
}

fn rmcp_tools() -> Result<Vec<Tool>, String> {
    let mut out = Vec::new();
    for def in tools::tool_definitions()
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        let mut tool: Tool =
            serde_json::from_value(def).map_err(|e| format!("tool definition: {e}"))?;
        // The MCP Apps link (SEP-1865): hosts read it from the
        // blend_file_summary DEFINITION in tools/list to prefetch
        // and render the scene-summary App. Results are unchanged.
        if tool.name == "blend_file_summary" {
            tool.meta = Some(app::tool_ui_meta());
        }
        out.push(tool);
    }
    Ok(out)
}

/// One backing-tool call for the Apps snapshot: its value, or its
/// typed error carried as data (a Blender that is not running is a
/// state the view renders, not a render failure).
async fn snapshot_call(server: &GateServer, name: &str, args: Map<String, Value>) -> Value {
    match server.call_tool(name, &args).await {
        Ok(out) => out.value,
        Err(msg) => serde_json::json!({"error": msg}),
    }
}

/// Assemble the scene-summary snapshot at read time from the
/// backing read tools. Cost bound: four summary calls plus
/// `object_summary` for at most `app::OBJECT_DETAIL_MAX` objects
/// named by the collection tree — never a full census, never a
/// render, never viewport pixels.
async fn scene_snapshot(server: &GateServer) -> Value {
    let empty = Map::new();
    let bridge_status = snapshot_call(server, "bridge_status", empty.clone()).await;
    let blend_file_summary = snapshot_call(server, "blend_file_summary", empty.clone()).await;
    let collection_summary = snapshot_call(server, "collection_summary", empty.clone()).await;
    let lock_status = snapshot_call(server, "lock_status", empty).await;
    let mut object_summaries = Vec::new();
    for name in app::object_names_from_collections(&collection_summary) {
        let mut args = Map::new();
        args.insert("name".to_string(), Value::String(name.clone()));
        let summary = snapshot_call(server, "object_summary", args).await;
        object_summaries.push(serde_json::json!({"name": name, "summary": summary}));
    }
    serde_json::json!({
        "bridge_status": bridge_status,
        "blend_file_summary": blend_file_summary,
        "collection_summary": collection_summary,
        "lock_status": lock_status,
        "object_summaries": object_summaries,
        "generated_by": "blender-gate scene-summary (MCP Apps)",
    })
}

impl ServerHandler for GateHandler {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    fn get_info(&self) -> RmcpServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        let mut extensions = ExtensionCapabilities::new();
        extensions.insert(app::UI_EXTENSION_ID.to_string(), app::extension_settings());
        capabilities.extensions = Some(extensions);
        RmcpServerConfig::new(capabilities).with_server_info(Implementation::new(
            "blender-gate",
            env!("CARGO_PKG_VERSION"),
        ))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult {
            resources: vec![app::scene_resource()],
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, ErrorData> {
        if request.uri != app::SCENE_URI {
            return Err(ErrorData::invalid_params(
                format!("unknown resource: {}", request.uri),
                None,
            ));
        }
        let payload = scene_snapshot(&self.server).await;
        let html = app::render_scene_summary(&payload);
        Ok(
            ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
                uri: app::SCENE_URI.to_string(),
                mime_type: Some(app::APP_MIME_TYPE.to_string()),
                text: html,
                meta: Some(app::resource_ui_meta()),
            }])
            .into(),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = rmcp_tools()
            .map_err(|e| ErrorData::internal_error(format!("internal_error: {e}"), None))?;
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        match self.server.call_tool(&request.name, &args).await {
            Ok(out) => {
                let text = serde_json::to_string_pretty(&out.value).unwrap_or_default();
                let mut content = vec![ContentBlock::text(text)];
                if let Some(data) = out.image_base64 {
                    content.push(ContentBlock::image(data, "image/png"));
                }
                let mut result = CallToolResult::success(content);
                result.structured_content = Some(out.value);
                Ok(result.into())
            }
            Err(msg) => Ok(CallToolResult::error(vec![ContentBlock::text(msg)]).into()),
        }
    }
}

const DUPLEX_BUFFER_BYTES: usize = 1024 * 1024;

/// Serve until stdin EOF: the era guard owns stdio, the SDK service
/// sits behind an in-process duplex (bloch's serve shape).
async fn serve_modern(handler: GateHandler) -> std::io::Result<()> {
    let (client_side, server_side) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
    let (server_read, server_write) = tokio::io::split(server_side);
    let (client_read, client_write) = tokio::io::split(client_side);
    let stdout: crate::guard::SharedStdout = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
    let ordering = crate::guard::Ordering::new();
    let serve = tokio::spawn(async move {
        let transport = AsyncRwTransport::new_server(server_read, server_write);
        match handler.serve(transport).await {
            Ok(running) => running
                .waiting()
                .await
                .map(|_| ())
                .map_err(|e| std::io::Error::other(e.to_string())),
            Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => Ok(()),
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    });
    let mut pump = tokio::spawn(crate::guard::pump(
        client_read,
        Arc::clone(&stdout),
        Arc::clone(&ordering),
    ));
    let guard_result = crate::guard::run(tokio::io::stdin(), client_write, stdout, ordering).await;
    let serve_result = match serve.await {
        Ok(result) => result,
        Err(e) => Err(std::io::Error::other(e.to_string())),
    };
    if tokio::time::timeout(Duration::from_secs(2), &mut pump)
        .await
        .is_err()
    {
        pump.abort();
    }
    guard_result.and(serve_result)
}

/// Run the stdio MCP server until EOF on stdin. stdout is the
/// protocol channel; diagnostics go to stderr.
pub fn serve_stdio(config: ServerConfig) -> std::io::Result<()> {
    eprintln!(
        "blender-gate: MCP server ready (endpoint {}, policy {}, audit {})",
        config.endpoint_path.display(),
        config
            .policy
            .source
            .as_ref()
            .map_or("none: execute_code default-deny".to_string(), |p| p
                .display()
                .to_string()),
        config.audit_path.display()
    );
    let handler = GateHandler::new(GateServer::new(config));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve_modern(handler))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rmcp_tools_match_definitions() {
        let served = serde_json::to_value(rmcp_tools().unwrap()).unwrap();
        let defs = tools::tool_definitions();
        assert_eq!(
            served.as_array().unwrap().len(),
            defs.as_array().unwrap().len()
        );
        for (s, d) in served
            .as_array()
            .unwrap()
            .iter()
            .zip(defs.as_array().unwrap())
        {
            assert_eq!(s["name"], d["name"]);
            assert_eq!(s["inputSchema"], d["inputSchema"]);
        }
    }

    #[test]
    fn read_confined_refuses_escape_and_oversize() {
        let base =
            std::env::temp_dir().join(format!("blender-gate-confine-{}", std::process::id()));
        let root = base.join("rt");
        std::fs::create_dir_all(root.join("renders")).unwrap();
        let inside = root.join("renders").join("a.png");
        std::fs::write(&inside, b"12345").unwrap();
        let outside = base.join("secret.txt");
        std::fs::write(&outside, b"secret").unwrap();
        assert_eq!(read_confined(&root, &inside, 16).unwrap(), b"12345");
        assert!(read_confined(&root, &inside, 4)
            .unwrap_err()
            .contains("cap"));
        assert!(read_confined(&root, &outside, 16)
            .unwrap_err()
            .contains("outside"));
        let sneaky = root
            .join("renders")
            .join("..")
            .join("..")
            .join("secret.txt");
        assert!(read_confined(&root, &sneaky, 16)
            .unwrap_err()
            .contains("outside"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
