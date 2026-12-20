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
`/new` replaces the current Session instead of adding to a list, and
`Esc` closes an open workflow panel instead of switching focus away.

Overlays are non-modal (owner e11211: モーダルで他操作を止めない). Keyboard
focus is explicit — input, `/workflows` panel, question popup — and Tab
cycles it through the open surfaces. Keys outside a surface's own bindings
are still handled globally or by the input line, so typing, scrolling,
Ctrl-C/Ctrl-E/Ctrl-D, and commands keep working while a panel or question is
open.

`EhtApp` stays UI-agnostic: its push events (`sessions`, `stream`,
`tool.question`, `tool.question.cancelled`, `tool.plan`, `tool.html`,
`plan.mode`) travel over an in-process channel to the UI thread, and user
actions call `EhtApp` from worker threads because several calls block. Logs go
to `$XDG_STATE_HOME/eht/eht.log` because the UI owns the terminal.

Questions, HTML cards, and plan cards are additionally served by a loopback-only
HTTP server (`src/browser.rs`) behind a per-process token in the URL path,
opened with `terminal-browser open --split right` when the binary is on `PATH`
(owner answer 4). Answers posted from the browser complete the same pending
question as the TUI popup; `tool.question.answered` closes the popup, and
`/browse` reopens the focused Session's latest card. The browser pane shares
the terminal with the TUI — an accepted UX cost; the popup remains the
fallback. Cards render as transcript text either way.

Releases ship the `eht` binary as a tarball; the signed `.dmg`, AppImage, and
deb bundles end with the GUI.
