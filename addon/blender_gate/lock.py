"""Session table and single-writer lock for one live Blender instance.

Pure Python, no bpy: unit-tested with plain ``python3``.

Model (PLAN §2.1, "Shared use"):

- Any number of sessions may be open. A session names its owner
  (the model/agent driving it) and carries its lane stamp
  (``origin_lane`` + ``content_label``, D-1030) from birth.
- Reads are free: they need no session at all.
- Writes need the write lock. Exactly one session holds it at a
  time (the named scene owner). Contenders queue FIFO; release or
  lease expiry grants the lock to the head of the queue.
- The lock is a lease: it expires ``LEASE_SECONDS`` after the last
  write by the holder (or after the grant, for a queued session
  that has not written yet), so a crashed owner cannot hold the
  scene forever.

All time is passed in (``now``), never read here, so behaviour is
deterministic under test.
"""

from __future__ import annotations

import re
import secrets
from dataclasses import dataclass, field

LEASE_SECONDS = 600.0
SESSIONS_MAX = 64
QUEUE_MAX = 32
OWNER_BYTES_MAX = 64
LANE_PATTERN = re.compile(r"^[a-z][a-z0-9_-]{0,31}$")
CONTENT_LABELS = ("sfw", "nsfw")
OWNER_PATTERN = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._@:/-]{0,63}$")


class LockError(Exception):
    """A typed refusal: ``code`` is stable, ``message`` is for humans."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass
class Session:
    session_id: str
    owner: str
    origin_lane: str
    content_label: str
    opened_at: float

    def public(self) -> dict:
        return {
            "session_id": self.session_id,
            "owner": self.owner,
            "origin_lane": self.origin_lane,
            "content_label": self.content_label,
            "opened_at": self.opened_at,
        }


@dataclass
class SessionTable:
    sessions: dict = field(default_factory=dict)
    holder: str | None = None
    lease_until: float = 0.0
    queue: list = field(default_factory=list)

    # -- sessions -------------------------------------------------------

    def open(self, owner: str, origin_lane: str, content_label: str, now: float) -> Session:
        if not isinstance(owner, str) or not OWNER_PATTERN.match(owner):
            raise LockError(
                "bad_params",
                f"owner must match {OWNER_PATTERN.pattern} (at most {OWNER_BYTES_MAX} bytes)",
            )
        if not isinstance(origin_lane, str) or not LANE_PATTERN.match(origin_lane):
            raise LockError("bad_params", f"origin_lane must match {LANE_PATTERN.pattern}")
        if content_label not in CONTENT_LABELS:
            raise LockError("bad_params", f"content_label must be one of {CONTENT_LABELS}")
        if len(self.sessions) >= SESSIONS_MAX:
            raise LockError("capacity", f"at most {SESSIONS_MAX} open sessions")
        session_id = secrets.token_hex(16)
        assert session_id not in self.sessions
        session = Session(session_id, owner, origin_lane, content_label, now)
        self.sessions[session_id] = session
        return session

    def get(self, session_id: object) -> Session:
        if not isinstance(session_id, str) or session_id not in self.sessions:
            raise LockError("no_session", "unknown or closed session")
        return self.sessions[session_id]

    def close(self, session_id: object, now: float) -> None:
        session = self.get(session_id)
        if session.session_id in self.queue:
            self.queue.remove(session.session_id)
        if self.holder == session.session_id:
            self._grant_next(now)
        del self.sessions[session.session_id]

    # -- the write lock -------------------------------------------------

    def _expire(self, now: float) -> None:
        """Lazily expire a lapsed lease, passing the lock on. Bounded:
        each pass removes one queue entry, the queue is capped."""
        for _ in range(QUEUE_MAX + 1):
            if self.holder is None or now < self.lease_until:
                return
            self._grant_next(now)

    def _grant_next(self, now: float) -> None:
        self.holder = None
        self.lease_until = 0.0
        while self.queue:
            candidate = self.queue.pop(0)
            if candidate in self.sessions:
                self.holder = candidate
                self.lease_until = now + LEASE_SECONDS
                return

    def acquire(self, session_id: object, now: float) -> dict:
        session = self.get(session_id)
        self._expire(now)
        if self.holder is None:
            self.holder = session.session_id
            self.lease_until = now + LEASE_SECONDS
        elif self.holder != session.session_id and session.session_id not in self.queue:
            if len(self.queue) >= QUEUE_MAX:
                raise LockError("capacity", f"write queue is full ({QUEUE_MAX})")
            self.queue.append(session.session_id)
        return self.status(now, session.session_id)

    def release(self, session_id: object, now: float) -> dict:
        session = self.get(session_id)
        self._expire(now)
        if session.session_id in self.queue:
            self.queue.remove(session.session_id)
        elif self.holder == session.session_id:
            self._grant_next(now)
        else:
            raise LockError("not_holder", "this session neither holds nor awaits the lock")
        return self.status(now, session.session_id)

    def require_writer(self, session_id: object, now: float) -> Session:
        """The one check every write-class op passes. Renews the lease."""
        session = self.get(session_id)
        self._expire(now)
        if self.holder != session.session_id:
            holder = self.sessions.get(self.holder) if self.holder else None
            owner = holder.owner if holder else None
            raise LockError(
                "lock_held" if owner else "not_holder",
                f"write lock held by {owner}" if owner else "acquire the write lock first",
            )
        self.lease_until = now + LEASE_SECONDS
        return session

    def status(self, now: float, session_id: str | None = None) -> dict:
        self._expire(now)
        holder = self.sessions.get(self.holder) if self.holder else None
        out = {
            "holder": holder.public() if holder else None,
            "lease_remaining_s": max(0.0, round(self.lease_until - now, 3)) if holder else 0.0,
            "queue": [self.sessions[s].owner for s in self.queue if s in self.sessions],
            "open_sessions": len(self.sessions),
        }
        if session_id is not None:
            out["you_hold"] = self.holder == session_id
            out["your_queue_position"] = (
                self.queue.index(session_id) + 1 if session_id in self.queue else None
            )
        return out
