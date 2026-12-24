# Folder trust

**Status: Accepted.**

jcode starts every MCP server in a session's working directory
(`.jcode/mcp.json`, `.mcp.json`, `.claude/mcp.json`) without approval
([jcode#1176](https://github.com/1jehuang/jcode/issues/1176)), and the SDK
cannot create a session without them. EHT also runs the hook and finish
commands of the workspace's `.eht/config.yaml`. So EHT does not open a folder
that carries commands until the user approves them.

The folder's config also replaces the user's value by value, so it could turn
off a check the user set in their own config: `hooks: {pre_tool: []}` removes a
gate without carrying any command. EHT asks about that too, naming each check:

- a `hooks.pre_tool`, `hooks.post_tool` or `modes.finish` command of the user
  that the merged config no longer has;
- a `hooks.pre_tool_timeout_ms` lower than the user's (default 5000) while the
  user has a `pre_tool` hook, since a hook that times out lets the call through;
- `modes.grilling`, `modes.quint` or `modes.alloy` turned from `true` to
  `false`;
- `modes.default` turned from `plangoal` to `interactive`.

Models, routing and UI settings are choices, not checks, and are not asked
about. A new config field that turns a check on has to be added to this list.

- The check runs before anything that starts or contacts the runtime, and again
  before every session create or attach and every turn, including child
  sessions, skill-run steps and `/open`.
- An approval binds the canonical workspace path to a SHA-256 of the four files
  and, if the folder turns any of the user's checks off, to a hash of the user's
  values for those checks. A change of either asks again; other edits of the
  user config do not. It is stored in `$XDG_STATE_HOME/eht/trust.json`, and a
  damaged record trusts nothing. The config that is used is merged from the very
  user and folder contents that were checked.
- With an invalid user config, what a folder turns off cannot be told. No turn or
  session starts then, and a transcript still resumes if the four files are as
  approved.
- Every MCP entry counts, disabled ones too, since they can be connected by
  name. A file that cannot be read or exceeds 1 MiB refuses the folder. A file
  that does not parse is reported as holding nothing; the parser accepts at
  least what jcode 1.11.7 accepts.
- The daemon loads the MCP config of its own start directory for all sessions,
  so EHT starts `jcode serve` and `jcode api-bridge` itself, in
  `<state_root>/runtime-cwd`, instead of through the SDK's `ensure_runtime`.
  The SDK's offer to upgrade a running daemon to a bundled binary goes with it.

`tests/formal/trust.qnt` models the rule that a session or turn only starts with
approved content and approved removals of checks.

## Limits

- Plain `jcode` is unaffected.
- A model can rewrite these files and reload MCP in the middle of a turn. It
  already has `bash`.
- The daemon reads the files after EHT checked them; a write in between is not
  seen.
- A daemon that someone else started inside an untrusted directory already holds
  its servers.
- The approval covers command lines, not the programs and scripts they run.
- On non-Unix systems the runtime is still started by the SDK, in EHT's current
  directory.
