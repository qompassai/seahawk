#!/usr/bin/env bash
# Rung-3 reference-client verification (PLAN §2.1: "Reference clients for
# verification are rose/diver and phlow"). Starts a headless Blender with the
# add-on, drives blender-gate through phlow's rmcp client (mcp_probe) and
# Diver's native Lua client, then shuts Blender down. Records go to OUT_DIR.
#
#   scripts/verify_clients.sh <blender> <blender-gate bin> <mcp_probe bin> <diver repo> <out dir>
#
# Blender runs under the Tiger Style canonical argv (-b -Y, never -y).
set -euo pipefail

BLENDER=$1 GATE=$2 PROBE=$3 DIVER=$4 OUT=$5
for p in "$BLENDER" "$GATE" "$PROBE" "$DIVER" "$OUT"; do
    [[ $p == /* ]] || { echo "absolute paths only: $p" >&2; exit 2; }
done
REPO=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p -m 700 "$OUT/runtime" "$OUT/diver-data"
export BLENDER_GATE_RUNTIME_DIR=$OUT/runtime
EP=$OUT/runtime/endpoint.json
rm -f "$EP"

timeout --kill-after=10s 300s "$BLENDER" -b -Y --factory-startup --offline-mode -noaudio -t 2 \
    --python-exit-code 1 --log-file "$OUT/blender.log" \
    -P "$REPO/scripts/headless_serve.py" -- --addon-dir "$REPO/addon" --port 0 --deadline 240 --fixture \
    >"$OUT/blender.out" 2>&1 &
BPID=$!
for _ in $(seq 1 600); do [[ -f $EP ]] && break; sleep 0.1; done
[[ -f $EP ]] || { echo "listener never came up" >&2; exit 1; }

fail=0
# phlow's client returns the first text block of a result (inline image
# blocks are not surfaced) and turns isError into a non-zero exit with the
# tool's text, so a refusal is checked by its typed text, not by exit code.
probe() {  # probe <label> <ok|refused> <expect-substring> <tool> <json-args>
    local label=$1 want=$2 expect=$3; shift 3
    local log=$OUT/phlow-$label.txt rc=0
    timeout 120 "$PROBE" -- "$GATE" serve --endpoint "$EP" --policy "$OUT/no-policy.json" \
        --audit "$OUT/audit.jsonl" --call "$@" >"$log" 2>&1 || rc=$?
    if { [[ $want == ok && $rc == 0 ]] || [[ $want == refused && $rc == 1 ]]; } \
        && grep -q 'negotiated_version: 2026-07-28' "$log" && grep -qF -- "$expect" "$log"; then
        echo "PASS phlow $label"
    else
        echo "FAIL phlow $label (see $log)"; fail=1
    fi
}
probe status ok '"background":true' bridge_status '{}'
probe object ok '"faces":6' object_summary '{"name":"Hero"}'
probe render ok '"mime_type":"image/png"' render_thumbnail '{"size":64,"engine":"CYCLES","samples":2}'
probe refused refused 'reported an error: not_found:' object_summary '{"name":"Nobody"}'
# Sessions live in the add-on, so they span probe processes: open one, then
# show the execute_code gate deciding default-deny for it through phlow.
probe session ok '"session_id"' session_open '{"owner":"phlow","origin_lane":"general","content_label":"sfw"}'
SID=$(grep -o '"session_id":"[0-9a-f]*"' "$OUT/phlow-session.txt" | head -1 | cut -d'"' -f4)
probe gate ok '"policy_denied"' execute_code "{\"session_id\":\"$SID\",\"code\":\"x = 1\"}"

if timeout 180 nvim --clean --headless -l "$REPO/scripts/verify_diver.lua" \
    "$DIVER" "$GATE" "$EP" "$OUT/diver-data" "$OUT/diver.json" >"$OUT/diver.txt" 2>&1; then
    echo "PASS diver (see $OUT/diver.txt)"
else
    echo "FAIL diver (see $OUT/diver.txt)"; fail=1
fi
cat "$OUT/diver.txt"

python3 -I - "$EP" <<'PY'
import json, socket, sys
e = json.load(open(sys.argv[1]))
s = socket.create_connection((e["host"], e["port"]), timeout=30)
s.sendall((json.dumps({"id": 1, "token": e["token"], "op": "shutdown", "session": None, "params": {}}) + "\n").encode())
print("shutdown", s.recv(4096).decode().strip())
PY
wait "$BPID" && grep -q 'OK headless_serve' "$OUT/blender.out" && echo "PASS blender clean exit" || { echo "FAIL blender exit"; fail=1; }
exit $fail
