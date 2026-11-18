# blender-gate wire protocol (add-on ⇄ server), v1

Our protocol, written clean-room. The only thing taken from the Blender
Lab MCP is its public architecture shape (an add-on opens a localhost
TCP socket; a separate MCP process relays to it) and its default port.

## Transport

- TCP, **127.0.0.1 only** (the add-on asserts loopback at bind).
  Default port 9876; `0` picks an ephemeral port (tests, headless).
- **One request per connection.** The client connects, writes one
  line, reads one line, and the add-on closes.
- A line is one UTF-8 JSON object terminated by `\n`; at most 4 MiB.
- The add-on serves on Blender's main thread (bpy is not thread-safe):
  a 50 ms `bpy.app.timers` poll in the GUI, a blocking loop in
  headless mode. A client connection that stays idle past 10 s is dropped.

## Discovery and authentication

On start the add-on writes `endpoint.json` into the runtime dir:

```json
{"host": "127.0.0.1", "port": 9876, "token": "<64 hex>", "pid": 1234,
 "blender_version": "5.3.0", "mode": "gui"}
```

- Runtime dir: `$BLENDER_GATE_RUNTIME_DIR`, else
  `$XDG_RUNTIME_DIR/blender-gate` (dir 0700, file 0600, atomic write).
- The token is fresh per listener start (256 bits, `secrets`), and
  compared in constant time.
- The server refuses an endpoint file that is not a regular 0600 file
  owned by its own uid, or names a non-loopback host.
- A second listener refuses to start while the endpoint names a live
  pid: one live instance per runtime dir.

Trust boundary: the token proves the caller can read this user's
runtime dir. **Code running as the same OS user can talk to the add-on
directly and skip the server's gate.** The add-on's own lock and stamp
checks still apply on that path, but policy, preview-before-run and audit
do not. The OS user is the boundary; see README "Security".

## Messages

```text
request : {"id": <int>, "token": <str>, "op": <str>,
           "session": <str|null>, "params": {...}}
response: {"id": <int>, "ok": true, "result": {...}}
        | {"id": <int|null>, "ok": false,
           "error": {"code": <str>, "message": <str>}}
```

Framing errors answered before the id is known carry `"id": null`.

## Op classes

| class | rule (enforced in the add-on's dispatcher) |
|-------|----------------------------------------------|
| read  | free: no session, no lock |
| lock  | session and lock management |
| write | `session` must hold the write lock, checked **before** the handler runs; the check renews the lease |
| admin | `shutdown`, registered only in headless mode |

## Ops

read: `bridge_status`, `blend_file_summary`, `list_objects`,
`object_summary`, `collection_summary`, `viewport_screenshot`,
`viewport_navigate`, `render_thumbnail`, `render_viewport`,
`api_docs_search`.

lock: `session_open {owner, origin_lane, content_label}`,
`session_close`, `lock_acquire`, `lock_release`, `lock_status`,
`session_info`.

write: `execute_code {code}`, `blend_open {path, reclassified}`,
`blend_save {path}`.

File-producing ops (renders, screenshots) write only under
`<runtime dir>/renders/` and return `{path, sha256, width, height,
mime_type}`. The server inlines the PNG only after confirming that the path
resolves inside the runtime dir and that the bytes hash to `sha256`.

## Session lock

- Sessions: up to 64 open. Each carries `owner`, `origin_lane`
  (`[a-z][a-z0-9_-]{0,31}`) and `content_label` (`sfw`|`nsfw`).
- One holder of the write lock; contenders queue FIFO (max 32).
- The lock is a 600 s lease, renewed by every write; on lapse or
  release it passes to the head of the queue (skipping closed
  sessions).

## Lane stamp

Every scene of the live file carries the ID property
`blender_gate_stamp` = JSON `{"content_label", "origin_lanes"}`. It is
written before and after every write op, and it is monotone (`nsfw` is
never lowered). It travels inside any saved .blend.

- `session_open` with a label below the live stamp → `lane_law`.
- `blend_open` re-reads the in-file stamp after loading. If the stamp is
  above the session's label and the server did not pass
  `reclassified: true`, the add-on loads an empty factory file and
  answers `lane_law`. With `reclassified: true`, the stamp is
  rewritten to the session's label. That is the only downgrade path.

## Error codes

`bad_frame`, `unauthorized`, `unknown_op`, `bad_params`, `not_found`,
`no_session`, `not_holder`, `lock_held`, `capacity`, `lane_law`,
`unavailable_in_background`, `internal`. The server adds its own:
`not_running`, `endpoint_insecure`, `timeout`, `transport`,
`policy_denied`, `tripwire`, `unpreviewed`, `audit_failed`,
`unknown_tool`.
