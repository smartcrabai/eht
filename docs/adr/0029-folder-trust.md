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

Commands run with the workspace as their current directory, so the folder
chooses what a relative program such as `./guard.sh` in the user's own config
means: its own file, or through a symlink any other program, such as `/bin/true`,
which lets every call through. EHT therefore also asks about such a program of a
hook or finish command, the user's or the folder's, and names each one. The
program is the first word as `hooks::parse_command` reads it, if it contains a
path separator and is not absolute. EHT follows it one entry at a time, and it
is asked about when an entry of the workspace is on the way and either

- it leads to a regular file, wherever that is, or
- a symlink of the workspace is on the way, whatever it leads to, nothing
  included. The prompt says that it is a link and where it leads.

A bare name, an absolute path, a missing file that no link of the workspace
leads to, and a path such as `../x` that never passes through the workspace are
not asked about.

- Whenever it asks, the prompt also names the project skills of the folder
  (`.jcode/skills`, `.agents/skills`, `.claude/skills`; callable names only, at
  most 50 from at most 200 files). Skills alone ask nothing and are no part of
  the approval: loading one runs nothing (ADR-0030).
- The check runs before anything that starts or contacts the runtime, and again
  before every session create or attach and every turn, including child
  sessions, skill-run steps and `/open`.
- An approval binds the canonical workspace path to a SHA-256 of the four files
  and, if the folder turns any of the user's checks off, to a hash of the user's
  values for those checks. A change of either asks again; other edits of the
  user config do not.
- For such a program the approval holds a hash of the command line, the
  resolved target path and, if the target is a regular file, its whole content.
  Hashing the content is the cheapest binding that cannot miss a replacement:
  size and modification time can be kept by whoever writes the file, and a git
  object id covers tracked files only. A target that a link leads to outside the
  workspace is bound too, so an update of that program asks again. The folder's
  own commands go into the hash of the four files, the user's into the second
  hash. A file that cannot be read, or exceeds 1 GiB, refuses the folder; the
  limit is high as compiled programs are large.
- The approval is stored in `$XDG_STATE_HOME/eht/trust.json`, and a
  damaged record trusts nothing. The config that is used is merged from the very
  user and folder contents that were checked.
- With an invalid user config, what a folder turns off cannot be told. No turn or
  session starts then, and a transcript still resumes if the four files, and the
  programs of its own commands that it chooses, are as approved.
- Every MCP entry counts, disabled ones too, since they can be connected by
  name. A file that cannot be read or exceeds 1 MiB refuses the folder. A file
  that does not parse is reported as holding nothing; the parser accepts at
  least what jcode 1.11.7 accepts.
- A folder whose MCP files together name more than 50 servers is refused, like a
  file over 1 MiB: jcode would start them all, and nobody checks a prompt that
  long. A name in two files counts once.
- The daemon loads the MCP config of its own start directory for all sessions,
  so EHT starts `jcode serve` and `jcode api-bridge` itself, in
  `<state_root>/runtime-cwd`, instead of through the SDK's `ensure_runtime`.
  The SDK's offer to upgrade a running daemon to a bundled binary goes with it.

`tests/formal/trust.qnt` models the rule that a session or turn only starts with
approved content, approved removals of checks and approved programs.

## Limits

- Plain `jcode` is unaffected.
- A model can rewrite these files and reload MCP in the middle of a turn. It
  already has `bash`.
- The daemon reads the files after EHT checked them; a write in between is not
  seen.
- A daemon that someone else started inside an untrusted directory already holds
  its servers.
- The approval covers command lines and the folder files they name as their
  program, not other files these read or run: arguments (`sh ./guard.sh`), a
  later part of a `modes.finish` shell line, a program spelled with `$PWD` or
  another expansion, and a bare name found through a relative `PATH` entry.
- On non-Unix systems the runtime is still started by the SDK, in EHT's current
  directory.
