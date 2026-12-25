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
- It goes out only when the Session is idle: no turn (waiting for an answer
  included), waiting input, approved plan about to start, skill run or restore.
  Missed times collapse into one repetition.
- A repetition lasts until the Session is idle again, so a skill run that a
  PlanGoal repetition starts is part of it.
- Budgets: 20 runs, 120 minutes and 2,000,000 tokens, each configurable under
  `loop` in `config.yaml`. Raising one from a workspace file needs folder trust
  (ADR-0029).
- Tokens are input plus output from the `TokenUsage` events of the loop's own
  turns in its Session, with cached prompt tokens. jcode sends several
  snapshots of one model call; each call is counted once. Child sessions
  (`eht_subagent`, workflow agents, the advisor) report to the tool that runs
  them, not to the Session, and are **not** counted.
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

- The budgets are checked when a repetition ends, except the time, so one turn
  can overshoot the token budget. A child session's cost is bounded only by the
  run and time limits.
- A scheduled task that jcode already holds, made by another client or an
  earlier EHT, is not EHT's to remove.
- EHT does not configure Sessions that jcode's own tools spawn, such as a
  swarm. Whether they keep the block is up to jcode.
