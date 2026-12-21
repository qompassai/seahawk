"""Write ops and the live-file lane stamp (rung 2).

Every op here is class ``write``: the dispatcher has already checked
that the caller's session holds the write lock before these run.

Lane stamp (D-1030, PLAN §2.1 lane posture): the live file carries a
stamp ``{"content_label", "origin_lanes"}`` on every scene, as the ID
property ``blender_gate_stamp`` (JSON text). It is written on every
write and is monotone: ``nsfw`` dominates ``sfw`` and is never
lowered by this add-on. It rides inside the .blend on any save, even
a save made by executed code, so a scene built under an NSFW session
stays marked wherever it goes.

Policy lives in the Rust server (decide(), audit, reclassification
records). The add-on enforces what it alone can see: the live stamp.
"""

from __future__ import annotations

import contextlib
import io
import json
import os

import bpy

from .lock import CONTENT_LABELS
from .protocol import GateError, Op

STAMP_KEY = "blender_gate_stamp"
CODE_BYTES_MAX = 256 * 1024
OUTPUT_BYTES_MAX = 64 * 1024


def _rank(label: str) -> int:
    return CONTENT_LABELS.index(label)


def read_stamp() -> dict | None:
    """The live file's stamp: the most restrictive across scenes."""
    best = None
    for scene in bpy.data.scenes:
        raw = scene.get(STAMP_KEY)
        if not isinstance(raw, str):
            continue
        try:
            stamp = json.loads(raw)
        except ValueError:
            continue
        label = stamp.get("content_label")
        if label not in CONTENT_LABELS:
            continue
        lanes = sorted(set(stamp.get("origin_lanes", [])))
        if best is None or _rank(label) > _rank(best["content_label"]):
            best = {"content_label": label, "origin_lanes": lanes}
        elif label == best["content_label"]:
            best["origin_lanes"] = sorted(set(best["origin_lanes"]) | set(lanes))
    return best


def write_stamp(session) -> dict:
    """Merge the session's stamp into every scene; never lowers."""
    current = read_stamp()
    label = session.content_label
    lanes = {session.origin_lane}
    if current is not None:
        if _rank(current["content_label"]) > _rank(label):
            label = current["content_label"]
        lanes |= set(current["origin_lanes"])
    stamp = {"content_label": label, "origin_lanes": sorted(lanes)}
    text = json.dumps(stamp, sort_keys=True)
    for scene in bpy.data.scenes:
        scene[STAMP_KEY] = text
    return stamp


def check_session_fits_live_file(content_label: str) -> None:
    """Lane law at session_open: an sfw session cannot be opened over
    a live file stamped nsfw (gated reclassification happens at
    blend_open, against a file on disk, never against the live one)."""
    stamp = read_stamp()
    if stamp and _rank(stamp["content_label"]) > _rank(content_label):
        raise GateError(
            "lane_law",
            f"the live file is stamped {stamp['content_label']}; a {content_label} session cannot open over it",
        )


def _session(ctx):
    return ctx.table.get(ctx.session)


def _abs_blend(params: dict) -> str:
    path = params.get("path")
    if not isinstance(path, str) or not os.path.isabs(path) or path.startswith("-") or not path.endswith(".blend"):
        raise GateError("bad_params", "path must be an absolute path ending in .blend")
    return os.path.normpath(path)


def execute_code(params: dict, ctx) -> dict:
    """Run gated bpy source. The Rust server has already passed it
    through decide() and audited it; this op does not re-decide."""
    code = params.get("code")
    if not isinstance(code, str) or not code or len(code.encode()) > CODE_BYTES_MAX:
        raise GateError("bad_params", f"code must be a non-empty string of at most {CODE_BYTES_MAX} bytes")
    session = _session(ctx)
    stamp = write_stamp(session)
    out, err = io.StringIO(), io.StringIO()
    namespace = {"bpy": bpy, "__name__": "__blender_gate__"}
    ok, error = True, None
    try:
        compiled = compile(code, "<blender-gate>", "exec")
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            exec(compiled, namespace)  # noqa: S102 — this is the gated op
    except Exception as exc:  # noqa: BLE001 — reported, not raised
        ok, error = False, f"{type(exc).__name__}: {exc}"
    result = namespace.get("result")
    try:
        json.dumps(result)
    except (TypeError, ValueError):
        result = repr(result)[:OUTPUT_BYTES_MAX]
    write_stamp(session)  # executed code cannot strip the stamp
    return {
        "ok": ok,
        "error": error,
        "stdout": out.getvalue()[:OUTPUT_BYTES_MAX],
        "stderr": err.getvalue()[:OUTPUT_BYTES_MAX],
        "result": result,
        "stamp": stamp,
    }


def blend_open(params: dict, ctx) -> dict:
    """Open a .blend. The Rust server pre-checked the sidecar and any
    reclassification record and says whether a label downgrade is
    approved; this op re-checks the in-file stamp after loading and
    backs out to an empty file if it violates the session's label."""
    path = _abs_blend(params)
    approved = params.get("reclassified") is True
    if not os.path.isfile(path):
        raise GateError("not_found", f"no file {path}")
    session = _session(ctx)
    bpy.ops.wm.open_mainfile(filepath=path, load_ui=False)
    stamp = read_stamp()
    if stamp and _rank(stamp["content_label"]) > _rank(session.content_label) and not approved:
        bpy.ops.wm.read_homefile(use_empty=True, use_factory_startup=True)
        raise GateError(
            "lane_law",
            f"{path} carries an in-file {stamp['content_label']} stamp; it cannot open into a "
            f"{session.content_label} session without a reclassification record (the file was unloaded)",
        )
    if approved and stamp:
        # The Owner's record reclassified this file: the in-file stamp
        # is rewritten to the session's label, the one sanctioned
        # downgrade path.
        text = json.dumps({"content_label": session.content_label, "origin_lanes": stamp["origin_lanes"]}, sort_keys=True)
        for scene in bpy.data.scenes:
            scene[STAMP_KEY] = text
    return {"path": path, "stamp_before": stamp, "stamp": write_stamp(session)}


def blend_save(params: dict, ctx) -> dict:
    path = _abs_blend(params)
    parent = os.path.dirname(path)
    if not os.path.isdir(parent):
        raise GateError("not_found", f"directory {parent} does not exist")
    stamp = write_stamp(_session(ctx))
    bpy.ops.wm.save_as_mainfile(filepath=path, check_existing=False, copy=False)
    return {"path": path, "stamp": stamp}


def session_info(params: dict, ctx) -> dict:
    """The arbiter's view of one session plus the live stamp: what the
    Rust gate decides on. Class lock: needs a session, not the lock."""
    out = _session(ctx).public()
    out["live_stamp"] = read_stamp()
    out["holds_lock"] = ctx.table.holder == ctx.session
    return out


def write_ops() -> dict:
    return {
        "execute_code": Op("write", execute_code),
        "blend_open": Op("write", blend_open),
        "blend_save": Op("write", blend_save),
        "session_info": Op("lock", session_info),
    }
