# Subagents: child sessions, dedicated model, no swarm

**Status: Accepted.**

`eht_subagent` runs a self-contained subtask in a child SDK session in the
same workspace (PR8). The child is a plain session in the user's shared
runtime with no custom tools — nesting is impossible by construction, and EHT
does not use jcode's swarm. The child model is `models.subagent`, falling back
to the parent Session's model. The tool blocks the parent's tool call until
the child's `TurnDone` and returns the accumulated report text as the tool
result; a cancellation or the thirty-minute backstop returns the partial
report as a tool error, which the parent model reads.

A child whose model fails continues on another one
([ADR-0027](0027-model-fallback.md#child-sessions)).

Concurrency is capped at two running children process-wide (a counting
semaphore in `Inner`); a third invocation waits for a slot and abandons the
wait if the parent turn is cancelled. Cancellation wiring: the handler polls
the parent turn's `RunControl`, and on cancellation sends the SDK `cancel`
for the child session — the child never outlives the parent turn
(`tests/formal/subagent.qnt`). Finished or cancelled children are archived so
they do not clutter the user's session list.
