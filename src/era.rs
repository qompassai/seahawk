// Era negotiation and translation for stdio downstreams
// (`stddown.rs`): the seam between Seahawk's modern agent-side
// era (2026-07-28, the only era Seahawk serves) and whatever era
// a stdio downstream MCP server speaks.
//
// Why this module exists: most third-party MCP servers are stdio
// servers, and most of those speak a legacy era. Seahawk's own
// posture is modern-only on the agent side and always will be;
// nothing here changes that. South of the seam, Seahawk is a
// client, and a client speaks the server's era or refuses to
// speak at all. This module is the whole translation surface:
//
// - Negotiation (`offer_sequence`, `adopt`): which protocol
//   versions Seahawk offers at `initialize`, in which order, and
//   which returned version it accepts. A downstream that answers
//   with an era outside the known table, or refuses every known
//   era, is refused loudly by the caller (`EraRefusal`) — the
//   session is never silently downgraded to an era Seahawk does
//   not know how to translate.
// - Translation (`initialize_params`, `raw_tools`,
//   `translate_call_result`): the tools/list and tools/call
//   envelopes are shape-stable across every known era, so
//   translation is mostly by construction — Seahawk builds its
//   served tools from name/description/inputSchema only, so a
//   downstream's modern-only fields (title, icons, task
//   execution hints) never leak north as claims Seahawk makes,
//   and north-side `_meta` is consumed by the wire guard and
//   never forwarded south because Seahawk authors every south
//   frame itself. The functions below are the explicit part:
//   the initialize params per era, and result normalization.

use serde_json::{Value, json};

/// The modern era: the only era Seahawk serves agent-side, and
/// the first era it offers any downstream.
pub const MODERN_ERA: &str = "2026-07-28";

/// Every era Seahawk can speak south of the seam, newest first.
/// Negotiation walks this list in order when a downstream
/// refuses an offer. An era not in this table is an era Seahawk
/// does not know how to translate, and is refused.
pub const KNOWN_ERAS: [&str; 5] = [
    MODERN_ERA,
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Whether `version` is an era Seahawk can translate.
pub fn is_known_era(version: &str) -> bool {
    KNOWN_ERAS.contains(&version)
}

/// A downstream era refusal: the downstream would not or could
/// not settle on an era Seahawk can translate. Always loud —
/// the caller turns this into a typed refusal and an op-log
/// entry for that downstream only.
#[derive(Debug)]
pub struct EraRefusal(pub String);

impl std::fmt::Display for EraRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for EraRefusal {}

/// The sequence of protocol versions to offer at `initialize`,
/// in order. With an operator pin (`[[stdio]] era = "..."`),
/// exactly the pin is offered — a pinned downstream that refuses
/// its pin is refused, never renegotiated behind the operator's
/// back. Without a pin, the known eras newest-first.
pub fn offer_sequence(pin: Option<&str>) -> Vec<&'static str> {
    match pin {
        Some(pinned) => KNOWN_ERAS
            .iter()
            .copied()
            .filter(|era| *era == pinned)
            .collect(),
        None => KNOWN_ERAS.to_vec(),
    }
}

/// Adopts the era a downstream's `initialize` result settles on.
/// `offered` is the version Seahawk sent; `returned` is the
/// result's `protocolVersion` (the server's choice governs the
/// session, per MCP negotiation). Adoption rules:
///
/// - The result must carry a `protocolVersion`; a missing one
///   is a refusal (there is no era to translate to).
/// - A returned version equal to the offer is adopted.
/// - A returned version different from the offer is adopted
///   only when it is a known era — the server picked an era
///   Seahawk can translate, and that pick is the session era.
/// - A returned version outside the known table is a refusal:
///   Seahawk never silently downgrades a session to an era it
///   cannot translate.
pub fn adopt(offered: &str, returned: Option<&str>) -> Result<String, EraRefusal> {
    let Some(returned) = returned else {
        return Err(EraRefusal(format!(
            "downstream initialize result carried no protocolVersion \
             (offered {offered}); there is no era to translate to"
        )));
    };
    if returned == offered {
        return Ok(returned.to_string());
    }
    if is_known_era(returned) {
        return Ok(returned.to_string());
    }
    Err(EraRefusal(format!(
        "downstream settled on protocol era {returned:?}, which Seahawk \
         cannot translate (known: {}); refusing the downstream rather \
         than silently downgrading the session",
        KNOWN_ERAS.join(", ")
    )))
}

/// The per-request `_meta` a modern-era (2026-07-28) session
/// carries on every south frame. The modern era has NO
/// `initialize` handshake: the era, client identity, and client
/// capabilities travel in each request's `_meta` under the
/// `io.modelcontextprotocol/` keys, exactly as Seahawk's own
/// agent-side clients present them north. A modern-only
/// downstream (the fleet's own servers are the type specimen)
/// refuses a classic `initialize` — even one offering the very
/// version it supports — so this meta is the whole session
/// establishment for that era.
pub fn era_meta(client_version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_ERA,
        "io.modelcontextprotocol/clientInfo": {
            "name": "seahawk",
            "version": client_version
        },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

/// Whether an `initialize` error frame is the modern era's
/// signature refusal: the downstream reports the offered
/// version as BOTH the requested version and the sole supported
/// version, yet refuses the handshake itself. That combination
/// is a modern-only server announcing "this version, but not
/// via `initialize`" — the cue for the caller to settle the
/// session the modern way (a `_meta`-carrying request) instead
/// of walking to an older era the server does not speak. A
/// legacy server refusing the modern offer names its own era
/// in `supported`, which never matches this shape.
pub fn is_modern_shape_refusal(error: &Value, offered: &str) -> bool {
    if offered != MODERN_ERA {
        return false;
    }
    let Some(data) = error.get("data") else {
        return false;
    };
    data.get("requested").and_then(Value::as_str) == Some(offered)
        && data
            .get("supported")
            .and_then(Value::as_array)
            .is_some_and(|supported| supported.len() == 1 && supported[0].as_str() == Some(offered))
}

/// The `initialize` params Seahawk sends a stdio downstream for
/// `era`. The shape is identical across every known era —
/// protocolVersion, empty capabilities, clientInfo — which is
/// precisely why the offer walk in `stddown.rs` can retry the
/// same params under a different version string.
pub fn initialize_params(era: &str, client_version: &str) -> Value {
    json!({
        "protocolVersion": era,
        "capabilities": {},
        "clientInfo": {"name": "seahawk", "version": client_version}
    })
}

/// One tool entry from a downstream `tools/list` result, in the
/// raw shape the surface builder consumes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawTool {
    pub name: String,
    pub description: String,
    /// The tool's input schema; a missing or non-object schema
    /// is normalized to a bare object schema by `raw_tools`.
    pub input_schema: Value,
}

/// Extracts the tool entries from a `tools/list` result. The
/// envelope (`{"tools": [...]}` with name / description /
/// inputSchema per entry) is stable across every known era;
/// entries from newer eras may carry extra fields (title,
/// icons, execution hints) that are deliberately NOT carried
/// through — Seahawk's served surface is built from exactly
/// these three fields, so a downstream's fields never become
/// Seahawk's claims. Entries without a string name are skipped;
/// a result with no tools array yields an empty list.
pub fn raw_tools(result: &Value) -> Vec<RawTool> {
    let Some(tools) = result.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            let input_schema = match tool.get("inputSchema") {
                Some(schema @ Value::Object(_)) => schema.clone(),
                _ => json!({"type": "object"}),
            };
            Some(RawTool {
                name: name.to_string(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                input_schema,
            })
        })
        .collect()
}

/// Normalizes a downstream `tools/call` result for the north
/// side. The CallToolResult shape (content blocks, isError) is
/// stable across every known era, so an object result passes
/// verbatim; anything else is wrapped as a text block, the same
/// normalization the Epic downstream applies.
/// `structuredContent` (a 2025-06-18+ field) passes through
/// untouched when present: it is the downstream's data, reported
/// as such, and Seahawk claims no task or structure semantics
/// of its own from it.
pub fn translate_call_result(result: Value) -> Value {
    if result.is_object() {
        result
    } else {
        json!({"content": [{"type": "text", "text": result.to_string()}]})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_sequence_walks_known_eras_newest_first() {
        assert_eq!(offer_sequence(None), KNOWN_ERAS.to_vec());
        assert_eq!(offer_sequence(None)[0], MODERN_ERA);
    }

    #[test]
    fn offer_sequence_with_pin_offers_exactly_the_pin() {
        assert_eq!(offer_sequence(Some("2025-03-26")), vec!["2025-03-26"]);
        assert_eq!(offer_sequence(Some(MODERN_ERA)), vec![MODERN_ERA]);
        // An unknown pin yields no offers at all; config load
        // refuses unknown pins before this is ever called, and
        // an empty sequence here can only refuse, never guess.
        assert!(offer_sequence(Some("1999-01-01")).is_empty());
    }

    #[test]
    fn adopt_accepts_the_offer_and_known_alternates() {
        assert_eq!(
            adopt("2026-07-28", Some("2026-07-28")).expect("same era"),
            "2026-07-28"
        );
        // The server's pick governs when it is an era Seahawk
        // can translate.
        assert_eq!(
            adopt("2026-07-28", Some("2025-03-26")).expect("known alternate"),
            "2025-03-26"
        );
        assert_eq!(
            adopt("2025-11-25", Some("2024-11-05")).expect("oldest known"),
            "2024-11-05"
        );
    }

    #[test]
    fn adopt_refuses_unknown_eras_and_missing_versions() {
        let unknown = adopt("2026-07-28", Some("2027-01-01")).expect_err("future era");
        assert!(unknown.0.contains("2027-01-01"), "{unknown}");
        assert!(unknown.0.contains("cannot translate"), "{unknown}");
        let missing = adopt("2026-07-28", None).expect_err("missing version");
        assert!(missing.0.contains("no protocolVersion"), "{missing}");
    }

    #[test]
    fn initialize_params_shape_is_era_stable() {
        for era in KNOWN_ERAS {
            let params = initialize_params(era, "0.3.1");
            assert_eq!(params["protocolVersion"], era);
            assert_eq!(params["clientInfo"]["name"], "seahawk");
            assert_eq!(params["capabilities"], json!({}));
        }
    }

    #[test]
    fn era_meta_carries_the_modern_session_in_meta() {
        let meta = era_meta("0.3.1");
        assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], MODERN_ERA);
        assert_eq!(
            meta["io.modelcontextprotocol/clientInfo"]["name"],
            "seahawk"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientInfo"]["version"],
            "0.3.1"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({})
        );
    }

    #[test]
    fn modern_shape_refusal_matches_only_the_signature() {
        // The rmcp modern-era refusal: requested == supported
        // == the offered modern version, handshake refused.
        let signature = json!({"code": -32022, "message": "Unsupported protocol version",
            "data": {"requested": "2026-07-28", "supported": ["2026-07-28"]}});
        assert!(is_modern_shape_refusal(&signature, MODERN_ERA));
        // A legacy server refusing the modern offer names its
        // own era instead: not the signature, the walk goes on.
        let legacy = json!({"code": -32002, "message": "unsupported protocol version",
            "data": {"requested": "2026-07-28", "supported": ["2025-03-26"]}});
        assert!(!is_modern_shape_refusal(&legacy, MODERN_ERA));
        // No data payload, or a non-modern offer: never the
        // signature.
        let bare = json!({"code": -32002, "message": "unsupported"});
        assert!(!is_modern_shape_refusal(&bare, MODERN_ERA));
        assert!(!is_modern_shape_refusal(&signature, "2025-03-26"));
    }

    #[test]
    fn raw_tools_normalizes_and_drops_modern_only_fields() {
        let result = json!({"tools": [
            {"name": "echo", "description": "Echoes.", "inputSchema": {"type": "object"},
             "title": "Echo", "icons": [{"src": "data:..."}],
             "execution": {"taskSupport": "optional"}},
            {"name": "bare"},
            {"description": "nameless — skipped"},
            {"name": "odd_schema", "inputSchema": "not-an-object"}
        ]});
        let tools = raw_tools(&result);
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description, "Echoes.");
        assert_eq!(tools[0].input_schema, json!({"type": "object"}));
        assert_eq!(tools[1].name, "bare");
        assert_eq!(tools[1].input_schema, json!({"type": "object"}));
        assert_eq!(tools[2].name, "odd_schema");
        assert_eq!(tools[2].input_schema, json!({"type": "object"}));
        assert!(raw_tools(&json!({})).is_empty());
        assert!(raw_tools(&json!({"tools": []})).is_empty());
    }

    #[test]
    fn call_result_passes_objects_and_wraps_the_rest() {
        let object = json!({"content": [{"type": "text", "text": "hi"}], "isError": false});
        assert_eq!(translate_call_result(object.clone()), object);
        let wrapped = translate_call_result(json!("plain"));
        assert_eq!(wrapped["content"][0]["text"], "\"plain\"");
    }
}
