# SKILL.state runtime

**Status: Accepted.**

Long-running work runs on the SKILL.state protocol (arXiv:2608.26263): the
model only ever sees the invariant spec `P`, the structured state `Σ`, and
the latest observation `O`. One step is one jcode turn, ending in
`eht_state_update {state_patch, status}`. The patch is an RFC 7396 Merge
Patch validated against the schema in `P`; an invalid patch never changes
`Σ` and consumes one of five retries before the run blocks. On `continue`
the SDK history is cleared (`client.clear`) and only the fresh triple is
resent — reasoning is never carried. `done`/`blocked` end the run; a hard
ceiling of 10,000 steps stops runaway loops. Files live in
`<workspace>/.eht/state/<session>/`: `skill.json` pinned by `skill.sha256`,
`state.json` written atomically, and the `patches.jsonl` audit log that is
never sent to the model. `EhtApp::start_skill_run` activates the built-in
coding domain spec; `resume_skill_run` re-verifies the hash and continues
after an app restart. User prompts are rejected while a run owns the
Session. The pump drives steps inside one UI turn: the one-message-per-turn
guard lifts only after a real `TurnDone` (`RunControl::send_step`). The
state machine is modeled in `tests/formal/skill_state.qnt`.

## Superseded

ADR-0028 moves the run files out of the workspace: they live in
`state/<session>/` under `$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/`
(default `~/.local/state/eht/...`), not `<workspace>/.eht/state/<session>/`.
