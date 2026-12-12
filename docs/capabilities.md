# Capability doc — seahawk

- **Server:** seahawk 0.3.1 (`ai.qompass/seahawk`)
- **Implementation:** rmcp
- **Protocol era:** 2026-07-28
- **Transport:** stdio
- **Surface of record:**
  - The installed server at `/opt/seahawk/bin/seahawk` (card invocation: the binary plus `/home/phaedrus/.config/seahawk/seahawk.toml`; gunsmith specs at `/opt/seahawk/specs/` generated from source commit `4c776b6` — see the divergence note in §6)
  - This repo's source (local `main` at `e42b549`, and the apps lineage `pax/seahawk-apps-20261209` at `0548dcb` where named)
- **Probe basis:** LIVE — a stdio probe of the installed server on 2026-12-11 (`server/discover`, `tools/list`, `prompts/list`, `resources/list`, `resources/templates/list`; list/discover calls only — no `tools/call` was issued, because every call requires the agent token)
- **Evidence rule:** every claim below traces to that live probe or to source in this tree — file named where it matters.
- **Scope:** this doc is descriptive and prescriptive only; it changes no code.

---

## Format spec — the fixed section set for every fleet capability doc

- Every fleet MCP server carries one capability doc in its repo's docs, following this exact section set, in this order:
  - **0. Header**
    - Server name, version, registry name, implementation, protocol era, transport
    - The surface of record (installed binary / card / specs) and the date of the probe the doc rests on
    - Example:
    ```markdown
    # Capability doc — seahawk

    - **Server:** seahawk 0.3.1 (`ai.qompass/seahawk`)
    - **Implementation:** rmcp
    - **Protocol era:** 2026-07-28
    - **Transport:** stdio
    - **Surface of record:** the installed server at `/opt/seahawk/bin/seahawk` (probe date 2026-12-11)
    ```
  - **1. Instructions**
    - The server's `instructions` string, drafted to the surveyed pattern (see the fleet instructions survey)
    - First line ≤ 250 chars carrying the key rule (some clients show only the first 250 chars of a deferred server's first line)
    - Call rules paired with skip rules
    - Failure behaviour stated
    - Total ≤ 2,048 chars (the known client truncation ceiling)
    - The doc prints the string verbatim and its two counts
    - Example (excerpt — the string as entered, first and last lines shown):
    ```json
    "instructions": "Seahawk brokers Unreal Engine's editor MCP server: every tools/call must carry the agent token in _meta[\"seahawk/agent_token\"] — the wire guard refuses calls without it, and a refusal is final, not a retry prompt.\n…\nRead every refusal by name — unauthorized, seahawk_target_capability, seahawk_unknown_tool — and stop: prompts/list, resources/list, and resources/templates/list answer -32601 by design (the guard serves discover, ping, tools/list, tools/call only), not as a transient error."
    ```
  - **2. Capability declarations**
    - Field by field, alphabetical (completions, experimental, extensions, logging, prompts, resources, tools)
    - Current declaration (from a live discover/probe or the code)
    - Recommended declaration
    - The behaviour that backs it — or why it stays undeclared
    - No recommended declaration without the behaviour that backs it
    - Example (one field, entered as seahawk enters it):
    ```json
    "tools": {}
    ```
    - Example (the field's doc entry):
    ```markdown
    - **Current:** declared `{}`
    - **Recommended:** keep `{}`
    - **Why:** backed live — `tools/list` serves 4 tools under the card launch's core profile; no `listChanged` (the list is fixed per launch profile and build).
    ```
  - **3. Per-tool annotations**
    - A table over *every* tool from a live `tools/list`
    - The four hints (readOnly, destructive, idempotent, openWorld)
    - Current value (or "unset → spec default") and recommended value
    - Each justified by what the tool does in code
    - The meaning of each hint, with its spec citation
    - Example (one tool's row, and the profile it comes from):
    ```markdown
    | seahawk_status | T | F | T | F | Broker status read; does not connect downstream. |
    ```
    ```json
    "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
    ```
  - **4. Completions candidates**
    - Which prompt arguments / resource-template variables should complete, and from which server-held set
    - If no surface exists where completions apply, the doc says so plainly, with the evidence
    - Example (the exchange a candidate would serve):
    ```json
    → { "method": "completion/complete",
        "params": {
          "ref": { "type": "ref/prompt", "name": "recall" },
          "argument": { "name": "note", "value": "dec" } } }

    ← { "result": { "completion": {
          "values": ["decisions.md", "december-walk.md"],
          "total": 2, "hasMore": false } } }
    ```
    - Example (the no-surface verdict, as seahawk's doc states it):
    ```markdown
    - **Verdict: none.** Live probes return `-32601` for `prompts/list` and `resources/templates/list` (the wire guard serves only discover, ping, tools/list, tools/call) — there is no argument surface a `completion/complete` handler could serve.
    ```
  - **5. Structured-output candidates**
    - Which tools should declare `outputSchema` and return `structuredContent` (schema shape sketched for the top candidates)
    - Which stay text, and why
    - Example (one candidate's declaration):
    ```json
    "outputSchema": { "type": "object", "properties": { "downstream_reachable": { "type": "boolean" }, "execute_enabled_count": { "type": "integer" } } }
    ```
  - **6. Gaps summary**
    - The delta between current and recommended, ordered by value
    - The implementation backlog this doc creates
    - Example (one gap entry):
    ```markdown
    - **1. `instructions` is one 1,435-char line describing a surface the card launch does not serve.**
      - The first-250 window cuts the token rule's context, and the string never names the core profile that actually governs the served list.
      - Fix: set the §1 string in `get_info`. One string, no surface change.
    ```

---

## 1. Instructions

- **Current state: present, but one line and mis-scoped.**
  - A live `server/discover` against the installed server returns an `instructions` string of **1,435 chars on a single line** — the first line *is* the whole string, so the first-250 window shows only the opening of the token rule.
  - The string (apps lineage `src/server.rs`, `get_info`) covers the token rule, the execute/actuate two-key default-deny, GUI registrations, vision grounding, and target adapters — but never states that the card launch serves only the **core profile**, so most of the tools it describes are absent from the served `tools/list` (see §3 and §6 gap 1).
  - In local `main`'s source, `get_info` (`src/server.rs`) sets a shorter variant (no target-adapters paragraph); the live string matches the apps lineage.
- **Counts (recommended string):** 1,404 chars total; first line 213 chars.
- **Cite:** [MCP schema — `instructions` on the discover/initialize result](https://modelcontextprotocol.io/specification/2026-07-28/schema)
- **What you enter:**

```json
"instructions": "Seahawk brokers Unreal Engine's editor MCP server: every tools/call must carry the agent token in _meta[\"seahawk/agent_token\"] — the wire guard refuses calls without it, and a refusal is final, not a retry prompt.\nThe card launch serves the core profile only: seahawk_status, seahawk_surface, seahawk_oplog, and target.list. Brokered editor tools, gui.*, vision, blender, and acquisition tools exist only under a wider launch profile (--profile / SEAHAWK_TOOL_PROFILE); if a tool is not in tools/list, do not call it.\nCall seahawk_status first for broker health, seahawk_surface for the brokered surface and its classes, target.list before driving any target — an operation outside a target's declaration is refused seahawk_target_capability before the target is touched.\nExecute-class and actuate-class tools are default-deny: they additionally require policy enablement and a per-call operator token in _meta[\"seahawk/operator_token\"]. Never invent, reuse, or log either token; op-log entries carry digests only.\nIf the question is not about the broker, the editor surface, a target, or the op log, do not call seahawk at all.\nRead every refusal by name — unauthorized, seahawk_target_capability, seahawk_unknown_tool — and stop: prompts/list, resources/list, and resources/templates/list answer -32601 by design (the guard serves discover, ping, tools/list, tools/call only), not as a transient error."
```

- **Drafting notes** — DRAFT ONLY; no code is changed by this doc:
  - The current string's rules are all retained; the draft adds the two facts a caller needs first and cannot see today: the core-profile scope of the card launch, and the `-32601`-by-design behaviour of the other list methods.
  - The draft drops the vision-grounding procedure detail (it belongs to the wider profiles' launches, whose own `get_info` variant can carry it) in favour of the profile rule that decides whether those tools exist at all.

## 2. Capability declarations

- **Source:** the live `server/discover` result (installed server, 2026-12-11).
- **Current declarations, as returned:**

```json
"capabilities": {
  "tools": {}
}
```

- **Net:**
  - The declared set is honest for the installed build: tools only.
  - The divergence is in source, not in the declaration — the apps lineage's `get_info` additionally enables resources and the MCP Apps UI extension, neither of which the installed build declares or serves (§6 gap 4).

### completions

- **Current:** undeclared
- **Recommended:** stay undeclared
- **Why:**
  - No surface exists for completions to attach to: live `prompts/list` and `resources/templates/list` answer `-32601` (the wire guard, `src/guard.rs`, serves only `server/discover`, `ping`, `tools/list`, and `tools/call`).
  - Declaring it would promise a handler with nothing to complete.
- **Cite:** [MCP — Completion](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/completion)
- **What you enter** (only if a surface existed — seahawk enters nothing):

```json
"completions": {}
```

### experimental

- **Current:** undeclared
- **Recommended:** stay undeclared
- **Why:**
  - The server offers no experimental, non-standard capability on the agent side; its downstream bridge to Epic's legacy-era server is internal and not declared as a client-facing capability.
- **Cite:** [MCP schema — `experimental` capability map](https://modelcontextprotocol.io/specification/2026-07-28/schema)
- **What you enter** (seahawk enters nothing):

```json
"experimental": {}
```

### extensions

- **Current:** undeclared (live discover carries no `extensions`)
- **Recommended:** stay undeclared on the installed build
- **Why:**
  - Nothing backs an extension declaration live: `resources/list` answers `-32601` at the guard, so no Apps board resource is reachable through the installed server's wire surface.
  - The apps lineage (`pax/seahawk-apps-20261209`, `src/server.rs` `get_info` + `src/app.rs`) declares `io.modelcontextprotocol/ui` and implements `list_resources`/`read_resource` for the broker dashboard — that declaration becomes correct only when a build from that lineage is installed *and* the guard admits the resource methods (§6 gap 4).
- **Cite:** [MCP — Extensions overview](https://modelcontextprotocol.io/extensions/overview)
- **What you enter** (seahawk enters nothing today):

```json
"extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": ["text/html;profile=mcp-app"] } }
```

### logging

- **Current:** undeclared
- **Recommended:** stay undeclared
- **Why:**
  - The server emits no `notifications/message`; its audit trail is the op log, served as data through `seahawk_oplog`, not as log notifications.
  - Logging is also deprecated in the 2026-07-28 era.
- **Cite:** [MCP — Logging](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging)
- **What you enter** (seahawk enters nothing):

```json
"logging": {}
```

### prompts

- **Current:** undeclared
- **Recommended:** stay undeclared
- **Why:**
  - The server defines no prompts; live `prompts/list` answers `-32601` at the guard.
  - Its guidance to callers belongs in `instructions` (§1), not in prompt templates it does not have.
- **Cite:** [MCP — Prompts](https://modelcontextprotocol.io/specification/2026-07-28/server/prompts)
- **What you enter** (seahawk enters nothing):

```json
"prompts": { "listChanged": false }
```

### resources

- **Current:** undeclared
- **Recommended:** stay undeclared on the installed build
- **Why:**
  - Live `resources/list` answers `-32601`: the guard (`src/guard.rs`) admits only `server/discover`, `ping`, `tools/list`, and `tools/call`, and drops or refuses everything else — no resource is reachable, so declaring `resources` would be false advertising.
  - The apps lineage implements `list_resources`/`read_resource` (the `ui://seahawk/broker-dashboard` board) behind an `enable_resources()` declaration the installed build does not carry; landing that build plus a guard admission for the resource methods is what would back a declaration (§6 gap 4).
- **Cite:** [MCP — Resources](https://modelcontextprotocol.io/specification/2026-07-28/server/resources)
- **What you enter** (seahawk enters nothing today):

```json
"resources": {}
```

### tools

- **Current:** declared `{}`
- **Recommended:** keep `{}`
- **Why:**
  - Backed live: `tools/list` serves 4 tools under the card launch (the core profile of `src/profile.rs`: the three native broker tools, plus `target.list` on the installed lineage).
  - No `listChanged` — the served list is fixed per launch profile and build; a profile change is a relaunch, not a list change.
- **Cite:** [MCP — Tools](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)
- **What you enter:**

```json
"tools": {}
```

## 3. Per-tool annotations

- **Source:** live `tools/list` against the installed server — **4 tools**, and every one carries all four hints explicitly.
- **In source:** the three native tools share one read profile in `native_tools()` (`src/server.rs`); `target.list` carries the same profile on the installed lineage.
- **Defaults:** "spec default" never applies on the live surface, because nothing is unset.
- **Cite:** [MCP — Tools (annotations)](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)
- **What you enter — the read profile (all four live tools):**

```json
"annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }
```

- **What each hint means** (spec wording, [MCP schema — `ToolAnnotations`](https://modelcontextprotocol.io/specification/2026-07-28/schema)):
  - **`readOnlyHint`** — if true, the tool does not modify its environment.
    - Default when omitted: **false**.
    - Cite: [MCP schema — `ToolAnnotations`](https://modelcontextprotocol.io/specification/2026-07-28/schema)
  - **`destructiveHint`** — if true, the tool may perform destructive updates to its environment; if false, the tool performs only additive updates.
    - Meaningful only when `readOnlyHint` is false.
    - Default when omitted: **true**.
    - Cite: [MCP schema — `ToolAnnotations`](https://modelcontextprotocol.io/specification/2026-07-28/schema)
  - **`idempotentHint`** — if true, calling the tool repeatedly with the same arguments will have no additional effect on its environment.
    - Meaningful only when `readOnlyHint` is false.
    - Default when omitted: **false**.
    - Cite: [MCP schema — `ToolAnnotations`](https://modelcontextprotocol.io/specification/2026-07-28/schema)
  - **`openWorldHint`** — if true, the tool may interact with an "open world" of external entities; if false, the tool's domain of interaction is closed.
    - The schema's own example: the world of a web search tool is open, whereas that of a memory tool is not.
    - Default when omitted: **true**.
    - Cite: [MCP schema — `ToolAnnotations`](https://modelcontextprotocol.io/specification/2026-07-28/schema)
  - **Standing caveat (the schema's own note):** all annotation properties are *hints* — they are not guaranteed to faithfully describe tool behaviour, and clients should never make tool-use decisions based on annotations received from untrusted servers.
    - Cite: [MCP — Tools](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)

### The live surface (core profile)

- **Verdict:** the current profile is correct for all four; no change recommended.
- **Why:** each is a read over broker-held state with no side effects on the editor, the targets, or the op log — so readOnly T, destructive F, idempotent T, openWorld F is exact.

| Tool | readOnly | destructive | idempotent | openWorld | Justification (from the live descriptions) |
|---|---|---|---|---|---|
| seahawk_status | T | F | T | F | Broker status: downstream reachability, surface counts, execute policy, op-log health. Explicitly does not connect downstream. |
| seahawk_surface | T | F | T | F | Brokered surface with classes, withheld unclassified tools, skipped toolsets. Nuance: `refresh: true` drops the cached downstream session and rebuilds the snapshot — a broker-cache touch, not an environment modification; readOnly T stands, but the refresh semantics belong in the description (they are). |
| seahawk_oplog | T | F | T | F | Recent op-log entries: tool, class, args digest, outcome, latency. Digests only — raw argument values are never logged. |
| target.list | T | F | T | F | Target adapter declarations with depth, capabilities, last-known attach state. Listing never probes (a null attach state means never probed). |

- **openWorld F is correct for all four:** seahawk's domain is closed — its own broker state, its configured downstream on loopback, and its declared targets; the downstream URL is refused at config parse if it is not loopback (`src/config.rs`).

### Beyond the live list — the wider surface, from source

- The live list is profile-scoped, not the whole server. Under wider launch profiles (`src/profile.rs` packs: acquire, blender, broker, feedback, gui, vision), source defines further tools, all with explicit annotations:
  - `seahawk_acquire` (acquisition verb) — F / T / F / F: a gated write surface whose `delete_verified` action deletes, so destructive T is exact.
  - `gui.observe` / `gui.ground` (vision reads) — T / F / T / F; `gui.act_verified` — F / T / F / F (actuate-class, default-deny).
  - `code.feedback` — T / F / T / F (read-class by contract; the dispatch table in `src/tooling.rs` is the enforcement).
  - Brokered downstream tools derive annotations by class in `brokered_tool()` (`src/server.rs`): Read → T/F/T/F; Write, Actuate, and Execute → F/T/F/F, with execute/actuate descriptions prefixed by the default-deny two-key notice.
- **No annotation gap is recorded against the wider surface either** — the class derivation is uniform and the two destructive profiles are honestly T.

## 4. Completions candidates

- **Verdict: none — plainly, with the evidence.**
- **Why:**
  - Completions attach to prompt arguments and resource-template variables.
  - Live probes of the installed server return `-32601` for both `prompts/list` and `resources/templates/list` — the wire guard (`src/guard.rs`) serves only `server/discover`, `ping`, `tools/list`, and `tools/call`.
  - There are no prompts and no resource templates, so there is no argument surface a `completion/complete` handler could serve, and the `completions` capability stays undeclared (§2).
- **The near-miss worth recording:**
  - `target.list`'s declarations and `seahawk_surface`'s class table are server-held sets that callers pick from — but they are reached through tool calls and tool arguments, and completions do not apply to tool arguments, only to prompt arguments and resource-template variables.
  - Until seahawk grows prompts or resource templates: nothing to build.
- **Cite:** [MCP — Completion](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/completion)
- **What you enter** (the exchange shape, for when a surface exists — seahawk serves none today):

```json
→ { "method": "completion/complete",
    "params": {
      "ref": { "type": "ref/prompt", "name": "recall" },
      "argument": { "name": "note", "value": "dec" } } }

← { "result": { "completion": {
      "values": ["decisions.md", "december-walk.md"],
      "total": 2, "hasMore": false } } }
```

## 5. Structured-output candidates

- **The pattern matches the fleet's usual inversion, on source evidence:**
  - No live tool declares an `outputSchema` (verified in the live `tools/list`).
  - In source, the call paths already attach `structuredContent`: the native dispatch sets `result.structured_content = Some(payload)` (`src/server.rs`), brokered results preserve the downstream's structured content, and even refusals carry a structured `{ "error": { "code", "message" } }` payload alongside the `isError` text.
  - No `tools/call` was issued during this doc's probe (every call requires the agent token), so the emission claim is source-derived, stated as such; the declaration gap is live-verified.
- **Recommendation:** declare `outputSchema` for the four live tools — the payloads already exist; the declaration is what lets clients validate and consume them as data.
- **Cite:** [MCP — Tools (`outputSchema` / `structuredContent`)](https://modelcontextprotocol.io/specification/2026-07-28/server/tools)

- **Candidate 1 — seahawk_status** (the health read every caller makes first)
  - Field set to be pinned from the handler's return value at implementation time.
  - **What you enter:**

```json
"outputSchema": { "type": "object", "properties": { "downstream_reachable": { "type": "boolean" }, "execute_enabled_count": { "type": "integer" }, "oplog_healthy": { "type": "boolean" } } }
```

- **Candidate 2 — target.list** (the declaration table other tools' refusals cite)
  - **What you enter:**

```json
"outputSchema": { "type": "object", "properties": { "targets": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" }, "depth": { "enum": ["scripted-deep", "generic-floor"] }, "capabilities": { "type": "array", "items": { "type": "string" } }, "attach_state": { "type": ["string", "null"] } } } } } }
```

- **Candidate 3 — seahawk_oplog** (bounded recent entries; `limit` defaults 50, max 500 per the live input schema)
  - **What you enter:**

```json
"outputSchema": { "type": "object", "properties": { "entries": { "type": "array", "items": { "type": "object", "properties": { "tool": { "type": "string" }, "class": { "type": "string" }, "args_digest": { "type": "string" }, "outcome": { "type": "string" }, "latency_ms": { "type": "number" } } } } } }
```

- **Candidate 4 — seahawk_surface** (the class table for the brokered surface)
  - Follow the same pattern once the snapshot shape is pinned: tools with classes, withheld unclassified tools, skipped toolsets.
- **What stays text: nothing on the success path needs to — and error results already have both shapes.**
  - Refusals arrive as `isError` text naming the refusal (`unauthorized`, `seahawk_target_capability`, `seahawk_unknown_tool`) *and* a structured error payload in source.
  - The name in the text is the human/agent contract; the structured payload is the machine contract. Neither needs a declared `outputSchema` on the error path.

## 6. Gaps summary — the backlog this doc creates, ordered by value

- **1. `instructions` is one 1,435-char line describing a surface the card launch does not serve.**
  - The first-250 window cuts the token rule mid-context, and the string walks through GUI, vision, and execute rules for tools the core profile never lists — a client cannot tell which rules apply to the 4 tools it can actually see.
  - Fix: set the §1 string in `get_info` (1,404 chars, first line 213; DRAFT ONLY in this doc). One string, no surface change.
- **2. `prompts/list`, `resources/list`, and `resources/templates/list` answer `-32601` instead of empty lists.**
  - The guard's allowlist (`src/guard.rs`: discover, ping, tools/list, tools/call only) makes standard client capability probing read as a hard method failure rather than an honest empty surface.
  - Fix: either admit the three list methods at the guard and answer empty lists from the handler, or keep the refusal and rely on §1's drafted sentence to pre-empt the probe — the doc's draft already carries the sentence; the code choice is an Owner/implementation act.
- **3. `outputSchema` declared on 0 of 4 live tools while the call paths already attach `structuredContent`.**
  - The payload discipline exists in source; the declaration doesn't.
  - Fix: pin each live tool's return shape and declare it, `seahawk_status` and `target.list` first (§5). Pure declaration work against an existing behaviour.
- **4. DIVERGENCE — the installed build is reproducible from neither local `main` nor the specs' stamped commit.**
  - `/opt/seahawk/specs/server.json` stamps `sourceCommit 4c776b6`, whose tree has neither `target.list` nor the long instructions the installed binary serves.
  - The served surface (target adapters + the target paragraph in `instructions`) matches the apps lineage `pax/seahawk-apps-20261209` (`0548dcb`, also `origin/main`); local `main` (`e42b549`) is an ancestor of that lineage but its own surface differs — native status/surface/oplog/**acquire**, shorter instructions, no `src/app.rs`.
  - The same lineage declares resources + the UI extension and implements the broker-dashboard resource, which the installed build neither declares nor serves (live discover: tools only; `resources/list` → `-32601`).
  - Fix (Owner act): land the apps lineage, rebuild, regenerate the `/opt` specs from the installed commit, and re-probe — a rebuild from local `main` today silently drops `target.list` and the target-adapter instructions.
- **Everything else probed needs no work:**
  - The capability declarations (tools only, honest for the installed build)
  - All four live tools' annotations, and the class-derived annotations on the wider surface
  - The absence of completions and prompts
