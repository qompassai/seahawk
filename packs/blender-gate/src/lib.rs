//! blender-gate: clean-room Rust MCP server for a live Blender.
//!
//! An rmcp server (this crate) relays to the blender-gate add-on, which
//! opens a token-authenticated loopback socket inside Blender. Reads
//! pass freely; writes serialize through the add-on's single-writer
//! session lock. See README.md and PROTOCOL.md.

pub mod app;
pub mod audit;
pub mod bridge;
pub mod decide;
pub mod gated;
pub mod guard;
pub mod policy;
pub mod server;
pub mod spec;
pub mod tools;
