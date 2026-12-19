# Finish gate: done requires green commands

**Status: Accepted.**

A SKILL.state run for coding work may not complete while its project's checks
fail (PR7). `modes.finish` in `config.yaml` lists shell commands — typically
the test run — executed with `sh -c` in the Session workspace, each bounded at
ten minutes. When the model reports `done` through `eht_state_update`, the
gate runs first: a red command rejects the report with the bounded output
excerpt as the tool error, burns one retry of the shared budget, and leaves
the run active; exhausting the budget blocks the run instead of completing it.
The merge patch itself is already applied either way — gate feedback never
rolls back state. With `finish` unset or empty there is no gate.

The coding-spec instructions tell the model what done means: a review pass
that deletes dead code and prefers the smallest correct form, plus the test
run. The cleanup itself is the model's work; the gate only verifies.
`tests/formal/finish_gate.qnt` models completion requiring a green gate, the
bounded retries, and blocking at budget exhaustion.
