import json
import os
import sys

ERA = os.environ.get("FIXTURE_ERA", "2026-07-28")

TOOLS = [
    {
        "name": "echo",
        "description": "Echoes the text argument back.",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "note",
        "description": "Records a note (write-class in the test config).",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "crash",
        "description": "Dies without answering (supervision fixture).",
        "inputSchema": {"type": "object"},
    },
]


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main():
    if os.environ.get("FIXTURE_MODE") == "die":
        sys.exit(3)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            frame = json.loads(line)
        except ValueError:
            continue
        method = frame.get("method")
        fid = frame.get("id")
        if method == "initialize":
            offered = (frame.get("params") or {}).get("protocolVersion")
            if offered != ERA:
                if fid is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {
                            "code": -32002,
                            "message": f"unsupported protocol version {offered}",
                        },
                    })
                continue
            if fid is not None:
                send({
                    "jsonrpc": "2.0",
                    "id": fid,
                    "result": {
                        "protocolVersion": ERA,
                        "capabilities": {},
                        "serverInfo": {"name": "stdio-fixture", "version": "1.0.0"},
                    },
                })
        elif method == "tools/list":
            if fid is not None:
                send({"jsonrpc": "2.0", "id": fid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            params = frame.get("params") or {}
            name = params.get("name")
            args = params.get("arguments") or {}
            if name == "crash":
                os._exit(4)
            if fid is not None:
                if name == "echo":
                    text = args.get("text", "")
                elif name == "note":
                    text = "noted:" + args.get("text", "")
                else:
                    send({
                        "jsonrpc": "2.0",
                        "id": fid,
                        "error": {"code": -32601, "message": f"unknown tool {name}"},
                    })
                    continue
                send({
                    "jsonrpc": "2.0",
                    "id": fid,
                    "result": {
                        "content": [{"type": "text", "text": text}],
                        "isError": False,
                    },
                })
        elif method == "ping":
            if fid is not None:
                send({"jsonrpc": "2.0", "id": fid, "result": {}})
        # Notifications (no id) are ignored.


if __name__ == "__main__":
    main()
