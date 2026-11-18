"""Scene-spec: the scene's blocking-level state as a file in the project
tree (PLAN §2.1: "Scene state lives in the .blend + a scene-spec file in
the project tree, never in one model's chat").

Schema ``blender-gate/scene-spec/v1`` carries: scene settings (frame
range, fps, resolution, active camera), the collection tree, and per
object its type, collections, parent (with the exact parent-inverse
matrix), transforms, and type data: camera lens/clips, light
type/energy/color, empty display, and for meshes their local
**proxy bounds** (min/max corners). Mesh geometry is NOT carried: on
apply a mesh becomes a box spanning its bounds (blocking proxy).
Object types other than MESH/EMPTY/CAMERA/LIGHT are listed under
``skipped``. Output is deterministic: sorted names, values rounded to
6 decimals, so export → apply → export is a fixed point.

``scene_spec_get`` is a read op; ``scene_spec_apply`` is a write op in
replace mode (removes every object and collection of the active scene,
then builds the spec).
"""

from __future__ import annotations

import bpy
import mathutils

from .ops_write import read_stamp, write_stamp
from .protocol import GateError, Op

SCHEMA = "blender-gate/scene-spec/v1"
TYPES = ("MESH", "EMPTY", "CAMERA", "LIGHT")
ROOT = "__scene__"
OBJECTS_MAX = 5000
COLLECTIONS_MAX = 1000
BOX_FACES = ((0, 1, 3, 2), (4, 6, 7, 5), (0, 4, 5, 1), (2, 3, 7, 6), (0, 2, 6, 4), (1, 5, 7, 3))


def _r(values) -> list:
    return [round(float(v), 6) + 0.0 for v in values]  # + 0.0 folds -0.0


def _is_identity(m) -> bool:
    return all(abs(m[i][j] - (1.0 if i == j else 0.0)) < 1e-9 for i in range(4) for j in range(4))


def build_spec() -> dict:
    scene = bpy.context.scene
    r = scene.render
    collections = []

    def walk(coll, parent: str, depth: int) -> None:
        assert depth < 64, "collection tree too deep"
        for child in sorted(coll.children, key=lambda c: c.name):
            collections.append({"name": child.name, "parent": parent})
            walk(child, child.name, depth + 1)

    walk(scene.collection, ROOT, 0)
    objects, skipped = [], []
    for obj in sorted(scene.objects, key=lambda o: o.name):
        if obj.type not in TYPES:
            skipped.append({"name": obj.name, "type": obj.type})
            continue
        entry = {
            "name": obj.name,
            "type": obj.type,
            "collections": sorted(ROOT if c == scene.collection else c.name for c in obj.users_collection),
            "parent": obj.parent.name if obj.parent else None,
            "location": _r(obj.location),
            "rotation_mode": obj.rotation_mode,
            "rotation_euler": _r(obj.rotation_euler),
            "scale": _r(obj.scale),
        }
        if obj.parent and not _is_identity(obj.matrix_parent_inverse):
            entry["matrix_parent_inverse"] = [_r(row) for row in obj.matrix_parent_inverse]
        data = obj.data
        if obj.type == "MESH":
            corners = [tuple(c) for c in obj.bound_box]
            entry["proxy_bounds"] = [_r(min(c[i] for c in corners) for i in range(3)),
                                     _r(max(c[i] for c in corners) for i in range(3))]
        elif obj.type == "CAMERA":
            entry["camera"] = {"type": data.type, "lens": round(data.lens, 6),
                               "clip_start": round(data.clip_start, 6), "clip_end": round(data.clip_end, 6)}
        elif obj.type == "LIGHT":
            entry["light"] = {"type": data.type, "energy": round(data.energy, 6), "color": _r(data.color)}
        else:
            entry["empty"] = {"display_type": obj.empty_display_type,
                              "display_size": round(obj.empty_display_size, 6)}
        objects.append(entry)
    return {
        "schema": SCHEMA,
        "scene": {
            "name": scene.name,
            "frame_start": scene.frame_start,
            "frame_end": scene.frame_end,
            "fps": r.fps,
            "fps_base": round(r.fps_base, 6),
            "resolution": [r.resolution_x, r.resolution_y],
            "camera": scene.camera.name if scene.camera else None,
        },
        "collections": collections,
        "objects": objects,
        "skipped": skipped,
        "stamp": read_stamp(),
    }


def scene_spec_get(params: dict, ctx) -> dict:
    return build_spec()


def _vec(entry: dict, key: str, size: int) -> list:
    value = entry.get(key)
    if not (isinstance(value, list) and len(value) == size
            and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in value)):
        raise GateError("bad_params", f"object {entry.get('name')!r}: {key} must be {size} numbers")
    return value


def _validate(spec: object) -> dict:
    if not isinstance(spec, dict) or spec.get("schema") != SCHEMA:
        raise GateError("bad_params", f"spec must be an object with schema {SCHEMA!r}")
    for key, cap in (("objects", OBJECTS_MAX), ("collections", COLLECTIONS_MAX)):
        if not isinstance(spec.get(key), list) or len(spec[key]) > cap:
            raise GateError("bad_params", f"spec.{key} must be a list of at most {cap}")
    if not isinstance(spec.get("scene"), dict):
        raise GateError("bad_params", "spec.scene must be an object")
    names = [o.get("name") for o in spec["objects"] if isinstance(o, dict)]
    if len(names) != len(spec["objects"]) or len(set(names)) != len(names) or not all(isinstance(n, str) and n for n in names):
        raise GateError("bad_params", "objects must be objects with unique non-empty names")
    for o in spec["objects"]:
        if o.get("type") not in TYPES:
            raise GateError("bad_params", f"object {o['name']!r}: type must be one of {TYPES}")
    return spec


def _box(name: str, bounds: list):
    lo, hi = bounds
    verts = [(x, y, z) for x in (lo[0], hi[0]) for y in (lo[1], hi[1]) for z in (lo[2], hi[2])]
    mesh = bpy.data.meshes.new(name)
    mesh.from_pydata(verts, [], BOX_FACES)
    return mesh


def scene_spec_apply(params: dict, ctx) -> dict:
    spec = _validate(params.get("spec"))
    session = ctx.table.get(ctx.session)
    scene = bpy.context.scene
    # replace mode: clear the active scene's objects and collections
    for obj in list(scene.objects):
        bpy.data.objects.remove(obj, do_unlink=True)
    for coll in list(scene.collection.children_recursive):
        bpy.data.collections.remove(coll)
    s = spec["scene"]
    scene.name = s.get("name", scene.name)
    scene.frame_start, scene.frame_end = int(s.get("frame_start", 1)), int(s.get("frame_end", 250))
    scene.render.fps, scene.render.fps_base = int(s.get("fps", 24)), float(s.get("fps_base", 1.0))
    res = s.get("resolution", [1920, 1080])
    scene.render.resolution_x, scene.render.resolution_y = int(res[0]), int(res[1])

    made = {ROOT: scene.collection}
    for c in spec["collections"]:
        name, parent = c.get("name"), c.get("parent")
        if not isinstance(name, str) or parent not in made:
            raise GateError("bad_params", f"collection {name!r}: parent {parent!r} must precede it")
        coll = bpy.data.collections.new(name)
        if coll.name != name:
            raise GateError("internal", f"collection name {name!r} is taken elsewhere in the file")
        made[parent].children.link(coll)
        made[name] = coll

    objs = {}
    for o in spec["objects"]:
        name, kind = o["name"], o["type"]
        if kind == "MESH":
            bounds = o.get("proxy_bounds")
            if not (isinstance(bounds, list) and len(bounds) == 2):
                raise GateError("bad_params", f"object {name!r}: proxy_bounds must be [min, max]")
            data = _box(name, [_vec({"name": name, "v": v}, "v", 3) for v in bounds])
        elif kind == "CAMERA":
            data = bpy.data.cameras.new(name)
            cam = o.get("camera", {})
            data.type = cam.get("type", "PERSP")
            data.lens = float(cam.get("lens", 50.0))
            data.clip_start, data.clip_end = float(cam.get("clip_start", 0.1)), float(cam.get("clip_end", 1000.0))
        elif kind == "LIGHT":
            light = o.get("light", {})
            data = bpy.data.lights.new(name, light.get("type", "POINT"))
            data.energy = float(light.get("energy", 1000.0))
            data.color = _vec(light, "color", 3) if "color" in light else (1.0, 1.0, 1.0)
        else:
            data = None
        obj = bpy.data.objects.new(name, data)
        if obj.name != name:
            raise GateError("internal", f"object name {name!r} is taken elsewhere in the file")
        if kind == "EMPTY":
            empty = o.get("empty", {})
            obj.empty_display_type = empty.get("display_type", "PLAIN_AXES")
            obj.empty_display_size = float(empty.get("display_size", 1.0))
        for cname in o.get("collections") or [ROOT]:
            if cname not in made:
                raise GateError("bad_params", f"object {name!r}: unknown collection {cname!r}")
            made[cname].objects.link(obj)
        obj.rotation_mode = o.get("rotation_mode", "XYZ")
        obj.location = _vec(o, "location", 3)
        obj.rotation_euler = _vec(o, "rotation_euler", 3)
        obj.scale = _vec(o, "scale", 3)
        objs[name] = obj
    for o in spec["objects"]:
        parent = o.get("parent")
        if parent is None:
            continue
        if parent not in objs:
            raise GateError("bad_params", f"object {o['name']!r}: unknown parent {parent!r}")
        child = objs[o["name"]]
        child.parent = objs[parent]
        rows = o.get("matrix_parent_inverse")
        child.matrix_parent_inverse = mathutils.Matrix(rows) if rows else mathutils.Matrix.Identity(4)
    camera = s.get("camera")
    scene.camera = objs.get(camera) if camera else None
    stamp = write_stamp(session)
    return {"objects": len(objs), "collections": len(spec["collections"]), "stamp": stamp}


def spec_ops() -> dict:
    return {
        "scene_spec_get": Op("read", scene_spec_get),
        "scene_spec_apply": Op("write", scene_spec_apply),
    }
