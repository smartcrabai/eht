# Turns that jcode starts while eht is idle

**Status: Accepted.**

The jcode daemon can start a turn on its own: a `bash` command run with
`run_in_background` and `wake` (or `stall_wake_seconds`) wakes the model when it
ends. eht read a Session's events only while a turn of its own ran, and closed
the connection after it.

With jcode 1.11.7 this was the result: the daemon starts such a turn only when a
client is still attached to the Session. So nothing ran and nothing hung. The
completion notice waited in the daemon and was folded into the next prompt. A
client that does stay attached gets every event of the woken turn, and its tool
results are accepted.

## Decision

- An attached client also owns the Session's tools: a second eht on the same
  Session is refused while the first stays attached. So eht stays attached only
  while jcode may still wake the Session, and otherwise closes the connection
  with the turn, as before.
- While something is pending after a turn that ends well, eht keeps that
  connection and reads it on a thread. Every 2 seconds the thread looks whether
  anything is still pending, and closes the connection when nothing is. It
  listens only to the Session on screen, after a turn of its own in this
  process.
- A woken turn runs through the same code as a prompt's turn: hooks, permission
  requests and questions, interrupt, the queue for what you type, status. A
  `woken by jcode` line marks it.
- The API bridge has no event for the start of a turn. eht takes the first
  event that only a turn produces: a tool call, a permission request, text,
  reasoning, a connection phase, or a notice injected with no input of ours.
- eht stops listening, so that the daemon starts no turn, whenever the tools it
  configured there could be looser than what applies now: Plan Mode or the mode
  changes; a `/loop` turn ran in the Session, now or earlier (a command it
  left behind must not wake a turn outside the loop's budget and without its
  restrictions); the turn failed or was cancelled; another Session is opened;
  eht quits. The notice then waits for your next prompt, as before.
- When a woken turn starts, eht reads the configuration again, folder trust
  included. If that fails, or the Session must now plan and was not configured
  for it, eht cancels the turn.
- A prompt sent while a woken turn runs does not race it: eht reads that turn
  to its end first (what is typed joins it, as in any turn), and only then
  configures tools and sends. jcode refuses to configure tools during a turn,
  and a message sent then would block the connection that has to return the
  turn's tool results.
- A dropped connection is reported once. The next prompt attaches again.
- While it is attached, eht holds a lock on a file under its state directory. A
  second eht that jcode refuses finds it and says that another eht window is
  waiting for a background task, instead of showing jcode's refusal.

## What is pending

The SDK has no call that lists background tasks, and no event says that one is
pending. The closest reliable signal is what jcode itself acts on: one
`<id>.status.json` per task in `jcode-bg-tasks` under the temporary directory.
This is not an API, so it was read in jcode 1.11.7. A task of the Session is
pending when

- it is running, its daemon is alive (or it is detached), and it has `wake`, or
  `stall_wake_seconds`, or it is a `bash` or `selfdev-build` task with `notify`.
  jcode reviews such a command after 5 minutes, then less often, whether or not
  `wake` was asked, and `notify` is on unless the model turns it off;
- or it ended with `wake` less than 10 seconds ago, so that the turn may still
  be on its way.

A file that cannot be read counts as nothing pending, as does a daemon that has
another `TMPDIR` than eht. The mistake is then the old behaviour: the notice
waits for the next prompt.

Two other things can make jcode start a turn and leave no such file: messages
and worker reports of a `swarm`, and a background `await_members`. eht does not
stay attached for them. jcode then queues them for the next prompt.

`schedule` stays blocked (ADR-0031). `tests/formal/woken.qnt` models when eht
listens and is replayed against the implementation.

## Consequences

- A woken turn costs tokens without a prompt of yours, as it does in jcode's own
  clients.
- A long-running command, such as a development server started in the
  background, keeps eht attached for as long as it runs, because jcode may wake
  the model for it.
- A woken turn of a Session you left (`/new`, `/open`, `/resume`) that already
  runs is read to its end; no further one is started there.
- If jcode wakes a Session in the moment between eht configuring the tools and
  sending a prompt, an eht tool call of that woken turn can stay unanswered
  until jcode's tool timeout.
