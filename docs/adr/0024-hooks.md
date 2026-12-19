# YAML hooks around EHT-executed custom tools

**Status: Accepted.**

`hooks.pre_tool` / `hooks.post_tool` (string or list, YAML) hook the tools EHT
executes itself — `eht_html`, `eht_question`, `eht_plan`, `eht_spec`,
`eht_state_update`, `eht_subagent` — while jcode's own hooks keep covering
built-in tools inside the runtime (PR11). The contract mirrors jcode's
HOOKS.md verbatim: same `JCODE_HOOK_*` env names (payload capped at 16 KB),
full tool input JSON on stdin, `~/` expansion, shell-style parsing but direct
execution in the session working directory. The gate chain runs synchronously
in declaration order: exit 2 or a JSON `permissionDecision: deny`/`ask` (or
legacy `decision: block`) blocks with the reason as the tool error,
`updatedInput` rewrites chain through, `additionalContext`/`systemMessage`
append to object results as `pre_tool_context`. Every other failure —
timeouts (`pre_tool_timeout_ms`, default 5s), other exit codes, missing
binaries, malformed JSON — fails open, because a broken policy must degrade
to no policy rather than brick every session. Timeout kills the whole process
group so orphaned grandchildren cannot hold the pipes open. `post_tool`
observers are fire-and-forget with `JCODE_HOOK_STATUS` ok/error and never
affect the call. Hook config is read once per turn. `hooks.qnt` pins the core
safety property: a blocked call never executes, and execution means the gate
did not block.
