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
Both restore the transcript from the daemon's history (`get_history`) through
the same events as live output, within the same size limit. That history has no
tool durations and marks a failed tool only by its `Error: ` text.
`/new` replaces the current Session instead of adding to a list.

The screen stacks a two-line heading, a borderless scrolling transcript, an
optional working line, the bottom dock, a prompt composer, and a one-line
footer. The heading names the version, whether the Session is new or resumed,
the workspace, the model and the effort. The home directory is `~`. The
transcript uses `›` for prompts, `•` for replies, `●` for tools, and `✗` for
failures, so color is not the only cue. Each call has one tool block with a
short label, state, elapsed time, and result details subject to `/show` and
output folding. While collapsed, a read shows only its header with the line
count, an edit its counts and numbered changed lines, and a running command its
latest output lines. These come from a digest of the whole output, because a
block stores only its first 2 KiB; Ctrl-E and `/show tool full` show that
stored output as it is. Failed calls show their error. Unified diff additions
and deletions use green and red foregrounds only. Blank lines separate turns, a
message from its answer, and tool blocks from the text around them. Plan and
purple HTML cards stay inline. The working line shows a spinner, elapsed time,
`Esc to interrupt`, and SKILL.state progress when available. Input the model
has not received yet is directly below it as `↳ queued for next step: …`, one
row each and at most three rows. After a failed turn, a hint says that Up
recalls the message. The footer keeps model, reasoning effort, plan mode when
active, and workspace on the left, with short status on the right. Key hints
follow the status, or stand alone when idle: `Ctrl-E expand` during a turn, and
`? help` while the message box has the focus and is empty, because only then
`?` opens the help. If the hints would shorten the left side, the status stays
alone. It estimates remaining context for recognized Anthropic and OpenAI
providers when token usage and a nonzero effective context budget are
available, as `N% context left`; below 70 columns the word `left` gives way to
the status.

Questions, workflow confirmations, spec approvals, permission requests, and
`/workflows` use
scrollable panes in a non-modal bottom dock (owner e11211: モーダルで他操作を止めない).
The dock takes at most half the screen height above the composer rather than
covering the transcript. Tab and Shift-Tab cycle focus forward and backward through the
composer, workflows, argument list, and question panes that are open. Typing is routed to
the focused pane, so return to the composer to send prompts or commands.
Page Up, Page Down, and the wheel scroll the transcript in any focus, and End
returns to its tail. Ctrl-E toggles folds without revealing hidden categories,
and Ctrl-D quits when both the composer and question-answer buffers are empty.

The first Ctrl-C interrupts a turn that runs or whose prompt is on its way, and
keeps the composer draft; with no turn it clears the draft. It never quits, but
shows "Press Ctrl+C again to exit". A second Ctrl-C within 2 seconds quits; any
other key, a paste, or the 2 seconds passing makes the next one a first press
again. Every way of quitting restores the terminal first and then waits up to 2
seconds until jcode has taken the cancellation of each running turn
(`tests/formal/quit_ctrl_c.qnt`).

`/model`, `/effort`, `/mode`, `/plan`, and `/show` without an argument open a
list of their arguments in the dock (`tests/formal/choice_list.qnt`). The list
takes the keys and keeps them when a question or permission request arrives, so
that the Enter meant for the list cannot answer or grant it. Another Session
closes it, and a model list that arrives after that or after Esc is dropped.
The models come from the routes of `get_runtime_info`, because `list_models`
names no provider; a route is kept when it is available and `jcode auth status`
does not report its login as logged out.

In the composer, Enter submits, Ctrl-J (or Shift-Enter where the terminal
reports it) inserts a newline, and Up and Down move between lines and then
through the last 100 inputs. Typing `/` or `@` opens a list of commands or
workspace files, which Tab completes and Esc closes. Enter runs the selected
command. If that still needs an argument, Enter completes it instead, and if an
argument is already there, it runs as typed. Otherwise Esc interrupts the
active turn. In a pane Esc belongs to that pane.

Input entered during a turn goes to the daemon as a soft interrupt with a
client id and counts as delivered on the matching `SoftInterruptInjected`.
Without the bridge's `soft_interrupt_ids` capability it waits in EHT until the
turn ends. When a turn finishes, input still pending is the prompt of the next
turn. On an interrupt or an error it returns to the composer, in order and
before the draft. EHT first withdraws it from the daemon by id, so every
accepted input is in exactly one of pending, delivered, or returned
(`tests/formal/tui_session.qnt`; CI replays its traces with real key presses
against the app and a fake daemon). If the daemon cannot say whether it used an
input, EHT returns it, because the user can still delete it.

Permission requests of the daemon are questions with the fixed options Allow,
Allow always, and Deny. They share the question's state transitions, but the
answer goes to jcode, the browser page does not serve them, and they end with
their turn. They take no typed text and leave the focus on a composer draft, so
the next key of someone who is typing cannot grant a permission. Child sessions
cannot ask the user; their requests are not shown.

The UI captures the mouse for the wheel, so selecting text by dragging may need
Shift or Option. `/copy` sends the latest response through OSC 52; the terminal
does not confirm it, and in tmux it depends on `set-clipboard`.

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
`tool.question`, `tool.question.answered`, `tool.question.cancelled`,
`tool.plan`, `tool.html`, `plan.mode`, `history`, `input.delivered`,
`input.returned`) travel over an in-process channel to the UI thread, and user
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

On a Rex terminal with a local `terminal-browser`, the first visible completed
response opens one separate right-hand preview without moving input focus.
The preview shows completed responses only and updates in place. A pending
question holds updates; switching sessions or hiding output clears the page.
Closing the preview or losing its connection disables it until EHT restarts.
The terminal transcript and `/browse` are unchanged. The preview has no
answer route and does not run HTML supplied by the model.

Releases ship the `eht` binary as a tarball; the signed `.dmg`, AppImage, and
deb bundles end with the GUI.
