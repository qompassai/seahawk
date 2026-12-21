# blender-gate

A clean-room Rust MCP server for a **live** Blender instance. The
estate's answer to the Blender Lab MCP (PLAN §2.1, Owner ruling D2,
2026-11-17): the same capability surface (summaries, screenshots,
viewport navigation, renders, API search, code execution), but with
the guard layer designed in rather than wrapped on afterwards.

```text
any MCP client ──stdio, modern era──▶ blender-gate (Rust, rmcp =3.8.0)
  (Claude, phlow, Diver/rose, …)          │ policy · decide() · audit
                                          ▼ loopback TCP + token
                                    blender_gate add-on (bpy, in Blender)
                                          session lock · lane stamp
```

The existing `custom.blender` connector (headless, autoexec off)
remains the **batch/census route**. blender-gate is the **live route**.

## Clean-room statement

No Blender Lab MCP code and no community `mcp-for-blender` code was
read or copied. The inputs were the public description of the Lab
server's architecture and tool categories (via `artlist-PLAN.md` §1.2),
the bpy API of the installed Blender, and estate code: the era guard
is adopted from `bloch/src/guard.rs`, with attribution in the file.
Tool **names** are ours; name-level parity with the Lab's 26 tools is
not claimed.

## Tools

| class | tools |
|-------|-------|
| read (free) | `bridge_status`, `blend_file_summary`, `list_objects`, `object_summary`, `collection_summary`, `viewport_screenshot`*, `viewport_navigate`*, `render_thumbnail`, `render_viewport`, `api_docs_search`, `scene_spec_export` |
| lock | `session_open`, `session_close`, `lock_acquire`, `lock_release`, `lock_status` |
| write (gated, audited) | `execute_code`, `blend_open`, `blend_save`, `scene_spec_apply` |

\* GUI sessions only; a headless Blender refuses with
`unavailable_in_background`.

Renders support WORKBENCH, EEVEE, and **CPU-only** CYCLES. A headless
gate should not depend on the GPU driver.

## Shared use: many models, one scene

Reads are free. Writes need the **write lock**, held by one named
scene owner at a time. Other sessions queue FIFO. The lock is a 600 s
lease renewed by each write, so a crashed owner cannot hold the scene
forever. The lock lives **in the add-on**, the one place that every
server process (one per client) passes through.

## The execute_code gate

1. `execute_code` with `mode=plan` (the default) returns the source,
   its sha256 `plan_id`, the static tripwire findings, and the decision.
2. `execute_code` with `mode=run` and that `plan_id` runs it once.
   The plan is single-use and expires after 15 min.

`decide()` (`src/decide.rs`) is pure and **default-deny**. A lane runs
code only if the Owner's policy grants it. It refuses on lane law, on
denied tripwire categories, without the write lock, or without a
matching preview. Every plan, run, open and save is appended to the
audit log and synced **before** Blender is called; if the audit write
fails, the call is refused.

The tripwire scan is **not a sandbox**: Python can reach anything the
Blender process can. The controls with teeth are Owner policy,
preview-before-run, the lock, and the audit trail.

## Lane posture (D-1030)

Every session is stamped `origin_lane` + `content_label`. The live
file carries a monotone stamp inside the .blend (`nsfw` dominates).
`blend_save` also writes a `<file>.blend.gate.json` sidecar. An sfw
session cannot open over an nsfw live file. An nsfw-built file cannot
be opened into an sfw session unless the Owner has written a
**reclassification record** for its exact sha256. Without one, the file
is refused before loading (by its sidecar) or unloaded after loading
(by its in-file stamp).

## Scene spec: state in the project tree

`scene_spec_export` writes the scene's blocking-level state (scene
settings, collection tree, per-object transforms, parenting, and
camera/light/empty data, with meshes as proxy bounds) to a
deterministic JSON file (`blender-gate/scene-spec/v1`).
`scene_spec_apply` rebuilds a scene from that file. Export → apply into
a fresh Blender → export is byte-identical (live-tested). The spec
carries the lane stamp, so applying an nsfw-built spec in an sfw session
needs an Owner reclassification record.

## Files and configuration

| what | default |
|------|---------|
| endpoint (add-on → server) | `$XDG_RUNTIME_DIR/blender-gate/endpoint.json` (0600) |
| policy (Owner-written) | `$XDG_CONFIG_HOME/blender-gate/policy.json`; missing = no lane may execute |
| reclassification records | `<policy reclassification_dir>/<sha256>.json`, default `~/.config/blender-gate/reclass/` |
| audit log | `$XDG_STATE_HOME/blender-gate/audit.jsonl` (0600) |

Policy shape: see `src/policy.rs`. Example:
`{"version": 1, "lanes": {"general": {"execute_code": true, "content_labels": ["sfw"]}}}`.

## Running

- GUI: install `addon/blender_gate` as an extension, then use
  *3D Viewport → Sidebar → blender-gate → Start*.
- Headless (estate scripts as files, `-Y` always, `-y` never):
  `scripts/headless_serve.py` (see its docstring for the canonical argv).
- Server: `blender-gate serve [--endpoint P] [--policy P] [--audit P]`.

## Security

- Loopback-only socket, a per-start 256-bit token, and a 0600 endpoint
  file owned by the user. The server refuses anything else.
- **Same-user code can bypass the server**: it can read the token and
  talk to the add-on directly, skipping policy, preview and audit. The
  add-on's lock and lane-stamp checks still apply. The OS user is the
  trust boundary, as with any local IPC.
- `execute_code` runs on Blender's main thread with no timeout that can
  interrupt it. A runaway script wedges Blender; the server's 300 s
  deadline returns `timeout` to the client, but Blender stays busy.
- Records the server reads but never writes (policy, reclassification)
  can be forged by anything with the user's file access. Their
  integrity is the file system's.

## Reference clients

`scripts/verify_clients.sh <blender> <blender-gate> <mcp_probe> <Diver repo> <out dir>`
drives a live headless Blender through phlow's rmcp client
(`phlow-mcp` example `mcp_probe`) and Diver's native Lua client
(`lua/ai/mcp/client.lua`, run with `nvim --clean -l`, against a scratch
registry). Note: phlow's client surfaces only the first text block of a
result, so inline images reach phlow as the JSON record (path, sha256),
not as image content.

## Tests

- `python3 -I addon/tests/test_lock_protocol.py`: lock and protocol (no bpy).
- `cargo test`: hermetic (unit, era posture, fake add-on, gate).
- `BLENDER_GATE_BLENDER=/abs/blender cargo test --test live_blender -- --ignored`:
  live headless Blender, two server processes, gate and lane law.

## Licence

Server: Apache-2.0. Add-on: GPL-3.0-or-later (bpy add-ons are GPL by
Blender's terms). They are separate programs that talk over a socket.
