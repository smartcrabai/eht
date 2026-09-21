# EHT

A desktop GUI app. It operates the coding agent jcode and provides its own UX,
including HTML generation, questions, and Plan Mode.

## Language

**Provider**: A concrete provider id reported by `jcode auth status --json`.
EHT adds synthetic `auto` as the unspecified selection. Concrete provider ids
are passed to jcode with `-p`; `auto` omits `-p` so jcode selects an
authenticated provider.
_Avoid_: SDK, agent, tool, backend

**Session**:
A single conversation thread. Only the native format stored by jcode at
`$JCODE_HOME/sessions/<id>.json` is the conversation's source of truth; EHT keeps
its id as a reference and resumes with `--resume`. Because EHT uses jcode's own
home, the same Session can be resumed from both EHT and a plain `jcode --resume`
on the CLI. _Avoid_: chat, thread, conversation

**Workspace**:
A project directory opened in EHT. It is used as `-C` when launching jcode and
is also where the Session index (`.eht/sessions.json`) is stored.
_Avoid_: project, folder

**Session Status**: サイドバーに表示されるSessionの実行状態:
Running(実行中)/WaitingForInput(質問・承認待ち)/Idle(入力待ち)/Error(異常終了)。
_Avoid_: セッション状態(表記揺れ)

**EhtTool**:
A definition of an EHT-specific tool consisting of
name/description/inputSchema/handler (the three tools for HTML generation,
questions, and Plan presentation). Through the Tool
Bridge, it appears to the model as the MCP tool `mcp__eht__<name>`. _Avoid_:
custom tool, ToolSpec (old name)

**Tool Bridge**:
A Unix domain socket server running inside the app process. It receives
`tools/call` from the stdio
MCP server that jcode launches (the app executable relaunched as
`<exe> mcp-bridge`), runs the EhtTool handler, and reflects the result in the
UI.
_Avoid_: RPC server, IPC (avoid the generic terms when referring to this concept)

**jcode Home**: The home jcode itself resolves: `$JCODE_HOME` when that variable
is set and non-empty, otherwise `~/.jcode`. It stores `mcp.json`, credentials,
and session files. EHT reads and writes this home but never sets `JCODE_HOME`,
so it is shared with the user's own jcode.
_Avoid_: config directory, home directory

**Capability Flags**:
`supportsNativePlanMode` is false, while `supportsMidSessionModelSwitch` and
`supportsPerToolDisable` are true. These are fixed backend constants, not
per-Provider declarations, and the UI uses them to determine its behavior.
_Avoid_: フィーチャーフラグ

**Plan Mode** (EHT-specific): A planning UX that standardizes plan presentation
through EHT's own Plan tool (HTML output + a five-choice menu). During planning,
jcode is forced to remove write tools with `--tool-profile
minimal` and `--disabled-tools`. _Avoid_:
plan mode (variant). It is distinct from the Plan/Act permission mode provided
by jcode and must not be confused with it.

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
