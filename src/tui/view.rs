//! Draws a [`Model`]: Session sidebar, transcript, input line, status line,
//! and the question popup on top when one is open.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::domain::magic_words::find_magic_words;
use crate::domain::visibility::apply_visibility;
use crate::types::{SessionStatus, VisibilityCategory};

use super::model::{EntryKind, Model};

pub fn draw(frame: &mut Frame<'_>, model: &Model) {
    let [body, input, status] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let [sidebar, main] =
        Layout::horizontal([Constraint::Length(28), Constraint::Min(10)]).areas(body);

    draw_sessions(frame, model, sidebar);
    draw_transcript(frame, model, main);
    draw_input(frame, model, input);
    draw_status(frame, model, status);
    if model.workflows.open {
        draw_workflows(frame, model, frame.area());
    }
    if !model.questions.is_empty() {
        draw_question(frame, model, frame.area());
    }
}

/// One-line agent counts by status, for phase rows and the footer.
fn wf_counts(agents: &[&crate::workflow::WorkflowAgentView]) -> String {
    let mut parts = Vec::new();
    for status in ["running", "queued", "done", "failed", "stopped"] {
        let count = agents.iter().filter(|agent| agent.status == status).count();
        if count > 0 {
            parts.push(format!("{count} {status}"));
        }
    }
    if parts.is_empty() {
        "idle".to_string()
    } else {
        parts.join(" · ")
    }
}

fn wf_status_color(status: &str) -> Color {
    match status {
        "running" => Color::Green,
        "queued" | "paused" => Color::Yellow,
        "done" => Color::Gray,
        "failed" | "stopped" => Color::Red,
        _ => Color::White,
    }
}

#[allow(clippy::too_many_lines)]
fn draw_workflows(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    use super::model::WfLevel;
    let panel = &model.workflows;
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Workflows · ↑↓ select · Enter drill · Esc back/close · p pause/resume · x stop · r restart · s save · f filter ");
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let mut lines: Vec<Line<'_>> = Vec::new();
    match panel.level {
        WfLevel::Runs => {
            if panel.runs.is_empty() {
                lines.push(Line::from(
                    "No workflow runs yet. ultracode or eht_workflow starts one.",
                ));
            }
            for (i, run) in panel.runs.iter().enumerate() {
                let selected = i == panel.run;
                let agents: Vec<_> = run.agents.iter().collect();
                let line = Line::from(vec![
                    if selected { "> ".into() } else { "  ".into() },
                    Span::styled(run.name.clone(), wf_status_color(&run.status)),
                    Span::raw(format!(
                        " · {} · {} agents · {}",
                        run.status,
                        run.agents.len(),
                        wf_counts(&agents)
                    )),
                ]);
                lines.push(if selected { line.reversed() } else { line });
            }
        }
        WfLevel::Phases => {
            let phases = panel.phases();
            let Some(run) = panel.current_run() else {
                lines.push(Line::from("Run gone."));
                frame.render_widget(Paragraph::new(lines), inner);
                return;
            };
            lines.push(Line::from(format!(
                "{} · {} · {} agents",
                run.name,
                run.status,
                run.agents.len()
            )));
            lines.push(Line::default());
            for (i, phase) in phases.iter().enumerate() {
                let selected = i == panel.phase;
                let agents: Vec<_> = run
                    .agents
                    .iter()
                    .filter(|agent| {
                        agent.phase.as_deref().unwrap_or(super::model::WF_NO_PHASE) == phase
                    })
                    .collect();
                let line = Line::from(format!(
                    "{} {} — {}",
                    if selected { '>' } else { ' ' },
                    phase,
                    wf_counts(&agents)
                ));
                lines.push(if selected { line.reversed() } else { line });
            }
        }
        WfLevel::Agents => {
            const FILTERS: [&str; 6] = ["all", "running", "queued", "done", "failed", "stopped"];
            let agents = panel.agents();
            lines.push(Line::from(format!(
                "agents · filter: {} (f cycles)",
                FILTERS[panel.filter]
            )));
            lines.push(Line::default());
            for (i, agent) in agents.iter().enumerate() {
                let selected = i == panel.agent;
                let label = agent
                    .label
                    .clone()
                    .unwrap_or_else(|| format!("agent {}", agent.seq));
                let line = Line::from(vec![
                    if selected { "> ".into() } else { "  ".into() },
                    Span::styled(format!("#{:<3}", agent.seq), Color::DarkGray),
                    Span::styled(label, wf_status_color(&agent.status)),
                    Span::raw(format!(" · {}", agent.status)),
                ]);
                lines.push(if selected { line.reversed() } else { line });
            }
            if agents.is_empty() {
                lines.push(Line::from("No agents in this view."));
            }
        }
        WfLevel::Detail => {
            let agents = panel.agents();
            if let Some(agent) = agents.get(panel.agent) {
                let cap = if panel.detail_expanded {
                    usize::MAX
                } else {
                    400
                };
                lines.push(Line::from(format!(
                    "agent #{} · {} · attempts {}{}",
                    agent.seq,
                    agent.status,
                    agent.attempts,
                    agent
                        .label
                        .as_ref()
                        .map(|label| format!(" · {label}"))
                        .unwrap_or_default()
                )));
                lines.push(Line::default());
                lines.push(Line::from("prompt:".dark_gray()));
                for line in agent.prompt.chars().take(cap).collect::<String>().lines() {
                    lines.push(Line::from(format!("  {line}")));
                }
                if !agent.tool_calls.is_empty() {
                    lines.push(Line::default());
                    lines.push(Line::from("tool calls:".dark_gray()));
                    for call in &agent.tool_calls {
                        let color = match call.state.as_str() {
                            "running" => Color::Yellow,
                            "failed" => Color::Red,
                            _ => Color::Green,
                        };
                        lines.push(Line::from(vec![
                            Span::raw(format!("  {}", call.name)),
                            Span::styled(format!(" · {}", call.state), color),
                        ]));
                    }
                }
                if let Some(error) = &agent.error {
                    lines.push(Line::default());
                    lines.push(Line::styled("error:".to_string(), Color::Red));
                    for line in error.lines() {
                        lines.push(Line::from(format!("  {line}")));
                    }
                }
                if let Some(result) = &agent.result {
                    lines.push(Line::default());
                    lines.push(Line::from("result:".dark_gray()));
                    for line in result.chars().take(cap).collect::<String>().lines() {
                        lines.push(Line::from(format!("  {line}")));
                    }
                }
                lines.push(Line::default());
                lines.push(Line::from(
                    "Enter expands/collapses · j/k scroll · Esc back".dark_gray(),
                ));
            } else {
                lines.push(Line::from("Agent gone."));
            }
        }
    }
    let scroll = if panel.level == WfLevel::Detail {
        panel.detail_scroll
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

fn status_glyph(status: SessionStatus) -> (&'static str, Color) {
    match status {
        SessionStatus::Running => ("●", Color::Green),
        SessionStatus::WaitingForInput => ("?", Color::Yellow),
        SessionStatus::Idle => ("○", Color::Gray),
        SessionStatus::Error => ("✕", Color::Red),
    }
}

fn draw_sessions(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let items: Vec<ListItem<'_>> = model
        .sessions
        .iter()
        .map(|session| {
            let (glyph, color) = status_glyph(session.status);
            let short: String = session.id.chars().take(8).collect();
            let mut spans = vec![Span::styled(glyph, color), Span::raw(format!(" {short}"))];
            if model.plan_mode(&session.id) {
                spans.push(Span::styled(" plan", Color::Magenta));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(model.selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(" Sessions "))
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        area,
        &mut state,
    );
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

fn transcript_text(model: &Model) -> Text<'_> {
    let Some(session) = model.current() else {
        return Text::from(format!(
            "Workspace {}\nNo Session yet. /new creates one; /help lists commands.",
            model.workspace
        ));
    };
    let mut lines: Vec<Line<'_>> = Vec::new();
    for entry in model.transcript(&session.native_ref) {
        match entry.kind {
            EntryKind::Prompt => {
                for line in entry.text.lines() {
                    lines.push(Line::from(vec!["› ".bold(), line.to_string().bold()]));
                }
            }
            EntryKind::Card => {
                for line in entry.text.lines() {
                    lines.push(Line::styled(line.to_string(), Color::Magenta));
                }
            }
            EntryKind::Output(category) => {
                let projection = if model.expanded {
                    crate::domain::visibility::VisibilityProjection {
                        visible: model.visibility.mode(category)
                            != crate::types::VisibilityMode::Hidden,
                        text: entry.text.clone(),
                        folded: false,
                        fold_count: 0,
                    }
                } else {
                    apply_visibility(category, &entry.text, &model.visibility)
                };
                if !projection.visible {
                    continue;
                }
                for line in projection.text.lines() {
                    lines.push(Line::styled(line.to_string(), category_style(category)));
                }
                if projection.folded {
                    lines.push(Line::styled(
                        format!("… {} more lines (Ctrl-E)", projection.fold_count),
                        Color::DarkGray,
                    ));
                }
            }
        }
    }
    Text::from(lines)
}

fn draw_transcript(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let title = model.current().map_or_else(
        || " EHT ".to_string(),
        |s| {
            format!(
                " {} · {} · {} ",
                s.native_ref,
                s.model.as_deref().unwrap_or("default model"),
                s.reasoning_effort.map_or("default effort", |e| e.as_str())
            )
        },
    );
    let paragraph = Paragraph::new(transcript_text(model))
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title(title));
    let inner_height = area.height.saturating_sub(2);
    let total =
        u16::try_from(paragraph.line_count(area.width.saturating_sub(2))).unwrap_or(u16::MAX);
    let bottom = total.saturating_sub(inner_height);
    let offset = bottom.saturating_sub(model.scroll);
    frame.render_widget(paragraph.scroll((offset, 0)), area);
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
    let editing = model.questions.is_empty();
    let text = if editing { model.input.as_str() } else { "" };
    frame.render_widget(
        Paragraph::new(input_line(text)).block(Block::default().borders(Borders::ALL)),
        area,
    );
    if editing {
        let width = u16::try_from(unicode_width(text)).unwrap_or(u16::MAX);
        frame.set_cursor_position((
            area.x.saturating_add(1).saturating_add(width),
            area.y.saturating_add(1),
        ));
    }
}

fn draw_status(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let text = model.notice.clone().unwrap_or_else(|| {
        let base = format!("{} · /help · Ctrl-D quit", model.workspace);
        match model.workflow_progress_line() {
            Some(line) => format!("{line} — {base}"),
            None => base,
        }
    });
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
        area,
    );
}

fn draw_question(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let question = &model.questions[0];
    let options = question.options.as_deref().unwrap_or(&[]);
    let mut lines: Vec<Line<'_>> = question
        .question
        .lines()
        .map(|line| Line::from(line.to_string()))
        .collect();
    lines.push(Line::default());
    for (i, option) in options.iter().enumerate() {
        let selected = i == model.option_cursor && model.input.is_empty();
        let line = Line::from(format!("{} {option}", if selected { '>' } else { ' ' }));
        lines.push(if selected { line.reversed() } else { line });
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        "answer: ".dark_gray(),
        model.input.as_str().into(),
    ]));
    let waiting = model.questions.len() - 1;
    let title = if waiting > 0 {
        format!(" Question · {waiting} more waiting ")
    } else {
        " Question ".to_string()
    };

    let width = area.width.saturating_sub(8).min(90);
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(" ↑↓ choose · type to answer freely · Enter send "),
        ),
        popup,
    );
}

/// Display width of `text`; wide (CJK) characters take two cells.
fn unicode_width(text: &str) -> usize {
    Line::from(text).width()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use super::*;
    use crate::types::VisibilitySettings;

    fn rendered(model: &Model) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| draw(frame, model)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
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
    fn question_popup_lists_options() {
        let mut model = model_with_session();
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q", "sessionRef": "n-1", "question": "Ship it?",
                    "options": ["yes-option", "no-option"]}),
        );
        let screen = rendered(&model);
        assert!(screen.contains("Ship it?"));
        assert!(screen.contains("> yes-option"));
        assert!(screen.contains("  no-option"));
    }
}
