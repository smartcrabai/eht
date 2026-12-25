# Waking the model with `eht_monitor`

**Status: Accepted.**

The model often waits for something outside its turn: a log line, a build, a CI
status. Without help it polls with `sleep`, which holds the turn and costs
tokens, or stops and asks the user to come back. jcode's `schedule` tool stays
blocked (ADR-0031): the daemon runs its tasks without a budget and past the UI.

## Decision

- A model tool `eht_monitor {command, description, timeout_minutes}` runs
  `sh -c <command>` in the workspace. Lines it prints, on stdout or stderr,
  reach the model as later messages.
- Every start and every extension (the same command again while it runs) asks
  the user, in the dock and like a permission: Allow or Deny, no "always", no
  typed answer and no browser page. The prompt shows the command, the deadline,
  the caps and that output is sent to the model. `hooks.pre_tool` applies, and
  folder trust (ADR-0029) is checked before asking and again before starting.
- Refused without asking: while planning (Plan Mode, or `PlanGoal` outside a
  skill run), where nothing may be written, and in a `/loop` turn. A monitor's
  turns would run when the loop's turn is over, outside its token budget and
  without its tool restrictions, and may outlive the loop. Counting them would
  tie the loop's accounting to every later notification, so EHT refuses instead.
- At most 3 monitors at once. The deadline is 60 minutes from the approval
  unless asked otherwise, at most 24 hours from the latest approval. It is
  wall-clock time: a computer that slept past it stops the monitor on waking.
- Lines are collected for 1 second into one notification of at most 20 lines of
  500 characters, then `(N lines omitted)`. Terminal sequences, control
  characters and characters that hide or reorder text are stripped. Each line is
  prefixed, and the message says it is data and not instructions.
- At most 20 notifications in any hour and 200 in all. At the hourly cap, and
  while the Session is not idle, lines wait and collapse into the next
  notification. The 200th stops the monitor.
- More than 200 lines a minute for two minutes running, or 5000 in one minute,
  stops it. Output without line ends counts as one line per 4 KiB.
- A notification is an input of its own in the existing queue: never combined
  with typed input or steered into a turn, and sent only when the Session is
  idle, with no question or permission open and not in `PlanGoal` mode. Its turn
  is a normal turn. It is never put back into the composer.
- When the command ends, EHT kills what it left behind and delivers the
  remaining lines with its exit status.
- `/monitor` lists, `/monitor stop <id>|all` stops. `/new`, `/open` and quitting
  stop every monitor. An interrupt (Esc) stops none.
- A monitor does not follow the user to another folder. `/open` stops them when
  the line is entered, before the folder trust check and the import of an earlier
  version's sessions (ADR-0033), so also when the folder is then refused.

## Processes

Each command leads a session and process group of its own, with no controlling
terminal, and stopping kills the group. EHT also kills the groups on `SIGHUP`,
`SIGINT`, `SIGQUIT`, `SIGTERM` and `SIGABRT`, and when a panic unwinds out of
`main`.

`SIGKILL` cannot be caught. After `kill -9` of eht, the commands keep running:
one dies at its next write to the closed pipe, one that stays silent (a `sleep`,
`tail -F` of a quiet file) stays until you kill it. Its deadline no longer
applies. A process that moves to a session of its own (`setsid`) leaves the
group and is not killed by any stop.

## Not kept

Nothing about a monitor is written to disk, and no output goes to EHT's log or
telemetry. `--continue`, `--resume` and a restart start without monitors. The
notifications already sent are part of the conversation jcode keeps.

`tests/formal/monitor.qnt` models the monitor and is replayed against the
implementation.

## Consequences

- The output of a command reaches a model that has tools. Marking it as data
  lowers the risk of prompt injection but does not remove it; jcode's permission
  requests apply to what the model then does, as in any turn.
- Each notification is a turn and costs tokens: up to 200 per monitor.
- A command that buffers its output (`grep` without `--line-buffered`) delivers
  late or never.
