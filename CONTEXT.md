# EHT

A terminal UI. It operates the coding agent jcode and provides its own UX,
including HTML generation, questions, and Plan Mode.

## SKILL.state

仕様 P（不変）・状態 Σ・観測 O だけをモデルに渡す長時間実行プロトコル
（arXiv:2608.26263、ADR-0017）。1 ステップ = 1 jcode ターン。ターン末は
`eht_state_update` で RFC 7396 patch と status（continue/done/blocked）を
返す。検証を通らない patch は Σ を変えない。履歴はステップごとに消去する。

# Language

**Provider**: A jcode provider reported as authenticated by
`jcode --no-update auth status --json`. The SDK's provider catalog is not an
authenticated-status report, and SDK session creation has no provider-binding
field; an authenticated provider is not a guarantee of the provider used for a
new session. _Avoid_: selected Provider (unless binding is verified)

**Session**:
A conversation thread identified by jcode's native session id. EHT stores that
id as `nativeRef` in `sessions.json` under
`$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default
`~/.local/state/eht/...`) and uses SDK
`attach_session` to reconnect through the shared jcode runtime. Reattachment of
an EHT-created SDK session after an EHT restart was verified against jcode
v0.88.0. Attaching existing CLI-created sessions from EHT and using plain
`jcode --resume` remain unverified.
_Avoid_: chat, thread, guaranteed CLI-compatible session

**Workspace**:
A project directory opened in EHT. The SDK uses it as the session's
`working_dir`; EHT stores its Session index in `sessions.json` under
`$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default
`~/.local/state/eht/...`) and never writes into `<workspace>/.eht`.
_Avoid_: project, folder

**Session Status**: サイドバーに表示されるSessionの実行状態:
Running(実行中)/WaitingForInput(質問・承認待ち)/Idle(入力待ち)/Error(異常終了)。
_Avoid_: セッション状態(表記揺れ)

**EhtTool**:
An EHT-specific tool definition (HTML generation, questions, Plan
presentation, or a monitor), registered through the SDK for an EHT session. These tools are
available only inside the EHT sessions to which they are configured, not in a
plain jcode TUI session. _Avoid_: app-wide MCP tool

**Session tool configuration**:
The SDK's session-scoped enabled/disabled tool configuration and custom tool
definitions. It is held in memory and must be reapplied after attach or
reconnect and before turns; EHT does not register its tools in
`$JCODE_HOME/mcp.json`.

**jcode Home**: The home jcode itself resolves: `$JCODE_HOME` when that variable
is set and non-empty, otherwise `~/.jcode`. EHT and the SDK use the user's
shared jcode runtime and home. EHT never sets `JCODE_HOME`, creates an
EHT-owned home, or writes an EHT MCP server registration to `mcp.json`.
_Avoid_: config directory, isolated EHT home

**Capability Flags**: The connected jcode runtime must advertise `session_tools`
(available in `jcode >= 0.88.0`). Backend capabilities reflect the SDK
integration, including session model switching and per-tool configuration.
They do not imply provider selection or native Plan Mode support; those remain
distinct limitations.
_Avoid_: Provider-specific guarantee

**Monitor** — a command `eht_monitor` runs after the user allowed it, whose
output lines wake the model, under a deadline and notification caps (ADR-0034).

**Woken turn** — a turn jcode starts while EHT is idle, when a background
command ends; EHT listens for it only while such a task is pending and the
tools it configured hold (ADR-0035).

**Workflow** — model-written JavaScript orchestrating concurrent subagents
through `eht_workflow` (ADR-0025); deterministic, approved before running,
resumable, started by the `ultracode` magic word or a saved workflow name.

**Hook** — a YAML-configured gate (`pre_tool`) or observer (`post_tool`)
around EHT-executed custom tools, contract-compatible with jcode's HOOKS.md
(ADR-0024); gate failures fail open.

**Routing** — one opt-in Jev classification at skill-run start picks the
run's model from `routing.candidates` (ADR-0023); failure never blocks.

**Advisor** — a read-only child session on `models.advisor` invoked before
plan approval and before completion; reference-only, failure never blocks
(ADR-0022).

**Subagent** — a child SDK session with its own model for self-contained
subtasks, spawned through `eht_subagent`; capped, cancelled with the parent,
no swarm (ADR-0021).

**Finish gate** — `modes.finish` shell commands must pass in the workspace
before a SKILL.state run may complete (ADR-0020).

**Spec approval** — with `modes.quint`/`modes.alloy`, PlanGoal planning
requires a verified formal spec approved by the user (diagram PNG for Quint,
source for Alloy) before the plan (ADR-0019).

**Session Mode** — `interactive` (default) or `plangoal`; the latter adds a
read-only planning phase on the plan model until the user approves a plan,
which starts a SKILL.state run (ADR-0018).

**Plan Mode** (EHT-specific): A planning UX that standardizes plan
presentation through EHT's Plan tool (HTML output + a five-choice menu). The
SDK has no `minimal` tool profile, so Plan Mode uses an explicit safe enabled
allowlist, applies the write-tool denylist (including `replace`), and verifies
the result with `list_tools`; parity with the former CLI profile is not
claimed. Normal turns leave the enabled allowlist unset, preserving runtime
defaults. In-memory configuration is reapplied after attach/reconnect and
before turns. It is distinct from jcode's own Plan/Act permission mode.
_Avoid_: unverified CLI-profile parity

**Magic Word**: Keywords in prompts (exactly "ultracode", "ultrathink",
"orchestrate",
"workflowz"). They are visually highlighted on input based on a hardcoded list
and cannot be added or changed through configuration.
_Avoid_: マジックキーワード, トリガーワード

**Grid Block**: HTML生成ツールに渡す1つのコンテンツ領域。開始座標(0-indexed,
左上原点)・横グリッド数・縦グリッド数・コンテンツタイプ・内容で構成される。
_Avoid_: セル, パネル

**Visibility Mode**: Tool
Call/ユーザー向け出力/思考の3カテゴリそれぞれに独立して設定できる表示制御の状態:
Hidden(非表示)/Rolling(最大行数超で折りたたみ、展開可能、ディスクには全量保存)/Full(全て表示)。
_Avoid_: 表示モード
