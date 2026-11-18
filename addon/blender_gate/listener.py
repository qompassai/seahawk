"""Loopback TCP listener, polled on Blender's main thread.

bpy is not thread-safe, so the socket is never served from a thread:
``poll()`` does bounded non-blocking work and returns. In the GUI a
``bpy.app.timers`` callback calls it; in headless (``-b``) mode, where
timers never fire, ``serve_blocking()`` loops on it until shutdown or
deadline.

Authentication: a fresh 256-bit token per listener start, written
with the port into ``endpoint.json`` (dir 0700, file 0600) under the
runtime dir. The socket binds loopback only. The token proves the
caller can read this user's runtime dir — the OS user boundary is the
trust boundary; it is NOT a defence against code running as the same
user (see SECURITY in README.md).
"""

from __future__ import annotations

import json
import os
import secrets
import select
import socket
import time

from .protocol import MAX_LINE_BYTES, Context, error, handle_line

DEFAULT_PORT = 9876
CLIENTS_MAX = 16
CLIENT_DEADLINE_S = 10.0
READ_CHUNK = 65536
REQUESTS_PER_POLL_MAX = 8
LOOPBACK = ("127.0.0.1",)


def runtime_dir() -> str:
    override = os.environ.get("BLENDER_GATE_RUNTIME_DIR")
    if override:
        base = override
    else:
        xdg = os.environ.get("XDG_RUNTIME_DIR")
        assert xdg, "XDG_RUNTIME_DIR is unset; set BLENDER_GATE_RUNTIME_DIR"
        base = os.path.join(xdg, "blender-gate")
    assert os.path.isabs(base), "runtime dir must be absolute"
    os.makedirs(base, mode=0o700, exist_ok=True)
    os.chmod(base, 0o700)
    return base


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


class Listener:
    def __init__(self, ops: dict, ctx: Context, port: int = DEFAULT_PORT, host: str = "127.0.0.1") -> None:
        assert host in LOOPBACK, "blender-gate binds loopback only"
        assert 0 <= port <= 65535
        self.ops = ops
        self.ctx = ctx
        self.host = host
        self.port = port
        self.token = secrets.token_hex(32)
        self.sock: socket.socket | None = None
        self.clients: dict = {}  # socket -> [bytearray, deadline]
        self.dir = runtime_dir()
        self.endpoint_path = os.path.join(self.dir, "endpoint.json")
        self.shutdown_requested = False

    # -- lifecycle --------------------------------------------------------

    def start(self, extra: dict | None = None) -> dict:
        assert self.sock is None, "listener already started"
        if os.path.exists(self.endpoint_path):
            try:
                with open(self.endpoint_path, encoding="utf-8") as fh:
                    other = json.load(fh)
                other_pid = int(other.get("pid", 0))
            except (OSError, ValueError):
                other_pid = 0
            if other_pid and other_pid != os.getpid() and _pid_alive(other_pid):
                raise RuntimeError(
                    f"another blender-gate listener is live (pid {other_pid}); one live instance per runtime dir"
                )
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((self.host, self.port))
        sock.listen(CLIENTS_MAX)
        sock.setblocking(False)
        self.sock = sock
        self.port = sock.getsockname()[1]
        endpoint = {"host": self.host, "port": self.port, "token": self.token, "pid": os.getpid()}
        endpoint.update(extra or {})
        tmp = self.endpoint_path + f".{os.getpid()}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(endpoint, fh)
        os.replace(tmp, self.endpoint_path)
        return {"host": self.host, "port": self.port, "endpoint": self.endpoint_path}

    def stop(self) -> None:
        for client in list(self.clients):
            client.close()
        self.clients.clear()
        if self.sock is not None:
            self.sock.close()
            self.sock = None
        try:
            with open(self.endpoint_path, encoding="utf-8") as fh:
                mine = json.load(fh).get("token") == self.token
        except (OSError, ValueError):
            mine = False
        if mine:
            os.remove(self.endpoint_path)

    # -- serving ----------------------------------------------------------

    def poll(self, wait_s: float = 0.0) -> int:
        """One bounded pass: accept, read, answer complete requests.
        Returns the number of requests answered."""
        assert self.sock is not None, "listener not started"
        readable, _, _ = select.select([self.sock, *self.clients], [], [], wait_s)
        answered = 0
        now = time.monotonic()
        for sock in readable:
            if sock is self.sock:
                self._accept(now)
                continue
            buf, _deadline = self.clients[sock]
            try:
                chunk = sock.recv(READ_CHUNK)
            except (BlockingIOError, InterruptedError):
                continue
            except OSError:
                self._drop(sock)
                continue
            if not chunk:
                self._drop(sock)
                continue
            buf.extend(chunk)
            if b"\n" in buf:
                line = bytes(buf[: buf.index(b"\n")])
                self._answer(sock, handle_line(line, self.token, self.ops, self.ctx))
                answered += 1
            elif len(buf) > MAX_LINE_BYTES:
                self._answer(sock, error(None, "bad_frame", f"frame exceeds {MAX_LINE_BYTES} bytes"))
            if answered >= REQUESTS_PER_POLL_MAX:
                break
        for sock, (_buf, deadline) in list(self.clients.items()):
            if now > deadline:
                self._drop(sock)
        return answered

    def _accept(self, now: float) -> None:
        try:
            client, _addr = self.sock.accept()
        except (BlockingIOError, InterruptedError):
            return
        if len(self.clients) >= CLIENTS_MAX:
            client.close()
            return
        client.setblocking(False)
        self.clients[client] = [bytearray(), now + CLIENT_DEADLINE_S]

    def _answer(self, sock: socket.socket, response: dict) -> None:
        payload = (json.dumps(response, separators=(",", ":")) + "\n").encode("utf-8")
        try:
            sock.setblocking(True)
            sock.settimeout(CLIENT_DEADLINE_S)
            sock.sendall(payload)
        except OSError:
            pass
        self._drop(sock)

    def _drop(self, sock: socket.socket) -> None:
        self.clients.pop(sock, None)
        try:
            sock.close()
        except OSError:
            pass

    def serve_blocking(self, deadline_s: float) -> None:
        """Headless mode: serve until a shutdown op or the deadline."""
        assert deadline_s > 0
        end = time.monotonic() + deadline_s
        while not self.shutdown_requested and time.monotonic() < end:
            self.poll(wait_s=0.2)
