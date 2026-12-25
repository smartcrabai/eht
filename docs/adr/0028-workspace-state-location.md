# Workspace state location

**Status: Accepted.** Supersedes the state-file locations of ADR-0001,
ADR-0015, ADR-0017 and ADR-0025.

EHT never creates or writes anything under `<workspace>/.eht`. A user must be
able to open EHT in any repository — including ones they do not own — without
polluting it, so all EHT-created state moves to the per-user state root:
`$XDG_STATE_HOME/eht` when `XDG_STATE_HOME` is set and absolute, else
`~/.local/state/eht`. Each workspace gets
`<state_root>/workspaces/<slug>-<hash8>/`, where the slug is the workspace's
final path component with characters outside `[A-Za-z0-9._-]` replaced by `-`
(truncated to 40 characters, `root` for `/`) and hash8 is the first 8 lowercase
hex characters of the SHA-256 of the normalized absolute workspace path, so
same-named directories never collide. Inside it, `sessions.json` is the
session index and `state/<session>/` holds the skill-run files
(`skill.json`, `skill.sha256`, `state.json`, `patches.jsonl`) and the
workflow-run journals (`workflow-<name>.jsonl`) unchanged in format. There is
no deletion of old directories and no migration of them, except that the session
index of eht 0.4.0 is imported (ADR-0033).

Explicit workflow save (`s` in the `/workflows` view) writes to
`~/.config/eht/workflows/<name>.js` (`$XDG_CONFIG_HOME` respected), not the
workspace. Load paths are unchanged: project `.eht/workflows/` is still read —
it remains a manual, project-shared placement users may commit by hand — then
`~/.config/eht/workflows/`, then built-ins. `.eht/config.yaml` and
`.eht/plugins/` likewise remain read-only inputs; EHT reads them when present
and never writes them.
