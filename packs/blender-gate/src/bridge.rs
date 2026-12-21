//! Client side of the add-on wire protocol (PROTOCOL.md).
//!
//! One request per TCP connection to the loopback listener the
//! add-on opened. The endpoint file (port + token) is re-read on
//! every call, so a Blender restart needs no server restart. Every
//! exchange is bounded: connect timeout, per-op deadline, response
//! line cap.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Largest response line accepted from the add-on.
pub const RESPONSE_BYTES_MAX: usize = 4 * 1024 * 1024;
/// Connect bound: the listener is local, so this only covers a
/// stalled Blender main thread that has not accepted yet.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Endpoint files are tiny; anything larger is not ours.
const ENDPOINT_BYTES_MAX: u64 = 4096;

/// A typed bridge failure. `code` values are stable strings shared
/// with the add-on's error codes plus the bridge's own
/// (`not_running`, `endpoint_insecure`, `timeout`, `transport`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError {
    pub code: String,
    pub message: String,
}

impl BridgeError {
    pub fn new(code: &str, message: impl Into<String>) -> BridgeError {
        BridgeError {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

/// Where the add-on's endpoint file lives: an explicit path, else
/// `$BLENDER_GATE_RUNTIME_DIR/endpoint.json`, else
/// `$XDG_RUNTIME_DIR/blender-gate/endpoint.json` — the same
/// resolution order as the add-on's `runtime_dir()`.
pub fn default_endpoint_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BLENDER_GATE_RUNTIME_DIR") {
        return Some(PathBuf::from(dir).join("endpoint.json"));
    }
    std::env::var_os("XDG_RUNTIME_DIR").map(|dir| {
        PathBuf::from(dir)
            .join("blender-gate")
            .join("endpoint.json")
    })
}

/// Read and vet the endpoint file. It carries a credential, so it
/// must be a regular file owned by this user with no group/other
/// permission bits; anything else is refused, never used.
pub fn read_endpoint(path: &Path) -> Result<Endpoint, BridgeError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(BridgeError::new(
                "not_running",
                format!(
                    "no blender-gate listener: {} does not exist (start it from Blender's sidebar, or run scripts/headless_serve.py)",
                    path.display()
                ),
            ))
        }
        Err(e) => return Err(BridgeError::new("transport", format!("{}: {e}", path.display()))),
    };
    // std exposes no getuid(); /proc/self is owned by this process's
    // uid, which avoids a libc dependency for one call.
    let my_uid = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX);
    if !meta.file_type().is_file()
        || meta.uid() != my_uid
        || meta.permissions().mode() & 0o077 != 0
        || meta.len() > ENDPOINT_BYTES_MAX
    {
        return Err(BridgeError::new(
            "endpoint_insecure",
            format!(
                "{} must be a regular file owned by this user, mode 0600, at most {ENDPOINT_BYTES_MAX} bytes",
                path.display()
            ),
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| BridgeError::new("transport", format!("{}: {e}", path.display())))?;
    let endpoint: Endpoint = serde_json::from_str(&text)
        .map_err(|e| BridgeError::new("transport", format!("endpoint file: {e}")))?;
    if endpoint.host != "127.0.0.1" {
        return Err(BridgeError::new(
            "endpoint_insecure",
            format!("endpoint host must be loopback, got {}", endpoint.host),
        ));
    }
    if endpoint.token.len() < 32 {
        return Err(BridgeError::new(
            "endpoint_insecure",
            "endpoint token is too short",
        ));
    }
    Ok(endpoint)
}

/// The bridge: endpoint location plus a request-id counter.
pub struct Bridge {
    endpoint_path: PathBuf,
    next_id: AtomicU64,
}

impl Bridge {
    pub fn new(endpoint_path: PathBuf) -> Bridge {
        Bridge {
            endpoint_path,
            next_id: AtomicU64::new(1),
        }
    }

    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint_path
    }

    /// The runtime dir the add-on writes outputs under (the endpoint
    /// file's directory). File results are only ever read from here.
    pub fn runtime_dir(&self) -> Option<&Path> {
        self.endpoint_path.parent()
    }

    /// Send one op; return its `result` object or the typed error.
    pub async fn call(
        &self,
        op: &str,
        session: Option<&str>,
        params: Map<String, Value>,
        deadline: Duration,
    ) -> Result<Value, BridgeError> {
        let endpoint = read_endpoint(&self.endpoint_path)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({
            "id": id,
            "token": endpoint.token,
            "op": op,
            "session": session,
            "params": Value::Object(params),
        });
        let mut line = serde_json::to_vec(&request)
            .map_err(|e| BridgeError::new("transport", format!("encode: {e}")))?;
        line.push(b'\n');

        let addr = (endpoint.host.as_str(), endpoint.port);
        let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| BridgeError::new("timeout", "connect to the add-on timed out"))?
            .map_err(|e| {
                BridgeError::new(
                    "not_running",
                    format!(
                        "add-on listener unreachable on {}:{} (pid {}): {e}",
                        endpoint.host, endpoint.port, endpoint.pid
                    ),
                )
            })?;
        let exchange = async {
            stream.write_all(&line).await?;
            stream.flush().await?;
            let mut reader = BufReader::new(&mut stream).take(RESPONSE_BYTES_MAX as u64 + 1);
            let mut buf = Vec::new();
            reader.read_until(b'\n', &mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        };
        let buf = tokio::time::timeout(deadline, exchange)
            .await
            .map_err(|_| {
                BridgeError::new(
                    "timeout",
                    format!("op {op} exceeded its {}s deadline (Blender's main thread may be busy or hung)", deadline.as_secs()),
                )
            })?
            .map_err(|e| BridgeError::new("transport", format!("exchange: {e}")))?;
        if buf.len() > RESPONSE_BYTES_MAX {
            return Err(BridgeError::new(
                "transport",
                format!("response exceeds {RESPONSE_BYTES_MAX} bytes"),
            ));
        }
        decode_response(&buf, id)
    }
}

/// Decode one response line and correlate it to the request id.
pub fn decode_response(buf: &[u8], id: u64) -> Result<Value, BridgeError> {
    if buf.is_empty() {
        return Err(BridgeError::new(
            "transport",
            "add-on closed the connection without answering",
        ));
    }
    let frame: Value = serde_json::from_slice(buf)
        .map_err(|e| BridgeError::new("transport", format!("response is not JSON: {e}")))?;
    if frame.get("id").and_then(Value::as_u64) != Some(id) {
        // A framing error answered before the id was parsed carries
        // id null; surface its message rather than a bare mismatch.
        if let Some(err) = frame.get("error") {
            return Err(error_from(err));
        }
        return Err(BridgeError::new(
            "transport",
            "response id does not match request",
        ));
    }
    match frame.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
        Some(false) => Err(error_from(frame.get("error").unwrap_or(&Value::Null))),
        None => Err(BridgeError::new("transport", "response lacks ok")),
    }
}

fn error_from(err: &Value) -> BridgeError {
    BridgeError::new(
        err.get("code")
            .and_then(Value::as_str)
            .unwrap_or("internal"),
        err.get("message")
            .and_then(Value::as_str)
            .unwrap_or("unspecified add-on error"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_correlates_ids_and_types_errors() {
        let ok = br#"{"id":4,"ok":true,"result":{"a":1}}"#;
        assert_eq!(decode_response(ok, 4).unwrap(), json!({"a": 1}));
        assert_eq!(decode_response(ok, 5).unwrap_err().code, "transport");
        let err =
            br#"{"id":4,"ok":false,"error":{"code":"lock_held","message":"write lock held by a"}}"#;
        let e = decode_response(err, 4).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("lock_held", "write lock held by a")
        );
        let framing =
            br#"{"id":null,"ok":false,"error":{"code":"bad_frame","message":"parse error"}}"#;
        assert_eq!(decode_response(framing, 9).unwrap_err().code, "bad_frame");
        assert_eq!(decode_response(b"", 1).unwrap_err().code, "transport");
        assert_eq!(
            decode_response(b"not json", 1).unwrap_err().code,
            "transport"
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("blender-gate-bridge-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn endpoint_must_be_private_and_loopback() {
        let dir = scratch("ep");
        let path = dir.join("endpoint.json");
        let good = r#"{"host":"127.0.0.1","port":9876,"token":"0123456789abcdef0123456789abcdef","pid":1}"#;
        std::fs::write(&path, good).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_endpoint(&path).unwrap_err().code, "endpoint_insecure");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_endpoint(&path).unwrap().port, 9876);
        std::fs::write(&path, good.replace("127.0.0.1", "0.0.0.0")).unwrap();
        assert_eq!(read_endpoint(&path).unwrap_err().code, "endpoint_insecure");
        std::fs::write(
            &path,
            good.replace("0123456789abcdef0123456789abcdef", "short"),
        )
        .unwrap();
        assert_eq!(read_endpoint(&path).unwrap_err().code, "endpoint_insecure");
        assert_eq!(
            read_endpoint(&dir.join("absent.json")).unwrap_err().code,
            "not_running"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
