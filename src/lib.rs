//! Seahawk — the estate's authenticated broker for Unreal Engine's
//! built-in MCP server.
//!
//! Agent side: modern-era MCP (2026-07-28) over stdio, behind the
//! fleet era guard + sequencer, with per-call token authentication
//! enforced in the guard. Downstream: a client of Epic's
//! ModelContextProtocol plugin server (legacy era, Streamable HTTP,
//! loopback only). Tools are curated by a compiled-in class table
//! (read / write / actuate / execute) refined by operator policy;
//! actuate- and execute-class calls are default-deny and
//! additionally require a per-call operator token. Every brokered
//! call and every guard refusal lands in an append-only op log.
//!
//! S4 adds a built-in host-GUI provider (`gui` module): GUI
//! applications the operator registers in policy (Blender, Unity,
//! ComfyUI, Aseprite, …) appear as `gui.<app>.observe` (read) and
//! `gui.<app>.actuate` (actuate) tools, driven over X11 by Seahawk
//! itself. Registration exists only as operator-edited policy data;
//! there is no agent-callable registration path. The 0.8.0
//! timed-sequence surface (`sequence` module) adds a third per-app
//! tool, `gui.<app>.sequence` (actuate): a caller-submitted input
//! timeline executed server-side on a monotonic deadline schedule
//! with digest checkpoints, for real-time targets whose input
//! windows a per-command cadence cannot hit.
//!
//! S5 adds vision grounding (`vision` module): three broker-level
//! tools — `gui.observe` (screenshot + display geometry, frames
//! referenced by digest), `gui.ground` (natural-language target →
//! coordinates via a pluggable grounder: a local Ollama-served
//! vision model, or the calling agent answering a broker ticket),
//! and `gui.act_verified` (actuate-class action through the same
//! decide() lattice, verified against a fresh capture with bounded
//! correction). Grounding is perception only; it grants no
//! permission.
//!
//! The D-230 wiring adds one read-class tool, `code.feedback`,
//! backed by a stdio tooling client (`tooling` module) of the
//! estate's language-tooling servers (theodolite for headless
//! diagnostics, periscope for diver's format/lint pipelines):
//! brokered engine code changes get structured LSP/lint/format
//! feedback in the op log and in the result, inside a bounded
//! fix-and-recheck episode. Feedback never writes.
//!
//! The acquisition lane (D-246/D-248, `acquisition` module) adds
//! one native verb, `seahawk_acquire`: a transport-agnostic,
//! decide()-gated pipeline that plans acquisition of
//! CLEARED-determination works from allowlisted domains into a
//! quarantine dir, censuses and verifies per-work manifests,
//! prepares the neemu ingest handoff, and runs the
//! delete-after-verified-extraction lifecycle. Neemu gains no
//! download surface; it ingests through its existing path.
//! D-503 adds the `seahawk_fetch` transport: the broker process
//! itself fetches over HTTPS (the verb's `fetch` action) under
//! the same decide() gate and caps, for deployments whose host
//! carries no refused fetch route.
//!
//! The generalization (2026-11-24, `target` module) puts every
//! automation target behind one adapter trait with a declared
//! capability set: the brokered Unreal downstream and the
//! Blender provider refit onto it unchanged, and three targets
//! are new — Unity (Editor batchmode + the unity CLI), Godot
//! (headless script execution), and a generic-GUI floor for
//! applications with no scripting API (Wayland window
//! discovery, grim screenshots, ydotool input). `target.list`
//! reports every adapter's declaration; per-target tools keep
//! the estate's class + decide() discipline.

pub mod acquisition;
pub mod app;
pub mod blender;
pub mod config;
pub mod downstream;
pub mod era;
pub mod floor;
pub mod freshness;
pub mod godot;
pub mod guard;
pub mod gui;
pub mod model;
pub mod oplog;
pub mod policy;
pub mod profile;
pub mod runner;
pub mod sequence;
pub mod server;
pub mod stddown;
pub mod stroke;
pub mod take;
pub mod target;
pub mod tooling;
pub mod unity;
pub mod vision;
