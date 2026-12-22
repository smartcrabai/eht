# Modes: Interactive and PlanGoal

**Status: Accepted.**

EHT Sessions run in one of two modes (owner answer, PR5). `Interactive` is the
default: free dialogue, and when the model presents a plan through `eht_plan`
an approving user answer starts a SKILL.state run the same way as in PlanGoal.
`PlanGoal` adds a planning phase: until a SKILL.state run exists, every user
prompt is rewritten with a goal-setting preamble, the write-class tool denylist
applies, and the turn uses `models.plan` (falling back to `models.default`)
instead of the Session model. The turn — never the stored Session — carries
the overridden model, so nothing is restored afterwards and the model never
switches mid-turn (`tests/formal/plangoal.qnt`).

The user decides: the `eht_plan` schema no longer carries the model's `choice`;
the tool only validates and presents. `Inner::present_plan` asks the approval
question through the same question machinery as `eht_question` — TUI bottom dock and
terminal-browser page included. Picking one of the five option labels approves;
any other (free-text) answer is revision feedback handed back to the model as
the tool result. An approval is consumed once, at the end of the turn, when
`drive_turn` starts the SKILL.state run with the plan as its goal; an errored
turn drops it.

`modes:` in `config.yaml` holds `default` (interactive|plangoal) and the
`grilling`/`quint`/`alloy` gates; every field is `Option` so layered workspace
files inherit rather than shadow. `grilling: true` extends the planning
preamble with an interrogation directive; Quint and Alloy gates are read by
the verification workflow (PR6) and do not change the planning prompt.
`/mode interactive|plangoal` overrides the configured default per Session.
