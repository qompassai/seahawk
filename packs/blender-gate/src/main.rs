//! blender-gate binary: `blender-gate serve` runs the stdio MCP server.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "blender-gate",
    version,
    about = "MCP server for a live Blender instance"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve MCP over stdio (modern era, 2026-07-28).
    Serve {
        /// The add-on's endpoint file. Default:
        /// $BLENDER_GATE_RUNTIME_DIR/endpoint.json, else
        /// $XDG_RUNTIME_DIR/blender-gate/endpoint.json.
        #[arg(long)]
        endpoint: Option<PathBuf>,
        /// The Owner's policy file (JSON). Default:
        /// $XDG_CONFIG_HOME/blender-gate/policy.json. Missing = no lane
        /// may execute code.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Audit log (JSONL). Default:
        /// $XDG_STATE_HOME/blender-gate/audit.jsonl.
        #[arg(long)]
        audit: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    match args.command {
        Command::Serve {
            endpoint,
            policy,
            audit,
        } => {
            let Some(endpoint_path) = endpoint.or_else(blender_gate::bridge::default_endpoint_path)
            else {
                eprintln!("blender-gate: no --endpoint and neither BLENDER_GATE_RUNTIME_DIR nor XDG_RUNTIME_DIR is set");
                return ExitCode::from(2);
            };
            let policy_path =
                policy.unwrap_or_else(|| blender_gate::policy::config_dir().join("policy.json"));
            let policy = match blender_gate::policy::Policy::load(&policy_path) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("blender-gate: {e}");
                    return ExitCode::from(2);
                }
            };
            let config = blender_gate::server::ServerConfig {
                endpoint_path,
                policy,
                audit_path: audit.unwrap_or_else(blender_gate::audit::default_path),
            };
            match blender_gate::server::serve_stdio(config) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("blender-gate: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
