"""Headless blender-gate listener for gates and smoke runs.

Run under the canonical argv (Tiger Style Blender skill):

  timeout --kill-after=10s 300s <BLENDER> -b -Y --factory-startup \
    --offline-mode -noaudio -t 2 --python-exit-code 1 \
    --log-file <abs.log> [file.blend] -P scripts/headless_serve.py -- \
    --addon-dir <abs addon dir> --port 0 --deadline 240 [--fixture]

``--fixture`` replaces the factory scene with a small deterministic
blocking scene (camera, light, two collections, three boxes) so read
tools have known content. Prints ``OK headless_serve`` on clean exit.
"""

import argparse
import os
import sys


def parse() -> argparse.Namespace:
    argv = sys.argv[sys.argv.index("--") + 1:] if "--" in sys.argv else []
    p = argparse.ArgumentParser(prog="headless_serve")
    p.add_argument("--addon-dir", required=True)
    p.add_argument("--port", type=int, default=0)
    p.add_argument("--deadline", type=float, default=240.0)
    p.add_argument("--fixture", action="store_true")
    args = p.parse_args(argv)
    assert os.path.isabs(args.addon_dir) and not args.addon_dir.startswith("-")
    assert 1.0 <= args.deadline <= 3600.0
    return args


def build_fixture() -> None:
    import bpy

    bpy.ops.wm.read_factory_settings(use_empty=True)
    scene = bpy.context.scene
    scene.name = "Plaza"
    scene.frame_start, scene.frame_end = 1, 240
    scene.render.resolution_x, scene.render.resolution_y = 1280, 720
    blocking = bpy.data.collections.new("Blocking")
    rig = bpy.data.collections.new("CameraRig")
    scene.collection.children.link(blocking)
    scene.collection.children.link(rig)
    mesh = bpy.data.meshes.new("Box")
    verts = [(x, y, z) for x in (-0.5, 0.5) for y in (-0.5, 0.5) for z in (0.0, 1.0)]
    faces = [(0, 1, 3, 2), (4, 6, 7, 5), (0, 4, 5, 1), (2, 3, 7, 6), (0, 2, 6, 4), (1, 5, 7, 3)]
    mesh.from_pydata(verts, [], faces)
    for i, (name, x) in enumerate((("Hero", 0.0), ("Crowd_A", -2.0), ("Crowd_B", 2.0))):
        obj = bpy.data.objects.new(name, mesh)
        obj.location = (x, float(i), 0.0)
        blocking.objects.link(obj)
    cam = bpy.data.objects.new("Cam", bpy.data.cameras.new("Cam"))
    cam.location = (0.0, -9.0, 2.5)
    cam.rotation_euler = (1.35, 0.0, 0.0)
    rig.objects.link(cam)
    scene.camera = cam
    sun = bpy.data.objects.new("Sun", bpy.data.lights.new("Sun", "SUN"))
    sun.location = (3.0, -3.0, 6.0)
    rig.objects.link(sun)


def main() -> None:
    args = parse()
    sys.path.insert(0, args.addon_dir)
    import blender_gate  # noqa: E402 — path is set from argv

    if args.fixture:
        build_fixture()
    blender_gate.serve_headless(args.port, args.deadline)
    print("OK headless_serve", flush=True)


main()
