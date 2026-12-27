# Changelog

## 0.6.2 - 2026-12-27

- Right after a turn ended, opening `/mcp` or sending the next prompt could fail with `Session is busy`, or `/mcp` with `unknown_session`. jcode keeps the Session's lock for work of its own (provider prewarm, model catalog) for a moment after the turn, and `list_tools` does not wait for it. eht now asks again for up to 2 seconds, and treats the `unknown_session` wording of the same cause as worth waiting for. A turn that is really running is never hidden or repeated: nothing that starts a turn or sends a message is retried, so a prompt cannot run twice or overtake another, and a Session that stays busy is still reported with your draft kept.
- The second line of the heading lost the model's name in a narrow terminal. The line now gives up its hints, then the effort, before the name.
- Every call of an eht tool such as `eht_workflow` drew two cards for one run, and a fast second run could lose its result into the first one's card. jcode shows the model's call under one id and asks eht to run it under another. eht now reports under the id on screen, counting how many requests each shown call can have caused, so two runs still show two cards.

## 0.6.1 - 2026-12-26

- After a turn failed (rate limit, lost connection and the like), `/model`, `/mcp` or resuming the Session could end with `no reply to attach_session within 30s` or `still has a runtime owner`. jcode frees a failed Session only a moment after eht's connection to it closed, and eht attached again within that moment. eht now keeps a connection for 2 seconds for the next request, and waits when jcode says the Session is still held. The defect was found in 0.6.0 and is older: 0.5.0 has it too.

## 0.6.0 - 2026-12-25

**Upgrading from 0.5.0:** upgrade and quit every running eht. Nothing is migrated; monitors are not saved, so none survive a restart either way. While a background task may wake the model, eht stays attached to its Session — a second eht window on that Session cannot send until the first one closes or the task is done.

### Turns jcode starts

- When a background command wakes the model while eht is idle, the turn is now shown (marked `woken by jcode`), its eht tool calls are answered, and Esc or Ctrl+C cancels it. Before, jcode held the notice until your next prompt ([turns jcode starts](README.md#turns-jcode-starts)).
- eht stays attached to the Session on screen only while a background task may still wake it, and not after a `/loop` turn, a failed or cancelled turn, or a change of mode or Plan Mode. A second eht on that Session is told that another window is waiting.

### Monitors

- The model can run a long-running command with `eht_monitor` and be woken by its output lines. Every start and extension asks you first ([monitors](README.md#monitors)).
- Deadline 60 minutes (at most 24 hours, wall-clock time), at most 3 monitors, 20 notifications an hour and 200 in all each; a flood stops one. `/monitor` lists and stops them, and `/new`, `/open` and quit kill their process groups.
- Refused while planning and in a `/loop` turn.

### Known limitations

- If eht is killed with `kill -9`, a monitor's command keeps running until it next writes or you kill it.
- Whether a background task may wake the model is read from jcode's task status files; a jcode update that changes their format can make eht stop listening, never listen wrongly.
- A routed model of a skill run (`models.routing`) does not reach child sessions; they use jcode's default.

## 0.5.0 - 2026-12-25

**Upgrading from 0.4.0:** upgrade, quit every eht and jcode, and run `jcode server stop --force` once (it ends live sessions). Your config files are kept. The sessions listed by 0.4.0 are imported when you open their folder, see [State files move out of the workspace](#state-files-move-out-of-the-workspace). A folder that carries commands is now shown to you once before it opens.

### Security

- **eht 0.4.0 and earlier run a folder's commands as soon as you open it, without asking. Upgrade.** Running `eht` in a repository you cloned starts every MCP server in its `.jcode/mcp.json`, `.mcp.json` or `.claude/mcp.json` with your permissions and the jcode daemon's environment, because jcode starts them without approval ([jcode#1176](https://github.com/1jehuang/jcode/issues/1176)). The `hooks.pre_tool`, `hooks.post_tool` and `modes.finish` commands of its `.eht/config.yaml` also run unasked.
- **A folder's `.eht/config.yaml` could silently turn off the checks in your own config**, in eht 0.4.0 and earlier: `hooks: {pre_tool: []}` removes your `pre_tool` gate. eht now names each such check and asks before it opens the folder, even when the folder has no command: a removed or replaced `pre_tool`, `post_tool` or finish command, a shorter `pre_tool_timeout_ms`, `grilling`, `quint` or `alloy` turned off, and a `plangoal` default replaced by `interactive`. It asks again when your values for them change.
- **A folder could supply the program that your own hook or finish command runs**, in eht 0.4.0 and earlier: a relative program such as `./guard.sh` in `~/.config/eht/config.yaml` runs with the folder as its current directory. A folder could also ship `./guard.sh` as a link to `/bin/true` and so silence your `pre_tool` gate. eht now asks before the folder chooses the program of a command, yours or the folder's, as a file of its own or a link to any other, and asks again when the target or its content changes.
- eht now lists these commands and asks before it opens such a folder, and asks again when any of those files changes ([folder trust](README.md#folder-trust)). Run without a terminal, it refuses an unapproved folder.
- eht now starts `jcode serve` and `jcode api-bridge` in a directory of its own, so the daemon no longer loads the MCP servers of the directory you happened to be in. **After upgrading, quit eht and jcode and run `jcode server stop --force`** (it ends live sessions): a daemon that eht 0.4.0 or earlier started in an untrusted directory keeps that directory's MCP servers. `jcode server reload` is not enough, as it leaves the daemon running when the jcode binary has not changed.
- A folder whose `.jcode/mcp.json`, `.mcp.json` and `.claude/mcp.json` together name more than 50 MCP servers is now refused before it opens, even if it was approved before.

### State files move out of the workspace

eht no longer creates or writes anything in `<workspace>/.eht`, so opening a repository never pollutes it. The session index, skill-run state and workflow journals now live under `$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default `~/.local/state/eht/...`), and saving a workflow from the `/workflows` view writes `~/.config/eht/workflows/`.

- **The session list of 0.4.0 is imported.** When you open a folder (at the start or with `/open`) that has a `.eht/sessions.json`, its sessions are merged into the new list, once, and eht says `Imported N sessions from the previous version`. The old files are neither changed nor deleted, so 0.4.0 keeps working in that folder. A conversation that is listed already is not added again.
  - Only the session ids and creation times are taken, and only for conversations that jcode itself records as belonging to that folder. Others are left out, as are sessions that never got a prompt, which jcode did not keep.
  - Nothing is imported, and eht says why in one line, when `.eht` or the file is a symlink or is not owned by you; when git tracks `.eht/sessions.json`, or `.eht` itself as a symlink or submodule, or cannot tell whether it does (a shared `.eht/config.yaml` or workflow that git tracks does not matter); when the file is broken, empty, unreadable, larger than 4 MiB or holds more than 10,000 entries; or when jcode's session data cannot be read. eht tries again the next time the folder is opened.
- **Skill runs and workflow journals are not migrated.** Those that 0.4.0 stored in `<workspace>/.eht` are not picked up. The old files stay where they are, and you can delete them yourself once you no longer need 0.4.0.
- `.eht/config.yaml`, `.eht/workflows/` and `.eht/plugins/` are still read when present — they remain the way to share project settings, workflows and plugins — but eht only reads them and never writes them.

### `/model`

- The `/model` list now also holds the models of your jcode provider profiles (`[[providers.<name>.models]]` in jcode's user `config.toml`), as `<name>:<id>`. A file that cannot be read or is invalid is reported in one line, and the rest of the list is shown.
- Workflow agents without a `model` option and without `models.subagent` now run on the Session's `/model`, as `eht_subagent` children already did. Before, they ran on jcode's default model.

### `/mcp`

- `/mcp` lists the MCP servers jcode runs: name, scope (`user`, `project`, `claude`), transport, on/off and status, with the entry that wins when a name is configured twice. Enter on a server offers `test`, and `login`/`logout` for a remote one ([MCP servers](README.md#mcp-servers)).
- `/mcp list` prints the table; `/mcp test|login|logout <name>` run directly; `/` completion offers the subcommands and server names.
- A config file that is not valid, which jcode skips without a word, is listed as `broken: <path>`. A failed remote server shows `/mcp login <name>`.
- `/mcp add`, `remove`, `enable` and `disable`, also as actions of a server, change jcode's `~/.jcode/mcp.json`, or with `--scope project` the workspace's `.mcp.json`. User changes apply from the next `/new` ([changing servers](README.md#changing-servers)). Claude Code's files are only read, and a change that would have no effect is refused.
- `/mcp add` with no arguments asks step by step for the name, type, command line or URL, environment or headers and scope, shows the entry, and writes it on `y` ([step by step](README.md#adding-step-by-step)). Esc cancels and writes nothing.
- A secret-looking `--env` or `--header` must be given as `${VAR}`. After a project change, quit eht and run `eht <dir>` to review the folder again: until then it starts no session or turn there.

### Advisor

- A failing `models.advisor` is now said on screen, in one line that names the model spec and the kind of failure: model not available, authentication, rate limit, timeout or other. Before, most failures were silent. It is not repeated until the model or the kind changes, or the advisor has answered in between. The turn goes on as before.

### `/loop`

- `/loop <Nm|Nh> <instruction>` repeats an instruction in the current Session, starting at once. `/loop status` and `/loop stop` show and end it. A leading `/skillname` calls the skill every time ([loop](README.md#loop)).
- A loop ends after 20 runs, 2 hours or 2M tokens (`loop.max_runs`, `loop.max_minutes`, `loop.max_tokens`), when one of its turns fails or is interrupted, and on `/new`, `/open` or quit. It is not saved. A folder that raises a budget needs approval.
- The token budget includes what the loop's turns cause: `eht_subagent`, workflows, the advisor, their fallback models and model routing. The turns a loop sends, and their child sessions, run without jcode's `swarm` tool, whose agents' usage jcode does not report; your own turns keep it.
- `/loop` is refused in PlanGoal mode and while a skill run is active.
- **eht no longer gives any of its sessions jcode's `schedule` tool**, whose tasks run from the daemon without a budget.

### Agent Skills

- `/name [arguments]` calls a skill: the line is sent as your message with the skill's `SKILL.md` attached, and eht says which directory it loaded ([skills](README.md#skills)).
- `/` completion lists skills after the commands, and `/skills` shows each one's scope and directory. A command wins over a skill of the same name.
- Skills in `~/.claude/skills` can be called too, even those added after jcode's first run.
- When eht asks you to trust a folder, it also names the folder's project skills. Skills alone do not ask.

### Model fallback for subagents

- `eht_subagent` children and workflow agents now switch models like a turn does, on `models.subagent_fallback`, or on `models.fallback` when that is unset. **If you already set `models.fallback`, children use it too**; `models.subagent_fallback: []` keeps them on their model.
- A child that already showed text or ran a tool continues on the next model in the same child session, without asking and without getting its task again. If it cannot, the parent is told how far it got.
- The switch shows as a notice and in the `/workflows` view.

### Reasoning effort in model specs

- Every model in `models.*` and `routing.candidates`, the `/model` argument and the `model` option of a workflow `agent()` may end in `:<effort>`, as in `claude-opus-5-6:low`. `{model: ..., reasoning_effort: ...}` takes the id verbatim. A suffix that is neither an effort nor plausibly part of the id is now an error. A prefix is part of the id only if it names a connection or a `[providers.<name>]` profile of jcode's `config.toml`.
- `/effort` or Shift+Tab wins over the spec's effort, which wins over `models.reasoning_effort`. Subagents, workflow agents and the advisor take the effort of their own model spec only (a subagent without `models.subagent`: of the parent's); without a suffix nothing changes for them.
- An effort that an earlier version copied from `models.reasoning_effort` into a Session counts as a `/effort` choice, so it wins over a spec's and the config's.
- EHT clears an effort it had set, once none applies, only on Claude and OpenAI runtimes. Elsewhere the last one stays.
- The footer marks an effort that comes from the model spec as `(model spec)`.
- `models.plan` now reaches the planning turn; it was dropped before.

### Switch mode and effort with Tab

- With nothing open, Tab switches between `interactive` and `plangoal`, and Shift+Tab steps the reasoning effort: default, low, medium, high. With a list, question, pane or login open, both move the focus as before.
- The footer shows the mode, and marks an effort that comes from `config.yaml` as `(config default)`.
- `models.reasoning_effort` now applies at each turn to a Session without its own choice, instead of being copied into new Sessions.

### Filter lists by several words

- The filter of an argument list such as `/model` takes space-separated words, and a row must match all of them, so `opus 5-6` finds `claude-opus-5-6`.

### Sign in from the terminal UI

- `/login` signs in without leaving the chat: pick a provider from a list, or name it with `/login <provider>`. The panel shows the sign-in URL and device code, and takes a pasted code or API key without drawing it. Ctrl+Y copies the URL, for SSH.
- `/logout [provider]` removes a login after a confirmation, and `/auth` shows the status.
- Esc or Ctrl+C cancels a login and leaves the running turn alone.
- An unknown command is reported without its arguments and, if it has any, not kept in history, so a key after a mistyped `/login` does not stay on screen.

### Known limitations

- Folder approval covers command lines, not what the scripts they run do afterwards. A command such as `sh ./guard.sh`, and a program found through a relative `PATH` entry, are not asked about.
- jcode still starts project MCP servers without approval ([jcode#1176](https://github.com/1jehuang/jcode/issues/1176)); eht gates the folder instead, so plain `jcode` is not protected.
- `/mcp add` refuses literal secrets in secret-named `--env` and `--header` only. A secret inside command arguments or a URL is written as typed and only masked on the confirmation.

## 0.4.0 - 2026-12-24

### Model fallback

With `models.fallback`, a turn that fails because of a rate or usage limit, overload, a network error, a missing model or a refused request continues on the next model in the list. Without it, eht behaves as before.

```yaml
models:
  default: claude-opus-4-5
  fallback: [gpt-5.5]   # tried in order
```

- **List models from another provider.** jcode (not 0.88.0) holds a rate-limited provider for some minutes and fails all of its models, so a second model from the same company does not help then.
- **eht asks before continuing once the turn has done something.** If the turn has already shown text or run a tool, eht does not switch by itself, so that no tool runs twice without you.
- **It does not switch when your paid balance runs out** (`insufficient_quota`).
- It does not switch on a login failure either; eht tells you to run `eht login`.
- A model that failed rests for 30 minutes. Plan Mode and the model list of a running turn are kept.

### Workflows

- Agents that were stopped or failed run again on resume instead of returning `null`.
- An edited script, or a second run of it, no longer gets stale answers for the changed calls and the parallel agents after them. **Journals written by earlier versions are not replayed**; those agents run once more.
- Pausing also stops agents that are waiting for a free slot.
- Replayed agents no longer count as run or against the limit of 1000 calls.

### Questions, approvals and skill runs

- A workflow, plan or spec approval left unanswered for more than 110 seconds stays open instead of counting as rejected.
- A question the model stopped waiting for is closed with its turn, so it no longer makes later questions fail.
- A question that arrives just after Esc is not opened, so the interrupt no longer times out.
- In a skill run, a `done` that fails the completion checks now overrides an earlier accepted `done` of the same turn.
- A completion check with a large output (about 64 KiB on Linux) no longer hangs until the 10 minute timeout and fails.
