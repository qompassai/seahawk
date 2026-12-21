//! Live gate: headless Blender + the real add-on + two independent
//! blender-gate server processes (two "models" sharing one scene).
//!
//! Ignored by default; run explicitly:
//!   BLENDER_GATE_BLENDER=/abs/path/to/blender cargo test --test live_blender -- --ignored
//! Blender runs under the canonical argv of the Tiger Style Blender
//! skill (-b -Y --factory-startup --offline-mode -noaudio, pinned -t,
//! --python-exit-code 1, bounded by timeout). Renders use CPU CYCLES:
//! the gate must not depend on the GPU driver.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{audit_lines, temp_dir, Mcp};
use serde_json::{json, Value};

pub struct LiveBlender {
    child: Child,
    pub runtime: PathBuf,
    pub log: PathBuf,
}

impl LiveBlender {
    pub fn start(tag: &str, extra_blend: Option<&Path>) -> LiveBlender {
        let bin = std::env::var("BLENDER_GATE_BLENDER").expect(
            "set BLENDER_GATE_BLENDER to the absolute Blender binary path to run live gates",
        );
        assert!(
            bin.starts_with('/'),
            "BLENDER_GATE_BLENDER must be absolute"
        );
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let runtime = temp_dir(tag);
        let log = runtime.join("blender.out");
        let out = std::fs::File::create(&log).unwrap();
        let mut cmd = Command::new("timeout");
        cmd.args([
            "--kill-after=10s",
            "300s",
            &bin,
            "-b",
            "-Y",
            "--factory-startup",
            "--offline-mode",
            "-noaudio",
            "-t",
            "2",
            "--python-exit-code",
            "1",
        ]);
        cmd.arg("--log-file").arg(runtime.join("blender.log"));
        if let Some(blend) = extra_blend {
            cmd.arg(blend);
        }
        cmd.arg("-P").arg(repo.join("scripts/headless_serve.py"));
        cmd.arg("--")
            .arg("--addon-dir")
            .arg(repo.join("addon"))
            .args(["--port", "0", "--deadline", "240"]);
        if extra_blend.is_none() {
            cmd.arg("--fixture");
        }
        let child = cmd
            .env("BLENDER_GATE_RUNTIME_DIR", &runtime)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .expect("spawn blender");
        let ep = runtime.join("endpoint.json");
        let deadline = Instant::now() + Duration::from_secs(90);
        while !ep.exists() {
            assert!(
                Instant::now() < deadline,
                "listener never came up; see {}",
                log.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        LiveBlender {
            child,
            runtime,
            log,
        }
    }

    pub fn endpoint(&self) -> PathBuf {
        self.runtime.join("endpoint.json")
    }

    /// The headless-only admin op, sent directly (not an MCP tool).
    pub fn stop(mut self) {
        let ep: Value =
            serde_json::from_str(&std::fs::read_to_string(self.endpoint()).unwrap()).unwrap();
        let mut sock =
            TcpStream::connect(("127.0.0.1", ep["port"].as_u64().unwrap() as u16)).unwrap();
        let req =
            json!({"id": 1, "token": ep["token"], "op": "shutdown", "session": null, "params": {}});
        sock.write_all(format!("{req}\n").as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(sock).read_line(&mut line).unwrap();
        assert!(line.contains("\"ok\":true"), "{line}");
        let status = self.child.wait().unwrap();
        let out = std::fs::read_to_string(&self.log).unwrap_or_default();
        assert!(status.success(), "blender exit {status}; log:\n{out}");
        assert!(
            out.contains("OK headless_serve"),
            "missing sentinel; log:\n{out}"
        );
        assert!(
            !self.endpoint().exists(),
            "endpoint file not removed on shutdown"
        );
    }
}

fn ok(srv: &mut Mcp, tool: &str, args: Value) -> (Value, Value) {
    let (is_error, body, result) = srv.call(tool, args);
    assert!(!is_error, "{tool}: {body}");
    (body, result)
}

fn refused(srv: &mut Mcp, tool: &str, args: Value, code: &str) {
    let (is_error, body, _) = srv.call(tool, args);
    assert!(is_error, "{tool} should be refused, got {body}");
    let text = body.as_str().unwrap();
    assert!(
        text.starts_with(&format!("{code}:")),
        "{tool}: expected {code}, got {text}"
    );
}

#[test]
#[ignore = "needs a Blender binary: set BLENDER_GATE_BLENDER and pass --ignored"]
fn rung1_read_surface_and_shared_lock() {
    let live = LiveBlender::start("live-r1", None);
    let mut a = Mcp::spawn(&live.endpoint());
    let mut b = Mcp::spawn(&live.endpoint());

    let (status, _) = ok(&mut a, "bridge_status", json!({}));
    assert_eq!(status["background"], true);
    assert!(status["blender_version"]
        .as_str()
        .unwrap()
        .starts_with("5."));

    let (summary, _) = ok(&mut a, "blend_file_summary", json!({}));
    let scene = &summary["scenes"][0];
    assert_eq!(scene["name"], "Plaza");
    assert_eq!(scene["object_count"], 5);
    assert_eq!(scene["camera"], "Cam");
    let settings_before = (scene["engine"].clone(), scene["resolution"].clone());

    let (meshes, _) = ok(&mut a, "list_objects", json!({"type": "MESH"}));
    assert_eq!(meshes["total"], 3);
    let (hero, _) = ok(&mut b, "object_summary", json!({"name": "Hero"}));
    assert_eq!(hero["dimensions"], json!([1.0, 1.0, 1.0]));
    assert_eq!(hero["mesh"]["faces"], 6);
    assert_eq!(hero["collections"], json!(["Blocking"]));
    let (tree, _) = ok(&mut a, "collection_summary", json!({}));
    let kids: Vec<&str> = tree["tree"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(kids, vec!["Blocking", "CameraRig"]);

    let (docs, _) = ok(
        &mut a,
        "api_docs_search",
        json!({"query": "resolution_x", "limit": 5}),
    );
    let paths: Vec<&str> = docs["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"bpy.types.RenderSettings.resolution_x"),
        "{paths:?}"
    );

    let (thumb, result) = ok(
        &mut a,
        "render_thumbnail",
        json!({"size": 64, "engine": "CYCLES", "samples": 2}),
    );
    assert_eq!(
        (thumb["width"].as_u64(), thumb["height"].as_u64()),
        (Some(64), Some(36))
    );
    assert_eq!(result["content"][1]["type"], "image");
    let (render, _) = ok(
        &mut b,
        "render_viewport",
        json!({"width": 96, "height": 54, "engine": "CYCLES", "samples": 2}),
    );
    assert_eq!(render["width"], 96);
    let (summary, _) = ok(&mut a, "blend_file_summary", json!({}));
    let scene = &summary["scenes"][0];
    assert_eq!(
        (scene["engine"].clone(), scene["resolution"].clone()),
        settings_before,
        "render settings not restored"
    );

    // adversarial reads
    refused(
        &mut a,
        "object_summary",
        json!({"name": "Nobody"}),
        "not_found",
    );
    refused(
        &mut a,
        "viewport_screenshot",
        json!({}),
        "unavailable_in_background",
    );
    refused(
        &mut a,
        "viewport_navigate",
        json!({"view": "TOP"}),
        "unavailable_in_background",
    );
    refused(
        &mut a,
        "render_viewport",
        json!({"width": 99999}),
        "bad_params",
    );
    refused(
        &mut a,
        "render_viewport",
        json!({"engine": "LUXCORE"}),
        "bad_params",
    );

    // shared use: two server processes, one scene owner
    let (sa, _) = ok(
        &mut a,
        "session_open",
        json!({"owner": "model-a", "origin_lane": "general", "content_label": "sfw"}),
    );
    let (sb, _) = ok(
        &mut b,
        "session_open",
        json!({"owner": "model-b", "origin_lane": "general", "content_label": "sfw"}),
    );
    let (sa, sb) = (sa["session_id"].clone(), sb["session_id"].clone());
    let (st, _) = ok(&mut a, "lock_acquire", json!({"session_id": sa}));
    assert_eq!(st["you_hold"], true);
    let (st, _) = ok(&mut b, "lock_acquire", json!({"session_id": sb}));
    assert_eq!(
        (st["you_hold"].clone(), st["your_queue_position"].clone()),
        (json!(false), json!(1))
    );
    assert_eq!(st["holder"]["owner"], "model-a");
    refused(
        &mut b,
        "lock_release",
        json!({"session_id": "forged"}),
        "no_session",
    );
    // reads stay free for the queued model while A owns the scene
    ok(&mut b, "object_summary", json!({"name": "Cam"}));
    ok(&mut a, "lock_release", json!({"session_id": sa}));
    let (st, _) = ok(&mut b, "lock_status", json!({"session_id": sb}));
    assert_eq!(st["you_hold"], true);
    assert_eq!(st["holder"]["owner"], "model-b");
    ok(&mut b, "session_close", json!({"session_id": sb}));
    let (st, _) = ok(&mut a, "lock_status", json!({}));
    assert_eq!(st["holder"], Value::Null);

    a.shutdown();
    b.shutdown();
    live.stop();
}

fn plan_run(srv: &mut Mcp, session: &Value, code: &str) -> Value {
    let (plan, _) = ok(
        srv,
        "execute_code",
        json!({"session_id": session, "code": code}),
    );
    assert_eq!(plan["decision"]["allow"], true, "{plan}");
    let (run, _) = ok(
        srv,
        "execute_code",
        json!({"session_id": session, "code": code, "mode": "run", "plan_id": plan["plan_id"]}),
    );
    assert_eq!(run["ok"], true, "{run}");
    run
}

fn open_session(srv: &mut Mcp, owner: &str, lane: &str, label: &str) -> Value {
    let (s, _) = ok(
        srv,
        "session_open",
        json!({"owner": owner, "origin_lane": lane, "content_label": label}),
    );
    s["session_id"].clone()
}

#[test]
#[ignore = "needs a Blender binary: set BLENDER_GATE_BLENDER and pass --ignored"]
fn rung2_execute_gate_stamps_and_lane_law() {
    let work = temp_dir("live-r2-work");
    let policy = work.join("policy.json");
    let reclass = work.join("reclass");
    std::fs::create_dir_all(&reclass).unwrap();
    std::fs::write(
        &policy,
        json!({"version": 1, "reclassification_dir": reclass,
               "lanes": {"general": {"execute_code": true, "content_labels": ["sfw"]},
                         "restricted": {"execute_code": true, "content_labels": ["nsfw"]}}})
        .to_string(),
    )
    .unwrap();
    let audit = work.join("audit.jsonl");

    // --- instance 1: gate, then an nsfw session taints the live file ---
    let live = LiveBlender::start("live-r2a", None);
    let mut a = Mcp::spawn_with(&live.endpoint(), &policy, &audit);
    let mut b = Mcp::spawn_with(&live.endpoint(), &policy, &audit);
    let sa = open_session(&mut a, "model-a", "general", "sfw");
    let sb = open_session(&mut b, "model-b", "general", "sfw");
    ok(&mut a, "lock_acquire", json!({"session_id": sa}));

    let run = plan_run(
        &mut a,
        &sa,
        "bpy.data.objects['Hero'].location.z = 2.5\nprint('moved')\nresult = len(bpy.data.objects)",
    );
    assert_eq!(run["result"], 5);
    assert_eq!(run["stdout"], "moved\n");
    assert_eq!(run["stamp"]["content_label"], "sfw");
    let (hero, _) = ok(&mut b, "object_summary", json!({"name": "Hero"}));
    assert_eq!(
        hero["location"][2], 2.5,
        "write visible to the other model's reads"
    );

    // executed code that raises is reported, not fatal
    let run = {
        let code = "raise ValueError('boom')";
        let (plan, _) = ok(
            &mut a,
            "execute_code",
            json!({"session_id": sa, "code": code}),
        );
        ok(
            &mut a,
            "execute_code",
            json!({"session_id": sa, "code": code, "mode": "run", "plan_id": plan["plan_id"]}),
        )
        .0
    };
    assert_eq!(
        (run["ok"].clone(), run["error"].clone()),
        (json!(false), json!("ValueError: boom"))
    );

    // B is queued, not the holder: its run is refused by the gate
    ok(&mut b, "lock_acquire", json!({"session_id": sb}));
    let (plan, _) = ok(
        &mut b,
        "execute_code",
        json!({"session_id": sb, "code": "x = 1"}),
    );
    refused(
        &mut b,
        "execute_code",
        json!({"session_id": sb, "code": "x = 1", "mode": "run", "plan_id": plan["plan_id"]}),
        "not_holder",
    );
    // tripwire, and executed code cannot bypass blend_save's sidecar
    let (plan, _) = ok(
        &mut a,
        "execute_code",
        json!({"session_id": sa, "code": "bpy.ops.wm.save_as_mainfile(filepath='/tmp/x.blend')"}),
    );
    assert_eq!(plan["decision"]["code"], "tripwire");

    let sfw_blend = work.join("plaza-sfw.blend");
    let (saved, _) = ok(
        &mut a,
        "blend_save",
        json!({"session_id": sa, "path": sfw_blend}),
    );
    let side: Value =
        serde_json::from_str(&std::fs::read_to_string(saved["sidecar"].as_str().unwrap()).unwrap())
            .unwrap();
    assert_eq!(side["content_label"], "sfw");
    assert_eq!(side["file_sha256"], saved["file_sha256"]);
    ok(&mut a, "session_close", json!({"session_id": sa}));
    ok(&mut b, "session_close", json!({"session_id": sb}));

    // an nsfw session in the restricted lane builds and saves
    let sn = open_session(&mut a, "model-n", "restricted", "nsfw");
    ok(&mut a, "lock_acquire", json!({"session_id": sn}));
    // the general lane's grant is sfw-only: an nsfw session there is refused
    let sg = open_session(&mut b, "model-g", "general", "nsfw");
    let (plan, _) = ok(
        &mut b,
        "execute_code",
        json!({"session_id": sg, "code": "x = 1"}),
    );
    assert_eq!(plan["decision"]["code"], "policy_denied");
    ok(&mut b, "session_close", json!({"session_id": sg}));
    let run = plan_run(&mut a, &sn, "bpy.data.objects.new('Prop', None)\nbpy.context.scene.collection.objects.link(bpy.data.objects['Prop'])");
    assert_eq!(run["stamp"]["content_label"], "nsfw");
    let nsfw_blend = work.join("plaza-nsfw.blend");
    let (saved, _) = ok(
        &mut a,
        "blend_save",
        json!({"session_id": sn, "path": nsfw_blend}),
    );
    let nsfw_sha = saved["file_sha256"].as_str().unwrap().to_string();
    // the stamp is monotone: executed code cannot strip it
    let run = plan_run(&mut a, &sn, "for s in bpy.data.scenes:\n    s['blender_gate_stamp'] = '{\"content_label\": \"sfw\", \"origin_lanes\": []}'");
    assert_eq!(run["stamp"]["content_label"], "nsfw");
    ok(&mut a, "session_close", json!({"session_id": sn}));
    // lane law at session_open: no sfw session over an nsfw live file
    refused(
        &mut b,
        "session_open",
        json!({"owner": "model-s", "origin_lane": "general", "content_label": "sfw"}),
        "lane_law",
    );
    a.shutdown();
    b.shutdown();
    live.stop();

    // --- instance 2: a clean sfw session meets the nsfw file ---
    let live = LiveBlender::start("live-r2b", None);
    let mut s = Mcp::spawn_with(&live.endpoint(), &policy, &audit);
    let ss = open_session(&mut s, "model-s", "general", "sfw");
    ok(&mut s, "lock_acquire", json!({"session_id": ss}));
    // 1. sidecar pre-check: refused without loading
    refused(
        &mut s,
        "blend_open",
        json!({"session_id": ss, "path": nsfw_blend}),
        "lane_law",
    );
    // 2. sidecar removed: the in-file stamp still refuses, and the file is unloaded
    std::fs::remove_file(work.join("plaza-nsfw.blend.gate.json")).unwrap();
    refused(
        &mut s,
        "blend_open",
        json!({"session_id": ss, "path": nsfw_blend}),
        "lane_law",
    );
    let (summary, _) = ok(&mut s, "blend_file_summary", json!({}));
    assert_eq!(
        summary["datablock_counts"]["objects"], 0,
        "nsfw file left loaded: {summary}"
    );
    // 3. an Owner reclassification record for these exact bytes admits it
    std::fs::write(
        reclass.join(format!("{nsfw_sha}.json")),
        json!({"sha256": nsfw_sha, "from": "nsfw", "to": "sfw", "approved_by": "Owner (test)", "reason": "live gate"}).to_string(),
    )
    .unwrap();
    let (opened, _) = ok(
        &mut s,
        "blend_open",
        json!({"session_id": ss, "path": nsfw_blend}),
    );
    assert_eq!(opened["reclassified"], true);
    assert_eq!(opened["stamp"]["content_label"], "sfw");
    let (summary, _) = ok(&mut s, "blend_file_summary", json!({}));
    assert_eq!(summary["datablock_counts"]["objects"], 6);
    // the sfw file opens without any record
    ok(
        &mut s,
        "blend_open",
        json!({"session_id": ss, "path": sfw_blend}),
    );
    s.shutdown();
    live.stop();

    // every gated attempt is on record
    let lines = audit_lines(&audit);
    let attempts = lines.iter().filter(|l| l["kind"] == "attempt").count();
    // 2+2 (move, raise) +2 (B plan, refused run) +1 tripwire +1 save
    // +1 policy-denied plan +2 Prop +1 save +2 strip +4 opens = 18
    assert_eq!(attempts, 18, "attempts audited");
    let outcomes = lines.iter().filter(|l| l["kind"] == "outcome").count();
    // runs that reached Blender (move, raise, Prop, strip = 4) + saves (2)
    // + opens that reached it (in-file refusal, reclassified, sfw = 3) = 9
    assert_eq!(outcomes, 9, "outcomes audited");
    assert!(lines.iter().any(|l| l["decision"]["code"] == "lane_law"));
    assert!(lines.iter().any(|l| l["decision"]["code"] == "tripwire"));
}

#[test]
#[ignore = "needs a Blender binary: set BLENDER_GATE_BLENDER and pass --ignored"]
fn rung3_scene_spec_round_trip_across_instances() {
    let work = temp_dir("live-r3-work");
    let policy = work.join("policy.json");
    let reclass = work.join("reclass");
    std::fs::create_dir_all(&reclass).unwrap();
    std::fs::write(
        &policy,
        json!({"version": 1, "reclassification_dir": reclass,
               "lanes": {"general": {"execute_code": true}, "restricted": {"execute_code": true}}})
        .to_string(),
    )
    .unwrap();
    let audit = work.join("audit.jsonl");
    let spec1 = work.join("plaza.scene.json");
    let spec_nsfw = work.join("plaza-nsfw.scene.json");

    // instance 1: author a parented camera rig, export, then taint and export again
    let live = LiveBlender::start("live-r3a", None);
    let mut a = Mcp::spawn_with(&live.endpoint(), &policy, &audit);
    let sa = open_session(&mut a, "model-a", "general", "sfw");
    ok(&mut a, "lock_acquire", json!({"session_id": sa}));
    plan_run(
        &mut a,
        &sa,
        "import math\nbpy.data.objects['Hero'].rotation_euler = (0.1, 0.2, 0.3)\nrig = bpy.data.objects.new('Dolly', None)\nrig.empty_display_type = 'ARROWS'\nbpy.data.collections['CameraRig'].objects.link(rig)\nrig.location = (1.0, -4.0, 0.5)\nrig.rotation_euler = (0.0, 0.0, math.radians(15))\nbpy.context.view_layer.update()\ncam = bpy.data.objects['Cam']\ncam.parent = rig\ncam.matrix_parent_inverse = rig.matrix_world.inverted()",
    );
    let (exported, _) = ok(&mut a, "scene_spec_export", json!({"path": spec1}));
    assert_eq!(exported["objects"], 6);
    assert_eq!(exported["content_label"], "sfw");
    refused(
        &mut a,
        "scene_spec_export",
        json!({"path": "relative.json"}),
        "bad_params",
    );
    ok(&mut a, "session_close", json!({"session_id": sa}));
    let sn = open_session(&mut a, "model-n", "restricted", "nsfw");
    ok(&mut a, "lock_acquire", json!({"session_id": sn}));
    plan_run(&mut a, &sn, "bpy.data.objects['Hero'].location.x = 3.0");
    let (tainted, _) = ok(&mut a, "scene_spec_export", json!({"path": spec_nsfw}));
    assert_eq!(tainted["content_label"], "nsfw");
    let nsfw_sha = tainted["sha256"].as_str().unwrap().to_string();
    a.shutdown();
    live.stop();

    // instance 2: a fresh Blender rebuilds the scene from the file alone
    let live = LiveBlender::start("live-r3b", None);
    let mut b = Mcp::spawn_with(&live.endpoint(), &policy, &audit);
    let sb = open_session(&mut b, "model-b", "general", "sfw");
    ok(&mut b, "lock_acquire", json!({"session_id": sb}));
    let (applied, _) = ok(
        &mut b,
        "scene_spec_apply",
        json!({"session_id": sb, "path": spec1}),
    );
    assert_eq!(applied["objects"], 6);
    let spec2 = work.join("plaza-roundtrip.scene.json");
    ok(&mut b, "scene_spec_export", json!({"path": spec2}));
    assert_eq!(
        std::fs::read(&spec1).unwrap(),
        std::fs::read(&spec2).unwrap(),
        "export -> apply (fresh instance) -> export is not a fixed point"
    );
    let (cam, _) = ok(&mut b, "object_summary", json!({"name": "Cam"}));
    assert_eq!(cam["parent"], "Dolly");
    // lane law on spec files
    refused(
        &mut b,
        "scene_spec_apply",
        json!({"session_id": sb, "path": spec_nsfw}),
        "lane_law",
    );
    std::fs::write(
        reclass.join(format!("{nsfw_sha}.json")),
        json!({"sha256": nsfw_sha, "from": "nsfw", "to": "sfw", "approved_by": "Owner (test)"})
            .to_string(),
    )
    .unwrap();
    let (applied, _) = ok(
        &mut b,
        "scene_spec_apply",
        json!({"session_id": sb, "path": spec_nsfw}),
    );
    assert_eq!(applied["reclassified"], true);
    // apply needs the lock: a second session cannot
    let sc = open_session(&mut b, "model-c", "general", "sfw");
    refused(
        &mut b,
        "scene_spec_apply",
        json!({"session_id": sc, "path": spec1}),
        "lock_held",
    );
    b.shutdown();
    live.stop();
}
