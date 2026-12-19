# Replace the Tauri GUI with a terminal UI

**Status: Accepted.** Supersedes ADR-0010.

EHT runs as a terminal UI (`eht [workspace]`, ratatui on crossterm) instead of a
Tauri v2 window. The owner chose a memory-lean, terminal-native agent built on
jcode, and removed the GUI rather than maintaining two front ends. The idle
memory target is 50 MB resident.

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
