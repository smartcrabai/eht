# Dynamic workflows on QuickJS

**Status: Accepted.**

`eht_workflow` runs model-written JavaScript orchestrating concurrent
`agent()` subagent calls (PR12), contract-shaped after Claude Code's
workflows.md. The script starts with `export const meta` and runs inside
rquickjs on a dedicated thread. `agent(prompt, {schema, label, model,
stallMs})` dispatches its worker thread eagerly at call time and returns a
promise, so `Promise.all` branches truly run concurrently on a single JS
thread no matter the poll order; failure or cancellation resolves to `null`,
never a rejection. `pipeline`/`parallel` are a shim over `Promise.all` with
the 4096 batch cap; `phase`/`log` emit transcript events; `args` is a global.
Determinism is enforced: `Date.now`, `Math.random`, and bare `new Date()`
throw, and any `import` fails validation before start. Schema validation
compiles before the first attempt and retries at most 5 times, as do stalls.
Caps: concurrency 16 by default (`EHT_WORKFLOW_CONCURRENCY`, clamped 1..256),
1000 agent calls per run; crossing 25 agents emits the large-workflow
warning. Approval is a question with Yes / Yes, don't ask again (remembered
per workflow name for the process lifetime) / View script (published to the
browser page) / No. Resume: `.eht/state/<session>/workflow-<name>.jsonl`
records each agent that answered, by position and by the prompts up to and
including its own; a rerun replays matching results and re-executes everything
after the first mismatch. Stopped and failed agents are not recorded, so they
run again, and replays count neither as dispatched nor towards the call cap.
Named workflows
load from `.eht/workflows/`, then `~/.config/eht/workflows/`, then built-ins —
`deep-research` is embedded. The `ultracode` magic word in a user prompt adds
the orchestration preamble. Agents ride the subagent machinery (same model
fallback), so child sessions cannot nest workflows.

The `/workflows` view mirrors Claude Code's: the run list stops a run with
`x` without opening it; drilling goes run → phase → agents → detail with
Enter/→ and Esc/←; `j`/`k` scroll the detail, Enter expands it; `f` cycles
the status filter; `p` pauses a running run (no new agents start, also not
those waiting for a slot; in-flight agents finish), resumes a paused one, and re-runs a stopped or failed one
through the resume ledger; `x` stops the selected agent or the whole run;
`r` restarts the selected agent without consuming its retry budget; `s`
saves the script as a loadable workflow file in `.eht/workflows/`. A
one-line progress summary sits in the footer while a run is active, the
task-panel counterpart. Agents dispatched outside any `phase()` group under
"(no phase)".

Implemented since: the agent detail lists per-tool-call state
(`ToolExec`/`ToolDone` captured through a child observer, capped at 32);
usage-limit errors pause the run and probe twice before failing; plugins
distribute scripts through `.eht/plugins/<plugin>/workflows/` (project or
user config root, Claude Code's plugin layout); a prompt-cache stagger
holds same-generation followers (same model and schema) until the
leader's first output.

Remaining deviations: the usage-limit reset time is unknowable through
the SDK, so the pause is two fixed one-minute probes instead of
reset-aware waiting (tests shrink the probe through
`WorkflowLimits::usage_probe`); the stagger hold cap is five seconds
because Claude Code's own cap is undocumented; plugin distribution reads
the directory layout only, without a plugin manifest or marketplace.
`tests/formal/workflow.qnt` models the caps, the controls, and the ledger, and
CI replays its traces against `src/workflow.rs` (`npm run mbt` in
`tests/formal`).

## Superseded

ADR-0028 moves the resume journals out of the workspace: they live in
`state/<session>/` under `$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/`
(default `~/.local/state/eht/...`), not `.eht/state/<session>/`; and the `s`
key saves to `~/.config/eht/workflows/`, not `.eht/workflows/` (which remains
a manual project-shared placement that is still loaded).
