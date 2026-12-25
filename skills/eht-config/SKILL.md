---
name: eht-config
description: Use when creating, editing or debugging an EHT config file (`~/.config/eht/config.yaml` or `<workspace>/.eht/config.yaml`), such as choosing models and reasoning effort, adding hooks or a finish gate, setting the default mode, model routing or output visibility, or fixing an `invalid config` error.
---

EHT is a terminal UI for the jcode coding agent. It is configured with YAML files. This skill documents their format.

## Files

| File | Scope |
| --- | --- |
| `$XDG_CONFIG_HOME/eht/config.yaml`, else `~/.config/eht/config.yaml` | User |
| `<workspace>/.eht/config.yaml` | One workspace (the directory EHT was opened on; parent directories are not searched) |

- The name is exactly `config.yaml` (not `.yml`). `XDG_CONFIG_HOME` is used only when it is an absolute path.
- Both files and every field are optional. A missing or empty file changes nothing.
- A workspace value replaces the user value field by field. Lists are replaced, never concatenated.
- An omitted field, or one with no value (`default:`), inherits. An empty list (`[]`) is a value: it turns off the user's `hooks.*`, `modes.finish` or `routing.candidates` for that workspace.
- When a workspace file turns off a check of the user file (a hook, a finish command, a longer `hooks.pre_tool_timeout_ms`, `modes.grilling`, `modes.quint`, `modes.alloy` or a `plangoal` default) or raises a `loop.*` limit above the user's or the built-in one, EHT asks the user to approve the folder first.

## Rules when writing a config

- **Never put secrets in a config file** (API keys, tokens, passwords), including inside hook or finish command lines. EHT has no key for them: it signs in with jcode's credentials, and routing reads `OPENROUTER_API_KEY` from the environment.
- `hooks` and `modes.finish` run commands on the user's machine, including those in a repository's `.eht/config.yaml`. Open EHT only on repositories you trust, and add these fields only when the user asks.
- Change only what the user asked for. Put personal preferences in the user file and project rules (finish gate, hooks) in the workspace file.

## Minimal example

```yaml
models:
  default: claude-opus-4-5
```

## Fields

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `models.default` | model spec | jcode's default | Model of new Sessions. |
| `models.fallback` | list of model specs | off | Models a turn continues on, in order, when its model is rate limited, overloaded, unreachable, missing or refuses the request. List models of another provider: jcode holds a rate-limited provider for some minutes and fails all of its models. |
| `models.plan` | model spec | `models.default` | Model of PlanGoal planning turns. When this or `models.default` is set, planning turns use it. |
| `models.subagent` | model spec | see meaning | Model of `eht_subagent` children and of workflow agents that name none. Unset: subagents use the Session's model, workflow agents jcode's default. |
| `models.subagent_fallback` | list of model specs | `models.fallback` | The same for `eht_subagent` children and workflow agents (not the advisor). `[]` means children never switch. |
| `models.advisor` | model spec | off | Turns on a read-only advisor that reviews the plan before approval and the work before completion. |
| `models.reasoning_effort` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | jcode's default | Reasoning effort of a Session's turns where the model spec in use names none; child agents do not take it. Support depends on the model. |
| `hooks.pre_tool` | command or list | none | Gate run before each of EHT's own `eht_*` tools (not jcode's built-in tools). |
| `hooks.post_tool` | command or list | none | Observer run after each of those tools. Its result is ignored. |
| `hooks.pre_tool_timeout_ms` | integer (ms) | `5000` | Time limit of one `pre_tool` command. |
| `routing.candidates` | list of model specs | off | Models that Jev may pick from when a SKILL.state run starts. Needs `OPENROUTER_API_KEY`; each pick is a paid call. |
| `routing.jev` | model id | `typesafe/jev-1.13` | OpenRouter model that makes the pick. Taken verbatim: no effort suffix. |
| `modes.default` | `interactive`, `plangoal` | `interactive` | Mode of a Session until `/mode` changes it. |
| `modes.grilling` | boolean | `false` | PlanGoal: question the user until the goal is unambiguous before presenting a plan. |
| `modes.quint` | boolean | `false` | PlanGoal: tell the model to get a Quint spec approved by the user before the plan (an instruction; a plan without one is not blocked). Needs Node and pinned Quint tools (the error prints the install command). |
| `modes.alloy` | boolean | `false` | Same with Alloy (needs Java 17 or newer). With both on, the model picks one. |
| `modes.finish` | list of commands | none | Finish gate: each must exit 0 before a SKILL.state run can report done. |
| `loop.max_runs` | integer, 1 or more | `20` | Repetitions one `/loop` may run. |
| `loop.max_minutes` | integer, 1 or more | `120` | Minutes a `/loop` may run. |
| `loop.max_tokens` | integer, 1 or more | `2000000` | Input plus output tokens the turns of a `/loop` may use. Cached prompt tokens and the child sessions its turns cause count. |
| `ui.visibility.tool_call` | `hidden`, `rolling`, `full` | `rolling` | Display of tool calls. |
| `ui.visibility.user_output` | `hidden`, `rolling`, `full` | `rolling` | Display of replies. |
| `ui.visibility.thought` | `hidden`, `rolling`, `full` | `hidden` | Display of reasoning. |
| `ui.visibility.rolling_max_lines` | integer, 0 or more | `50` | Line count above which `rolling` output is folded. |

`ui.visibility.*` is read **only from the user file**, once at startup; in a workspace file it is accepted and has no effect. `/show` changes it while EHT runs.

Model ids must be ones the user's jcode providers offer; EHT does not check them when it loads the file.

## Model specs and reasoning effort

A model spec is a model id, optionally with `:<effort>`, the effort being `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`:

```yaml
models:
  default: claude-opus-4-5:low
  fallback:
    - gpt-5.5:high
    - {model: "my-gateway:thinking", reasoning_effort: medium}
```

- A connection prefix such as `claude-api:`, `claude-oauth@work:` or `ollama:` is part of the id, and so is the name of a provider profile: a `[providers.<name>]` table of jcode's `config.toml` (`$JCODE_HOME`, else `~/.jcode`), as in `my-proxy:model`. That file can hold secrets: never print it.
- Other colons stay part of the id when the id contains `/`, or the text after the last `:` contains a digit or is `latest` (`openai/gpt-5:free`, `llama3:8b`).
- Any other text after the last `:` is an error, so that a typo does not pass as a model.
- For an id that would be read wrongly, write `{model: ..., reasoning_effort: ...}`: `model` is taken verbatim and `reasoning_effort` is optional.
- jcode only gets the id.

The effort of a turn is the first of: the user's choice in this Session (`/effort` or Shift-Tab), the suffix of the model spec in use, `models.reasoning_effort`, the provider's default. `/model x:low` replaces an earlier `/effort`. Subagents, workflow agents and the advisor take only the suffix of their own model spec (a subagent without `models.subagent`: of the parent's), never that choice or `models.reasoning_effort`. A fallback model that refuses its effort is skipped. Each attempt of a child takes only the suffix of its own spec.

`/model` and the `model` option of a workflow `agent()` read the same specs.

## Commands in `hooks` and `modes.finish`

- `modes.finish` commands run with `sh -c` in the workspace, in order, each limited to 10 minutes. It takes a list, even for one command. A failure goes back to the model; after repeated failures the run is blocked.
- Hook commands run in the workspace **without a shell**: quotes work, but pipes, `&&`, `$VAR` and globs do not (call a script for those). `~/` is expanded only in the program path.
- A hook follows the contract of jcode's hooks (`HOOKS.md`): `JCODE_HOOK_*` environment variables, and for `pre_tool` the tool input as JSON on stdin. A `pre_tool` command blocks the tool by exiting 2 (stderr is the reason) or with a JSON deny. Any other failure, including a timeout, lets the tool run.

## Common setups

Fall back to other providers:

```yaml
models:
  default: claude-opus-4-5
  fallback:
    - gpt-5.5
    - gemini-2.5-pro
```

List models of another provider than the default's: jcode holds a rate-limited provider for some minutes and fails all of its models. After the turn has shown text or run a tool, EHT asks before it continues on the next model. A login failure never switches. A model that failed is skipped for 30 minutes, then the next turn starts on the default again.

Subagents and workflow agents go by the same rules and share that skip list with the Session. A child has nobody to ask, so after it has shown text or run a tool it continues on the next model by itself, in the same child session. Without `models.subagent_fallback` they use `models.fallback`.

When the child is on a named profile (`subagent: my-proxy:model`), a fallback on another provider needs the connection prefix, as in `claude-api:claude-sonnet-4-6`: a bare id stays on that profile.

```yaml
models:
  fallback: [gpt-5.5]
  subagent: claude-haiku-4-5
  subagent_fallback: [gpt-5.5-mini:low]   # [] would keep children on their model
```

Cheaper subagents, a stronger planner and an advisor:

```yaml
models:
  default: claude-sonnet-4-5
  plan: claude-opus-4-5
  subagent: claude-haiku-4-5
  advisor: claude-opus-4-5
  reasoning_effort: medium
```

Workspace file for a Rust project: plan first, and finish only when checks pass:

```yaml
modes:
  default: plangoal
  grilling: true
  finish:
    - cargo fmt --all --check
    - cargo test
```

Hooks (one command or a list):

```yaml
hooks:
  pre_tool: ~/.config/eht/hooks/check-tool.sh
  pre_tool_timeout_ms: 10000
  post_tool:
    - ~/.config/eht/hooks/log-tool.sh
```

Model routing:

```yaml
routing:
  candidates:
    - claude-haiku-4-5
    - claude-opus-4-5
```

Tighter `/loop` budgets:

```yaml
loop:
  max_runs: 10
  max_minutes: 60
  max_tokens: 500000
```

Quieter screen (user file):

```yaml
ui:
  visibility:
    tool_call: hidden
    thought: rolling
    rolling_max_lines: 20
```

## Fixing errors

The message is `invalid config <path>: error: line L column C: ...` (`reading <path>: ...` when the file cannot be read). It gives the position but does not quote the file. EHT has no separate check command:

- A bad user file stops EHT at startup.
- While EHT runs, a bad file stops new Sessions and new turns; inputs stay in the composer. A turn already running finishes with the config it started with.
- Fix and save the file, then send again (`/new` if no Session was created). No restart is needed.

| Message contains | Fix |
| --- | --- |
| `unknown field` | Fix the spelling or the nesting; the message lists the valid keys. |
| `unknown variant` | Use one of the listed values, in lowercase (`plangoal`, not `PlanGoal` or `plan_goal`). |
| `expected mapping start` | A section such as `models:` has no fields under it. Add one or delete the line. |
| `expected sequence start` | `modes.finish` and `routing.candidates` need a list: `[cargo test]`. |
| `duplicate mapping key` | Merge the two entries into one. |
| `did not match any variant of untagged enum HookCommands` | A hook must be a string or a list of strings. |
| `tabs disallowed` | Indent with spaces. |
| `invalid u32`, `invalid u64` | Use a whole number, 0 or more. |
