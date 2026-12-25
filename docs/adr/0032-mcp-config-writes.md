# Writing the MCP config

**Status: Accepted.**

ADR-0015 had EHT leave the user's MCP configuration untouched. Browsing alone
(`/mcp`) then left the user to edit JSON by hand, so `/mcp add`, `remove`,
`enable` and `disable` now write it. EHT still registers no server of its own.

- Only an explicit operation writes: a typed command or a picked action. The
  model has no tool for it, and a line that `/loop` sends goes to the model.
- Two files are written: jcode's `mcp.json` (`$JCODE_HOME` or `~/.jcode`), and
  with `--scope project` the workspace's `.mcp.json`. Claude Code's files are
  never edited, and neither are `.jcode/mcp.json` and `.claude/mcp.json`.
- jcode merges Claude Code's and the project files over its own, so a user-file
  copy of such an entry would usually do nothing. EHT creates no override:
  `disable` and `enable` of an entry jcode does not use from the chosen file are
  refused, naming the file it does use.
- A file is written only if it parses as jcode reads it. Untouched entries and
  fields keep their text and order. The new content goes to a temporary file that
  is renamed over the old one, with mode 0600. A link is followed only within
  jcode's directory or the workspace.
- An `env` or header whose name contains `TOKEN`, `KEY`, `SECRET`, `PASSWORD` or
  `AUTHORIZATION` takes only `${VAR}` references. No message repeats a value, and
  a refused line is not kept in the composer's history.
- A project change alters what folder trust (ADR-0029) approved. EHT does not
  update the approval. It refuses every new session and turn there, `/new`
  included, until it was quit and run again and the user reviewed the folder, and
  its message says so.
- A change to the user file applies from the next `/new`. Running sessions are
  left alone.
- Before it creates a missing user file, EHT runs `jcode mcp list`: jcode imports
  Codex's servers only while that file is missing.

## Limits

- Secrets in command arguments and URLs are not detected.
- `${VAR}` is expanded by the jcode daemon, whose environment can differ from
  EHT's, which the warning about unset variables looks at.
- A writer outside EHT that changes the file between the read and the rename is
  overwritten.
