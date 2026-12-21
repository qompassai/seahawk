"""blender-gate wire protocol (see PROTOCOL.md at the repo root).

Pure Python, no bpy. One request per connection, one JSON object per
line, UTF-8:

    request : {"id": <int>, "token": <str>, "op": <str>,
               "session": <str|null>, "params": {...}}
    response: {"id": <int>, "ok": true,  "result": {...}}
            | {"id": <int|null>, "ok": false,
               "error": {"code": <str>, "message": <str>}}

Every op has a class:

- ``read``  — free: no session, no lock (PLAN §2.1 "reads free").
- ``lock``  — session and lock management.
- ``write`` — the caller's session must hold the write lock; the
  check happens HERE, before the handler runs, so no write handler
  can forget it.
- ``admin`` — headless-serve control (``shutdown``); only registered
  when the listener runs in blocking headless mode.
"""

from __future__ import annotations

import hmac
import json
from dataclasses import dataclass
from typing import Callable

from .lock import LockError, SessionTable

MAX_LINE_BYTES = 4 * 1024 * 1024
OP_CLASSES = ("read", "lock", "write", "admin")


class GateError(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass
class Op:
    cls: str
    fn: Callable


@dataclass
class Context:
    table: SessionTable
    clock: Callable[[], float]
    session: object = None


def error(rid: object, code: str, message: str) -> dict:
    return {"id": rid, "ok": False, "error": {"code": code, "message": message}}


def handle_line(line: bytes, token: str, ops: dict, ctx: Context) -> dict:
    """Decode, authenticate, dispatch one request. Never raises."""
    assert isinstance(token, str) and len(token) >= 32
    if len(line) > MAX_LINE_BYTES:
        return error(None, "bad_frame", f"frame exceeds {MAX_LINE_BYTES} bytes")
    try:
        request = json.loads(line.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        return error(None, "bad_frame", f"parse error: {exc}")
    if not isinstance(request, dict):
        return error(None, "bad_frame", "request must be a JSON object")
    rid = request.get("id")
    if not isinstance(rid, int) or isinstance(rid, bool):
        return error(None, "bad_frame", "id must be an integer")
    supplied = request.get("token")
    if not isinstance(supplied, str) or not hmac.compare_digest(supplied, token):
        return error(rid, "unauthorized", "missing or wrong token")
    name = request.get("op")
    op = ops.get(name) if isinstance(name, str) else None
    if op is None:
        return error(rid, "unknown_op", f"unknown op: {name!r}")
    params = request.get("params", {})
    if not isinstance(params, dict):
        return error(rid, "bad_params", "params must be an object")
    ctx.session = request.get("session")
    try:
        if op.cls == "write":
            ctx.table.require_writer(ctx.session, ctx.clock())
        result = op.fn(params, ctx)
    except (GateError, LockError) as exc:
        return error(rid, exc.code, exc.message)
    except Exception as exc:  # noqa: BLE001 — a handler bug must not kill the listener
        return error(rid, "internal", f"{type(exc).__name__}: {exc}")
    assert isinstance(result, dict), f"op {name} returned {type(result).__name__}"
    return {"id": rid, "ok": True, "result": result}


def lock_ops() -> dict:
    """Session and lock ops: identical in GUI and headless modes."""

    def session_open(params: dict, ctx: Context) -> dict:
        session = ctx.table.open(
            params.get("owner"),
            params.get("origin_lane"),
            params.get("content_label"),
            ctx.clock(),
        )
        return session.public()

    def session_close(params: dict, ctx: Context) -> dict:
        ctx.table.close(ctx.session, ctx.clock())
        return {"closed": True}

    def lock_acquire(params: dict, ctx: Context) -> dict:
        return ctx.table.acquire(ctx.session, ctx.clock())

    def lock_release(params: dict, ctx: Context) -> dict:
        return ctx.table.release(ctx.session, ctx.clock())

    def lock_status(params: dict, ctx: Context) -> dict:
        sid = ctx.session if isinstance(ctx.session, str) else None
        if sid is not None:
            ctx.table.get(sid)
        return ctx.table.status(ctx.clock(), sid)

    return {
        "session_open": Op("lock", session_open),
        "session_close": Op("lock", session_close),
        "lock_acquire": Op("lock", lock_acquire),
        "lock_release": Op("lock", lock_release),
        "lock_status": Op("lock", lock_status),
    }
