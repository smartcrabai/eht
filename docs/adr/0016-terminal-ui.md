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

HTML output (plans, grid blocks) is shown as text until terminal-browser
support renders it (planned). Releases ship the `eht` binary as a tarball; the
signed `.dmg`, AppImage, and deb bundles end with the GUI.
