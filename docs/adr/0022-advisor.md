# Advisor: read-only reference opinion, never blocking

**Status: Accepted.**

With `models.advisor` set, EHT consults a read-only child session on that
model at two points (PR9): before the user approves a plan — the opinion is
inlined into the approval question under "Advisor (reference only)" — and
before a SKILL.state run completes, where the opinion rides the final
`eht_state_update` result and both are emitted as `tool.advisor` transcript
events. The advisor is reference-only: nothing branches on it, and every
failure — session creation, capability gaps on older runtimes, cancellation,
empty output — degrades to no opinion rather than an error. The child runs
with the SDK `read_only` session flag, is archived afterwards, and is bounded
at five minutes; unlike subagents it does not consume a concurrency slot and
cannot be cancelled by the parent because it never outlives the blocking
point that invoked it.
