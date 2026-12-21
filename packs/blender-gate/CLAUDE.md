# CLAUDE.md

Read `AGENTS.md` first — it is the primary instruction file for this
repository. Do not assume another instruction file was auto-loaded.
If anything here conflicts with `AGENTS.md`, surface the conflict
instead of silently weakening the repo rules in `AGENTS.md`.

## Claude Code notes

- This server is the live Blender route; the `custom.blender`
  connector remains the batch/census route (see `AGENTS.md`).
- Writes need the single-writer session lock and `execute_code` runs
  only through the default-deny `decide()` gate with an audit record
  per attempt, as described in `README.md`, `PROTOCOL.md`, and the
  agent card in `.well-known/agent-card.json`. Do not bypass either.
- Respect the clean-room statement in `README.md`.
- No `.claude/skills/` directory or `.agents/memory/` directory is
  shown in this repo's root listing; do not assume either exists.
