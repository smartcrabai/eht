//! Non-blocking panes above the composer.

use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use super::{Focus, Model};
use crate::auth::{self, Wait};
use crate::models::Choice;
use crate::tui::choices::{ChoiceList, ListKind};
use crate::tui::model::login::Stage;
use crate::tui::model::mcp_add::Step;

pub(super) struct Dock<'a> {
    title: Option<Line<'a>>,
    lines: Vec<Line<'a>>,
    /// Stays below the lines while they scroll.
    hints: Vec<Line<'a>>,
    selected: usize,
    scroll: Option<u16>,
    /// Line and column of the text cursor.
    cursor: Option<(usize, u16)>,
}

fn rows(lines: &[Line<'_>], width: u16) -> u16 {
    u16::try_from(
        Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .line_count(width),
    )
    .unwrap_or(u16::MAX)
}

impl<'a> Dock<'a> {
    fn new(
        title: impl Into<Line<'a>>,
        lines: Vec<Line<'a>>,
        selected: usize,
        scroll: Option<u16>,
    ) -> Self {
        Self {
            title: Some(title.into().bold()),
            lines,
            hints: Vec::new(),
            selected,
            scroll,
            cursor: None,
        }
    }

    fn heading_height(&self, width: u16) -> u16 {
        self.title
            .as_ref()
            .map_or(0, |title| rows(std::slice::from_ref(title), width))
    }

    fn hints_height(&self) -> u16 {
        u16::try_from(self.hints.len()).unwrap_or(u16::MAX)
    }

    pub(super) fn height(&self, width: u16) -> u16 {
        self.heading_height(width)
            .saturating_add(rows(&self.lines, width))
            .saturating_add(self.hints_height())
            .saturating_add(1)
    }

    pub(super) fn draw(self, frame: &mut Frame<'_>, area: Rect) -> (u16, u16, u16) {
        if area.is_empty() {
            return (0, 0, 0);
        }
        let area = if area.height > 2 {
            let rule = Block::default()
                .borders(Borders::TOP)
                .border_style(Color::DarkGray);
            let inner = rule.inner(area);
            frame.render_widget(rule, area);
            inner
        } else {
            area
        };
        let heading_height = self
            .heading_height(area.width)
            .min(area.height.saturating_sub(1).max(1));
        // One row must stay for the selected line.
        let hints_height = self
            .hints_height()
            .min(area.height.saturating_sub(heading_height + 1));
        let [title, content, hints] = Layout::vertical([
            Constraint::Length(heading_height),
            Constraint::Min(0),
            Constraint::Length(hints_height),
        ])
        .areas(area);
        let wrap = Wrap { trim: false };
        let selected_end = rows(
            &self.lines[..self.selected.saturating_add(1).min(self.lines.len())],
            content.width,
        );
        let max_scroll = rows(&self.lines, content.width).saturating_sub(content.height);
        let offset = self
            .scroll
            .unwrap_or_else(|| selected_end.saturating_sub(content.height))
            .min(max_scroll);
        if let Some((line, column)) = self.cursor {
            let row = rows(&self.lines[..line], content.width).checked_sub(offset);
            if let Some(row) = row.filter(|row| *row < content.height && content.width > 0) {
                let x = column.min(content.width - 1);
                frame.set_cursor_position((content.x + x, content.y + row));
            }
        }
        if let Some(text) = self.title {
            frame.render_widget(Paragraph::new(text).wrap(wrap), title);
        }
        frame.render_widget(Paragraph::new(self.hints), hints);
        frame.render_widget(
            Paragraph::new(self.lines).wrap(wrap).scroll((offset, 0)),
            content,
        );
        (offset, max_scroll, content.height)
    }
}

/// Put as many hints on each line as fit, without breaking one.
fn hint_lines(hints: &[&str], width: u16) -> Vec<Line<'static>> {
    let mut rows: Vec<String> = Vec::new();
    for hint in hints {
        match rows.last_mut() {
            Some(row)
                if super::unicode_width(row) + 3 + super::unicode_width(hint)
                    <= usize::from(width) =>
            {
                row.push_str(" · ");
                row.push_str(hint);
            }
            _ => rows.push((*hint).to_string()),
        }
    }
    rows.into_iter()
        .map(|row| Line::from(row).dark_gray())
        .collect()
}

/// One row of the argument list; a long name is cut, not its login or mark.
fn choice_row(choice: &Choice, selected: bool, mark: &'static str, width: u16) -> Line<'static> {
    let mut login = if choice.provider.is_empty() {
        String::new()
    } else {
        format!(" · {}", choice.provider)
    };
    let mark = if choice.current { mark } else { "" };
    let width = usize::from(width).saturating_sub(2 + mark.len());
    let name_width = super::unicode_width(&choice.name);
    if name_width + super::unicode_width(&login) > width {
        // The login takes at most half of a row too short for both.
        let room = (width / 2).max(width.saturating_sub(name_width));
        if super::unicode_width(&login) > room {
            login = format!("{}…", super::clipped(&login, room.saturating_sub(1)));
        }
    }
    let room = width.saturating_sub(super::unicode_width(&login));
    let name = if name_width > room {
        format!("{}…", super::clipped(&choice.name, room.saturating_sub(1)))
    } else {
        choice.name.clone()
    };
    let line = Line::from(vec![
        if selected { "› ".into() } else { "  ".into() },
        Span::raw(name),
        // Uncoloured when selected, so that the highlight is one block.
        Span::styled(
            login,
            if selected {
                Color::Reset
            } else {
                Color::DarkGray
            },
        ),
        mark.bold(),
    ]);
    if selected { line.reversed() } else { line }
}

/// The columns of one `/mcp` row. A row too long for the screen wraps, so that
/// the status is never cut off.
fn mcp_rows<'a>(model: &Model, list: &ChoiceList, width: u16) -> Vec<Line<'a>> {
    let rows: Vec<[String; 5]> = list
        .matches()
        .filter_map(|choice| model.mcp_row(choice))
        .map(|server| {
            let [scope, transport, enabled, status] = server.cells();
            [server.name.clone(), scope, transport, enabled, status]
        })
        .collect();
    let widths: [usize; 5] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| super::unicode_width(&row[column]))
            .max()
            .unwrap_or(0)
    });
    let aligned = 2 + widths.iter().sum::<usize>() + 2 * 4 <= usize::from(width);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let selected = index == list.cursor;
            let mut text = String::from(if selected { "› " } else { "  " });
            for (column, (cell, column_width)) in row.iter().zip(widths).enumerate() {
                if column > 0 {
                    text.push_str(if aligned { "  " } else { " · " });
                }
                text.push_str(cell);
                if aligned && column < 4 {
                    let pad = column_width.saturating_sub(super::unicode_width(cell));
                    text.extend(std::iter::repeat_n(' ', pad));
                }
            }
            let line = Line::from(text);
            if selected { line.reversed() } else { line }
        })
        .collect()
}

pub(super) fn choices(model: &Model, width: u16) -> Option<Dock<'_>> {
    let list = model.choices.as_ref()?;
    let mut title = list.kind.title();
    if !list.subject.is_empty() {
        title = format!("{title} {}", list.subject);
    }
    if !list.filter.is_empty() {
        title = format!("{title} · filter: {}", list.filter);
    }
    let mut lines: Vec<_> = list
        .matches()
        .enumerate()
        .map(|(index, choice)| {
            let mark = if list.kind.is_auth() {
                " (logged in)"
            } else {
                " (current)"
            };
            choice_row(choice, index == list.cursor, mark, width)
        })
        .collect();
    if list.kind == ListKind::Mcp {
        lines = mcp_rows(model, list, width);
    }
    let loading = list.loading.is_some();
    if loading {
        lines = vec![Line::from(if list.kind == ListKind::Mcp {
            "  Loading MCP servers…"
        } else if list.kind.is_auth() {
            "  Checking logins…"
        } else {
            "  Loading models…"
        })];
    } else if lines.is_empty() {
        lines.push(if list.kind == ListKind::Mcp && list.filter.is_empty() {
            Line::from("  No MCP servers configured").dark_gray()
        } else {
            Line::from("  No match · Backspace edits the filter").dark_gray()
        });
    }
    if list.kind == ListKind::Mcp && !loading {
        let broken = model.mcp_broken().iter();
        lines.extend(broken.map(|path| Line::from(format!("  broken: {path}")).red()));
        if let Some(note) = model.mcp_note() {
            lines.push(Line::from(format!("  {note}")).dark_gray());
        }
    }
    let hints: &[&str] = if model.focus != Focus::Choices {
        &["Tab to choose from this list"]
    } else if loading {
        &["Esc cancel", "Tab to message box"]
    } else {
        &[
            "↑↓ choose",
            "type to filter",
            "Enter select",
            "Esc close",
            "Tab to message box",
        ]
    };
    Some(Dock {
        hints: hint_lines(hints, width),
        ..Dock::new(title, lines, list.cursor, None)
    })
}

pub(super) fn question(model: &Model, width: u16) -> Option<Dock<'_>> {
    /// A longer first line scrolls with the rest of the question.
    const HEADING_ROWS: u16 = 2;
    const LABEL: &str = "Answer: ";
    let question = model.questions.first()?;
    let waiting = model.questions.len() - 1;
    let mut text = question.question.trim_start().lines();
    let mut heading = Line::from(vec!["? ".into(), text.next().unwrap_or_default().into()]);
    if waiting > 0 {
        heading.push_span(format!(" · {waiting} more waiting"));
    }
    let heading = heading.bold();
    let mut lines: Vec<_> = text.map(Line::from).collect();
    let title = if rows(std::slice::from_ref(&heading), width) > HEADING_ROWS {
        lines.insert(0, heading);
        None
    } else {
        Some(heading)
    };
    let keys_on_list =
        (model.choices.is_some() || model.login.is_some() || model.mcp_add.is_some())
            && model.focus != Focus::Question;
    let option_start = lines.len();
    lines.extend(
        question
            .options
            .iter()
            .flatten()
            .enumerate()
            .map(|(index, option)| {
                // No highlight while the keys are on the argument list.
                let selected = index == model.option_cursor
                    && model.question_answer.is_empty()
                    && !keys_on_list;
                let line = Line::from(format!(
                    "{} {}. {option}",
                    if selected { '›' } else { ' ' },
                    index + 1
                ));
                if selected { line.reversed() } else { line }
            }),
    );
    let mut cursor = None;
    let selected = if !model.question_answer.is_empty() {
        let label_width = u16::try_from(LABEL.len()).unwrap_or(0);
        let (answer, (row, column)) = model
            .question_answer
            .layout(width.saturating_sub(label_width), false);
        let row = lines.len() + usize::from(row);
        cursor = (model.focus == Focus::Question).then_some((row, label_width + column));
        lines.extend(answer.into_iter().enumerate().map(|(index, mut line)| {
            let label = if index == 0 { LABEL } else { "        " };
            line.spans.insert(0, label.into());
            line
        }));
        row
    } else if question
        .options
        .as_ref()
        .is_some_and(|options| !options.is_empty())
    {
        option_start + model.option_cursor
    } else {
        0
    };
    let choose = match question.options.as_ref().map_or(0, Vec::len).min(9) {
        0 => String::new(),
        1 => "↑↓ or 1 choose · ".to_string(),
        count => format!("↑↓ or 1–{count} choose · "),
    };
    let answer = if question.permission {
        ""
    } else {
        "type a free answer · "
    };
    let hint = if keys_on_list {
        "Tab to answer".to_string()
    } else {
        format!("{choose}{answer}Enter send · Tab to message box")
    };
    lines.push(Line::from(hint).dark_gray());
    Some(Dock {
        title,
        cursor,
        ..Dock::new("", lines, selected, model.question_scroll)
    })
}

/// The `/login` or `/logout` in progress. The hidden input is never drawn,
/// only whether it holds something.
pub(super) fn login(model: &Model, width: u16) -> Option<Dock<'_>> {
    let panel = model.login.as_ref()?;
    let title = match panel.provider {
        Some(provider) => format!("Log in to {}", provider.display_name),
        None => "Log out".to_string(),
    };
    let entered = |label: &str| {
        let state = if panel.input.0.is_empty() {
            ""
        } else {
            "entered, not shown"
        };
        Line::from(format!("{label} (input hidden): {state}"))
    };
    // Below the lines, so that it stays on screen while a long URL scrolls.
    let mut field = None;
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut hints: Vec<&str> = Vec::new();
    match &panel.stage {
        Stage::Checking => {
            lines.push("Checking the current login…".into());
            hints.push("Esc cancel");
        }
        Stage::ConfirmReplace | Stage::ConfirmLogout(_) => {
            let question = match (&panel.stage, &panel.provider) {
                (Stage::ConfirmLogout(id), _) => auth::logout_question(id),
                (_, Some(provider)) => auth::replace_question(provider),
                (_, None) => String::new(),
            };
            lines.push(question.into());
            field = Some(Line::from("Continue? [y/N]"));
            hints.extend(["y yes", "Enter/n no", "Esc cancel"]);
        }
        Stage::Starting => {
            lines.push("Requesting the sign-in URL…".into());
            hints.push("Esc cancel");
        }
        Stage::Waiting { url, code, wait } => {
            lines.push("Open this URL to sign in:".into());
            lines.push(url.as_str().cyan().into());
            if let Some(code) = code {
                lines.push(Line::from(vec![
                    "Enter this code there: ".into(),
                    code.as_str().bold(),
                ]));
            }
            match wait {
                Some(Wait::Device) => lines.push("Waiting for approval…".into()),
                Some(Wait::Paste { listener }) => {
                    lines.push(
                        if *listener {
                            "Waiting for the browser. If it cannot reach this machine, paste \
                             the URL it was sent to."
                        } else {
                            "Then paste what the page shows."
                        }
                        .into(),
                    );
                    field = Some(entered("Paste here"));
                    hints.extend(["Enter submit", "Ctrl+U clear"]);
                }
                None => {}
            }
            hints.extend(["Ctrl+Y copy URL", "Esc cancel"]);
        }
        Stage::Key => {
            lines.push("Type or paste the key.".into());
            field = Some(entered("API key"));
            hints.extend(["Enter save", "Ctrl+U clear", "Esc cancel"]);
        }
        Stage::SigningIn { url } => {
            lines.push(if url.is_some() {
                "Signing in…".into()
            } else {
                "Saving the key…".into()
            });
            if url.is_some() {
                hints.push("Ctrl+Y copy URL");
            }
            hints.push("Esc cancel");
        }
        Stage::Ended(reason) => {
            lines.push(reason.as_str().into());
            hints.push("Esc close");
        }
    }
    if let Some(note) = &panel.note {
        lines.push(note.as_str().yellow().into());
    }
    if model.focus != Focus::Login {
        hints = vec!["Tab to return to the login"];
    }
    let selected = lines.len().saturating_sub(1);
    let mut below: Vec<_> = field.into_iter().collect();
    below.extend(hint_lines(&hints, width));
    Some(Dock {
        hints: below,
        ..Dock::new(title, lines, selected, Some(panel.scroll))
    })
}

/// The steps of a bare `/mcp add`.
pub(super) fn mcp_add(model: &Model, width: u16) -> Option<Dock<'_>> {
    let wizard = model.mcp_add.as_ref()?;
    let title = format!("Add an MCP server · {}", wizard.heading());
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut hints: Vec<&str> = Vec::new();
    let mut field = None;
    let mut scroll = None;
    let mut selected = None;
    match wizard.step {
        Step::Name => {
            lines.push("Name of the server:".into());
            field = Some(&wizard.input);
            hints.push("Enter next");
        }
        Step::Transport | Step::Scope => {
            let options = wizard.options();
            selected = Some(wizard.cursor + 1);
            lines.push(if wizard.step == Step::Transport {
                "How jcode reaches it:".into()
            } else {
                "Where to write it:".into()
            });
            lines.extend(options.iter().enumerate().map(|(index, option)| {
                let at = index == wizard.cursor;
                let marker = if at { '›' } else { ' ' };
                let line = Line::from(format!("{marker} {}. {option}", index + 1));
                if at { line.reversed() } else { line }
            }));
            hints.extend(["↑↓ choose", "Enter next"]);
        }
        Step::Target => {
            lines.push(if wizard.http() {
                "URL (http:// or https://):".into()
            } else {
                "Command line ('…' and \"…\" keep spaces):".into()
            });
            field = Some(&wizard.input);
            hints.push("Enter next");
        }
        Step::Pairs => {
            lines.push(if wizard.http() {
                "Headers, one `Name: value` each; empty Enter when done. Secrets as ${VAR}.".into()
            } else {
                "Environment, one NAME=VALUE each; empty Enter when done. Secrets as ${VAR}.".into()
            });
            lines.extend(
                wizard
                    .pair_names()
                    .map(|name| Line::from(format!("  added: {name}")).dark_gray()),
            );
            field = Some(&wizard.input);
            hints.push("Enter add, or next when empty");
        }
        Step::Confirm => {
            lines.extend(wizard.summary().into_iter().map(Line::from));
            scroll = Some(wizard.scroll);
            hints.extend(["y write", "Enter/n cancel", "↑↓ scroll"]);
        }
    }
    if let Some(error) = &wizard.error {
        lines.push(error.as_str().red().into());
    }
    hints.push("Esc cancel");
    if model.focus != Focus::McpAdd {
        hints = vec!["Tab to return to the steps"];
    }
    let mut cursor = None;
    if let Some(input) = field {
        const LABEL: &str = "› ";
        let (text, (row, column)) = input.layout(width.saturating_sub(2), false);
        let row = lines.len() + usize::from(row);
        cursor = (model.focus == Focus::McpAdd).then_some((row, 2 + column));
        selected = Some(row);
        lines.extend(text.into_iter().enumerate().map(|(index, mut line)| {
            let label = if index == 0 { LABEL } else { "  " };
            line.spans.insert(0, label.into());
            line
        }));
    }
    let selected = selected.unwrap_or_else(|| lines.len().saturating_sub(1));
    Some(Dock {
        hints: hint_lines(&hints, width),
        cursor,
        ..Dock::new(title, lines, selected, scroll)
    })
}

/// One-line agent counts by status, for phase rows and the footer.
fn wf_counts<'a>(agents: impl Iterator<Item = &'a crate::workflow::WorkflowAgentView>) -> String {
    let mut counts = [0usize; 5];
    for agent in agents {
        let index = match agent.status.as_str() {
            "running" => 0,
            "queued" => 1,
            "done" => 2,
            "failed" => 3,
            "stopped" => 4,
            _ => continue,
        };
        counts[index] += 1;
    }
    let mut parts = Vec::new();
    for (count, status) in counts
        .iter()
        .zip(["running", "queued", "done", "failed", "stopped"])
    {
        if *count > 0 {
            parts.push(format!("{count} {status}"));
        }
    }
    if parts.is_empty() {
        "idle".to_string()
    } else {
        parts.join(" · ")
    }
}

fn char_prefix(text: &str, cap: usize) -> &str {
    &text[..text
        .char_indices()
        .nth(cap)
        .map_or(text.len(), |(byte, _)| byte)]
}

/// ` · <model> (fallback)` for an agent that left its own model.
fn fallback_note(agent: &crate::workflow::WorkflowAgentView) -> String {
    agent
        .model
        .as_ref()
        .map_or_else(String::new, |model| format!(" · {model} (fallback)"))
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

fn workflow_row<'a>(
    selected: bool,
    prefix: Span<'a>,
    label: Cow<'a, str>,
    style: impl Into<Style>,
    suffix: String,
    width: u16,
) -> Line<'a> {
    let width = usize::from(width);
    let suffix_width = super::unicode_width(&suffix);
    let label_width = width.saturating_sub(2 + prefix.width() + suffix_width);
    let text = label.split(char::is_control).next().unwrap_or_default();
    let label = if label_width == 0 {
        Cow::Borrowed("")
    } else if text.len() == label.len() && super::unicode_width(text) <= label_width {
        label
    } else {
        Cow::Owned(format!("{}…", super::clipped(text, label_width - 1)))
    };
    let suffix = if suffix_width <= width.saturating_sub(2 + prefix.width()) {
        suffix
    } else {
        super::clipped(&suffix, width.saturating_sub(2 + prefix.width())).to_owned()
    };
    let line = Line::from(vec![
        if selected { "> ".into() } else { "  ".into() },
        prefix,
        Span::styled(label, style),
        Span::raw(suffix),
    ]);
    if selected { line.reversed() } else { line }
}

#[allow(clippy::too_many_lines)]
pub(super) fn workflows(model: &Model, width: u16) -> Dock<'_> {
    use crate::tui::model::WfLevel;
    let panel = &model.workflows;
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
                lines.push(workflow_row(
                    selected,
                    Span::default(),
                    Cow::Borrowed(&run.name),
                    wf_status_color(&run.status),
                    format!(
                        " · {} · {} agents · {}",
                        run.status,
                        run.agents.len(),
                        wf_counts(run.agents.iter())
                    ),
                    width,
                ));
            }
        }
        WfLevel::Phases => {
            let phases = panel.phases();
            let Some(run) = panel.current_run() else {
                lines.push(Line::from("Run gone."));
                return Dock::new("Workflows", lines, 0, None);
            };
            lines.push(Line::from(format!(
                "{} · {} · {} agents",
                run.name,
                run.status,
                run.agents.len()
            )));
            lines.push(Line::default());
            for (i, phase) in phases.into_iter().enumerate() {
                let selected = i == panel.phase;
                let agents = run.agents.iter().filter(|agent| {
                    agent
                        .phase
                        .as_deref()
                        .unwrap_or(crate::tui::model::WF_NO_PHASE)
                        == phase.as_str()
                });
                let suffix = format!(" — {}", wf_counts(agents));
                lines.push(workflow_row(
                    selected,
                    Span::default(),
                    Cow::Owned(phase),
                    Style::default(),
                    suffix,
                    width,
                ));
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
                    .as_deref()
                    .map_or_else(|| Cow::Owned(format!("agent {}", agent.seq)), Cow::Borrowed);
                lines.push(workflow_row(
                    selected,
                    Span::styled(format!("#{:<3}", agent.seq), Color::DarkGray),
                    label,
                    wf_status_color(&agent.status),
                    format!(" · {}{}", agent.status, fallback_note(agent)),
                    width,
                ));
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
                    "agent #{} · {} · attempts {}{}{}",
                    agent.seq,
                    agent.status,
                    agent.attempts,
                    agent
                        .label
                        .as_ref()
                        .map(|label| format!(" · {label}"))
                        .unwrap_or_default(),
                    fallback_note(agent)
                )));
                lines.push(Line::default());
                lines.push(Line::from("prompt:".dark_gray()));
                for line in char_prefix(&agent.prompt, cap).lines() {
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
                    for line in char_prefix(result, cap).lines() {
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
    let (selected, scroll) = match panel.level {
        WfLevel::Runs => (panel.run, None),
        WfLevel::Phases => (panel.phase + 2, None),
        WfLevel::Agents => (panel.agent + 2, None),
        WfLevel::Detail => (0, Some(panel.detail_scroll)),
    };
    let esc = if matches!(panel.level, WfLevel::Runs) {
        "Esc hide"
    } else {
        "Esc back"
    };
    let hints = [
        "↑↓ select",
        "Enter drill",
        esc,
        "p pause/resume",
        "x stop",
        "r restart",
        "s save",
        "f filter",
    ];
    let mut hints = hint_lines(&hints, width);
    if matches!(panel.level, WfLevel::Runs) {
        let hint = "Tab moves focus between this panel and the message box";
        hints.push(Line::from(hint).dark_gray());
    }
    Dock {
        hints,
        ..Dock::new("Workflows", lines, selected, scroll)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::{
        tui::model::{Focus, WfLevel},
        workflow::{WorkflowAgentView, WorkflowRunView},
    };

    #[test]
    fn workflow_dock_preserves_phase_counts_and_detail_boundaries() {
        let mut model = Model::new("/w".into(), crate::types::VisibilitySettings::default());
        let detail =
            |label: &str| format!("{}\n{label}界\n{label} tail", "x".repeat(398 - label.len()));
        let agent = |seq, phase: &str, status: &str| WorkflowAgentView {
            seq,
            phase: Some(phase.into()),
            label: None,
            prompt: detail("prompt"),
            status: status.into(),
            attempts: 1,
            result: Some(detail("result")),
            error: None,
            tool_calls: vec![],
            model: None,
        };
        model.set_workflow_runs(vec![WorkflowRunView {
            id: "run".into(),
            name: "Build".into(),
            status: "running".into(),
            agents: vec![
                agent(0, "build", "done"),
                agent(1, "build", "running"),
                agent(2, "other", "failed"),
            ],
            phases: vec!["build".into(), "other".into()],
            outcome: None,
        }]);
        model.workflows.open = true;
        model.focus = Focus::Workflows;
        let press = |m: &mut Model, code| {
            m.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        };
        let lines = |m: &Model| {
            workflows(m, 100)
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        // Hints stay whole at every width, below the rows.
        let hints = |m: &Model, width| {
            let hints = workflows(m, width).hints;
            let mut hints: Vec<_> = hints.iter().map(ToString::to_string).collect();
            if m.workflows.level == WfLevel::Runs {
                let focus = hints.pop().unwrap_or_default();
                assert!(focus.starts_with("Tab moves focus"), "{focus}");
            }
            hints
        };
        for (esc, enter) in [("Esc hide", true), ("Esc back", false)] {
            assert_eq!(
                hints(&model, 100),
                [format!(
                    "↑↓ select · Enter drill · {esc} · p pause/resume · x stop · r restart · s save · f filter"
                )]
            );
            assert_eq!(
                hints(&model, 76),
                [
                    format!(
                        "↑↓ select · Enter drill · {esc} · p pause/resume · x stop · r restart"
                    ),
                    "s save · f filter".to_string()
                ]
            );
            if enter {
                press(&mut model, KeyCode::Enter);
            }
        }
        let phases = lines(&model);
        assert!(
            phases
                .iter()
                .any(|line| line.ends_with("1 running · 1 done")),
            "{phases:?}"
        );
        assert!(
            phases
                .iter()
                .any(|line| line.contains("other") && line.ends_with("1 failed")),
            "{phases:?}"
        );
        press(&mut model, KeyCode::Enter);
        press(&mut model, KeyCode::Enter);
        assert_eq!(model.workflows.level, WfLevel::Detail);
        for expanded in [false, true] {
            let rendered = lines(&model);
            for label in ["prompt", "result"] {
                assert!(rendered.contains(&format!("  {label}界")), "{rendered:?}");
                assert_eq!(rendered.contains(&format!("  {label} tail")), expanded);
            }
            press(&mut model, KeyCode::Enter);
        }
        for level in [WfLevel::Agents, WfLevel::Phases, WfLevel::Runs] {
            press(&mut model, KeyCode::Esc);
            assert_eq!(model.workflows.level, level);
            assert!(model.workflows.open);
        }
        press(&mut model, KeyCode::Esc);
        assert!(!model.workflows.open);
        assert_eq!(model.focus, Focus::Input);
    }
}
