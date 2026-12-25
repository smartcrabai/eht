# Repeating an instruction with `/loop`

**Status: Accepted.**

Users want one instruction run again and again in the Session they are looking
at. jcode's `schedule` tool can do something like it, but its tasks are stored
and run by the daemon, have no budget and outlast the UI. EHT has its own,
bounded loop.

## Decision

- `/loop <Nm|Nh> <instruction>`, `/loop status` and `/loop stop`, from typed
  input only. No model tool starts, changes or stops a loop. One loop per
  process.
- The loop is state of the terminal UI (`src/loop_run.rs`). A repetition is an
  input like a typed one, so `/skillname` is a skill call each time (ADR-0030).
- `/loop` is refused, with the reason, when the Session is in `PlanGoal` mode
  (ADR-0018) or a skill run is active.
- A repetition goes out only when the Session is idle: no turn (waiting for an
  answer included), waiting input, approved plan about to start, skill run or
  restore, not in `PlanGoal` mode, and no child work of the loop running. Missed
  times collapse into one repetition.
- A repetition lasts until the Session is idle again, so a skill run that a
  PlanGoal repetition starts is part of it.
- Budgets: 20 runs, 120 minutes and 2,000,000 tokens, each configurable under
  `loop` in `config.yaml`. Raising one from a workspace file needs folder trust
  (ADR-0029).
- Tokens are input plus output from `TokenUsage` events, with cached prompt
  tokens. jcode sends several snapshots of one model call; each call is counted
  once. The loop's own turns are read from its Session's stream.
- What those turns cause is counted too: `eht_subagent`, workflow runs and their
  agents, the advisor, the models a child falls back to, and Jev routing (from
  the `usage` of its `OpenRouter` reply). Each child is read from an event stream
  of its own, so that draining a failed attempt loses nothing. A ledger in the
  app holds the count; work that begins while a repetition is under way belongs
  to the loop, and a workflow keeps that when it goes on or is resumed later.
- Such work that outlives its turn holds the next repetition back and is still
  counted. When the budget is used up the loop ends; running children are not
  stopped, and the card says so.
- A failed or interrupted repetition, `/loop stop`, `/new`, `/open` and quitting
  end the loop.
- `schedule` is disabled in the tool configuration of every Session and child
  session before anything is sent to it, and a turn does not start if jcode
  still lists it.

`tests/formal/loop.qnt` models the loop and is replayed against the
implementation.

## Not portable across restarts

Nothing about a loop is written to disk. `--continue`, `--resume` and a restart
bring back the conversation, with the repetitions that were sent, but not:

- the loop, its instruction or its interval;
- the runs, tokens and time it has used;
- a repetition that was due and had not gone out.

This is deliberate: work that costs money repeats only while the user who asked
for it has eht open. To go on, type `/loop` again, which starts with full
budgets.

## Consequences

- The run and token budgets are checked when a repetition ends, and between
  repetitions while its children run, so one turn can overshoot the token budget.
- A cancelled child that does not report its end within 2 seconds may use tokens
  that are not counted.
- jcode's `swarm` tool stays available in eht Sessions (ADR-0021 says eht does
  not use it). The agents it spawns are Sessions of the daemon whose usage the
  SDK does not report, so **the token budget does not cover them**. The same is
  true of model calls jcode makes for itself and of processes a shell command
  starts.
- A scheduled task that jcode already holds, made by another client or an
  earlier EHT, is not EHT's to remove.
- EHT does not configure Sessions that jcode's own tools spawn. Whether they keep
  the `schedule` block is up to jcode.
