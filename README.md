# EHT

A terminal UI that operates the coding agent [jcode](https://jcode.sh) and
layers its own UX, including HTML generation, questions, and Plan Mode
(ADR-0016).

See [CONTEXT.md](CONTEXT.md) and [docs/adr/](docs/adr/) for terminology and design
decisions.

## Installation

### Homebrew

```sh
brew install smartcrabai/tap/eht
```

### Shell installer

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smartcrabai/eht/releases/latest/download/eht-installer.sh | sh
```

The shell installer places `eht` in `~/.local/bin`; make sure that directory is
on `PATH`.

### Cargo

```sh
cargo install --git https://github.com/smartcrabai/eht --locked --bin eht
```

## Prerequisites

EHT requires a jcode runtime whose API advertises `session_tools` (`jcode >=
0.88.0`). The SDK still needs the `jcode` executable, available on `PATH` or
selected with `EHT_JCODE_BINARY`; EHT does not bundle it. `eht logout` needs
`jcode >= 1.0.0`. Sign in with `eht login` ([Authentication](#authentication)).

Rust stable (selected by `rust-toolchain.toml`) is required only when building
from source.

## Folder trust

A repository can carry commands: MCP servers in `.jcode/mcp.json`, `.mcp.json`
or `.claude/mcp.json`, which jcode starts without asking
([jcode#1176](https://github.com/1jehuang/jcode/issues/1176)), and hook and
finish commands in `.eht/config.yaml`. Before EHT opens a folder that has any,
it lists each command or URL, the file it comes from, the names of its env
variables and headers, and the `${VAR}`s it reads, then asks `[y/N]`.
A folder whose three MCP files name more than 50 servers is refused without
asking; a name in two files counts once.

It also asks when the folder's `.eht/config.yaml` turns off a check of your own
config, even if the folder has no command, and names each one:

- a `pre_tool` or `post_tool` hook or a `modes.finish` command of yours that the
  folder removes or replaces;
- a shorter `pre_tool_timeout_ms` than yours while you have a `pre_tool` hook;
- a `loop.*` budget above yours, or above the built-in one;
- `modes.grilling`, `modes.quint` or `modes.alloy` set to `false` where you set
  `true`;
- `modes.default: interactive` where you set `plangoal`.

Commands run in the folder, so the folder chooses what a relative program such as
`./guard.sh` means, even in your own config. EHT asks when the program of your
hook or finish command, or of the folder's, is a file reached through the folder,
or goes through a symlink of the folder, wherever that leads:

```
your pre_tool hook "./guard.sh" runs this folder's file
your pre_tool hook "./guard.sh" runs this folder's link to "/usr/bin/true"
```

To always run your own script, give its absolute path or `~/…`.

Whenever EHT asks, it also names the folder's project [skills](#skills), as in
`skills (this folder): changelog, review` (at most 50). Skills alone do not ask
for approval, and adding one does not ask again.

- Only `y` or `yes` opens the folder. Anything else, or a run without a
  terminal, exits without starting anything.
- The approval is kept in `$XDG_STATE_HOME/eht/trust.json` for this path and
  this content. Any change to one of the four files asks again, and so does a
  change to such a program or to where it leads, or of your own values for the
  checks the folder turns off. While EHT is running, such a change gets no new
  session or turn: quit and run `eht <dir>` to review it. `/open` refuses an
  unapproved folder the same way.
- You approve the command lines and the programs listed above, not other files
  they read or run, such as the script in `sh ./guard.sh`. Read those too.
- Plain `jcode` does not ask. See [ADR-0029](docs/adr/0029-folder-trust.md)
  for the other limits.

## Sessions from eht 0.4.0

eht 0.4.0 kept its session list in `<workspace>/.eht/sessions.json`. When you
open a folder that has this file, eht merges its sessions into the current list,
once, and says `Imported N sessions from the previous version`. The old files are
not changed or deleted, so 0.4.0 keeps working.

The file is part of the folder, so it is treated as untrusted: it is read only
after [folder trust](#folder-trust), only session ids and times are taken, and
only conversations that jcode records as belonging to that folder are accepted.
Nothing is imported, and eht says why in one line, when:

- `.eht` or the file is a symlink or is not owned by you;
- git tracks `.eht/sessions.json`, or `.eht` itself as a symlink or submodule,
  or cannot tell whether it does. Other files that git tracks below `.eht`, such
  as a shared `config.yaml`, do not matter;
- the file is broken, empty, unreadable, larger than 4 MiB or holds more than
  10,000 entries;
- jcode's session data cannot be read.

eht tries again the next time the folder is opened. See
[ADR-0033](docs/adr/0033-previous-session-import.md).

## SDK integration

EHT drives turns through the official Rust SDK and the user's shared jcode
runtime and `JCODE_HOME`; it no longer launches `jcode run --ndjson`. The only
remaining CLI probe is `jcode --no-update auth status --json`: the SDK exposes
no authenticated-provider status API.

The connected harness must also advertise the `session_tools` capability. A
new CLI binary does not replace an already-running older daemon; EHT reports
the mismatch and recommends `jcode server reload` instead of killing a
user-owned process. The failure includes the API bridge identity from the SDK
handshake, which does not include the underlying daemon version.

EHT does not register an app-wide MCP server in `$JCODE_HOME/mcp.json` or run an
MCP bridge. EHT custom tools are configured for EHT SDK sessions only; they are
not available in the plain jcode TUI.

EHT stores native session ids in `sessions.json` under
`$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default
`~/.local/state/eht/...`; slug is the workspace directory name, hash8 a hash of
its absolute path). EHT never creates or writes anything in the workspace's
`.eht` directory. EHT-created SDK sessions
were verified to reattach after an EHT restart against jcode v0.88.0.
Compatibility with existing CLI sessions and plain `jcode --resume` remains
unverified and is not guaranteed. Tool configuration is in memory, so EHT
reapplies it after attach/reconnect and before turns. Ordinary turns leave the
SDK tool allowlist unset, so runtime built-ins remain available alongside
EHT's custom tools. Plan Mode uses an explicit safe allowlist and disables all
write-class tools, including `replace`; this is not claimed to match the old
`--tool-profile minimal`. Before jcode's fixed 120-second SDK callback deadline,
EHT returns a continuation instruction; the modal remains open and the model
must re-call `eht_question` with the same arguments until the user answers. The
approvals of plans, specs and workflows wait the same way. A question that is
still open when the turn ends is withdrawn.
SDK cancellation requests harness cancellation, not the former process-group
`SIGKILL`, so EHT cannot guarantee forceful termination of tool subprocesses.
See [ADR-0015](docs/adr/0015-jcode-sdk.md) for details.

The shared runtime does not receive the former per-turn `--no-update`,
`--no-selfdev`, or `JCODE_NO_TELEMETRY=1` child settings; jcode daemon policy
follows the user's runtime. EHT retains its own OTLP turn/tool metrics.

## Authentication

```sh
eht login [provider]     # without a provider, pick one by number
eht logout <provider>
eht auth status
```

In the terminal UI, `/login`, `/logout` and `/auth` do the same without leaving
the chat ([Signing in from the chat](#signing-in-from-the-chat)).

EHT stores nothing of its own: these commands use jcode's credential store
(ADR-0014, ADR-0026), so existing `jcode login` sign-ins keep working, and
other tools that use your jcode logins are affected by a change made here. EHT
asks before replacing or removing a login. A workspace directory named
`login`, `logout` or `auth` is opened as `eht ./login`.

- **Claude, Gemini**: open the printed URL, then paste the code it shows.
- **OpenAI**: the browser redirects back to EHT by itself. If it cannot reach
  this machine, paste the URL it was sent to instead.
- **GitHub Copilot**: open the URL and enter the printed device code.
- **API keys** (Anthropic API, OpenAI API, OpenRouter, Gemini API, Cursor,
  Jcode Subscription): type or paste the key; it is not shown. From a script,
  pipe it in: `eht login openrouter < key-file`. Keys are never taken as
  arguments. When a login already exists the first line answers the
  confirmation, so send `y` before the key.

`eht login` leaves out Antigravity (jcode has no scriptable login for it) and
`google` (jcode's Gmail integration, not a model provider). For these and any
other provider, use `jcode login <provider>`.

`eht logout` needs jcode 1.0.0 or later. jcode cannot remove the Gemini,
Antigravity, Google, GitHub Copilot or Jcode Subscription credentials this way.
Logging out of `claude` or `openai` removes all of its accounts and the saved
API key. Environment variables and other tools' logins are left alone. jcode
(seen with 1.11.7) keeps a `.bak` copy of a removed API key file under
`$JCODE_HOME/config/jcode/`; delete it, and revoke the key, if it must be gone.
The same goes for OAuth tokens: after logging out of `openai` or `claude`,
`openai-auth.bak` or `auth.bak` in `$JCODE_HOME` (default `~/.jcode`) can still
hold them. `eht logout` prints the path; logout does not revoke them upstream.

### Signing in from the chat

- `/login` opens a list of providers, marked `(logged in)` where a login
  exists. Type to filter, then Enter. `/login <provider>` starts directly.
  Neither needs a Session, and both work while the agent is working.
- A panel above the message box shows the sign-in URL and, for GitHub Copilot,
  the device code. Ctrl+Y sends the URL to your clipboard.
- A pasted code or URL and an API key are never drawn, and are not kept in the
  message history. Ctrl+U clears what you entered.
- Replacing a login asks `[y/N]` first; Enter keeps the old one.
- Esc or Ctrl+C cancels the login only: the running turn goes on. If the
  sign-in was already under way, EHT says that it may have been saved; check
  `/auth`. Quitting cancels a login too.
- While the panel is open you cannot type messages. Tab moves between it and a
  waiting question.
- `/logout` lists what can be removed, `/logout <provider>` asks right away,
  and `/auth` shows the status in the chat.

### Over SSH

Run `eht login` on the remote machine, open the printed URL in your local
browser and paste the code, or for OpenAI the address of the page the browser
failed to load (`http://localhost:...`), back into the terminal. In the
terminal UI, Ctrl+Y copies the URL to your local clipboard (OSC 52).

EHT retains the `jcode --no-update auth status --json` probe to display
authenticated providers; the SDK's provider catalog does not report which
providers are authenticated. The CLI probe does not select or bind a provider
to an SDK-created session; the SDK create-session API has no provider-selection
field.

EHT honors `$JCODE_HOME` when set and otherwise uses `~/.jcode`, but does not
set or relocate it. It edits `mcp.json` only on your [`/mcp`](#mcp-servers)
commands; its custom tools
are session-scoped to EHT and are not exposed to plain jcode TUI sessions.

## Skills

`/name [arguments]` calls an Agent Skill: the arguments go to the model as your
message, with the skill's `SKILL.md` attached, and EHT says which directory it
loaded. `/` completion lists skills after the commands, marked `[project]` or
`[user]`, and `/skills` lists all of them with their directories, including the
ones that cannot be called.

The skills are those jcode finds: `.jcode/skills`, `.agents/skills` and
`.claude/skills` in the project, `~/.jcode/skills`, `~/.agents/skills` and
Claude Code plugins. EHT also offers those in `~/.claude/skills`, at the lowest
precedence; the model does not see these on its own.

- A command wins over a skill of the same name. A name must match
  `[A-Za-z0-9_-]{1,64}`.
- A skill that was deleted or broke since it was listed is not sent, nor is a
  `SKILL.md` over 256 KiB.
- Loading runs nothing, and `allowed-tools` grants nothing.
- A call made during a turn waits and becomes its own turn. While a turn runs,
  completion and `/skills` show the last list read.
- `--continue` and `--resume` show the call as you typed it, never the attached
  body.
- When eht asks you to [trust a folder](#folder-trust), it also names the
  folder's project skills. Skills alone do not ask for approval.

This needs a jcode that advertises `runtime_commands`. See
[ADR-0030](docs/adr/0030-agent-skill-invocation.md).

## MCP servers

`/mcp` lists the MCP servers jcode runs, one row per configured entry:

```
NAME     SCOPE    TYPE   ON   STATUS
archive  user     stdio  off  off
docs     project  stdio  on   connected · 4 tools · wins (project)
docs     user     stdio  on   overridden
notes    user     stdio  on   connected · 3 tools
tracker  claude   http   on   failed
```

| Command | Does |
|---|---|
| `/mcp` | The list. Type to filter; Enter on a server offers its actions. |
| `/mcp list` | Prints the table into the chat. |
| `/mcp test <name>` | `jcode mcp test`: starts the server, lists its tools, stops it. |
| `/mcp login <name>` | `jcode mcp login`, for an `http` or `sse` server. |
| `/mcp logout <name>` | `jcode mcp logout`: forgets the stored login. |
| `/mcp add` | Asks for a new server [step by step](#adding-step-by-step). |
| `/mcp add <name> [--scope user\|project] [--env NAME=VALUE]… -- <command> [args…]` | Adds a local server. |
| `/mcp add <name> [--scope user\|project] [--header 'Name: value']… --url <url>` | Adds a remote (HTTP) server. |
| `/mcp remove <name> [--scope user\|project]` | Removes the entry. |
| `/mcp disable <name> [--scope user\|project]` | Keeps the entry and stops jcode from starting it. |
| `/mcp enable <name> [--scope user\|project]` | Undoes `disable`. |

- **Scope**: `user` is `~/.jcode/mcp.json`; `project` is `.jcode/mcp.json`,
  `.mcp.json` or `.claude/mcp.json` in the workspace; `claude` is Claude Code's
  `~/.claude.json` or `~/.claude/mcp.json`. When a name is in several, the row
  jcode uses says where it `wins` from and the others say `overridden`.
- **Broken files**: jcode skips a config file that is not valid without a word.
  The list and `/mcp list` name it as `broken: <path>`.
- **Status**: on/off and the transport come from `jcode mcp list --json`, which
  connects to nothing. To learn which servers failed, EHT attaches to the current
  Session, which makes jcode load its MCP servers as any attachment does. Tool
  counts come from the Session's tool list where jcode puts MCP tools in it
  (Claude models, or `tools.mcp_tools = "eager"`), else from the tool cache jcode
  keeps (`mcp-schema-cache.json`). `status not reported` means jcode said neither,
  as while a turn is running and its tool list has no MCP tools. A failed
  `http` or `sse` server shows `/mcp login <name>`, the usual fix.
- **Login** takes over the terminal until jcode is done, so the OAuth flow looks
  as it does in `jcode mcp login`; Ctrl+C cancels it. Turns go on meanwhile and
  EHT shows their output when you return.
- EHT shows no `env` or header value: it masks the configured ones, and anything
  shaped like a key or token, in what `test` and `logout` print. `login` writes to
  your terminal directly, unmasked.
- Like a session, `/mcp` runs nothing in a folder you have not
  [trusted](#folder-trust).
- EHT registers no server of its own
  ([ADR-0015](docs/adr/0015-jcode-sdk.md)) and changes the config only when you
  ask, as below.

### Changing servers

`add`, `remove`, `disable` and `enable` run only when you type them or pick them
from a server's actions; the model has no tool for them. **A change to the user
file applies from the next `/new`; a change to `.mcp.json` needs EHT run again
(below).**

```
/mcp add files -- npx -y @modelcontextprotocol/server-filesystem /tmp
/mcp add tracker --url https://example.com/mcp --header 'Authorization: Bearer ${TRACKER_TOKEN}'
```

- **Files**: the default scope `user` is jcode's `~/.jcode/mcp.json`
  (`$JCODE_HOME/mcp.json` when set). `--scope project` is `<workspace>/.mcp.json`.
  EHT writes no other file: Claude Code's files, `.jcode/mcp.json` and
  `.claude/mcp.json` are read-only to it.
- **Words**: `'…'` and `"…"` keep spaces; nothing is escaped or expanded.
  Everything after `--` belongs to the server's command. A new name is up to 64
  letters, digits, `_`, `.` or `-`.
- **Secrets**: an `--env` or `--header` whose name contains `TOKEN`, `KEY`,
  `SECRET`, `PASSWORD` or `AUTHORIZATION` takes only `${VAR}` references,
  optionally after `Bearer`, `Basic` or `Token`. EHT warns when a variable is not
  set in its own environment, and shows no value. It does not check other names,
  command arguments or URLs, which are stored as you type them.
- **No effect, no write**: `disable` and `enable` are refused when jcode uses
  another entry of that name, such as Claude Code's over yours. `add` and `remove`
  say which entry jcode uses when it is not the one you changed.
- **The file**: other entries and unknown fields keep their text and order. The
  file is replaced in one step and is readable by you only (mode 0600). A file
  that does not parse is left alone, and so is a link that leads out of jcode's
  directory or the workspace.
- **Project changes need your approval again**: `.mcp.json` is part of what
  [folder trust](#folder-trust) approves. After `--scope project`, quit EHT and
  run `eht <workspace>` to review and use the change. Until then no Session or
  turn starts there, `/new` included, and the open Session takes no further
  turns. A change that leaves the folder without commands needs no review.

#### Adding step by step

`/mcp add` with nothing behind it asks, one field at a time, for the name, the
type (stdio or http), the command line or URL, the environment variables or
headers (one per Enter, an empty one moves on) and the scope. It then shows the
file and the entry, and writes only on `y`. Esc cancels at any step and writes
nothing.

- The rules and messages are those of the typed `add` above. Input it refuses,
  such as a literal value for a secret name, is explained at that step and can be
  typed again. What only the files can tell, such as a name already there or a
  broken file, is reported after `y`.
- The command line is split as after `--`: `'…'` and `"…"` keep spaces. A header
  or variable is typed without quotes around it.
- What you type is shown as you type it. The confirmation shows `***` for what
  looks like a credential; the file gets what you typed.
- Nothing typed in the steps is kept in the composer's history.

This needs a jcode that has `jcode mcp list --json` (tried with 1.10.1).

## Loop

`/loop <Nm|Nh> <instruction>` repeats one instruction in the current Session, at
once and then every N minutes or hours (at least `1m`). `/loop status` shows it
and `/loop stop` ends it. There is one loop per eht process, and only you can
start it: the model has no tool for it.

```
/loop 10m /review-pr 42
```

Each repetition is sent like a line you typed, so a leading `/skillname [args]`
is a [skill call](#skills) every time. While the loop runs, the status line shows
`loop n/20 · next HH:MM · tokens/budget`.

`/loop` is refused, with the reason, in [PlanGoal mode](#usage) or while a skill
run is active. A repetition starts only when the Session is idle. While a turn,
a question, a permission request, a plan approval or a skill run is under way,
PlanGoal mode is on, or a child session or workflow that a repetition started
still runs, any number of missed repetitions become one, which goes out
afterwards.

The loop ends, and says why, when:

- it reaches a budget: 20 runs, 2 hours or 2M tokens;
- one of its turns fails, or you interrupt one with Esc or Ctrl+C;
- you run `/loop stop`, `/new` or `/open`;
- eht exits. Nothing is saved: `--continue`, `--resume` and a restart start
  without a loop.

`/loop stop` does not interrupt the turn under way. Runs and tokens are checked
when a turn ends, so the last turn can go past the token budget; the time limit
applies at once, and the turn then under way still finishes.

Tokens are input and output, cached prompt tokens included, of the loop's own
turns and of what they cause: `eht_subagent`, workflows and their agents (also
after the turn has ended, or when you resume one), the advisor, the models any of
these fall back to, and [model routing](#configuration). Turns you type yourself,
and their children, do not count. When children use up the budget the loop ends;
those still running are not stopped.

Turns the loop sends, the steps of a skill run one of them leads to, and their
child sessions run **without jcode's `swarm` tool**: jcode does not report the
usage of the agents it starts, so the token budget could not hold them. What you
type into such a turn while it runs shares its tools; your own turns have `swarm`
as before. Model calls jcode makes for itself, and processes a shell command
starts, are not counted either.

Change the budgets in [`config.yaml`](#configuration):

```yaml
loop:
  max_runs: 20          # repetitions
  max_minutes: 120      # how long the loop may run
  max_tokens: 2000000   # input plus output tokens of its turns
```

A workspace file that raises one of them needs your [approval](#folder-trust).

EHT also takes jcode's `schedule` tool away from every session it starts or
drives, child sessions included: its tasks live in the jcode daemon, run without
a budget and outlast eht. See [ADR-0031](docs/adr/0031-session-loop.md).

## Monitors

While it works, the model can ask to run a long-running command and be woken by
what it prints (`eht_monitor`), for example
`tail -F app.log | grep --line-buffered ERROR`, instead of polling.

**Every start asks you**, and so does every extension: the prompt shows the
command, the deadline and the notification caps, and there is no "always allow".
The lines the command prints are sent to the model. `hooks.pre_tool` applies to
the call. It is refused without asking while planning (Plan Mode, or
[PlanGoal mode](#usage) before a skill run) and in a [`/loop`](#loop) turn.

| Limit | Value |
| --- | --- |
| Monitors at once | 3 |
| Deadline (wall-clock time) | 60 minutes, or up to 24 hours from the approval |
| Notifications of one monitor | 20 in any hour, 200 in all |
| One notification | lines of 1 second: 20 lines of 500 characters, the rest counted |
| Flood | over 200 lines a minute for two minutes, or 5000 in one: stopped |

A notification starts a turn when the Session is idle. Until then, and at the
hourly cap, lines wait and go out together. The status line shows the time and
notifications left (`monitor 59m · 19/h · 199 left`).

```
/monitor              list the monitors
/monitor stop m1      stop one
/monitor stop all     stop all
```

A monitor also ends when its command does, at its deadline, after its last
notification, and on `/new`, `/open` or quit; stopping kills the command's whole
process group. Esc interrupts the turn, not the monitor. Nothing is saved:
`--continue`, `--resume` and a restart start without monitors. If eht is killed
with `kill -9`, its commands keep running until they next write or you kill them.
See [ADR-0034](docs/adr/0034-output-monitor.md).

## Turns jcode starts

The model can run a command in the background and ask to be woken when it ends
(`bash` with `run_in_background` and `wake`). While such a task is pending, eht
stays attached to the Session on screen after a turn, so that jcode can start
that turn while you are away. It is shown like any other, marked
`woken by jcode`, under the same folder trust, hooks, questions and mode. What
you type meanwhile joins it, and Esc cancels it.

Pending means a task that can wake the model: one with `wake` or
`stall_wake_seconds`, and also a running background `bash` command, which jcode
looks in on after 5 minutes. eht reads this from jcode's task status files and
closes the connection within seconds once nothing is pending. A Session with
nothing pending is not held at all.

While eht is attached, another eht cannot send to the same Session. It says so:
`another eht window is waiting for a background task in this session: close it,
or send again when the task is done`.

eht does not listen in these cases, and jcode then hands the notice to the model
with your next prompt:

- before the Session's first turn in this eht process, or after you leave it
  with `/new`, `/open` or `/resume`;
- in a Session that ran a [`/loop`](#loop) turn, so that nothing the loop left
  behind escapes its token budget and tool restrictions;
- after a turn that failed or was cancelled, after a change of mode or Plan
  Mode, and after the connection to jcode closed (eht says so once);
- for messages and reports of a `swarm`, which leave no task to wait for.

See [ADR-0035](docs/adr/0035-turns-jcode-starts.md).

## Session settings

- **Provider**: The SDK does not expose provider selection when creating a
  session. The authentication list is informational and does not guarantee
  which provider the harness uses.
- **Codex Fast**: The former `JCODE_OPENAI_SERVICE_TIER=priority|off` per-turn
  setting has no SDK equivalent. EHT cannot guarantee OpenAI priority-tier
  behavior or preserve the old Fast toggle semantics.
- **Model**: The SDK can change a session's model; changes take effect on a
  subsequent turn. `/model` takes a model spec, `<id>` or `<id>:<effort>`.
- **Reasoning**: EHT applies the reasoning effort through the SDK's session
  API. Supported values depend on the provider and model; changes affect future
  work, not an already-running turn. A turn uses the first of: your choice in
  this Session (`/effort` or Shift-Tab), the `:<effort>` of the model spec in
  use, `models.reasoning_effort`, the provider's default. A choice holds across
  model switches and fallback; `/model <id>:<effort>` replaces it. Subagents,
  workflow agents and the advisor take only the `:<effort>` of their own model
  spec (a subagent without `models.subagent`: of the parent's), never your
  choice or `models.reasoning_effort`. Going back to the default with nothing
  configured clears an override jcode holds only on the Claude and OpenAI
  providers. On another or unknown provider EHT keeps the current effort and
  says so; choose `none` instead.

## Configuration

EHT reads `$XDG_CONFIG_HOME/eht/config.yaml` (default `~/.config/eht/config.yaml`)
and then `<workspace>/.eht/config.yaml`; a Workspace value replaces the user
value field by field. Unknown keys and mistyped values are errors. The
workspace file is a read-only input like `.eht/workflows/` and `.eht/plugins/`:
EHT never writes into `<workspace>/.eht`. Its own state — the session index,
skill runs, workflow journals — lives under `$XDG_STATE_HOME/eht` (default
`~/.local/state/eht`), and saving a workflow from the `/workflows` view writes
`~/.config/eht/workflows/`.

Every field is documented for AI agents in the
[`eht-config` skill](skills/eht-config/SKILL.md); install it with
`npx skills add smartcrabai/eht --skill eht-config`.

```yaml
models:
  default: claude-opus-4-5:low # model for new Sessions, optionally :<effort>
  fallback: [gpt-5.5]          # models a failing turn continues on
  subagent_fallback: [gpt-5.5:low] # the same for children; unset: fallback, []: never
  reasoning_effort: high       # for specs without :<effort>
ui:
  visibility:                  # hidden|rolling|full
    tool_call: rolling
    user_output: rolling
    thought: hidden
    rolling_max_lines: 50
```

List models of another provider in `models.fallback`: jcode holds a
rate-limited provider for some minutes and fails all of its models.

Subagents and workflow agents fall back too, on `models.subagent_fallback`, or
on `models.fallback` when that is unset; `[]` keeps them on their model. The
rules are the Session's, with one difference: a child that already showed text
or ran a tool continues without asking, in the same child session, and is never
given its task again. A child on a named profile needs the connection prefix to
reach another provider (`claude-api:claude-sonnet-4-6`): a bare id stays on
that profile. A model that failed is skipped by children and the
Session alike for 30 minutes.

Every model in `models.*` and `routing.candidates` may end in `:<effort>`
(`none|minimal|low|medium|high|xhigh|max`), as in `claude-opus-5-6:low`. Colons
that belong to an id stay (`claude-api:sonnet`, `openai/gpt-5:free`,
`llama3:8b`); anything else after the last `:` is an error. `my-proxy:model`
needs a `[providers.my-proxy]` table in jcode's `config.toml`.
For an id that would be read wrongly, use
`{model: "...", reasoning_effort: low}`, where `model` is verbatim.
`routing.jev` is an OpenRouter id and is always verbatim. Jev sees each
candidate as written (`id:effort`), so one model can be offered at two efforts.

## Telemetry

EHT exports logs, traces, and metrics over OTLP **only when some `OTEL_*`
environment variable is set**. Without one, nothing leaves the machine; logs
go to `$XDG_STATE_HOME/eht/eht.log` (default `~/.local/state/eht/eht.log`;
filter with `RUST_LOG`) because the UI owns the terminal.

```sh
OTEL_SERVICE_NAME=eht \
OTEL_EXPORTER_OTLP_ENDPOINT=https://collector.example:4318 \
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $TOKEN" \
cargo run
```

- Transport: `http/protobuf` only (gRPC is not compiled in).
- `OTEL_SDK_DISABLED=true` turns export off; `OTEL_{TRACES,METRICS,LOGS}_EXPORTER=none`
  turns off one signal. `service.name` defaults to `eht`.
- Metrics include `eht.turn.count`, `eht.turn.duration`,
  `eht.session.created`, `eht.tool.calls`, and `eht.tool.duration`. The former
  `mcp-bridge` subprocess and `eht.mcp.requests` metric are removed.
- Prompt text, answers, and tool arguments are not recorded as EHT telemetry.

## Usage

```sh
eht [workspace]            # default: the current directory
eht --continue [workspace] # reopen the most recent Session of that workspace, with its transcript
eht --resume <id> [workspace]  # reopen one Session by id (no id: lists ids and exits)
```

EHT opens straight into one Session on one screen — a new one is created at
launch (Claude Code style), so `/new` is only needed to replace it.
`/mode interactive|plangoal` switches the Session mode, `/help` lists every
command. In PlanGoal mode turns are
read-only planning rounds on the plan model until you approve a presented
plan; the approval starts a SKILL.state run that drives itself to done. With
`modes.quint` or `modes.alloy` in `config.yaml`, planning first requires a
formal spec: EHT verifies it and shows the rendered state machine (Quint) or
the verified source (Alloy) in the browser for your approval or revision
feedback. `modes.finish` lists shell commands (the test run) that must pass
before a SKILL.state run may report done — red output goes back to the model
with a bounded retry budget. The model can delegate self-contained subtasks to
`eht_subagent` child sessions (`models.subagent`, capped at two concurrent
children); cancelling the parent turn cancels its children. Without
`models.subagent`, they and workflow agents without a `model` option run on the
Session's `/model`. With
`models.advisor` set, a read-only advisor reviews the plan before approval and
the work before completion — reference only, never blocking. If the advisor
fails, one line on screen names its model spec and the kind of failure (model
not available, authentication, rate limit, timeout or other). It shows again
in that Session only when the model or the kind changes, or after the advisor
has answered in between. With
`routing.candidates` and `OPENROUTER_API_KEY` set, one Jev classification picks
each skill run's model before it starts (paid per call, opt-in only); failure
keeps the default. `hooks.pre_tool`/`hooks.post_tool` mirror jcode's hook
contract for the custom tools EHT executes itself: gates block or rewrite,
observers are fire-and-forget, failures fail open. `ultracode` in a prompt
drives dynamic workflows (ADR-0025): model-written JavaScript with concurrent
`agent()` subagents on rquickjs, deterministic, user-approved before running,
resumable after restarts. `deep-research` is built in.

### Terminal view and keys

The screen has a startup heading, a borderless transcript, a prompt composer,
and a status footer. The transcript shows prompts, replies, inline cards, and
tool calls with their status, elapsed time, and foldable result details. While
EHT is working, a line above the composer area shows elapsed time, the
interrupt key and the current SKILL.state step when available. Input entered
meanwhile waits below that line as `↳ queued for next step: …`. The footer shows
the model, reasoning effort, mode and workspace. An effort without a note was
chosen with `/effort` or Shift-Tab; `(model spec)` marks the `:<effort>` of the
model in use, `(config default)` the one from `models.reasoning_effort`, and `default effort` is the provider's own. A narrow footer says
`(spec)`, `(config)` and `inter`. For recognized Anthropic and OpenAI
providers, it also estimates remaining context when token usage and a nonzero
effective context budget are available. On the right it shows the status and the
keys `Ctrl-E expand` during a turn and `? help` while the message box is empty.
If they do not all fit, only the status stays.

```text
eht 0.1.1 · new session in ~/demo
gpt-4.1-mini · default effort    /help commands · eht --continue resumes
› make the greeting friendlier and run the tests

• I will look at the greeting first.

● read src/greet.rs  3 lines · done 0.1s
● edit src/greet.rs  +1 -1 · done 0.2s
     1  fn greet() {
     2 -    println!("hello");
     2 +    println!("good morning");
     3  }

• The greeting is changed. Now the tests.

● bash cargo test · running 2.1s
  └ test case_1 ... ok
    test case_2 ... ok
⠋ Working (4s · Esc to interrupt)
↳ queued for next step: also update the changelog
────────────────────────────────────────────────────────────────────────
  questions, permission requests and /workflows open here
────────────────────────────────────────────────────────────────────────
› Message eht  ( / commands · @ files )
────────────────────────────────────────────────────────────────────────
gpt-4.1-mini · default effort · interactive · ~/demo  running · Ctrl-E expand · ? help
```

A collapsed tool block shows the line count of a read, the changed lines of
an edit, or the latest output of a running command. Ctrl-E shows the stored
output of every tool as it is. After a failed turn, Up in the empty composer
recalls the message.

`/login`, `/logout` and `/auth` are described under
[Signing in from the chat](#signing-in-from-the-chat).

`/model`, `/effort`, `/mode`, `/plan` and `/show` without an argument open a
list of their arguments; `/show` asks for the category and then the mode. The
`/model` list holds the models of the logged-in providers, then the models of
your own jcode provider profiles, and marks the current one. The latter are the
`[[providers.<name>.models]]` entries of jcode's user config
(`$JCODE_HOME/config.toml`, by default `~/.jcode/config.toml`), listed as
`<name>:<id>`; only the names and ids are read. If that file cannot be read or
is invalid, the rest of the list is shown with the reason. If the list cannot be
loaded, EHT says why and leaves `/model ` in the composer for typing a name. `/new`, `/open` and the other commands work as before.

Questions, approvals and permission requests share a non-modal bottom dock
with `/workflows` and these lists.
The dock sits above the composer without covering the transcript. Switch
back to the composer to type prompts or commands while the dock stays open.

| Focus | Keys |
| --- | --- |
| Anywhere | While suggestions, a question, a permission request, `/workflows`, an argument list or a login is open, Tab / Shift-Tab move the focus forward / backward through the composer and open panes (in the suggestion list, Tab completes). With nothing open, Tab switches the Session between `interactive` and `plangoal`, and Shift-Tab steps the reasoning effort through default, low, medium, high and back to default (any other level goes to default). Neither touches the message or `config.yaml`. Page Up / Page Down and the mouse wheel scroll the transcript, and End returns to its latest line. Ctrl-C interrupts the active turn (keeping the composer draft) or, when nothing runs, clears the draft; a second Ctrl-C within 2 seconds quits. Ctrl-E toggles folded output, and Ctrl-D quits when both the composer and question-answer buffers are empty. Quitting restores the terminal, then waits up to 2 seconds for jcode to take the cancellation of a running turn. |
| Composer | Enter submits a prompt or command. `?` in an empty message shows the same help as `/help`; anywhere else it is text. Ctrl-J inserts a newline. Up / Down move between lines, then through earlier inputs. In the open suggestion list of `/` commands or `@` files, Up / Down select, and Tab completes. Enter runs the selected command, or completes it if it still needs an argument; a command that has a list opens it. Esc closes that list, or else interrupts the active turn. |
| Argument list | Up / Down select, typing narrows the list (words are space separated and all must match, in the name or the provider), Enter applies the choice, and Esc closes it without interrupting the turn. Ctrl-C closes it and acts as a first press. A question or permission request that arrives leaves the keys on the list; press Tab to answer it. |
| Login or logout | Esc or Ctrl-C cancels it without interrupting the turn. `y` accepts a `[y/N]` question; `n` or Enter declines. Enter submits the hidden input, Ctrl-U clears it, Ctrl-Y copies the sign-in URL, and Up / Down scroll. |
| Question or approval | Up / Down select an option or scroll a question without options. Shift-Page Up / Shift-Page Down scroll the question pane. Enter submits the selection or a typed answer. `1` through `9` send the corresponding option immediately when the question-answer buffer is empty, even with a composer draft. |
| Permission request | As above, with Allow, Allow always and Deny, and without typed answers. It does not take the focus from a composer draft; press Tab to answer it. |
| Workflows | Up / Down select or scroll. Enter / Right drill down or expand agent detail. Left / Esc go back, and Esc closes the pane at the run list. `j` / `k` scroll agent detail, `f` cycles the agent filter, `p` pauses or resumes the run, `s` saves its script, `x` stops the run or selected agent, and `r` restarts the selected agent. |

Input entered while a turn runs goes to the model at its next opportunity. If
the installed jcode cannot report that, EHT keeps the input and sends it after
the turn. An interrupt or an error puts input the model has not received back
into the composer, before the current draft.

Notes on terminals:

- Ctrl-J is the reliable newline key. Shift-Enter works only in terminals that
  report it separately from Enter.
- EHT captures the mouse for the wheel. To select text by dragging, hold Shift,
  or Option in some macOS terminals. `/copy` copies the latest response.
- `/copy` uses OSC 52, so the terminal must allow it. In tmux it depends on the
  `set-clipboard` option.

## terminal-browser

With [`terminal-browser`](https://github.com/zenbu-labs/terminal-browser) on
`PATH`, question pages also open in a split browser pane (`terminal-browser
open --split right`) served by EHT's loopback-only page server; answering in
either place closes both. `/browse` reopens the focused Session's latest HTML
or plan card there. The pages live behind a per-process token in the URL path
on an ephemeral `127.0.0.1` port and never leave the machine. Without the
binary the TUI dock alone serves questions, and the browser pane shares the
terminal — closing it redraws the TUI.

## Development

```sh
cargo run -- [workspace]
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/e2e.sh   # end-to-end, without network (AGENTS.md)
```

`tests/formal/workflow.qnt`, `tests/formal/tui_session.qnt`,
`tests/formal/skills.qnt`, `tests/formal/loop.qnt` and `tests/formal/monitor.qnt` are also replayed against the implementation; this needs Node.js 22:

```sh
cd tests/formal
npm ci
npm run mbt
```

## Build

```sh
cargo build --release   # target/release/eht
```

## License

EHT is licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
Third-party attribution for code ported from cruise is preserved in
[NOTICE](NOTICE).
