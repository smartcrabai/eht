//! Renders the single-session transcript, bottom dock, composer and footer.

mod dock;

#[cfg(test)]
mod grids;

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::SessionView;
use crate::domain::visibility::{VisibilityProjection, apply_visibility};
use crate::event::digest::{DiffLine, DiffParser, DiffRow, DiffRowKind};
use crate::event::{ToolBlock, ToolState};
use crate::types::{ReasoningEffort, SessionStatus, VisibilityCategory, VisibilityMode};

use super::model::{EntryKind, Focus, Model, Suggestion};

pub fn draw(frame: &mut Frame<'_>, model: &Model) {
    let area = frame.area();
    let workflow = model
        .workflows
        .open
        .then(|| dock::workflows(model, area.width));
    let question = dock::question(model, area.width);
    let working = model.working();
    let heading_height = 2;
    let suggestions = model.suggestions();
    let suggestions_height = suggestion_rows(suggestions.len());
    let (composer, cursor) = model.input.layout(area.width.saturating_sub(2), true);
    let composer_height = u16::try_from(composer.len()).unwrap_or(u16::MAX) + 2;
    let queued = queued_lines(model, area.width);
    let queued_height = u16::try_from(queued.len()).unwrap_or(u16::MAX);
    let fixed_height = heading_height + queued_height + suggestions_height + composer_height + 3;
    let dock_limit = (area.height / 2).min(area.height.saturating_sub(fixed_height));
    let (login, login_height, dock_limit) = login_dock(model, area, fixed_height, dock_limit);
    let choices = dock::choices(model, area.width);
    let choices_height = choices.as_ref().map_or(0, |choices| {
        let shared = workflow.is_some() || question.is_some();
        let limit = if shared { dock_limit / 2 } else { dock_limit };
        choices.height(area.width).min(limit)
    });
    let dock_limit = dock_limit - choices_height;
    let (workflow_height, question_height) = match (&workflow, &question) {
        (Some(workflow), Some(question)) => {
            let question_height = question.height(area.width).min(dock_limit / 2);
            let workflow_height = workflow
                .height(area.width)
                .min(dock_limit - question_height);
            (
                workflow_height,
                question
                    .height(area.width)
                    .min(dock_limit - workflow_height),
            )
        }
        (Some(workflow), None) => (workflow.height(area.width).min(dock_limit), 0),
        (None, Some(question)) => (0, question.height(area.width).min(dock_limit)),
        (None, None) => (0, 0),
    };
    let [
        heading,
        body,
        work,
        queue,
        wf,
        ask,
        pick,
        sign_in,
        suggest,
        input,
        footer,
    ] = Layout::vertical([
        Constraint::Length(heading_height),
        Constraint::Min(1),
        Constraint::Length(u16::from(working.is_some())),
        Constraint::Length(queued_height),
        Constraint::Length(workflow_height),
        Constraint::Length(question_height),
        Constraint::Length(choices_height),
        Constraint::Length(login_height),
        Constraint::Length(suggestions_height),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .areas(area);
    draw_heading(frame, model, heading);
    draw_transcript(frame, model, body);
    if let Some((elapsed, step)) = working {
        const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let tick = usize::try_from((elapsed.as_millis() / 100) % SPINNER.len() as u128)
            .unwrap_or_default();
        let progress = step.map_or_else(String::new, |step| format!(" · SKILL.state step {step}"));
        frame.render_widget(
            Paragraph::new(format!(
                "{} Working ({}s · Esc to interrupt){progress}",
                SPINNER[tick],
                elapsed.as_secs()
            )),
            work,
        );
    }
    frame.render_widget(Paragraph::new(queued), queue);
    if let Some(workflow) = workflow {
        workflow.draw(frame, wf);
    }
    if let Some(question) = question {
        model.question_viewport.set(question.draw(frame, ask));
    }
    if let Some(choices) = choices {
        choices.draw(frame, pick);
    }
    if let Some(login) = login {
        login.draw(frame, sign_in);
    }
    draw_suggestions(frame, &suggestions, model.input.selected, suggest);
    draw_input(frame, model, composer, cursor, input);
    draw_status(frame, model, footer);
}

/// The login dock, its rows, and what that leaves of `dock_limit` to the other
/// docks. A sign-in URL wraps over many rows of a narrow terminal, so the login
/// takes what it needs and leaves one row of the transcript.
fn login_dock(
    model: &Model,
    area: Rect,
    fixed_height: u16,
    dock_limit: u16,
) -> (Option<dock::Dock<'_>>, u16, u16) {
    // The steps of `/mcp add` take the same place; only one is ever open.
    let login = dock::login(model, area.width).or_else(|| dock::mcp_add(model, area.width));
    let room = area.height.saturating_sub(fixed_height);
    let height = login
        .as_ref()
        .map_or(0, |login| login.height(area.width).min(room));
    (login, height, dock_limit.min(room - height))
}

fn draw_heading(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let session = if model.is_resumed() {
        "resumed session"
    } else {
        "new session"
    };
    let details = format!(
        " {} · {session} in {}",
        env!("CARGO_PKG_VERSION"),
        model.workspace_label()
    );
    let settings = heading_settings(
        status_model_name(model),
        &status_effort(model),
        usize::from(area.width),
    );
    let lines = vec![
        Line::from(vec!["eht".bold(), details.into()]),
        Line::from(settings).dark_gray(),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

/// The second line of the heading in `width` cells. The model's name matters
/// most, then the effort, then `/help`, then how to resume: each gives way
/// before one above it does.
fn heading_settings(name: &str, effort: &str, width: usize) -> String {
    const HINTS: [&str; 2] = [
        "    /help commands · eht --continue resumes",
        "    /help commands",
    ];
    let mut effort = format!(" · {effort}");
    if unicode_width(name) + unicode_width(&effort) > width {
        effort = short_effort(&effort);
    }
    // As in the footer, a long name is cut to 18 cells before the effort goes.
    if unicode_width(name).min(18) + unicode_width(&effort) > width {
        effort.clear();
    }
    let name = short_name(name, width - unicode_width(&effort));
    let settings = format!("{name}{effort}");
    let room = width - unicode_width(&settings);
    let hint = HINTS.into_iter().find(|hint| unicode_width(hint) <= room);
    settings + hint.unwrap_or_default()
}

/// Where the effort comes from, in fewer cells.
fn short_effort(effort: &str) -> String {
    effort
        .replace("(config default)", "(config)")
        .replace("(model spec)", "(spec)")
}

fn category_style(category: VisibilityCategory) -> Style {
    match category {
        VisibilityCategory::UserOutput => Style::default(),
        VisibilityCategory::ToolCall => Style::default().fg(Color::Cyan),
        VisibilityCategory::Thought => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
    }
}

fn project(model: &Model, category: VisibilityCategory, text: &str) -> VisibilityProjection {
    if model.expanded && model.visibility.mode(category) != VisibilityMode::Hidden {
        return VisibilityProjection {
            visible: true,
            text: text.to_string(),
            folded: false,
            fold_count: 0,
        };
    }
    apply_visibility(category, text, &model.visibility)
}

fn fold_line(lines: &mut Vec<Line<'_>>, projection: &VisibilityProjection) {
    if projection.folded {
        lines.push(more_lines(projection.fold_count));
    }
}

fn more_lines(count: usize) -> Line<'static> {
    Line::from(format!("  … {count} more lines (Ctrl-E)")).dark_gray()
}

fn transcript_text(model: &Model, width: u16) -> Text<'_> {
    let mut lines: Vec<Line<'_>> = Vec::new();
    let native_ref = model
        .current()
        .map_or("", |session| session.native_ref.as_str());
    let mut previous = None;
    for entry in model.transcript(native_ref) {
        let start = lines.len();
        match entry.kind {
            EntryKind::Prompt => {
                lines.extend(prompt_lines(&entry.text));
            }
            EntryKind::Card => lines.extend(
                entry
                    .text
                    .lines()
                    .map(|line| Line::styled(line, Color::Magenta)),
            ),
            EntryKind::Failure => {
                for (index, line) in entry.text.lines().enumerate() {
                    lines.push(Line::styled(
                        format!("{}{line}", if index == 0 { "✗ " } else { "  " }),
                        Color::Red,
                    ));
                }
            }
            EntryKind::Notice => {
                for (index, line) in entry.text.lines().enumerate() {
                    lines.push(Line::styled(
                        format!("{}{line}", if index == 0 { "⚠ " } else { "  " }),
                        Color::Yellow,
                    ));
                }
            }
            EntryKind::Tool => {
                if let Some(tool) = &entry.tool {
                    tool_lines(&mut lines, tool, model, width);
                }
            }
            EntryKind::Output(category) => {
                let projection = project(model, category, &entry.text);
                if !projection.visible {
                    continue;
                }
                for (index, line) in projection.text.lines().enumerate() {
                    let prefix = if index == 0 && category == VisibilityCategory::UserOutput {
                        "• "
                    } else {
                        "  "
                    };
                    lines.push(Line::styled(
                        format!("{prefix}{line}"),
                        category_style(category),
                    ));
                }
                fold_line(&mut lines, &projection);
            }
        }
        if lines.len() > start {
            // Set turns apart, a message from its answer, and tools from the
            // text around them.
            let gap = previous.is_some_and(|previous| {
                entry.kind == EntryKind::Prompt
                    || previous == EntryKind::Prompt
                    || (previous == EntryKind::Tool) != (entry.kind == EntryKind::Tool)
            });
            if gap {
                lines.insert(start, Line::default());
            }
            previous = Some(entry.kind);
        }
    }
    if model.can_retry() {
        lines.push(Line::from("↑ recalls your last message to retry").dark_gray());
    }
    for input in model.pending().filter(|input| !input.queued) {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(prompt_lines(&input.text));
    }
    Text::from(lines)
}

fn prompt_lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    text.lines()
        .map(|line| Line::from(vec!["› ".cyan().bold(), line.bold()]))
}

/// One row for each input that waits for the running turn.
fn queued_lines(model: &Model, width: u16) -> Vec<Line<'_>> {
    const LABEL: &str = "↳ queued for next step: ";
    const MAX_ROWS: usize = 3;
    let width = usize::from(width).saturating_sub(unicode_width(LABEL));
    let mut lines: Vec<_> = model
        .pending()
        .filter(|input| input.queued)
        .map(|input| {
            let text = input.text.trim();
            let first = text.lines().next().unwrap_or_default();
            let mut row = vec![LABEL.cyan()];
            if first.len() == text.len() && unicode_width(first) <= width {
                row.push(first.dark_gray());
            } else {
                row.push(clipped(first, width.saturating_sub(1)).dark_gray());
                row.push("…".dark_gray());
            }
            Line::from(row)
        })
        .collect();
    if lines.len() > MAX_ROWS {
        let more = lines.len() - (MAX_ROWS - 1);
        lines.truncate(MAX_ROWS - 1);
        lines.push(Line::from(format!("  … {more} more queued")).dark_gray());
    }
    lines
}

fn tool_lines(lines: &mut Vec<Line<'_>>, tool: &ToolBlock, model: &Model, width: u16) {
    let detail = tool
        .error
        .as_deref()
        .filter(|error| !error.is_empty())
        .unwrap_or(&tool.output);
    let projection = project(model, VisibilityCategory::ToolCall, detail);
    if !projection.visible {
        return;
    }
    let (state, color) = match tool.state {
        ToolState::Running => ("running", Color::Yellow),
        ToolState::Done => ("done", Color::Green),
        ToolState::Failed => ("failed", Color::Red),
    };
    let argument = &tool.display_argument;
    let name = if tool.name == "eht_subagent" {
        "agent"
    } else {
        &tool.name
    };
    let suffix = if tool.state != ToolState::Running && tool.elapsed_ms.is_none() {
        format!(" · {state}")
    } else {
        let elapsed = tool.millis();
        format!(" · {state} {}.{:01}s", elapsed / 1000, elapsed % 1000 / 100)
    };
    let digest = &tool.digest;
    let done = tool.state == ToolState::Done;
    let read = tool.name == "read" && tool.state != ToolState::Failed;
    let diff = done && tool.edits_files() && !digest.diff.is_empty();
    let counts: Vec<Span<'_>> = if read && done {
        let count = tool.lines_read();
        let unit = if count == 1 { "line" } else { "lines" };
        vec![format!("  {count} {unit}").dark_gray()]
    } else if diff {
        vec![
            format!("  +{}", digest.added).green(),
            format!(" -{}", digest.removed).red(),
        ]
    } else {
        Vec::new()
    };
    let label = format!("{name} {}", argument.lines().next().unwrap_or_default());
    let taken = 2 + unicode_width(&suffix) + counts.iter().map(Span::width).sum::<usize>();
    let available = usize::from(width).saturating_sub(taken);
    let mut header = vec![
        "● ".fg(color),
        clipped(label.trim_end(), available).to_owned().bold(),
    ];
    header.extend(counts);
    header.push(suffix.dark_gray());
    lines.push(Line::from(header));
    // Ctrl-E and `/show tool full` show the output as it is.
    if !model.expanded
        && model.visibility.mode(VisibilityCategory::ToolCall) == VisibilityMode::Rolling
    {
        if read {
            return;
        }
        if diff {
            diff_lines(lines, tool, model);
            return;
        }
        if tool.state == ToolState::Running && tool.name == "bash" {
            for (index, line) in digest.latest().enumerate() {
                let prefix = if index == 0 { "  └ " } else { "    " };
                lines.push(Line::from(format!("{prefix}{line}")).dark_gray());
            }
            return;
        }
    }
    let mut parser = DiffParser::default();
    for line in projection.text.lines() {
        let style = match parser.next(line) {
            DiffLine::Added(_) => Style::default().fg(Color::Green),
            DiffLine::Removed(_) => Style::default().fg(Color::Red),
            _ => Style::default(),
        };
        lines.push(Line::styled(format!("  {line}"), style));
    }
    fold_line(lines, &projection);
}

/// The changed lines of an edit with their line numbers.
fn diff_lines(lines: &mut Vec<Line<'_>>, tool: &ToolBlock, model: &Model) {
    let row = |row: &DiffRow| {
        let (sign, style) = match row.kind {
            DiffRowKind::Added => ('+', Style::default().fg(Color::Green)),
            DiffRowKind::Removed => ('-', Style::default().fg(Color::Red)),
            DiffRowKind::Context => (' ', Style::default()),
            DiffRowKind::Note => return Line::from(format!("  {}", row.text)).dark_gray(),
        };
        Line::styled(format!("  {:>4} {sign}{}", row.number, row.text), style)
    };
    let limit = usize::try_from(model.visibility.rolling_max_lines).unwrap_or(usize::MAX);
    let digest = &tool.digest;
    lines.extend(digest.diff.iter().take(limit).map(row));
    let hidden = digest.diff.len().saturating_sub(limit) + digest.cut;
    if hidden > 0 {
        lines.push(more_lines(hidden));
    }
}

fn draw_transcript(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    if area.is_empty() {
        return;
    }
    let paragraph = Paragraph::new(transcript_text(model, area.width)).wrap(Wrap { trim: false });
    let total = model.line_count(area.width, || {
        u16::try_from(paragraph.line_count(area.width)).unwrap_or(u16::MAX)
    });
    let tail = total.saturating_sub(area.height);
    model.transcript_tail.set(tail);
    let Some(top) = model.scroll.filter(|top| *top < tail) else {
        frame.render_widget(paragraph.scroll((tail, 0)), area);
        return;
    };
    let [rows, marker] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    let below = total - top - rows.height;
    frame.render_widget(paragraph.scroll((top, 0)), rows);
    frame.render_widget(
        Line::from(format!("↓ {below} lines below · PgDn / End"))
            .dark_gray()
            .right_aligned(),
        marker,
    );
}

/// Rows of the suggestion list with its hint; longer lists scroll with the
/// selection.
fn suggestion_rows(count: usize) -> u16 {
    const MAX_ROWS: u16 = 6;
    let rows = u16::try_from(count).unwrap_or(u16::MAX).min(MAX_ROWS);
    rows + u16::from(rows > 0)
}

fn draw_suggestions(
    frame: &mut Frame<'_>,
    suggestions: &[Suggestion<'_>],
    selected: usize,
    area: Rect,
) {
    let Some(suggestion) = suggestions.first() else {
        return;
    };
    let hint = if suggestion.prefix == "@" {
        "↑↓ select · Tab insert · Esc close"
    } else {
        "↑↓ select · Tab complete · Enter run · Esc close"
    };
    let [area, hint_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    frame.render_widget(Line::from(hint).dark_gray(), hint_area);
    let selected = selected.min(suggestions.len() - 1);
    let first = (selected + 1).saturating_sub(usize::from(area.height));
    let rows: Vec<_> = suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(usize::from(area.height))
        .map(|(index, s)| {
            let label = format!("{}{} {}", s.prefix, s.word, s.arguments);
            (index == selected, label.trim_end().to_string(), s)
        })
        .collect();
    let column = rows
        .iter()
        .map(|(_, label, _)| unicode_width(label))
        .max()
        .unwrap_or(0);
    let lines: Vec<_> = rows
        .into_iter()
        .map(|(selected, label, suggestion)| {
            let gap = " ".repeat(column - unicode_width(&label) + 2);
            let scope = suggestion
                .scope
                .map_or_else(String::new, |scope| format!("[{scope}]  "));
            Line::from(vec![
                if selected {
                    format!("› {label}").cyan().bold()
                } else {
                    format!("  {label}").into()
                },
                format!("{gap}{scope}{}", suggestion.description).dark_gray(),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_input(
    frame: &mut Frame<'_>,
    model: &Model,
    mut lines: Vec<Line<'_>>,
    (row, column): (u16, u16),
    area: Rect,
) {
    let editing = model.focus == Focus::Input;
    if model.input.is_empty() {
        lines[0].spans.push(if model.login.is_some() {
            "Login in progress · Esc cancels it".dark_gray()
        } else if model.mcp_add.is_some() {
            "Adding an MCP server · Esc cancels it".dark_gray()
        } else if editing {
            "Message eht  ( / commands · @ files )".dark_gray()
        } else {
            "Tab to message eht".dark_gray()
        });
    }
    for (index, line) in lines.iter_mut().enumerate() {
        let prompt = if index == 0 {
            "› ".cyan()
        } else {
            "  ".into()
        };
        line.spans.insert(0, prompt);
    }
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_style(Color::DarkGray),
        ),
        area,
    );
    if editing && area.width > 0 && area.height > row + 1 {
        let x = (column + 2).min(area.width - 1);
        frame.set_cursor_position((area.x + x, area.y + 1 + row));
    }
}

fn status_model_name(model: &Model) -> &str {
    let current = model.current();
    let runtime = model.runtime();
    model
        .current_turn_runtime()
        .and_then(|r| r.model.as_deref())
        .or_else(|| current.and_then(|s| s.model.as_deref().map(|spec| model.model_name(spec))))
        .or_else(|| {
            (!current.is_some_and(|s| {
                matches!(
                    s.status,
                    SessionStatus::Running | SessionStatus::WaitingForInput
                )
            }))
            .then(|| runtime.and_then(|r| r.model.as_deref()))
            .flatten()
        })
        .unwrap_or("default model")
}

/// The chosen effort, else the one in effect and where it comes from.
fn status_effort(model: &Model) -> Cow<'static, str> {
    let Some(session) = model.current() else {
        return "default effort".into();
    };
    if let Some(effort) = session.reasoning_effort {
        return effort.as_str().into();
    }
    let spec = session.model_effort;
    let expected = spec.or(session.config_effort).map(ReasoningEffort::as_str);
    // A fallback or planning turn runs on another spec's effort.
    let running = model
        .current_turn_runtime()
        .filter(|runtime| runtime.note.is_some() || runtime.plan_mode == Some(true))
        .and_then(|runtime| runtime.effort.as_deref())
        .filter(|effort| !effort.is_empty() && Some(*effort) != expected);
    match (running, expected) {
        (Some(effort), _) => effort.to_string().into(),
        (None, Some(effort)) if spec.is_some() => format!("{effort} (model spec)").into(),
        (None, Some(effort)) => format!("{effort} (config default)").into(),
        (None, None) => "default effort".into(),
    }
}

/// The reasoning effort and the mode, after what the turn says about its
/// model. A narrow footer shortens both.
fn status_details(model: &Model, narrow: bool) -> String {
    let mut effort = status_effort(model);
    let mut mode = model.current().and_then(|session| session.mode.as_deref());
    if narrow {
        effort = short_effort(&effort).into();
        mode = mode.map(|mode| if mode == "interactive" { "inter" } else { mode });
    }
    let mut details = match model
        .current_turn_runtime()
        .and_then(|runtime| runtime.note.as_deref())
    {
        Some(note) => format!(" · {note} · {effort}"),
        None => format!(" · {effort}"),
    };
    if let Some(mode) = mode {
        details.push_str(" · ");
        details.push_str(mode);
    }
    details
}

const HELP: &str = "? help";
const QUIT_HINT: &str = "Press Ctrl+C again to exit";

/// The keys that work now, as they follow a status word.
fn status_hints(model: &Model) -> String {
    let mut hints = String::new();
    if model.current().is_some_and(SessionView::is_busy) {
        hints.push_str(" · Ctrl-E expand");
    }
    if model.can_open_help() {
        hints.push_str(" · ");
        hints.push_str(HELP);
    }
    hints
}

#[expect(clippy::too_many_lines, reason = "one layout of the footer's cells")]
fn draw_status(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let current = model.current();
    let turn_runtime = model.current_turn_runtime();
    let name = status_model_name(model);
    let workspace = model.workspace_label();
    // A narrow footer needs the cells for the status.
    let narrow = area.width < 70;
    let mut fields = vec![Span::raw(status_details(model, narrow))];
    if let Some(percent) = model.remaining_context() {
        let left = if narrow { "" } else { " left" };
        fields.push(Span::raw(format!(" · {percent}% context{left}")));
    }
    if turn_runtime
        .and_then(|runtime| runtime.plan_mode)
        .unwrap_or_else(|| current.is_some_and(|s| model.plan_mode(&s.id)))
    {
        fields.extend([" · ".into(), "plan".yellow()]);
    }
    let width = usize::from(area.width);
    // The budgets of a running loop and of monitors matter more than the
    // settings of the turn.
    let loop_status = [model.loop_status(), model.monitor_status(narrow)]
        .into_iter()
        .flatten()
        .reduce(|loops, monitors| format!("{loops} · {monitors}"));
    if let Some(status) = &loop_status
        && fields.iter().map(Span::width).sum::<usize>() + unicode_width(status) + 16 > width
    {
        fields.clear();
    }
    let required = fields.iter().map(Span::width).sum::<usize>() + 4;
    let available = width.saturating_sub(required);
    let workspace_width = unicode_width(&workspace);
    let workspace_min = workspace_width.min(12).min(available / 3);
    let workspace_floor = workspace_width.min(6);
    let name_min = unicode_width(name).min(18).min(available - workspace_min);
    let mut right_budget = available.saturating_sub(workspace_min + name_min + 1);
    let mut workflow_reserved = false;
    let quitting = model.quit_armed.is_some();
    let (mut right, workflow_name) = if quitting {
        right_budget = unicode_width(QUIT_HINT).min(available);
        // The left side gives way, as it does for workflow progress.
        workflow_reserved = true;
        (clipped(QUIT_HINT, right_budget).to_owned(), "")
    } else if let Some(status) = &loop_status {
        // The budgets stay in view; the name and the workspace give way.
        let room = available.saturating_sub(name_min.min(3) + workspace_floor + 1);
        let fitted = clipped(status, right_budget.max(room));
        (right_budget, workflow_reserved) = (unicode_width(fitted), true);
        (fitted.to_owned(), "")
    } else if let Some(notice) = &model.notice {
        (clipped(notice, right_budget).trim_end().to_owned(), "")
    } else if let Some((progress, run_name)) = model.workflow_progress() {
        let left_floor = name_min.min(3) + workspace_floor;
        let progress_budget = right_budget.max(available.saturating_sub(left_floor + 1));
        let compact = progress.strip_suffix(" agents").unwrap_or(&progress);
        let abbreviated =
            compact
                .replacen("running · ", "run ", 1)
                .replacen("paused · ", "pause ", 1);
        let fitted = [progress.as_str(), compact, abbreviated.as_str()]
            .into_iter()
            .find(|text| unicode_width(text) <= progress_budget)
            .unwrap_or_else(|| clipped(&abbreviated, progress_budget));
        right_budget = right_budget.max(unicode_width(fitted));
        workflow_reserved = true;
        (fitted.to_owned(), run_name)
    } else {
        let status = match current.map(|s| s.status) {
            Some(SessionStatus::Running) => "running",
            Some(SessionStatus::WaitingForInput) => "waiting",
            Some(SessionStatus::Error) => "error",
            _ if model.can_open_help() => HELP,
            _ => "ready",
        };
        (clipped(status, available).to_owned(), "")
    };
    let workflow_name_budget = right_budget.saturating_sub(unicode_width(&right) + 3);
    if !workflow_name.is_empty() && workflow_name_budget > 0 {
        let fitted = short_name(workflow_name, workflow_name_budget);
        if fitted != "…" || workflow_name == "…" {
            right.push_str(" · ");
            right.push_str(&fitted);
        }
    }
    // Key hints join the status only where nothing has to be shortened for them.
    if right != HELP && !quitting {
        let hints = status_hints(model);
        let taken = [name, &workspace, &right, &hints].map(unicode_width);
        if taken.iter().sum::<usize>() < available {
            right.push_str(&hints);
        }
    }
    let right_width = u16::try_from(unicode_width(&right)).unwrap_or(u16::MAX);
    let left_budget = available.saturating_sub(usize::from(right_width) + 1);
    let workspace_min = if workflow_reserved && left_budget < workspace_min + name_min {
        workspace_floor.min(left_budget.saturating_sub(name_min.min(3)))
    } else {
        workspace_min.min(left_budget / 3)
    };
    let name_budget = left_budget.saturating_sub(workspace_min);
    let mut spans = vec![Span::raw(short_name(name, name_budget))];
    let workspace_width = left_budget.saturating_sub(spans[0].width());
    spans.extend(fields);
    if unicode_width(&workspace) <= workspace_width {
        spans.push(Span::raw(format!(" · {workspace}")));
    } else if workspace_width > 1 {
        let tail = workspace
            .char_indices()
            .map(|(index, _)| &workspace[index..])
            .find(|tail| unicode_width(tail) < workspace_width)
            .unwrap_or("");
        spans.push(Span::raw(format!(" · …{tail}")));
    }
    let [left, right_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(right_width)]).areas(area);
    frame.render_widget(Paragraph::new(Line::from(spans)), left);
    frame.render_widget(
        Paragraph::new(right).alignment(Alignment::Right),
        right_area,
    );
}

fn short_name(name: &str, width: usize) -> String {
    if unicode_width(name) <= width {
        name.to_string()
    } else if width == 0 {
        String::new()
    } else {
        format!("{}…", clipped(name, width - 1))
    }
}

fn clipped(text: &str, limit: usize) -> &str {
    if unicode_width(text) <= limit {
        return text;
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if unicode_width(&text[..next]) > limit {
            break;
        }
        end = next;
    }
    &text[..end]
}

/// Display width of `text`; wide (CJK) characters take two cells.
fn unicode_width(text: &str) -> usize {
    Line::from(text).width()
}

#[cfg(test)]
pub(crate) mod test_support {
    #![allow(clippy::unwrap_used)]

    use super::{Model, draw};
    use ratatui::{Terminal, backend::TestBackend};

    pub(crate) fn snapshot(model: &Model, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, model)).unwrap();
        terminal.backend().buffer().clone()
    }

    pub(crate) fn rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::test_support::{rows, snapshot};
    use super::*;
    use crate::types::VisibilitySettings;

    const SIZES: [(u16, u16); 2] = [(100, 30), (76, 24)];

    fn rendered(model: &Model) -> String {
        rows(&snapshot(model, 100, 24)).join("\n")
    }

    fn press(model: &mut Model, code: ratatui::crossterm::event::KeyCode) {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        model.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn submit(model: &mut Model, text: &str) {
        use ratatui::crossterm::event::KeyCode;
        for c in text.chars() {
            press(model, KeyCode::Char(c));
        }
        press(model, KeyCode::Enter);
        model.deliver_pending();
    }

    fn model_with_session() -> Model {
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        model.apply_event(
            "sessions",
            &json!({"sessions": [{
                "id": "abcdef1234", "provider": "auto", "status": "running", "nativeRef": "n-1",
                "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
                "model": "m-1", "fastMode": false, "reasoningEffort": "high",
                "capabilities": {
                    "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                    "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                    "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
                }
            }]}),
        );
        model
    }

    #[test]
    fn multiline_composer_snapshot_scrolls_after_six_rows() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (width, height) in SIZES {
            let mut model = model_with_session();
            add_visible_transcript(&mut model);
            for n in 1_u8..=7 {
                if n > 1 {
                    model.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
                }
                for c in format!("界-draft-{n}").chars() {
                    press(&mut model, KeyCode::Char(c));
                }
                let screen = rows(&snapshot(&model, width, height)).join("\n");
                let visible: Vec<_> = screen
                    .lines()
                    .filter(|row| row.contains("-draft-"))
                    .collect();
                let expected: Vec<_> = ((n + 1).saturating_sub(6).max(1)..=n)
                    .map(|row| format!("-draft-{row}"))
                    .collect();
                assert_eq!(visible.len(), expected.len(), "{width}x{height}:\n{screen}");
                for (row, text) in visible.iter().zip(expected) {
                    assert!(
                        row.contains('界') && row.contains(&text),
                        "{width}x{height}:\n{screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_filter_line_draws_the_space_between_words() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        model.on_paste("/effort");
        press(&mut model, KeyCode::Enter);
        for c in "x high".chars() {
            press(&mut model, KeyCode::Char(c));
        }
        let screen = rows(&snapshot(&model, 76, 24)).join("\n");
        assert!(screen.contains("/effort · filter: x high"), "{screen}");
        assert!(screen.contains("› xhigh"), "{screen}");
    }

    #[test]
    fn terminal_cursor_follows_the_text_in_the_focused_field() {
        let cursor = |model: &Model| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(76, 24)).unwrap();
            terminal.draw(|frame| draw(frame, model)).unwrap();
            let position = terminal.get_cursor_position().unwrap();
            (position.x, position.y)
        };
        let mut model = model_with_session();
        model.on_paste("one\n界x");
        assert_eq!(cursor(&model), (5, 21));
        press(&mut model, ratatui::crossterm::event::KeyCode::Up);
        assert_eq!(cursor(&model), (5, 20));
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-1", "question": "Why?"}),
        );
        model.on_paste("a\n界");
        assert_eq!(cursor(&model), (10, 17), "{}", {
            rows(&snapshot(&model, 76, 24)).join("\n")
        });
    }

    #[test]
    fn magic_word_on_second_composer_line_is_highlighted() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut model = model_with_session();
        for c in "first row".chars() {
            press(&mut model, KeyCode::Char(c));
        }
        model.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        for c in "plain ultrathink".chars() {
            press(&mut model, KeyCode::Char(c));
        }
        let buffer = snapshot(&model, 76, 24);
        let screen = rows(&buffer);
        let (y, row) = screen
            .iter()
            .enumerate()
            .find(|(_, row)| row.contains("plain ultrathink"))
            .unwrap();
        let cell = |word: &str| {
            let column = row.split_once(word).unwrap().0.chars().count();
            &buffer[(u16::try_from(column).unwrap(), u16::try_from(y).unwrap())]
        };
        let plain = cell("plain");
        let magic = cell("ultrathink");
        assert_ne!(
            (plain.fg, plain.bg, plain.modifier),
            (magic.fg, magic.bg, magic.modifier),
            "{screen:?}"
        );
    }

    #[test]
    fn slash_suggestions_snapshot_is_above_draft_and_esc_keeps_draft() {
        use ratatui::crossterm::event::KeyCode;

        for (width, height) in SIZES {
            let mut model = model_with_session();
            for c in "/hel".chars() {
                press(&mut model, KeyCode::Char(c));
            }
            let render = |model: &Model| rows(&snapshot(model, width, height)).join("\n");
            let screen = render(&model);
            let suggestion = screen.lines().skip(2).position(|row| {
                row.split_once("/help")
                    .is_some_and(|(_, description)| description.chars().any(char::is_alphabetic))
            });
            let draft = screen
                .lines()
                .skip(2)
                .position(|row| row.trim_end().ends_with("/hel"));
            assert!(
                matches!((suggestion, draft), (Some(s), Some(d)) if s < d),
                "{screen}"
            );
            press(&mut model, KeyCode::Esc);
            let closed = render(&model);
            assert!(
                closed.lines().any(|row| row.trim_end().ends_with("/hel")),
                "{closed}"
            );
            assert!(
                !closed.lines().skip(2).any(|row| row.contains("/help")),
                "{closed}"
            );
        }
    }

    #[test]
    fn tab_completes_a_slash_command() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        for c in "/wor".chars() {
            press(&mut model, KeyCode::Char(c));
        }
        press(&mut model, KeyCode::Tab);
        press(&mut model, KeyCode::Enter);
        let screen = rendered(&model);
        assert!(screen.contains("No workflow runs"), "{screen}");
    }

    #[test]
    fn non_git_file_suggestions_snapshot_and_tab_completion() {
        use ratatui::crossterm::event::KeyCode;
        use std::time::{Duration, Instant};

        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir(workspace.path().join("nested")).unwrap();
        std::fs::write(workspace.path().join("nested/unique-note.txt"), "fixture").unwrap();
        for (width, height) in SIZES {
            let mut model = Model::new(
                workspace.path().display().to_string(),
                VisibilitySettings::default(),
            );
            for c in "@nested/uni".chars() {
                press(&mut model, KeyCode::Char(c));
            }
            let render = |model: &Model| rows(&snapshot(model, width, height)).join("\n");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let screen = render(&model);
                let file = screen
                    .lines()
                    .position(|row| row.contains("nested/unique-note.txt"));
                let draft = screen
                    .lines()
                    .position(|row| row.trim_end().ends_with("@nested/uni"));
                if matches!((file, draft), (Some(f), Some(d)) if f < d) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{width}x{height}: missing file suggestion above draft:\n{screen}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            press(&mut model, KeyCode::Tab);
            let screen = render(&model);
            assert!(
                screen
                    .lines()
                    .any(|row| row.trim_end().ends_with("@nested/unique-note.txt")),
                "{screen}"
            );
        }
    }

    /// Sixty rows of one message.
    fn numbered(name: &str) -> String {
        let rows: Vec<_> = (1..=60).map(|n| format!("{name}{n:02}")).collect();
        rows.join("\n")
    }

    #[test]
    fn transcript_paging_shows_unseen_lines_and_end_returns_to_tail() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        submit(&mut model, &numbered("paging-row-"));
        let at_tail = |model: &Model| {
            let screen = rendered(model);
            assert!(screen.contains("paging-row-60"), "{screen}");
            assert!(!screen.contains("lines below"), "{screen}");
        };
        at_tail(&model);
        for return_key in [KeyCode::PageDown, KeyCode::End] {
            press(&mut model, KeyCode::PageUp);
            let screen = rendered(&model);
            let last = screen
                .lines()
                .filter_map(|row| row.split_once("paging-row-"))
                .filter_map(|(_, number)| number.get(..2)?.parse::<u16>().ok())
                .max()
                .unwrap();
            assert!(last < 60, "{screen}");
            assert!(
                screen.lines().any(|row| {
                    let marker = format!(" ↓ {} lines below · PgDn / End", 60 - last);
                    row.ends_with(&marker)
                }),
                "{screen}"
            );
            press(&mut model, return_key);
            at_tail(&model);
        }
    }

    #[test]
    fn a_scrolled_transcript_holds_its_place_and_stops_at_both_ends() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        press(&mut model, KeyCode::PageUp);
        assert_eq!(model.scroll, None, "nothing to scroll yet");
        submit(&mut model, &numbered("row-"));
        let first = |model: &Model| rows(&snapshot(model, 76, 24))[2].trim_end().to_string();
        first(&model);
        model.scroll_transcript(-3);
        let held = first(&model);
        let below = |model: &Model| {
            let screen = rows(&snapshot(model, 76, 24)).join("\n");
            let (_, rest) = screen
                .split_once("↓ ")
                .unwrap_or_else(|| panic!("{screen}"));
            rest.split_once(" lines below")
                .unwrap()
                .0
                .parse::<u16>()
                .unwrap()
        };
        let before = below(&model);
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "category": "userOutput", "text": "a\nb"}),
        );
        assert_eq!(first(&model), held, "new output moved the page");
        // Two lines, and the blank one between message and answer.
        assert_eq!(below(&model), before + 3);
        for _ in 0..20 {
            press(&mut model, KeyCode::PageUp);
        }
        assert_eq!(first(&model), "› row-01");
        press(&mut model, KeyCode::PageDown);
        assert_eq!(
            first(&model),
            "› row-11",
            "no dead key presses past the top"
        );
        press(&mut model, KeyCode::End);
        assert_eq!(model.scroll, None);
    }

    #[test]
    fn end_moves_the_composer_cursor_only_at_the_tail() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        submit(&mut model, &numbered("row-"));
        rendered(&model);
        model.on_paste("draft");
        for code in [
            KeyCode::Home,
            KeyCode::PageUp,
            KeyCode::End,
            KeyCode::Char('<'),
        ] {
            press(&mut model, code);
        }
        assert_eq!(model.input, "<draft");
        press(&mut model, KeyCode::End);
        press(&mut model, KeyCode::Char('>'));
        assert_eq!(model.input, "<draft>");
    }

    #[test]
    fn hidden_thoughts_stay_off_screen_and_output_shows() {
        let mut model = model_with_session();
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "category": "thought", "text": "secret-thinking"}),
        );
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "category": "userOutput", "text": "visible-answer"}),
        );
        let screen = rendered(&model);
        assert!(screen.contains("visible-answer"));
        assert!(!screen.contains("secret-thinking"));
        assert!(screen.contains("m-1 · high"));
    }

    #[test]
    fn rolling_output_folds_until_expanded() {
        let mut model = model_with_session();
        model.visibility.rolling_max_lines = 2;
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "category": "userOutput", "text": "l1\nl2\nl3-tail"}),
        );
        let screen = rendered(&model);
        assert!(screen.contains("1 more lines"));
        assert!(!screen.contains("l3-tail"));
        model.expanded = true;
        assert!(rendered(&model).contains("l3-tail"));
    }

    #[test]
    fn a_chosen_model_is_shown_without_its_connection() {
        for (spec, shown) in [
            (
                "claude-oauth@claude-jdoe:claude-haiku-5-5",
                "claude-haiku-5-5",
            ),
            ("openrouter:vendor/model:free", "vendor/model:free"),
            // A profile of the user's own, known from the loaded list.
            ("my-server:local-model", "local-model"),
        ] {
            let mut model = model_with_session();
            for c in "/model".chars() {
                press(&mut model, ratatui::crossterm::event::KeyCode::Char(c));
            }
            press(&mut model, ratatui::crossterm::event::KeyCode::Enter);
            model.apply_event(
                "tui.models",
                &json!({"request": 1, "models": [
                    {"value": "my-server:local-model", "name": "local-model"},
                ]}),
            );
            press(&mut model, ratatui::crossterm::event::KeyCode::Esc);
            model.sessions[0].model = Some(spec.to_string());
            let screen = rows(&snapshot(&model, 80, 24));
            let footer = screen.last().unwrap();
            assert!(
                screen[1].starts_with(&format!("{shown} ·")),
                "{}",
                screen[1]
            );
            assert!(footer.starts_with(&format!("{shown} ·")), "{footer}");
        }
    }

    #[test]
    fn a_model_list_fits_the_dock_and_keeps_its_mark_on_a_long_name() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        for c in "/model".chars() {
            press(&mut model, KeyCode::Char(c));
        }
        press(&mut model, KeyCode::Enter);
        let shown = rows(&snapshot(&model, 80, 24)).join("\n");
        assert!(shown.contains("Loading models…"), "{shown}");
        assert!(shown.contains("Esc cancel"), "{shown}");
        model.apply_event(
            "tui.models",
            &json!({"request": 1, "models": [
                {"value": "a", "name": "claude-a", "provider": "Anthropic"},
                {"value": "b", "name": "vendor/".to_string() + &"long-".repeat(30),
                 "provider": "OpenRouter", "current": true},
            ]}),
        );
        let shown = rows(&snapshot(&model, 80, 24));
        let selected = shown.iter().find(|row| row.starts_with('›')).unwrap();
        assert!(
            selected.trim_end().ends_with("… · OpenRouter (current)"),
            "{selected}"
        );
        assert!(
            shown
                .iter()
                .any(|row| row.starts_with("  claude-a · Anthropic"))
        );
        assert!(shown.join("\n").contains("Enter select · Esc close"));

        // A question meanwhile says how to reach it and has no highlight.
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n", "question": "ship it?",
                "options": ["yes", "no"]}),
        );
        let shown = rows(&snapshot(&model, 80, 24)).join("\n");
        assert!(shown.contains("Tab to answer"), "{shown}");
        assert!(
            shown.contains("  1. yes") && !shown.contains("› 1. yes"),
            "{shown}"
        );
        assert!(shown.contains("(current)"), "{shown}");
    }

    #[test]
    fn a_first_ctrl_c_shows_how_to_quit_until_it_expires() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::time::{Duration, Instant};

        let mut model = model_with_session();
        // The longest footer: context left and Plan mode.
        model.apply_event(
            "plan.mode",
            &json!({"sessionId": "abcdef1234", "active": true}),
        );
        model.notice = Some("Interrupted".into());
        model.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        for width in [80, 100] {
            let footer = rows(&snapshot(&model, width, 24)).pop().unwrap();
            assert!(
                footer.trim_end().ends_with("Press Ctrl+C again to exit"),
                "{footer}"
            );
        }
        assert!(model.expire_quit(Instant::now() + Duration::from_secs(2)));
        let footer = rows(&snapshot(&model, 80, 24)).pop().unwrap();
        assert!(footer.contains("Interrupted"), "{footer}");
        assert!(!footer.contains("again"), "{footer}");
    }

    #[test]
    fn startup_snapshot_shows_heading_and_borderless_layout() {
        let model = model_with_session();
        for (width, height) in SIZES {
            let rows = rows(&snapshot(&model, width, height));
            let heading = rows[..3].join("\n");
            let screen = rows.join("\n");
            for part in ["eht", env!("CARGO_PKG_VERSION"), "/w", "/help"] {
                assert!(
                    heading.to_lowercase().contains(part),
                    "heading lacks {part}:\n{screen}"
                );
            }
            assert!(!screen.contains(['│', '┌', '┐', '└', '┘', '║']), "{screen}");
            assert!(
                rows.iter().any(
                    |row| row.chars().filter(|c| matches!(c, '─' | '━' | '╌')).count()
                        >= usize::from(width / 2)
                ),
                "no horizontal rule:\n{screen}"
            );
        }
    }

    #[test]
    fn footer_keeps_session_details_when_right_status_is_set() {
        let mut model = model_with_session();
        model.notice = Some("Ready".into());
        model.apply_event(
            "plan.mode",
            &json!({"sessionId": "abcdef1234", "active": true}),
        );
        for (width, height) in SIZES {
            let buffer = snapshot(&model, width, height);
            let lines = rows(&buffer);
            let footer = lines.last().unwrap();
            for part in ["m-1", "high", "/w"] {
                assert!(footer.contains(part), "footer lacks {part}: {footer}");
            }
            let plan = footer
                .to_lowercase()
                .find("plan")
                .unwrap_or_else(|| panic!("{footer}"));
            let col = u16::try_from(footer[..plan].chars().count()).unwrap();
            assert!(
                matches!(
                    buffer[(col, height - 1)].fg,
                    Color::Yellow | Color::LightYellow
                ),
                "{footer}"
            );
            let status = footer.find("Ready").unwrap_or_else(|| panic!("{footer}"));
            assert!(
                footer[..status].chars().count() >= usize::from(width / 2),
                "{footer}"
            );
        }
    }

    fn dock_offsets(model: &Model, contents: &str) -> [usize; 2] {
        SIZES.map(|(width, height)| {
            let rows = rows(&snapshot(model, width, height));
            let locate = |text: &str| {
                rows.iter()
                    .position(|line| line.contains(text))
                    .unwrap_or_else(|| panic!("missing {text:?}:\n{}", rows.join("\n")))
            };
            let transcript = locate("visible-transcript");
            let panel = locate(contents);
            let composer = rows
                .iter()
                .rposition(|line| line.contains("composer-draft"))
                .unwrap_or_else(|| panic!("missing composer draft:\n{}", rows.join("\n")));
            assert!(
                transcript < panel && panel < composer,
                "{}",
                rows.join("\n")
            );
            assert!(
                composer - panel <= usize::from(height / 2) + 1,
                "dock starts too high:\n{}",
                rows.join("\n")
            );
            composer - panel
        })
    }

    fn assert_compact_dock(model: &Model, contents: &str) {
        let [wide, narrow] = dock_offsets(model, contents);
        assert!(
            wide.abs_diff(narrow) <= 1,
            "dock moved relative to the composer: {wide} vs {narrow} rows"
        );
    }

    fn add_visible_transcript(model: &mut Model) {
        model.apply_event(
            "stream",
            &json!({
                "sessionRef": "n-1", "category": "userOutput", "text": "visible-transcript"
            }),
        );
    }

    #[test]
    fn question_dock_snapshot_preserves_transcript_and_composer() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        add_visible_transcript(&mut model);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-1", "question": "Ship it?",
                    "options": ["yes-option", "no-option"]}),
        );
        press(&mut model, KeyCode::Tab);
        model.input = "composer-draft".into();
        assert_compact_dock(&model, "Ship it?");
        for (width, height) in SIZES {
            let screen = rows(&snapshot(&model, width, height)).join("\n");
            assert!(
                screen.contains("yes-option") && screen.contains("no-option"),
                "{screen}"
            );
        }
    }

    #[test]
    fn long_question_dock_scrolls_to_the_selected_option() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        add_visible_transcript(&mut model);
        let options: Vec<_> = (1..=26).map(|n| format!("answer-choice-{n:02}")).collect();
        model.apply_event("tool.question", &json!({
            "requestId": "q", "sessionRef": "n-1", "question": "What should we do?", "options": options
        }));
        for _ in 1..options.len() {
            press(&mut model, KeyCode::Down);
        }
        press(&mut model, KeyCode::Tab);
        model.input = "composer-draft".into();
        dock_offsets(&model, "answer-choice-26");
        for (width, height) in SIZES {
            let lines = rows(&snapshot(&model, width, height));
            assert!(
                lines
                    .iter()
                    .filter(|line| line.contains("answer-choice-"))
                    .count()
                    <= usize::from(height / 2)
            );
        }
    }

    #[test]
    fn workflows_dock_snapshot_preserves_transcript_and_composer() {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        add_visible_transcript(&mut model);
        submit(&mut model, "/workflows");
        model.set_workflow_runs(vec![crate::workflow::WorkflowRunView {
            id: "run-1".into(),
            name: "Render workflow".into(),
            status: "running".into(),
            agents: vec![],
            phases: vec![],
            outcome: None,
        }]);
        press(&mut model, KeyCode::Tab);
        model.input = "composer-draft".into();
        assert_compact_dock(&model, "Render workflow");
    }

    #[test]
    fn workflow_confirmation_uses_the_bottom_dock() {
        assert_approval_dock("Run workflow 'render' (preview)?", &["Yes", "No"]);
    }

    #[test]
    fn spec_approval_uses_the_bottom_dock() {
        assert_approval_dock(
            "Approve this Quint specification of the plan?",
            &["Approve"],
        );
    }

    fn assert_approval_dock(question: &str, options: &[&str]) {
        use ratatui::crossterm::event::KeyCode;

        let mut model = model_with_session();
        add_visible_transcript(&mut model);
        model.apply_event("tool.question", &json!({
            "requestId": "approval", "sessionRef": "n-1", "question": question, "options": options
        }));
        press(&mut model, KeyCode::Tab);
        model.input = "composer-draft".into();
        assert_compact_dock(&model, question);
        for (width, height) in SIZES {
            let screen = rows(&snapshot(&model, width, height)).join("\n");
            assert!(
                options.iter().all(|option| screen.contains(option)),
                "{screen}"
            );
        }
    }

    #[test]
    fn plan_and_purple_html_cards_remain_inline() {
        let mut model = model_with_session();
        add_visible_transcript(&mut model);
        model.apply_event(
            "tool.plan",
            &json!({
                "sessionRef": "n-1", "title": "Review the render", "html": "<p>Plan detail</p>"
            }),
        );
        model.apply_event("tool.html", &json!({
            "sessionRef": "n-1", "blocks": [{"contentType": "html", "content": "<p>Browser card detail</p>"}]
        }));
        let buffer = snapshot(&model, 76, 24);
        let lines = rows(&buffer);
        let locate = |text: &str| lines.iter().position(|row| row.contains(text)).unwrap();
        let html = locate("Browser card detail");
        assert!(locate("visible-transcript") < locate("Review the render"));
        assert!(locate("Review the render") < html);
        let line = &lines[html];
        let prefix = &line[..line.find("Browser card detail").unwrap()];
        let cell = &buffer[(
            u16::try_from(prefix.chars().count()).unwrap(),
            u16::try_from(html).unwrap(),
        )];
        assert!(
            matches!(cell.fg, Color::Magenta | Color::LightMagenta),
            "{cell:?}"
        );
    }

    #[test]
    fn skill_progress_joins_the_working_line() {
        let mut model = model_with_session();
        for (count, display) in [(0, 1), (1, 2), (1, 2)] {
            model.apply_event(
                "skill.state",
                &json!({"sessionRef": "n-1", "phase": "active", "steps": count}),
            );
            let screen = rendered(&model);
            assert!(
                screen.lines().any(|line| {
                    line.contains("Working")
                        && line.contains("Esc")
                        && line.contains(&format!("step {display}"))
                }),
                "{screen}"
            );
        }
        for phase in ["done", "blocked"] {
            model.apply_event(
                "skill.state",
                &json!({"sessionRef": "n-1", "phase": phase, "steps": 1}),
            );
            assert!(rendered(&model).contains(&format!("{phase} after 1 steps")));
        }
    }

    #[test]
    fn long_single_line_questions_page_without_answering() {
        use crate::tui::model::{Action, Focus};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (width, height) in SIZES {
            for (start, end, options, key, expected) in [
                (
                    "Question-start",
                    "question-end?",
                    ["Text", "JSON"],
                    KeyCode::Enter,
                    "note",
                ),
                (
                    "Run workflow 'render'",
                    "confirmation-end)?",
                    ["Yes", "No"],
                    KeyCode::Char('2'),
                    "No",
                ),
            ] {
                let mut model = model_with_session();
                add_visible_transcript(&mut model);
                model.input = "composer-draft".into();
                model.apply_event("tool.question", &json!({
                    "requestId": "q", "sessionRef": "n-1", "options": options,
                    "question": format!("{start} {}{end}", "description continues here ".repeat(90))
                }));
                let screen = |m: &Model| rows(&snapshot(m, width, height)).join("\n");
                assert!(screen(&model).contains(options[0]));
                for (code, endpoint) in [(KeyCode::PageUp, start), (KeyCode::PageDown, end)] {
                    for _ in 0..6 {
                        assert!(
                            model
                                .on_key(KeyEvent::new(code, KeyModifiers::SHIFT))
                                .is_none()
                        );
                        let rendered = screen(&model);
                        for text in ["visible-transcript", "composer-draft"] {
                            assert!(rendered.contains(text), "{rendered}");
                        }
                        assert_eq!(model.questions.len(), 1);
                        assert_eq!(model.scroll, None);
                    }
                    assert!(screen(&model).contains(endpoint));
                }
                press(&mut model, KeyCode::Down);
                assert!(screen(&model).contains(&format!("› 2. {}", options[1])));
                press(&mut model, KeyCode::Up);
                assert!(screen(&model).contains(&format!("› 1. {}", options[0])));
                press(&mut model, KeyCode::Tab);
                assert_eq!(model.focus, Focus::Input);
                press(&mut model, KeyCode::Tab);
                assert_eq!(model.focus, Focus::Question);
                if key == KeyCode::Enter {
                    for c in expected.chars() {
                        press(&mut model, KeyCode::Char(c));
                    }
                    assert!(screen(&model).contains("Answer: note"));
                }
                assert_eq!(
                    model.on_key(KeyEvent::new(key, KeyModifiers::NONE)),
                    Some(Action::Answer {
                        request_id: "q".into(),
                        answer: expected.into()
                    })
                );
                assert_eq!(model.input, "composer-draft");
            }
        }
    }

    #[test]
    fn long_alloy_approval_pages_independently_of_the_transcript() {
        use crate::tui::model::Action;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let source = (1..=40)
            .map(|n| format!("// source-line-{n:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        for (width, height) in SIZES {
            let mut model = model_with_session();
            model.input = "composer-draft".into();
            let question = json!({
                "requestId": "approval", "sessionRef": "n-1", "options": ["Approve"],
                "question": format!("Approve this Alloy specification of the plan?\n\n```\n{source}\n```")
            });
            let reply = json!({
                "sessionRef": "n-1", "category": "userOutput", "text": "row\n".repeat(40)
            });
            model.apply_event("stream", &reply);
            let screen = |m: &Model| rows(&snapshot(m, width, height)).join("\n");
            for answer_key in [KeyCode::Enter, KeyCode::Char('1')] {
                model.apply_event("tool.question", &question);
                assert!(screen(&model).contains("1. Approve"));
                for (code, expected) in [
                    (KeyCode::PageUp, "source-line-01"),
                    (KeyCode::PageDown, "source-line-40"),
                ] {
                    for _ in 0..6 {
                        let key = KeyEvent::new(code, KeyModifiers::SHIFT);
                        assert!(model.on_key(key).is_none());
                        assert!(screen(&model).contains("composer-draft"));
                    }
                    assert!(screen(&model).contains(expected));
                }
                assert!(screen(&model).contains("1. Approve"));
                assert_eq!(model.scroll, None);
                press(&mut model, KeyCode::PageUp);
                assert_eq!(model.scroll, Some(model.transcript_tail.get() - 10));
                press(&mut model, KeyCode::PageDown);
                assert_eq!(model.scroll, None);
                assert_eq!(
                    model.on_key(KeyEvent::new(answer_key, KeyModifiers::NONE)),
                    Some(Action::Answer {
                        request_id: "approval".into(),
                        answer: "Approve".into()
                    })
                );
                assert_eq!(model.input, "composer-draft");
            }
        }
    }

    fn set_status(model: &mut Model, status: SessionStatus) {
        let mut session = model.current().unwrap().clone();
        session.status = status;
        model.apply_event("sessions", &json!({"sessions": [session]}));
    }

    #[test]
    fn turn_model_and_plan_override_only_the_active_turn() {
        let mut model = model_with_session();
        let footer = |m: &Model| rows(&snapshot(m, 76, 24)).pop().unwrap();
        assert!(footer(&model).contains("m-1"));
        model.apply_event(
            "runtime.info",
            &json!({"sessionRef": "n-1", "model": "planner", "planMode": true}),
        );
        for status in [SessionStatus::Running, SessionStatus::WaitingForInput] {
            set_status(&mut model, status);
            let buffer = snapshot(&model, 76, 24);
            let line = rows(&buffer).pop().unwrap();
            assert!(line.starts_with("planner"), "{line}");
            let prefix = &line[..line.find(" · plan").unwrap() + " · ".len()];
            let column = u16::try_from(unicode_width(prefix)).unwrap();
            assert_eq!(buffer[(column, 23)].fg, Color::Yellow);
        }
        set_status(&mut model, SessionStatus::Idle);
        assert!(footer(&model).starts_with("m-1"));
        assert!(!footer(&model).contains("plan"));
        for active in [true, false] {
            model.apply_event(
                "plan.mode",
                &json!({"sessionId": "abcdef1234", "active": active}),
            );
            assert_eq!(footer(&model).contains("plan"), active);
        }
        set_status(&mut model, SessionStatus::Running);
        assert!(footer(&model).starts_with("m-1"));
        assert!(!footer(&model).contains("plan"));
    }

    #[test]
    fn ctrl_d_requires_empty_buffers_and_the_help_hint_an_empty_message() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut model = model_with_session();
        set_status(&mut model, SessionStatus::Idle);
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(rendered(&model).contains("? help"));
        model.input = "composer draft".into();
        assert!(!rendered(&model).contains("? help"));
        assert!(model.on_key(ctrl_d).is_none());
        assert!(!model.quit);
        model.input.clear();
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-1", "question": "Why?"}),
        );
        press(&mut model, KeyCode::Char('x'));
        assert!(!rendered(&model).contains("? help"));
        assert!(model.on_key(ctrl_d).is_none());
        assert!(!model.quit);
        press(&mut model, KeyCode::Backspace);
        // `?` would go to the answer.
        assert!(!rendered(&model).contains("? help"));
        assert!(model.on_key(ctrl_d).is_none());
        assert!(model.quit);
    }

    #[test]
    fn remaining_context_is_hidden_for_a_zero_budget() {
        let mut model = model_with_session();
        model.apply_event(
            "runtime.info",
            &json!({"sessionRef": "n-1", "provider": "Anthropic"}),
        );
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "usage": {"input": 30, "output": 0, "effectiveBudget": 0}}),
        );
        assert!(!rendered(&model).contains("context"));
    }

    #[test]
    fn command_diagnostic_is_readable_and_recorded_once() {
        let mut model = model_with_session();
        submit(&mut model, "/effort bogus");
        for (width, height) in SIZES {
            let screen = rows(&snapshot(&model, width, height));
            let transcript = screen[..screen.len() - 4].join("\n");
            assert_eq!(transcript.matches("Unknown effort bogus").count(), 1);
            for value in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
                assert!(transcript.contains(value), "{transcript}");
            }
        }
        assert_eq!(model.transcript("n-1").len(), 1);
    }

    #[test]
    fn a_refused_switch_is_readable_at_45_columns() {
        use ratatui::crossterm::event::KeyCode;

        /// The screen above the composer, with its wrapped lines joined.
        fn transcript(model: &Model) -> String {
            let screen = rows(&snapshot(model, 45, 20));
            let lines: Vec<_> = screen[..screen.len() - 4]
                .iter()
                .map(|l| l.trim())
                .collect();
            lines.join(" ")
        }

        // What the worker reports for a refused Tab or Shift+Tab.
        for reason in [
            "the jcode SDK cannot clear a previously set reasoning-effort override; choose the explicit `none` effort instead",
            "Invalid config /w/.eht/config.yaml at line 1, column 8",
        ] {
            let mut model = model_with_session();
            model.workspace = "/very-long-directory/project".into();
            let mut session = model.current().unwrap().clone();
            session.model = Some("claude-model-with-a-long-name".into());
            session.mode = Some("interactive".into());
            model.apply_event("sessions", &json!({"sessions": [session]}));
            model.command_diagnostic(reason.into());
            let shown = transcript(&model);
            assert!(shown.contains(reason), "{shown}");
        }
        // Without a Session the UI refuses by itself.
        for key in [KeyCode::Tab, KeyCode::BackTab] {
            let mut model = Model::new(
                "/very-long-directory/project".into(),
                VisibilitySettings::default(),
            );
            press(&mut model, key);
            let shown = transcript(&model);
            assert!(shown.contains("No Session selected"), "{shown}");
        }
    }

    #[test]
    fn tool_label_survives_a_truncated_later_input_field() {
        use crate::event::{MAX_TEXT_BYTES, StreamChunk, TurnAccumulator};
        use jcode_sdk::ApiEvent;

        let mut model = model_with_session();
        let mut turn = TurnAccumulator::default();
        let events = [
            ApiEvent::ToolStart {
                session_id: "n-1".into(),
                call_id: "edit".into(),
                name: "edit".into(),
            },
            ApiEvent::ToolInputDelta {
                session_id: "n-1".into(),
                call_id: "edit".into(),
                delta: r#"{"path":"src/important.rs","replacement":""#.into(),
            },
            ApiEvent::ToolInputDelta {
                session_id: "n-1".into(),
                call_id: "edit".into(),
                delta: "x".repeat(MAX_TEXT_BYTES),
            },
            ApiEvent::ToolDone {
                session_id: "n-1".into(),
                call_id: "edit".into(),
                name: "edit".into(),
                output: "updated".into(),
                error: None,
            },
        ];
        for (index, event) in events.into_iter().enumerate() {
            if let Some(chunk) = turn.push(event) {
                let StreamChunk::Tool(tool) = chunk else {
                    panic!("missing tool projection");
                };
                assert!(tool.input.len() <= 2048 + '…'.len_utf8());
                assert!(tool.display_argument.len() <= 2048 + '…'.len_utf8());
                model.apply_event("stream", &json!({"sessionRef": "n-1", "tool": tool}));
            }
            if index >= 2 {
                let state = if index == 2 { "running" } else { "done" };
                assert!(rendered(&model).contains(&format!("edit src/important.rs · {state}")));
            }
        }
    }

    #[test]
    fn a_narrow_heading_keeps_the_models_name_longest() {
        let heading = |name, effort, width| super::heading_settings(name, effort, width);
        let name = "a-model-with-a-long-name";
        for (width, expected) in [
            (
                100,
                "a-model-with-a-long-name · high (config default)    /help commands · eht --continue resumes",
            ),
            (
                70,
                "a-model-with-a-long-name · high (config default)    /help commands",
            ),
            (50, "a-model-with-a-long-name · high (config default)"),
            (40, "a-model-with-a-long-name · high (config)"),
            (36, "a-model-with-a-long… · high (config)"),
            (30, "a-model-with-a-long-name"),
            (10, "a-model-w…"),
        ] {
            assert_eq!(heading(name, "high (config default)", width), expected);
        }
        // A short name leaves room for `/help` sooner.
        assert_eq!(heading("m-1", "high", 30), "m-1 · high    /help commands");
    }

    #[test]
    fn the_footer_names_the_mode_and_where_the_effort_comes_from() {
        let mut model = model_with_session();
        let mut session = model.current().unwrap().clone();
        session.mode = Some("interactive".into());
        for (effort, config, wide, narrow) in [
            (Some("high"), Some("low"), "high", "high"),
            (None, Some("high"), "high (config default)", "high (config)"),
            (None, None, "default effort", "default effort"),
        ] {
            let level =
                |name: Option<&str>| name.map(|name| serde_json::from_value(json!(name)).unwrap());
            session.reasoning_effort = level(effort);
            session.config_effort = level(config);
            model.apply_event("sessions", &json!({"sessions": [session]}));
            for (width, effort, mode) in [(100, wide, "interactive"), (60, narrow, "inter")] {
                let footer = rows(&snapshot(&model, width, 24)).pop().unwrap();
                assert!(
                    footer.contains(&format!("m-1 · {effort} · {mode}")),
                    "{footer}"
                );
            }
        }
    }

    #[test]
    fn the_footer_names_the_effort_of_the_spec_or_of_the_turn() {
        let mut model = model_with_session();
        let mut session = model.current().unwrap().clone();
        session.reasoning_effort = None;
        session.model_effort = Some(ReasoningEffort::Low);
        session.config_effort = Some(ReasoningEffort::High);
        model.apply_event("sessions", &json!({"sessions": [session]}));
        for (width, expected) in [(100, "m-1 · low (model spec)"), (60, "m-1 · low (spec)")] {
            let footer = rows(&snapshot(&model, width, 24)).pop().unwrap();
            assert!(footer.contains(expected), "{footer}");
        }
        // A fallback model runs on its own effort.
        session.status = SessionStatus::Running;
        model.apply_event("sessions", &json!({"sessions": [session]}));
        model.apply_event(
            "runtime.info",
            &json!({"sessionRef": session.native_ref, "model": "b", "effort": "max",
                    "note": "fallback"}),
        );
        let footer = rows(&snapshot(&model, 100, 24)).pop().unwrap();
        assert!(footer.contains(" · fallback · max"), "{footer}");
    }

    #[test]
    fn dense_footer_reserves_the_full_status() {
        let mut model = model_with_session();
        model.workspace = "/very-long-directory".repeat(4) + "/project";
        let mut session = model.current().unwrap().clone();
        session.reasoning_effort = None;
        model.apply_event("sessions", &json!({"sessions": [session]}));
        model.apply_event("runtime.info", &json!({
            "sessionRef": "n-1", "provider": "Anthropic", "model": "recognizable-model-with-a-long-suffix", "planMode": true
        }));
        model.apply_event(
            "stream",
            &json!({
                "sessionRef": "n-1", "usage": {"input": 0, "output": 0, "effectiveBudget": 100}
            }),
        );
        let footer = |m: &Model, width| rows(&snapshot(m, width, 24)).pop().unwrap();
        let status = footer(&model, 76);
        assert!(status.ends_with("running"), "{status}");
        for field in [
            "recognizable",
            "default effort",
            "100% context left",
            "plan",
            "oject",
        ] {
            assert!(status.contains(field), "{status}");
        }
        model.set_workflow_runs(vec![crate::workflow::WorkflowRunView {
            id: "run".into(),
            name: "a very long workflow name".repeat(4),
            status: "running".into(),
            agents: vec![],
            phases: vec![],
            outcome: None,
        }]);
        let status = footer(&model, 76);
        assert!(status.ends_with("running · 0/0"), "{status}");
        let status = footer(&model, 60);
        assert!(status.starts_with("re"), "{status}");
        for field in ["oject", "default effort", "100% context", "plan"] {
            assert!(status.contains(field), "{status}");
        }
        assert!(status.ends_with("0/0"), "{status}");
    }

    #[test]
    fn footer_prioritizes_left_fields_and_workflow_counts() {
        let mut model = model_with_session();
        model.apply_event(
            "runtime.info",
            &json!({"sessionRef": "n-1", "provider": "Anthropic", "model": "recognizable-model-with-a-long-suffix", "planMode": true}),
        );
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-1", "usage": {"input": 30, "output": 0, "effectiveBudget": 100}}),
        );
        model.notice =
            Some("A long notice that should not take space from the required fields".into());
        for (width, height) in SIZES {
            let buffer = snapshot(&model, width, height);
            let footer = rows(&buffer).pop().unwrap();
            for field in [
                "recognizable-",
                "high",
                "70% context left",
                "plan",
                "/w",
                "A long notice",
            ] {
                assert!(footer.contains(field), "{footer}");
            }
            let plan = footer.find(" · plan").unwrap() + " · ".len();
            let column = u16::try_from(unicode_width(&footer[..plan])).unwrap();
            assert_eq!(buffer[(column, height - 1)].fg, Color::Yellow);
        }
        model.notice = None;
        model.set_workflow_runs(vec![crate::workflow::WorkflowRunView {
            id: "run".into(),
            name: "name that is too long to show in its entirety".repeat(4),
            status: "paused".into(),
            agents: vec![],
            phases: vec![],
            outcome: None,
        }]);
        for (width, height) in SIZES {
            let footer = rows(&snapshot(&model, width, height)).pop().unwrap();
            assert!(footer.contains("paused · 0/0 agents"), "{footer}");
        }
    }

    #[test]
    fn advisor_has_a_tool_marker_and_advisor_label() {
        let mut model = model_with_session();
        model.apply_event(
            "tool.advisor",
            &json!({
                "subject": "the proposed plan", "opinion": "check rollback before shipping"
            }),
        );
        let screen = rendered(&model);
        assert!(
            screen
                .lines()
                .any(|row| row.trim_start().starts_with("● advisor")),
            "{screen}"
        );
    }
}
