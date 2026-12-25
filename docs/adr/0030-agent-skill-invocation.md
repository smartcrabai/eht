# Calling Agent Skills as `/name`

**Status: Accepted.**

jcode finds Agent Skills and tells the model their names, and the model loads a
body with `skill_manage`. `/name` is a feature of jcode's own terminal UI: sent
through the SDK it is plain text. EHT lets the user call a skill.

## Decision

- jcode says which skills exist (`runtime_command` for skills: name,
  description, directory). EHT has no scanner of its own, except for
  `~/.claude/skills`, which jcode copies only on its first run. Those skills
  have the lowest precedence and are not added to the model's list.
- A call sends the arguments as the user message and `SKILL.md` as
  `system_reminder`. Without arguments the message is `/name`, because jcode
  turns an empty message with a reminder into an automatic one.
- The list is read again right before sending. A name that is gone is not sent,
  nor is a body over 256 KiB. Loading runs nothing, and `allowed-tools` grants
  nothing.
- Only names matching `[A-Za-z0-9_-]{1,64}` can be called, and a built-in
  command wins over a skill. Names and descriptions lose control characters,
  ANSI sequences and newlines before display.
- A call is a turn of its own. It is never steered into a running turn, which
  could not carry the reminder.
- In completion, a name typed in full comes first, so that Enter does not run a
  command that merely starts like it.

## Consequences

- History, and so `--continue` and `--resume`, shows the message that was sent:
  the arguments without `/name`, or `/name` alone. jcode leaves reminders out of
  the history, so the body does not show.
- jcode refuses the list while a turn runs. Completion and `/skills` then show
  the last one.
- A runtime without `runtime_commands` can list only `~/.claude/skills` and
  cannot load any skill.

`tests/formal/skills.qnt` models that only a listed skill waits or is sent.
