//! Renders the single-session transcript, bottom dock, composer and footer.

mod dock;

#[cfg(test)]
mod grids;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::domain::magic_words::find_magic_words;
use crate::domain::visibility::{VisibilityProjection, apply_visibility};
use crate::event::digest::{DiffLine, DiffParser, DiffRow, DiffRowKind};
use crate::event::{ToolBlock, ToolState};
use crate::types::{ReasoningEffort, SessionStatus, VisibilityCategory, VisibilityMode};

use super::model::{EntryKind, Focus, Model};

pub fn draw(frame: &mut Frame<'_>, model: &Model) {
    let area = frame.area();
    let workflow = model
        .workflows
        .open
        .then(|| dock::workflows(model, area.width));
    let question = dock::question(model, area.width);
    let working = model.working();
    let heading_height = 2;
    let composer_height = 3;
    let dock_limit = (area.height / 2).min(
        area.height
            .saturating_sub(heading_height + composer_height + 3),
    );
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
    let [heading, body, work, wf, ask, input, footer] = Layout::vertical([
        Constraint::Length(heading_height),
        Constraint::Min(1),
        Constraint::Length(u16::from(working.is_some())),
        Constraint::Length(workflow_height),
        Constraint::Length(question_height),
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
                "{} Working ({}s · Ctrl-C to interrupt){progress}",
                SPINNER[tick],
                elapsed.as_secs()
            )),
            work,
        );
    }
    if let Some(workflow) = workflow {
        workflow.draw(frame, wf);
    }
    if let Some(question) = question {
        model.question_viewport.set(question.draw(frame, ask));
    }
    draw_input(frame, model, input);
    draw_status(frame, model, footer);
}

fn draw_heading(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    const HINT: &str = "    /help commands · eht --continue resumes";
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
    let effort = format!(" · {}", status_effort(model));
    let fixed = unicode_width(&effort) + unicode_width(HINT);
    let name = short_name(
        status_model_name(model),
        usize::from(area.width).saturating_sub(fixed),
    );
    let lines = vec![
        Line::from(vec!["eht".bold(), details.into()]),
        Line::from(format!("{name}{effort}{HINT}")).dark_gray(),
    ];
    frame.render_widget(Paragraph::new(lines), area);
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
                for line in entry.text.lines() {
                    lines.push(Line::from(vec!["› ".cyan().bold(), line.bold()]));
                }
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
            // Set turns apart, and tools from the text around them.
            let gap = previous.is_some_and(|previous| {
                entry.kind == EntryKind::Prompt
                    || (previous == EntryKind::Tool) != (entry.kind == EntryKind::Tool)
            });
            if gap {
                lines.insert(start, Line::default());
            }
            previous = Some(entry.kind);
        }
    }
    Text::from(lines)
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
    let elapsed = tool.millis();
    let suffix = format!(" · {state} {}.{:01}s", elapsed / 1000, elapsed % 1000 / 100);
    let digest = &tool.digest;
    let done = tool.state == ToolState::Done;
    let listing = done && tool.name == "read" && digest.numbered > 0;
    let diff = done && tool.edits_files() && !digest.diff.is_empty();
    let counts: Vec<Span<'_>> = if listing {
        let unit = if digest.numbered == 1 {
            "line"
        } else {
            "lines"
        };
        vec![format!("  {} {unit}", digest.numbered).dark_gray()]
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
        if listing {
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
    let bottom = total.saturating_sub(area.height);
    frame.render_widget(
        paragraph.scroll((bottom.saturating_sub(model.scroll), 0)),
        area,
    );
}

fn input_line(input: &str) -> Line<'_> {
    let mut spans = Vec::new();
    let mut at = 0;
    for hit in find_magic_words(input) {
        if hit.start < at {
            continue;
        }
        spans.push(Span::raw(&input[at..hit.start]));
        spans.push(Span::styled(
            &input[hit.start..hit.end],
            Style::default().fg(Color::Yellow).bold(),
        ));
        at = hit.end;
    }
    spans.push(Span::raw(&input[at..]));
    Line::from(spans)
}

fn draw_input(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let editing = model.focus == Focus::Input;
    let text = model.input.as_str();
    let mut line = input_line(text);
    if text.is_empty() {
        line.spans.push(if editing {
            "Message eht · /help for commands".dark_gray()
        } else {
            "Tab to message eht".dark_gray()
        });
    }
    line.spans.insert(0, "› ".cyan());
    let cursor_offset = u16::try_from(unicode_width(text))
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let scroll = cursor_offset.saturating_sub(area.width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(line)
            .block(
                Block::default()
                    .borders(Borders::TOP | Borders::BOTTOM)
                    .border_style(Color::DarkGray),
            )
            .scroll((0, scroll)),
        area,
    );
    if editing && area.width > 0 && area.height > 1 {
        frame.set_cursor_position((area.x + cursor_offset.saturating_sub(scroll), area.y + 1));
    }
}

fn status_model_name(model: &Model) -> &str {
    let current = model.current();
    let runtime = model.runtime();
    model
        .current_turn_runtime()
        .and_then(|r| r.model.as_deref())
        .or_else(|| current.and_then(|s| s.model.as_deref()))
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

fn status_effort(model: &Model) -> &str {
    model
        .current()
        .and_then(|session| session.reasoning_effort.map(ReasoningEffort::as_str))
        .or_else(|| model.runtime().and_then(|r| r.effort.as_deref()))
        .unwrap_or("default effort")
}

fn draw_status(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let current = model.current();
    let turn_runtime = model.current_turn_runtime();
    let name = status_model_name(model);
    let effort = status_effort(model);
    let workspace = model.workspace_label();
    let mut fields = vec![Span::raw(format!(" · {effort}"))];
    if let Some(percent) = model.remaining_context() {
        // A narrow footer needs the cells for the status.
        let left = if area.width < 70 { "" } else { " left" };
        fields.push(Span::raw(format!(" · {percent}% context{left}")));
    }
    if turn_runtime
        .and_then(|runtime| runtime.plan_mode)
        .unwrap_or_else(|| current.is_some_and(|s| model.plan_mode(&s.id)))
    {
        fields.extend([" · ".into(), "plan".yellow()]);
    }
    let width = usize::from(area.width);
    let required = fields.iter().map(Span::width).sum::<usize>() + 4;
    let available = width.saturating_sub(required);
    let workspace_width = unicode_width(&workspace);
    let workspace_min = workspace_width.min(12).min(available / 3);
    let workspace_floor = workspace_width.min(6);
    let name_min = unicode_width(name).min(18).min(available - workspace_min);
    let mut right_budget = available.saturating_sub(workspace_min + name_min + 1);
    let mut workflow_reserved = false;
    let (mut right, workflow_name) = if let Some(notice) = &model.notice {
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
            _ if model.input.is_empty() && model.question_answer.is_empty() => "Ctrl-D quit",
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
                    line.contains("Working") && line.contains(&format!("step {display}"))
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
                        assert_eq!(model.scroll, 0);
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
                assert_eq!(model.scroll, 0);
                press(&mut model, KeyCode::PageUp);
                assert_eq!(model.scroll, 10);
                press(&mut model, KeyCode::PageDown);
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
    fn quit_hint_and_ctrl_d_both_require_empty_buffers() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut model = model_with_session();
        set_status(&mut model, SessionStatus::Idle);
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        model.input = "composer draft".into();
        assert!(!rendered(&model).contains("Ctrl-D quit"));
        assert!(model.on_key(ctrl_d).is_none());
        assert!(!model.quit);
        model.input.clear();
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-1", "question": "Why?"}),
        );
        press(&mut model, KeyCode::Char('x'));
        assert!(!rendered(&model).contains("Ctrl-D quit"));
        assert!(model.on_key(ctrl_d).is_none());
        assert!(!model.quit);
        press(&mut model, KeyCode::Backspace);
        assert!(rendered(&model).contains("Ctrl-D quit"));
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
