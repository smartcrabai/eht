# Jev model routing through the existing OpenRouter key

**Status: Accepted.**

With `routing.candidates` configured and `OPENROUTER_API_KEY` present,
`start_skill_run` makes exactly one classification call before the first
prompt (PR10): the task and candidates go to the Jev decision model
(`routing.jev`, default `typesafe/jev-1.13`) through OpenRouter structured
output, the answer must be a candidate verbatim, and the session model is
switched before the run starts. The decision lands in the transcript as a
`routing` event with Jev's one-line reason.

Cost and failure policy, per the owner's constraint: every classification is
one paid OpenRouter call (fractions of a cent — no zero-cost path exists, and
whether a jcode subscription route covers Jev is unverified), so routing is
inert unless the user configures candidates and provides the key, and EHT
never invokes it in tests. Any failure — no key, transport error, malformed
or out-of-candidates reply — keeps the session default; routing never blocks
a run. `EHT_OPENROUTER_URL` redirects the endpoint for tests and proxies.
The blocking curl call (bounded at 30s) happens once per run inside
`start_skill_run`, before the first prompt; runs started without routing pay
nothing. `routing.qnt` pins the contract: decisions are always candidates,
never re-taken mid-run, and failure keeps the default.
