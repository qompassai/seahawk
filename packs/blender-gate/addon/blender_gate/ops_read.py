"""Read/analysis ops (PLAN §2.1: "pass freely"). Every op here is
class ``read``: no session, no lock. None mutates scene data; the two
render ops change render settings for the duration of the render and
restore them exactly (``_RenderSettings``).

Outputs that are files (renders, screenshots) are written only under
the listener's own runtime dir; callers never choose the path.
"""

from __future__ import annotations

import hashlib
import itertools
import os

import bpy
import mathutils

from .protocol import GateError, Op

LIST_LIMIT_MAX = 1000
TREE_DEPTH_MAX = 16
RENDER_EDGE_MAX = 2048
THUMB_EDGE_MAX = 512
DOCS_LIMIT_MAX = 50
QUERY_BYTES_MAX = 256
ENGINES = ("BLENDER_WORKBENCH", "BLENDER_EEVEE", "CYCLES")
CYCLES_SAMPLES_MAX = 64
VIEWS = ("FRONT", "BACK", "LEFT", "RIGHT", "TOP", "BOTTOM")
DATA_COLLECTIONS = (
    "actions", "armatures", "brushes", "cameras", "collections", "curves",
    "fonts", "grease_pencils", "images", "lights", "materials", "meshes",
    "node_groups", "objects", "scenes", "shape_keys", "texts", "textures",
    "worlds",
)

_counter = itertools.count(1)
_docs_index: list | None = None


def _vec(v) -> list:
    return [round(float(x), 6) for x in v]


def _int_param(params: dict, key: str, default: int, lo: int, hi: int) -> int:
    value = params.get(key, default)
    if not isinstance(value, int) or isinstance(value, bool) or not lo <= value <= hi:
        raise GateError("bad_params", f"{key} must be an integer in [{lo}, {hi}]")
    return value


def _str_param(params: dict, key: str, required: bool = True) -> str | None:
    value = params.get(key)
    if value is None and not required:
        return None
    if not isinstance(value, str) or not value or len(value.encode()) > QUERY_BYTES_MAX:
        raise GateError("bad_params", f"{key} must be a non-empty string of at most {QUERY_BYTES_MAX} bytes")
    return value


def _out_path(out_dir: str, stem: str) -> str:
    os.makedirs(out_dir, mode=0o700, exist_ok=True)
    return os.path.join(out_dir, f"{stem}-{os.getpid()}-{next(_counter):06d}.png")


def _file_result(path: str, width: int, height: int) -> dict:
    if not os.path.isfile(path):
        raise GateError("internal", f"expected output missing: {path}")
    with open(path, "rb") as fh:
        digest = hashlib.sha256(fh.read()).hexdigest()
    return {"path": path, "sha256": digest, "width": width, "height": height, "mime_type": "image/png"}


# -- summaries -------------------------------------------------------------


def blend_file_summary(params: dict, ctx) -> dict:
    data = bpy.data
    counts = {}
    for name in DATA_COLLECTIONS:
        coll = getattr(data, name, None)
        if coll is not None:
            counts[name] = len(coll)
    scenes = []
    for scene in data.scenes:
        render = scene.render
        scenes.append({
            "name": scene.name,
            "frame_start": scene.frame_start,
            "frame_end": scene.frame_end,
            "frame_current": scene.frame_current,
            "fps": render.fps / render.fps_base,
            "resolution": [render.resolution_x, render.resolution_y, render.resolution_percentage],
            "engine": render.engine,
            "camera": scene.camera.name if scene.camera else None,
            "world": scene.world.name if scene.world else None,
            "unit_system": scene.unit_settings.system,
            "unit_scale": scene.unit_settings.scale_length,
            "object_count": len(scene.objects),
        })
    return {
        "filepath": data.filepath or None,
        "is_dirty": data.is_dirty,
        "is_saved": data.is_saved,
        "blender_version": bpy.app.version_string,
        "active_scene": bpy.context.scene.name,
        "datablock_counts": counts,
        "scenes": scenes,
    }


def list_objects(params: dict, ctx) -> dict:
    limit = _int_param(params, "limit", 200, 1, LIST_LIMIT_MAX)
    type_filter = _str_param(params, "type", required=False)
    coll_name = _str_param(params, "collection", required=False)
    if coll_name is not None:
        coll = bpy.data.collections.get(coll_name)
        if coll is None:
            raise GateError("not_found", f"no collection named {coll_name!r}")
        source = coll.all_objects
    else:
        source = bpy.context.scene.objects
    rows = []
    total = 0
    for obj in source:
        if type_filter is not None and obj.type != type_filter:
            continue
        total += 1
        if len(rows) < limit:
            rows.append({
                "name": obj.name,
                "type": obj.type,
                "parent": obj.parent.name if obj.parent else None,
                "location": _vec(obj.location),
                "collections": [c.name for c in obj.users_collection],
            })
    return {"objects": rows, "total": total, "truncated": total > len(rows)}


def object_summary(params: dict, ctx) -> dict:
    name = _str_param(params, "name")
    obj = bpy.data.objects.get(name)
    if obj is None:
        raise GateError("not_found", f"no object named {name!r}")
    out = {
        "name": obj.name,
        "type": obj.type,
        "data": obj.data.name if obj.data else None,
        "location": _vec(obj.location),
        "rotation_mode": obj.rotation_mode,
        "rotation_euler": _vec(obj.rotation_euler),
        "scale": _vec(obj.scale),
        "dimensions": _vec(obj.dimensions),
        "world_location": _vec(obj.matrix_world.translation),
        "bound_box_world": [_vec(obj.matrix_world @ mathutils.Vector(c)) for c in obj.bound_box],
        "parent": obj.parent.name if obj.parent else None,
        "children": [c.name for c in obj.children],
        "collections": [c.name for c in obj.users_collection],
        "hide_viewport": obj.hide_viewport,
        "hide_render": obj.hide_render,
        "modifiers": [{"name": m.name, "type": m.type, "show_viewport": m.show_viewport} for m in obj.modifiers],
        "constraints": [{"name": c.name, "type": c.type} for c in obj.constraints],
        "materials": [s.material.name if s.material else None for s in obj.material_slots],
        "vertex_groups": len(obj.vertex_groups),
        "action": obj.animation_data.action.name if obj.animation_data and obj.animation_data.action else None,
        "custom_properties": sorted(k for k in obj.keys() if not k.startswith("_")),
    }
    data = obj.data
    if obj.type == "MESH":
        out["mesh"] = {
            "vertices": len(data.vertices),
            "edges": len(data.edges),
            "faces": len(data.polygons),
            "shape_keys": [k.name for k in data.shape_keys.key_blocks] if data.shape_keys else [],
            "uv_layers": [u.name for u in data.uv_layers],
        }
    elif obj.type == "CAMERA":
        out["camera"] = {"type": data.type, "lens": data.lens, "sensor_width": data.sensor_width,
                         "clip_start": data.clip_start, "clip_end": data.clip_end}
    elif obj.type == "LIGHT":
        out["light"] = {"type": data.type, "energy": data.energy, "color": _vec(data.color)}
    elif obj.type == "ARMATURE":
        out["armature"] = {"bones": len(data.bones)}
    return out


def _collection_node(coll, depth: int, limit: int) -> dict:
    node = {
        "name": coll.name,
        "objects": [o.name for o in itertools.islice(coll.objects, limit)],
        "object_count": len(coll.objects),
        "hide_viewport": coll.hide_viewport,
        "hide_render": coll.hide_render,
        "children": [],
    }
    if depth >= TREE_DEPTH_MAX:
        node["children_truncated"] = len(coll.children)
        return node
    node["children"] = [_collection_node(c, depth + 1, limit) for c in coll.children]
    return node


def collection_summary(params: dict, ctx) -> dict:
    limit = _int_param(params, "objects_per_collection", 50, 0, LIST_LIMIT_MAX)
    name = _str_param(params, "name", required=False)
    if name is None:
        root = bpy.context.scene.collection
    else:
        root = bpy.data.collections.get(name)
        if root is None:
            raise GateError("not_found", f"no collection named {name!r}")
    linked = set()
    for scene in bpy.data.scenes:
        linked.update(c.name for c in scene.collection.children_recursive)
    orphans = sorted(c.name for c in bpy.data.collections if c.name not in linked)
    return {"tree": _collection_node(root, 0, limit), "unlinked_collections": orphans}


# -- renders -----------------------------------------------------------------


class _RenderSettings:
    """Snapshot/restore of every render setting the render ops touch."""

    def __init__(self, scene) -> None:
        r = scene.render
        self.scene = scene
        self.saved = (r.engine, r.resolution_x, r.resolution_y, r.resolution_percentage,
                      r.filepath, r.image_settings.file_format, r.image_settings.color_mode)
        c = scene.cycles
        self.cycles = (c.device, c.samples, c.use_denoising)

    def __enter__(self):
        return self.scene.render

    def __exit__(self, *exc) -> None:
        r = self.scene.render
        (r.engine, r.resolution_x, r.resolution_y, r.resolution_percentage,
         r.filepath, r.image_settings.file_format, r.image_settings.color_mode) = self.saved
        c = self.scene.cycles
        (c.device, c.samples, c.use_denoising) = self.cycles


def _render(scene, path: str, width: int, height: int, engine: str, samples: int = 8) -> None:
    """Render the scene camera to ``path``. CYCLES runs on the CPU only:
    a headless gate must not depend on the GPU driver (primo's NVIDIA
    driver wedged in D-state on 2026-11-17 and hung Workbench renders)."""
    if scene.camera is None:
        raise GateError("not_found", f"scene {scene.name!r} has no camera")
    with _RenderSettings(scene) as r:
        r.engine = engine
        r.resolution_x = width
        r.resolution_y = height
        r.resolution_percentage = 100
        r.image_settings.file_format = "PNG"
        r.image_settings.color_mode = "RGBA"
        r.filepath = path
        if engine == "CYCLES":
            scene.cycles.device = "CPU"
            scene.cycles.samples = samples
            scene.cycles.use_denoising = False
        bpy.ops.render.render(write_still=True, scene=scene.name)


def _fit(scene, edge: int) -> tuple:
    r = scene.render
    w, h = max(1, r.resolution_x), max(1, r.resolution_y)
    if w >= h:
        return edge, max(1, round(edge * h / w))
    return max(1, round(edge * w / h)), edge


def _engine(params: dict) -> str:
    engine = params.get("engine", "BLENDER_WORKBENCH")
    if engine not in ENGINES:
        raise GateError("bad_params", f"engine must be one of {ENGINES}")
    return engine


def make_render_ops(out_dir: str) -> dict:
    def render_thumbnail(params: dict, ctx) -> dict:
        edge = _int_param(params, "size", 256, 16, THUMB_EDGE_MAX)
        engine = _engine(params)
        samples = _int_param(params, "samples", 8, 1, CYCLES_SAMPLES_MAX)
        scene = bpy.context.scene
        width, height = _fit(scene, edge)
        path = _out_path(out_dir, "thumb")
        _render(scene, path, width, height, engine, samples)
        return _file_result(path, width, height)

    def render_viewport(params: dict, ctx) -> dict:
        scene = bpy.context.scene
        engine = _engine(params)
        samples = _int_param(params, "samples", 8, 1, CYCLES_SAMPLES_MAX)
        dw, dh = _fit(scene, min(RENDER_EDGE_MAX, max(scene.render.resolution_x, scene.render.resolution_y)))
        width = _int_param(params, "width", dw, 16, RENDER_EDGE_MAX)
        height = _int_param(params, "height", dh, 16, RENDER_EDGE_MAX)
        path = _out_path(out_dir, "render")
        _render(scene, path, width, height, engine, samples)
        return _file_result(path, width, height)

    def viewport_screenshot(params: dict, ctx) -> dict:
        window, area, region = _view3d()
        path = _out_path(out_dir, "screenshot")
        with bpy.context.temp_override(window=window, area=area, region=region):
            bpy.ops.screen.screenshot_area(filepath=path)
        return _file_result(path, area.width, area.height)

    return {
        "render_thumbnail": Op("read", render_thumbnail),
        "render_viewport": Op("read", render_viewport),
        "viewport_screenshot": Op("read", viewport_screenshot),
    }


# -- viewport (GUI only) -------------------------------------------------------


def _view3d():
    if bpy.app.background:
        raise GateError("unavailable_in_background", "no window: Blender runs headless (-b)")
    best = None
    for window in bpy.context.window_manager.windows:
        for area in window.screen.areas:
            if area.type != "VIEW_3D":
                continue
            if best is None or area.width * area.height > best[1].width * best[1].height:
                region = next((r for r in area.regions if r.type == "WINDOW"), None)
                if region is not None:
                    best = (window, area, region)
    if best is None:
        raise GateError("not_found", "no 3D viewport is open")
    return best


def _view_state(area) -> dict:
    r3d = area.spaces.active.region_3d
    return {
        "view_location": _vec(r3d.view_location),
        "view_rotation": _vec(r3d.view_rotation),
        "view_distance": round(r3d.view_distance, 6),
        "view_perspective": r3d.view_perspective,
    }


def viewport_navigate(params: dict, ctx) -> dict:
    window, area, region = _view3d()
    r3d = area.spaces.active.region_3d
    view = params.get("view")
    frame = params.get("frame")
    if view is not None and view not in (*VIEWS, "CAMERA"):
        raise GateError("bad_params", f"view must be one of {VIEWS + ('CAMERA',)}")
    if frame is not None and frame not in ("ALL", "SELECTED"):
        raise GateError("bad_params", "frame must be ALL or SELECTED")
    with bpy.context.temp_override(window=window, area=area, region=region):
        if view == "CAMERA":
            if bpy.context.scene.camera is None:
                raise GateError("not_found", "scene has no camera")
            r3d.view_perspective = "CAMERA"
        elif view is not None:
            bpy.ops.view3d.view_axis(type=view)
        if frame == "ALL":
            bpy.ops.view3d.view_all()
        elif frame == "SELECTED":
            bpy.ops.view3d.view_selected()
    for key, size in (("location", 3), ("rotation", 4)):
        value = params.get(key)
        if value is None:
            continue
        if not (isinstance(value, list) and len(value) == size and all(isinstance(x, (int, float)) for x in value)):
            raise GateError("bad_params", f"{key} must be a list of {size} numbers")
        setattr(r3d, "view_location" if size == 3 else "view_rotation", value)
    distance = params.get("distance")
    if distance is not None:
        if not isinstance(distance, (int, float)) or not 0 < distance < 1e6:
            raise GateError("bad_params", "distance must be a number in (0, 1e6)")
        r3d.view_distance = distance
    perspective = params.get("perspective")
    if perspective is not None:
        if perspective not in ("PERSP", "ORTHO"):
            raise GateError("bad_params", "perspective must be PERSP or ORTHO")
        r3d.view_perspective = perspective
    area.tag_redraw()
    return _view_state(area)


# -- API docs search (live RNA introspection) ------------------------------------


def _build_docs_index() -> list:
    rows = []
    for name in dir(bpy.types):
        cls = getattr(bpy.types, name, None)
        rna = getattr(cls, "bl_rna", None)
        if rna is None:
            continue
        rows.append(("type", f"bpy.types.{name}", rna.description or ""))
        for prop in rna.properties:
            if prop.identifier == "rna_type":
                continue
            rows.append(("property", f"bpy.types.{name}.{prop.identifier}",
                         f"[{prop.type}] {prop.description or prop.name or ''}"))
    for module in dir(bpy.ops):
        submod = getattr(bpy.ops, module, None)
        for op_name in dir(submod):
            try:
                rna = getattr(submod, op_name).get_rna_type()
            except (AttributeError, KeyError, RuntimeError):
                continue
            rows.append(("operator", f"bpy.ops.{module}.{op_name}", rna.description or ""))
    return rows


def api_docs_search(params: dict, ctx) -> dict:
    global _docs_index
    query = _str_param(params, "query")
    limit = _int_param(params, "limit", 20, 1, DOCS_LIMIT_MAX)
    terms = [t for t in query.lower().split() if t]
    if _docs_index is None:
        _docs_index = _build_docs_index()
    scored = []
    for kind, path, desc in _docs_index:
        ident, text = path.lower(), desc.lower()
        if not all(t in ident or t in text for t in terms):
            continue
        score = sum(3 * (t in ident.rsplit(".", 1)[-1]) + 2 * (t in ident) + (t in text) for t in terms)
        scored.append((-score, len(path), path, kind, desc))
    scored.sort()
    return {
        "blender_version": bpy.app.version_string,
        "source": "live RNA introspection of the running Blender",
        "total_matches": len(scored),
        "results": [{"kind": k, "path": p, "description": d} for _s, _l, p, k, d in scored[:limit]],
    }


def bridge_status(params: dict, ctx) -> dict:
    return {
        "blender_version": bpy.app.version_string,
        "background": bpy.app.background,
        "filepath": bpy.data.filepath or None,
        "pid": os.getpid(),
        "lock": ctx.table.status(ctx.clock()),
    }


def read_ops(out_dir: str) -> dict:
    ops = {
        "bridge_status": Op("read", bridge_status),
        "blend_file_summary": Op("read", blend_file_summary),
        "list_objects": Op("read", list_objects),
        "object_summary": Op("read", object_summary),
        "collection_summary": Op("read", collection_summary),
        "viewport_navigate": Op("read", viewport_navigate),
        "api_docs_search": Op("read", api_docs_search),
    }
    ops.update(make_render_ops(out_dir))
    return ops
