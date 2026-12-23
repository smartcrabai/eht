# Replace the Tauri GUI with a terminal UI

**Status: Accepted.** Supersedes ADR-0010.

EHT runs as a terminal UI (`eht [workspace]`, ratatui on crossterm) instead of a
Tauri v2 window. The owner chose a memory-lean, terminal-native agent built on
jcode, and removed the GUI rather than maintaining two front ends. The idle
memory target is 50 MB resident.

The TUI is single-session, Claude Code style (owner e11211): launching opens
one Session directly on one screen — a fresh one created in the background at
startup, no `/new` needed, and no session-list sidebar. `--continue` reopens
the most recent Session of the workspace, `--resume <id>` one picked Session
(matching Claude Code's `--continue`/`--resume`; the bare `--resume` picker is
not ported — without an id EHT lists the workspace's Session ids and exits).
`/new` replaces the current Session instead of adding to a list.

The screen stacks a version/workspace heading, a borderless scrolling
transcript, an optional working line, the bottom dock, a prompt composer,
and a one-line footer. The transcript uses `›` for prompts, `•` for replies,
`●` for tools, and `✗` for failures, so color is not the only cue. Each call
has one tool block with a short label, state, elapsed time, and result details
subject to `/show` and output folding. Unified diff additions and deletions
use green and red foregrounds only. Plan and purple HTML cards stay inline.
The working line shows a spinner, elapsed time, the Ctrl-C hint, and
SKILL.state progress when available.
The footer keeps model, reasoning effort, plan mode when active, and workspace
on the left, with short status on the right. It estimates remaining context
for recognized Anthropic and OpenAI providers when token usage and a nonzero
effective context budget are available.

Questions, workflow confirmations, spec approvals, and `/workflows` use
scrollable panes in a non-modal bottom dock (owner e11211: モーダルで他操作を止めない).
The dock takes at most half the screen height above the composer rather than
covering the transcript. Tab and Shift-Tab cycle focus forward and backward through the
composer, workflows, and question panes that are open. Typing is routed to
the focused pane, so return to the composer to send prompts or commands.
Page Up and Page Down scroll the transcript in any focus. Ctrl-C interrupts
the active turn, Ctrl-E toggles folds without revealing hidden categories,
and Ctrl-D quits when both the composer and question-answer buffers are empty.

In the question pane, Up and Down select an option or scroll a question without
options. Shift-Page Up and Shift-Page Down scroll the question pane. Enter sends
the selection or a typed answer, and keys `1` through `9` send available numbered
options immediately when the question-answer buffer is empty, even with a
composer draft. In workflows, Up and Down select or
scroll, Enter or Right drills down or toggles agent detail, and Left or Esc
goes back. Esc at the run list closes the pane. In agent detail `j` and `k`
scroll, and in the agent list `f` cycles the filter. With a run selected,
`p` pauses or resumes it and `s` saves its script. `x` stops the run from the
run or phase list, or stops the selected agent from the agent list or detail.
`r` restarts the selected agent from the agent list or detail.

`EhtApp` stays UI-agnostic: its push events (`sessions`, `stream`,
`tool.question`, `tool.question.cancelled`, `tool.plan`, `tool.html`,
`plan.mode`) travel over an in-process channel to the UI thread, and user
actions call `EhtApp` from worker threads because several calls block. Logs go
to `$XDG_STATE_HOME/eht/eht.log` because the UI owns the terminal.

Questions, HTML cards, and plan cards are additionally served by a loopback-only
HTTP server (`src/browser.rs`) behind a per-process token in the URL path,
opened with `terminal-browser open --split right` when the binary is on `PATH`
(owner answer 4). Answers posted from the browser complete the same pending
question as the TUI dock; `tool.question.answered` removes the question, and
`/browse` reopens the focused Session's latest card. The browser pane shares
the terminal with the TUI, an accepted UX cost. The dock remains the fallback.
Cards render as transcript text either way.

Releases ship the `eht` binary as a tarball; the signed `.dmg`, AppImage, and
deb bundles end with the GUI.
