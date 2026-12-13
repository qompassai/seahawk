# AGENTS.md

## What this repo is

Blender-gate is a clean-room Rust MCP server for a **live** Blender
instance: summaries, screenshots, viewport navigation, renders, API
search, and code execution, with the guard layer designed in rather
than wrapped on afterwards.

```text
any MCP client ──stdio, modern era──▶ blender-gate (Rust, rmcp =3.8.0)
                                          │ policy · decide() · audit
                                          ▼ loopback TCP + token
                                    blender_gate add-on (bpy, in Blender)
                                          session lock · lane stamp
```

The existing `custom.blender` connector (headless, autoexec off)
remains the **batch/census route**. Blender-gate is the **live
route**.

## Clean-room statement

No Blender Lab MCP code and no community `mcp-for-blender` code was
read or copied (see `README.md` for the full statement and inputs).
Tool names are this repo's own; name-level parity with the Lab's 26
tools is not claimed.

## Tools

- Read (free): `bridge_status`, `blend_file_summary`, `list_objects`,
  `object_summary`, `collection_summary`, `viewport_screenshot`*,
  `viewport_navigate`*, `render_thumbnail`, `render_viewport`,
  `api_docs_search`, `scene_spec_export`
- Lock: `session_open`, `session_close`, `lock_acquire`,
  `lock_release`, `lock_status`
- Write (gated, audited): `execute_code`, `blend_open`, `blend_save`,
  `scene_spec_apply`

\* GUI sessions only; a headless Blender refuses with
`unavailable_in_background`.

Renders support WORKBENCH, EEVEE, and CPU-only CYCLES.

## Shared use: many models, one scene

Reads are free. Writes need the **write lock**, held by one named
scene owner at a time; other sessions queue FIFO. The lock is a 600 s
lease renewed by each write. The lock lives in the add-on.

## Layout

- `src/` — the Rust server (`src/lib.rs`, `src/main.rs`; package
  `blender-gate`, version 0.2.0, edition 2021, Apache-2.0).
  `rmcp` is pinned at `=3.8.0` — the fleet version, modern protocol
  era only; see `src/guard.rs`.
- `addon/` — the in-Blender `blender_gate` add-on.
- `tests/`, `scripts/` — tests and scripts.
- `PROTOCOL.md` — protocol documentation.
- `server.json` — MCP registry entry (`ai.qompass/blender-gate`).
- `.well-known/agent-card.json` — agent card.
- `flake.nix` — fleet-pinned reproducible dev environment. No other
  build, test, or run entry point is named in the evidence.

## Conventions

- Writes are gated and audited, and `execute_code` runs only through
  the default-deny `decide()` gate; do not add an ungated write path.
- No `.agents/memory/` or skills directory is shown in this repo's
  root listing; check before assuming one exists.
