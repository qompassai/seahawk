"""blender-gate add-on: the Blender end of the blender-gate MCP server.

Clean-room (fathom discipline): written from the public description
of the Blender Lab MCP's architecture (add-on opens a localhost TCP
socket; a separate MCP process relays to it) and from the bpy API.
No Blender Lab or community mcp-for-blender code was read or copied.

The listener never starts on its own: the user starts it from the
3D-view sidebar (GUI), or an estate script starts it headless.
"""

from __future__ import annotations

import time

import bpy

from . import listener as _listener
from .lock import CONTENT_LABELS, SessionTable
from .ops_read import read_ops
from .ops_spec import spec_ops
from .ops_write import check_session_fits_live_file, write_ops
from .protocol import Context, Op, lock_ops

bl_info = {
    "name": "blender-gate",
    "author": "Qompass AI",
    "version": (0, 1, 0),
    "blender": (5, 1, 0),
    "location": "3D Viewport > Sidebar > blender-gate",
    "description": "Loopback control socket for the blender-gate MCP server",
    "category": "Development",
}

POLL_INTERVAL_S = 0.05

_state: dict = {"listener": None}


def build(port: int, background: bool) -> _listener.Listener:
    """Assemble the op table and listener. ``admin`` ops exist only
    in headless mode."""
    table = SessionTable()
    ctx = Context(table=table, clock=time.monotonic)
    out_dir = _listener.runtime_dir() + "/renders"
    ops = {}
    ops.update(read_ops(out_dir))
    ops.update(lock_ops())
    ops.update(write_ops())
    ops.update(spec_ops())
    plain_open = ops["session_open"].fn

    def session_open(params: dict, ctx_) -> dict:
        # Lane law first: an sfw session never opens over an
        # nsfw-stamped live file. Label validation stays in the table.
        if params.get("content_label") in CONTENT_LABELS:
            check_session_fits_live_file(params["content_label"])
        return plain_open(params, ctx_)

    ops["session_open"] = Op("lock", session_open)
    lst = _listener.Listener(ops, ctx, port=port)
    if background:
        def shutdown(params: dict, _ctx) -> dict:
            lst.shutdown_requested = True
            return {"shutting_down": True}

        ops["shutdown"] = Op("admin", shutdown)
    return lst


def serve_headless(port: int, deadline_s: float) -> dict:
    assert bpy.app.background, "serve_headless is for -b runs"
    lst = build(port, background=True)
    info = lst.start({"blender_version": bpy.app.version_string, "mode": "headless"})
    print(f"blender-gate: listening {info}", flush=True)
    try:
        lst.serve_blocking(deadline_s)
    finally:
        lst.stop()
    return info


# -- GUI -----------------------------------------------------------------------


def _tick():
    lst = _state["listener"]
    if lst is None:
        return None
    lst.poll(0.0)
    return POLL_INTERVAL_S


def start_gui(port: int = _listener.DEFAULT_PORT) -> dict:
    assert _state["listener"] is None, "listener already running"
    lst = build(port, background=False)
    info = lst.start({"blender_version": bpy.app.version_string, "mode": "gui"})
    _state["listener"] = lst
    bpy.app.timers.register(_tick, first_interval=POLL_INTERVAL_S, persistent=True)
    return info


def stop_gui() -> None:
    lst = _state["listener"]
    _state["listener"] = None
    if bpy.app.timers.is_registered(_tick):
        bpy.app.timers.unregister(_tick)
    if lst is not None:
        lst.stop()


class BLENDERGATE_OT_start(bpy.types.Operator):
    bl_idname = "blender_gate.start"
    bl_label = "Start blender-gate listener"
    bl_description = "Open the loopback control socket (token-authenticated)"

    port: bpy.props.IntProperty(name="Port", default=_listener.DEFAULT_PORT, min=0, max=65535)

    def execute(self, context):
        if _state["listener"] is not None:
            self.report({"WARNING"}, "blender-gate is already listening")
            return {"CANCELLED"}
        info = start_gui(self.port)
        self.report({"INFO"}, f"blender-gate listening on {info['host']}:{info['port']}")
        return {"FINISHED"}


class BLENDERGATE_OT_stop(bpy.types.Operator):
    bl_idname = "blender_gate.stop"
    bl_label = "Stop blender-gate listener"

    def execute(self, context):
        stop_gui()
        return {"FINISHED"}


class BLENDERGATE_PT_panel(bpy.types.Panel):
    bl_label = "blender-gate"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "blender-gate"

    def draw(self, context):
        lst = _state["listener"]
        col = self.layout.column()
        if lst is None:
            col.label(text="Listener: off")
            col.operator(BLENDERGATE_OT_start.bl_idname)
            return
        col.label(text=f"Listening 127.0.0.1:{lst.port}")
        holder = lst.ctx.table.status(time.monotonic())["holder"]
        col.label(text=f"Scene owner: {holder['owner'] if holder else '—'}")
        col.operator(BLENDERGATE_OT_stop.bl_idname)


_classes = (BLENDERGATE_OT_start, BLENDERGATE_OT_stop, BLENDERGATE_PT_panel)


def register():
    for cls in _classes:
        bpy.utils.register_class(cls)


def unregister():
    stop_gui()
    for cls in reversed(_classes):
        bpy.utils.unregister_class(cls)
