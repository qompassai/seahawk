"""Unit tests for the bpy-free add-on modules (lock, protocol). Run:
    python3 -I addon/tests/test_lock_protocol.py

The package's __init__ imports bpy, so the package is registered
here as a bare namespace whose submodules load without it.
"""

import json
import os
import sys
import types
import unittest

_PKG_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "blender_gate")
_pkg = types.ModuleType("blender_gate")
_pkg.__path__ = [os.path.normpath(_PKG_DIR)]
sys.modules["blender_gate"] = _pkg

from blender_gate.lock import LEASE_SECONDS, QUEUE_MAX, LockError, SessionTable
from blender_gate.protocol import Context, Op, handle_line, lock_ops

TOKEN = "t" * 64


class Clock:
    def __init__(self) -> None:
        self.now = 1000.0

    def __call__(self) -> float:
        return self.now


def ops_with_write():
    ops = lock_ops()
    ops["touch"] = Op("write", lambda params, ctx: {"touched": True})
    ops["peek"] = Op("read", lambda params, ctx: {"peeked": True})
    return ops


def req(op, session=None, params=None, token=TOKEN, rid=1):
    return json.dumps({"id": rid, "token": token, "op": op, "session": session, "params": params or {}}).encode()


class LockTests(unittest.TestCase):
    def setUp(self) -> None:
        self.t = SessionTable()
        self.a = self.t.open("agent-a", "general", "sfw", 0.0).session_id
        self.b = self.t.open("agent-b", "general", "sfw", 0.0).session_id

    # validation
    def test_first_acquire_holds(self):
        s = self.t.acquire(self.a, 0.0)
        self.assertTrue(s["you_hold"])
        self.assertEqual(s["holder"]["owner"], "agent-a")

    def test_release_grants_head_of_queue(self):
        self.t.acquire(self.a, 0.0)
        s = self.t.acquire(self.b, 1.0)
        self.assertFalse(s["you_hold"])
        self.assertEqual(s["your_queue_position"], 1)
        self.t.release(self.a, 2.0)
        self.assertEqual(self.t.require_writer(self.b, 3.0).owner, "agent-b")

    def test_write_renews_lease(self):
        self.t.acquire(self.a, 0.0)
        self.t.require_writer(self.a, LEASE_SECONDS - 1)
        self.t.require_writer(self.a, 2 * LEASE_SECONDS - 2)

    def test_close_holder_passes_lock(self):
        self.t.acquire(self.a, 0.0)
        self.t.acquire(self.b, 0.0)
        self.t.close(self.a, 1.0)
        self.assertEqual(self.t.status(1.0)["holder"]["owner"], "agent-b")

    # adversarial
    def test_non_holder_write_names_owner(self):
        self.t.acquire(self.a, 0.0)
        with self.assertRaises(LockError) as cm:
            self.t.require_writer(self.b, 1.0)
        self.assertEqual(cm.exception.code, "lock_held")
        self.assertIn("agent-a", cm.exception.message)

    def test_write_without_any_holder(self):
        with self.assertRaises(LockError) as cm:
            self.t.require_writer(self.a, 0.0)
        self.assertEqual(cm.exception.code, "not_holder")

    def test_lease_expiry_frees_and_passes(self):
        self.t.acquire(self.a, 0.0)
        self.t.acquire(self.b, 0.0)
        with self.assertRaises(LockError):
            self.t.require_writer(self.a, LEASE_SECONDS + 1)  # a lapsed; b granted
        self.assertEqual(self.t.require_writer(self.b, LEASE_SECONDS + 1).owner, "agent-b")

    def test_queued_session_closed_is_skipped(self):
        c = self.t.open("agent-c", "general", "sfw", 0.0).session_id
        self.t.acquire(self.a, 0.0)
        self.t.acquire(self.b, 0.0)
        self.t.acquire(c, 0.0)
        self.t.close(self.b, 1.0)
        self.t.release(self.a, 2.0)
        self.assertEqual(self.t.status(2.0)["holder"]["owner"], "agent-c")

    def test_release_by_stranger_refused(self):
        self.t.acquire(self.a, 0.0)
        with self.assertRaises(LockError) as cm:
            self.t.release(self.b, 1.0)
        self.assertEqual(cm.exception.code, "not_holder")

    def test_unknown_and_closed_sessions_refused(self):
        for bad in (None, 7, "nope"):
            with self.assertRaises(LockError) as cm:
                self.t.acquire(bad, 0.0)
            self.assertEqual(cm.exception.code, "no_session")
        self.t.close(self.a, 0.0)
        with self.assertRaises(LockError):
            self.t.acquire(self.a, 0.0)

    def test_open_validates_stamp(self):
        for owner, lane, label in (("", "general", "sfw"), ("a b", "general", "sfw"),
                                   ("x" * 65, "general", "sfw"), ("a", "General", "sfw"),
                                   ("a", "general", "SFW"), ("a", "general", "maybe")):
            with self.assertRaises(LockError):
                self.t.open(owner, lane, label, 0.0)

    def test_queue_is_bounded(self):
        self.t.acquire(self.a, 0.0)
        ids = [self.t.open(f"q{i}", "general", "sfw", 0.0).session_id for i in range(QUEUE_MAX + 1)]
        for sid in ids[:QUEUE_MAX]:
            self.t.acquire(sid, 0.0)
        with self.assertRaises(LockError) as cm:
            self.t.acquire(ids[QUEUE_MAX], 0.0)
        self.assertEqual(cm.exception.code, "capacity")


class ProtocolTests(unittest.TestCase):
    def setUp(self) -> None:
        self.clock = Clock()
        self.ctx = Context(table=SessionTable(), clock=self.clock)
        self.ops = ops_with_write()

    def call(self, *a, **k):
        return handle_line(req(*a, **k), TOKEN, self.ops, self.ctx)

    def test_reads_are_free(self):
        self.assertEqual(self.call("peek")["result"], {"peeked": True})

    def test_write_requires_lock_then_succeeds(self):
        sid = self.call("session_open", params={"owner": "a", "origin_lane": "general", "content_label": "sfw"})["result"]["session_id"]
        self.assertEqual(self.call("touch", session=sid)["error"]["code"], "not_holder")
        self.call("lock_acquire", session=sid)
        self.assertTrue(self.call("touch", session=sid)["ok"])

    def test_wrong_or_missing_token(self):
        self.assertEqual(self.call("peek", token="x" * 64)["error"]["code"], "unauthorized")
        line = json.dumps({"id": 1, "op": "peek"}).encode()
        self.assertEqual(handle_line(line, TOKEN, self.ops, self.ctx)["error"]["code"], "unauthorized")

    def test_framing_errors(self):
        for line, code in ((b"not json", "bad_frame"), (b"[1]", "bad_frame"),
                           (b'{"id":"1","token":"x"}', "bad_frame"), (b'{"id":true}', "bad_frame"),
                           (b"\xff\xfe", "bad_frame")):
            self.assertEqual(handle_line(line, TOKEN, self.ops, self.ctx)["error"]["code"], code, line)

    def test_unknown_op_and_bad_params(self):
        self.assertEqual(self.call("rm_rf")["error"]["code"], "unknown_op")
        line = json.dumps({"id": 1, "token": TOKEN, "op": "peek", "params": [1]}).encode()
        self.assertEqual(handle_line(line, TOKEN, self.ops, self.ctx)["error"]["code"], "bad_params")

    def test_handler_crash_is_contained(self):
        self.ops["boom"] = Op("read", lambda p, c: 1 / 0)
        r = self.call("boom")
        self.assertEqual(r["error"]["code"], "internal")
        self.assertIn("ZeroDivisionError", r["error"]["message"])


if __name__ == "__main__":
    unittest.main()
