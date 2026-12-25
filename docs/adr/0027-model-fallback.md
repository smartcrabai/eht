# Model fallback for turns

**Status: Accepted.**

With `models.fallback`, a turn that fails for a reason another model can fix
(rate limit, overload, transport, missing model, refused request) continues on
the next listed model. Without it nothing changes. Which failures count, the
30 minute cooldown and the order of switch, retry and give up come from
[`jcode-fallback`](https://github.com/smartcrabai/jcode-fallback), which Cruise
uses too.

- A login failure never switches: which account is billed must not change
  silently.
- Once the request has shown text or run a tool, EHT asks before it continues,
  so that no tool runs twice by itself.
- A prompt the runtime accepted is not sent again; the model is asked to go on.
- Every attempt gets the turn's Plan Mode, and the turn keeps the model list it
  started with.
- jcode itself holds a provider for some minutes after a rate limit and fails
  its other models without sending (not in 0.88.0). EHT does not lift that
  hold: it reports the skipped models in one line and lets them rest only when
  they were really sent to. It goes by the returned failure, not by version.
- A list entry may carry `:<effort>`. Each attempt uses its own model's effort,
  unless the user chose one with `/effort`; a model that refuses the effort is
  skipped like one jcode refuses. Entries are compared by id alone.
