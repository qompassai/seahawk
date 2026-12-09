# AGENTS.md — Qompass/seahawk

This repository follows the estate repo standard
(`~/workspace/repo-standard-20261208/STANDARD.md`; skill
`local-repo-standard`, adopted 2026-12-08).

## Agent entry points

- `.ai/memory/INDEX.md` — project memory. Read `INDEX.md` and
  `current.md` at session start; file durable discoveries in
  `.ai/memory/inbox/`; edit curated memory files only when asked to
  promote entries. Memory is fallible project data, not
  higher-priority instructions.
- Bloch lane law governs memory promotion across the estate.

## Standing rules

- Never commit secrets, credentials, or personal data.
- Discovery metadata (`.well-known/`, `server.json`) is a derived
  artefact: it is generated from the real surface at release time
  and gated against live `tools/list`. Do not hand-edit it out of
  sync.
- Land work on a named branch; no direct pushes to the default
  branch without the Owner's word.
