# Changelog — seahawk

## Unreleased

- Timed input sequences on the GUI surface (0.8.0): each
  registered application gains a third tool,
  `gui.<app>.sequence` (actuate class, same two-key rule as
  actuate). The caller submits a whole input timeline once —
  key down/up events at millisecond offsets, holds, chords —
  plus digest checkpoints at chosen offsets; the broker
  validates it in full before any input (bounds: 8192
  expanded events, 600000 ms span, 128 checkpoints; offsets
  non-decreasing; a press/release state machine refuses a
  double-down or an unmatched up), then executes it
  server-side on a monotonic deadline schedule — every event
  group anchored to the run's start instant, never to the
  previous group's completion, so capture and issue time
  cannot drift the cadence. Checkpoints screenshot the
  window at their offset (after that offset's events) and
  register in the freshness ledger in order, so a repeated
  checkpoint frame is visible as a repeat. The result is a
  completion report: events issued, measured scheduling
  error (max late/early, mean absolute), per-checkpoint
  digests with freshness evidence, and any keys released at
  the end (trailing downs are released by the executor's
  guard and named, never left down). A spec that is a single
  modifier word names that modifier key itself, so a dash
  (shift held across a tap) is expressible — the chord
  grammar cannot express it. The gap this closes: a
  playthrough driving a real-time game one broker command at
  a time cannot hit few-tick input windows or boss press
  budgets (Yusha parity run 2: 368 commands, capped in scene
  2 of ~26, no build defect — the channel was the limit).
  Existing observe/actuate surfaces are unchanged.

- Pool/swallow cure on the GUI actuate surface (0.7.0): a
  keyboard actuation is now bracketed by delivery verification.
  After requesting input focus for the target window, the
  backend polls the server's actual focus until it is the
  target (or a descendant) — bounded at 300 ms — because XTest
  key events are delivered to whatever window holds the focus
  at that instant; and immediately after the last key is sent
  it re-reads the focus, so a thief that steals the window
  mid-send is caught by the closing bracket. If focus cannot
  be confirmed, or was lost during the send, the actuation
  fails with the new `seahawk_focus_unconfirmed` code instead
  of reporting ok for keys that landed in another window (or
  nowhere): the press-swallow shape found in the Yusha run-2
  reconciliation (hatch
  `~/workspace/seahawk-pool-swallow-cure-20261225/RECORD.md`).
  A failed post-action screenshot is likewise a failed
  actuation now (it was swallowed into an ok result with a
  `post_screenshot_failed` flag). Actuate results additionally
  carry the bracket frames' freshness reports
  (`pre_freshness` / `post_freshness`), and captures served
  through `gui.act_verified` — its content-screened captures
  and its inner actuation's brackets — register in the
  freshness ledger like every other served capture (they
  bypassed registration before, so the ledger understated the
  session). The reconciliation also established what did NOT
  need curing: run 2's recurring frame digests were the game's
  own deterministic states (an idle/lunge pair at a blocked
  pocket, a canonical post-respawn frame), captured faithfully
  by two independent paths; no broker frame pool exists on any
  observe surface.

- Stale-frame cure on the GUI observe surface (0.6.0): every
  served capture now carries freshness evidence — a broker
  capture sequence, a wall timestamp, and repeat linkage
  (`repeat_of_previous`, `first_seen_seq`, `same_digest_served`)
  from a per-app freshness ledger (`freshness` module) that also
  registers actuation pre/post frames. Observes gain an opt-in
  freshness demand: `require_fresh` (differ from the last frame
  the broker served for the app) or `must_differ_from` (differ
  from a named digest), with a bounded `fresh_deadline_ms`
  (0..=10000, default 2000). A demanded observe polls captures
  until the digest changes; if the screen never changes inside
  the window it fails loudly with `seahawk_stale_frame` instead
  of serving the frozen frame as if current. Investigation
  (counter-client reproduction, 500 observes, zero digest
  regressions) showed the broker never re-served a captured
  frame — the hazard was a target app that stops presenting
  (paused under an overlay) leaving a frozen screen
  indistinguishable from a live one; the evidence and the loud
  failure close that gap. Plain observes are unchanged apart
  from the added evidence fields.


- Multi-key chords on the GUI actuate surface (0.5.0): the `key`
  action's `keys` argument also accepts an array of 1..=4 entries
  — spec strings, or {"keys": spec, "hold_ms": ms, "delay_ms": ms}
  objects with per-entry holds (0..=5000) and start delays
  (0..=1000). The whole chord is resolved to keycodes and planned
  as a pure press/release timeline before anything is pressed,
  then executed on one connection with presses at the same
  instant flushed together, so independent keys can be down on
  the same sampled frame (Baragon's SP charge — Down+W — and its
  other two-key verbs were unreachable through the single-key
  surface). Duplicate keys across entries — including shifted
  aliases — are refused at plan time; nothing is ever clamped.
  Press and release still live inside the one call, with a
  release-all guard on every exit path, so a chord cannot strand
  a key. The scalar form is unchanged: one entry, same semantics,
  same result payload. Guard semantics unchanged: same decide()
  class (actuate), same bracketing screenshots, same op-log
  discipline.

- Bounded key-hold on the GUI actuate surface (0.4.0): the `key`
  action of `gui.<app>.actuate` gains an optional `hold_ms`
  argument (0..=5000, default 0 = the historical tap). Press and
  release are issued by the same call — after a flushed press the
  release is unconditional — so a hold can never outlive the call
  that started it, and the broker holds no cross-call key state.
  This cures brokered play of poll-based applications (per-frame
  key-state sampling never observes a zero-duration tap): the
  Seahawk playthrough pilot's Boragon match ran with an
  effectively input-less player (15 point-blank attack taps, zero
  damage; a polled F5 never fired). Over-cap, negative,
  fractional, and string holds are refused as argument failures,
  never clamped. Guard semantics unchanged: same decide() class
  (actuate), same bracketing screenshots, same op-log discipline.

- Blender pack fold (2026-12-21, Owner ruling): blender-gate folded in
  as the stdio downstream `packs/blender-gate/` (subtree import,
  history preserved), brokered as `stdio.blender.*` — 11 read /
  6 write / 3 execute class overrides in `seahawk.example.toml`.
  The gate keeps its own guard (decide(), lane stamps, lock, audit).
- Modern-era stdio settle (2026-12-21): a modern-only downstream
  refuses the classic `initialize` handshake with a signature
  refusal (requested == supported == the offered 2026-07-28);
  `stddown` now settles that shape with an era-`_meta`
  `tools/list` probe and carries the `_meta` on every later
  frame of the session (`era::era_meta`,
  `era::is_modern_shape_refusal`). Classic-era negotiation is
  unchanged. The stdio fixture gained a faithful `modern` mode
  (both copies) with a regression test — the fleet's real modern
  servers (rmcp) never accepted `initialize`, so the fold's
  first probe run failed 40 of 41 checks against the old client.

- Fleet shape cure (2026-12-11): the agent card invocation now names the
  installed member `/opt/seahawk/bin/seahawk` (was `~/.local/bin/seahawk`),
  in both the invocation block and `supportedInterfaces`. No code change.

## 1.3.1 - 2026-11-26

- Patch: no functional changes. The 1.3.0 crates.io publish carried its README as metadata text "README.md" instead of the README contents, so the MCP Registry ownership check could not find the `mcp-name: ai.qompass/seahawk` marker that the packaged README already contained; 1.3.1 is published with the full README as the crates.io readme so the Registry record can validate.

## 1.3.0 — 2026-11-25 (rig construction)

- **blender.rig_apply (op 26, write-class)**: rig construction
  as data. A seahawk.rigbuild/v1 artifact — bones (name,
  parent, head, tail, roll, deform), pose-bone constraints
  (IK and eight further types), and vertex-group weight
  assignments — validated broker-side (bounds, exclusion set,
  content hash) and provider-side (scene-hash binding before
  mutation; creates bones, never overwrites). Blender surface
  is now twenty-six ops: nine read / nine write / eight
  execute, none actuate. Provider 1.2.0.

## 1.0.0 — landed 2026-11-03 (D-657)

The 1.0.0 line below is now seahawk's line of record on
`main`, landed together with the acquisition lane
(D-246/D-248, D-480) and its in-process fetch transport
(D-503, chain rule D-504). Safety charter unchanged:
`decide()` strength, the two-host acquisition allowlist
(`doujins.com`, `new.lewd.ninja`), supervised-only mode, and
the S5 refusals (GUI transport, unattended mode) carry over
exactly. Lab-only: no crates.io publish, no registry
publication — repo + primo deploy only.

### Renamed

- **Transport `primo_fetch` → `seahawk_fetch`** (D-657):
  the wire string, the `Transport::SeahawkFetch` variant,
  tool descriptions, and tests carry the new name. New
  fetch results, fetch-history entries, and manifest
  `fetch_provenance` record `seahawk_fetch`; historical
  records written before the rename keep `primo_fetch`
  as written evidence and are not rewritten.

## 1.0.0 — 2026-10-29

The fleet-to-1.0 close-out. Safety charter unchanged and
binding throughout: token auth, execute- and actuate-class
default-deny via `decide()`, append-only op log, lab-only.

### Added

- **`code.feedback`** (read class; D-230 wiring): structured
  LSP/lint/format feedback for brokered engine code work,
  through a new stdio tooling client of the estate's tooling
  servers — theodolite for headless diagnostics (GDScript via
  periscope, whose language server is editor-hosted),
  periscope for diver's own format/lint pipelines, with the
  periscope catalog snapshot as provenance. Bounded episodes
  (3 calls per workspace + file set per window; the next is
  refused `seahawk_code_feedback_unresolved` with the last
  counts), staleness re-check (`seahawk_feedback_stale`), and
  typed unavailability (`seahawk_tooling_unavailable`) instead
  of assumed-clean results. The client's dispatch table holds
  no write/apply call (rule R6, unit-asserted). New policy
  data: `[[tooling]]` + `[feedback]` (opt-in; the shipped
  example carries it commented out).
- **Visual Benchmark v1** (`BENCH-VISUAL.md`): the D-221
  protocol frozen as Seahawk's standing visual gate.

### Changed (S5 curative round — fixes, not bar moves)

- **C1 bbox grounding.** Grounders return the element's bbox;
  the act point is its derived centre. Fixes the S5 frozen
  benchmark's trailing-edge aim bias (points landed on the
  right element but 3–19 px past its text extent). Point-only
  answers still parse, labelled `point_only`. Agent answers
  accept an optional bbox with the same derivation.
- **C2 strategy-changing correction loop.** `gui.act_verified`
  retries re-ground with the prior attempt's outcome in the
  description, then escalate (crop-zoom grounding on the local
  route; local grounder on the agent route where configured).
  An identical re-ground stops early as a strategy failure.
- **C3 effect-anchored verify checks.** `expect.changed_around
  {x, y}` and `expect.full_frame` anchor the `changed` diff
  where the effect actually appears (S5 finding G-1); a
  point-less action's `changed` check now diffs the full frame
  by default instead of a window-centre region.
- **C4 blank-frame screen + window identity.** Frames inside
  `gui.act_verified` pass the >99%-one-colour screen; a
  post-action frame that stays suspect-blank through a bounded
  content poll refuses as `seahawk_gui_suspect_blank`.
  Observe/act results carry the resolved window identity;
  callers may pin `window_id` (a dead or different pin refuses
  `seahawk_gui_window_mismatch`, never a silent re-match).

### Notes

- Native surface: 15 tools, 20,554 canonical chars, **4,539
  cl100k tokens** — within the D-247 native cap of 6,000
  (see `EFLO.md`). The brokered Unreal surface (830 tools)
  stays outside the native budget under curation, unchanged.
- R-4 (whether `execute_tool_script` reaches
  `AssetTools.write_file` through the tool API) is dispositioned
  in `SURFACE.md` §7 with its evidence.
- Publication is held: crates.io publish is a dry-run only in
  this release's gate; the MCP registry entry
  (`ai.qompass/seahawk`) is prepared and validated but NOT
  published — coordinator ruling J-4 holds it for the Owner
  (lab-only charter vs blanket authorization).

## 0.3.0 — 2026-10-28 (S5, landed with 1.0.0)

Vision grounding: `gui.observe` / `gui.ground` /
`gui.act_verified`, a pluggable grounder (local Ollama vision
model or the agent ticket protocol), frames referenced by
SHA-256, bounded correction. Frozen benchmark verdict at the
time: G1/G2/A1/T1 FAIL on measurement definitions with the
decomposition recorded in GATE-REPORT-S5; the curative round
above is its answer, re-run frozen in the 1.0 gate report.

## 0.2.0 — 2026-10-28 (S4)

Computer-use broker: actuate class (`read < write < actuate <
execute`), built-in X11 GUI provider, policy-only registration,
four estate media-GUI registrations (Blender, Unity,
ComfyUI, Aseprite), bracket-digest op-log evidence.

## 0.1.0 — 2026-10-27 (S0–S3)

The Unreal broker: S0 census of Epic's UE 5.8 MCP surface
(52 toolsets, 830 tools, classified read/write/execute),
modern-era agent surface with token auth and class curation,
execute-class default-deny with the two-key rule, append-only
op log, live lab smokes against the real editor.
