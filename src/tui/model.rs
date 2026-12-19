//! Terminal UI state: folds `EhtApp` push events and key presses into what the
//! view draws, and turns user intent into [`Action`]s the run loop executes.
//!
//! Pure: no terminal and no jcode, so every rule here is unit-testable.

use std::collections::HashMap;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;

use crate::app::SessionView;
use crate::types::{
    AUTO_PROVIDER, ReasoningEffort, SessionStatus, VisibilityCategory, VisibilityMode,
    VisibilitySettings,
};

/// Transcript bytes kept per Session; older entries are dropped first so a
/// long-running Session cannot grow the process without bound.
pub const MAX_TRANSCRIPT_BYTES: usize = 1024 * 1024;

/// Something the run loop must ask `EhtApp` to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    OpenWorkspace(String),
    CreateSession {
        provider: String,
        workspace: String,
    },
    ResumeSession(String),
    Send {
        session_id: String,
        text: String,
    },
    Interrupt(String),
    SetPlanMode {
        session_id: String,
        active: bool,
    },
    SetModel {
        session_id: String,
        model: String,
    },
    SetEffort {
        session_id: String,
        effort: ReasoningEffort,
    },
    SetVisibility(VisibilityCategory, VisibilityMode),
    Answer {
        request_id: String,
        answer: String,
    },
    /// Open the focused Session's latest card in terminal-browser.
    Browse(String),
    SetMode {
        session_id: String,
        mode: String,
    },
}

/// What one transcript entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A prompt the user sent.
    Prompt,
    /// Streamed agent output, subject to the Visibility Mode of its category.
    Output(VisibilityCategory),
    /// A plan card or grid rendered as text.
    Card,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    pub text: String,
}

/// An open `eht_question`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionView {
    pub request_id: String,
    pub session_ref: String,
    pub question: String,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    /// Loopback question page for terminal-browser; absent without the server.
    #[serde(default)]
    pub browser_url: Option<String>,
}

#[derive(Debug, Default)]
pub struct Model {
    pub workspace: String,
    pub sessions: Vec<SessionView>,
    /// Index into `sessions` of the focused Session.
    pub selected: usize,
    /// Keyed by the Session's native ref, which is what stream events carry.
    transcripts: HashMap<String, Vec<Entry>>,
    /// Open questions, oldest first; the first one is shown.
    pub questions: Vec<QuestionView>,
    /// Highlighted option of the shown question.
    pub option_cursor: usize,
    /// Session ids with Plan Mode on.
    plan_modes: HashMap<String, bool>,
    /// Latest terminal-browser card URL per Session native ref.
    card_urls: HashMap<String, String>,
    pub input: String,
    pub notice: Option<String>,
    pub visibility: VisibilitySettings,
    /// Shows folded Rolling output in full.
    pub expanded: bool,
    /// Lines scrolled up from the bottom of the transcript.
    pub scroll: u16,
    /// Session id to focus once the `sessions` event lists it.
    pending_select: Option<String>,
    pub quit: bool,
}

const HELP: &str = "/new [provider]  /open <dir>  /resume  /browse  /model <id>  /effort <level>  /plan on|off  /show tool|output|thought hidden|rolling|full  /quit · Tab: next session · Ctrl-C: interrupt · Ctrl-E: expand · PgUp/PgDn: scroll";

impl Model {
    #[must_use]
    pub fn new(workspace: String, visibility: VisibilitySettings) -> Self {
        Self {
            workspace,
            visibility,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn current(&self) -> Option<&SessionView> {
        self.sessions.get(self.selected)
    }

    #[must_use]
    pub fn transcript(&self, native_ref: &str) -> &[Entry] {
        self.transcripts.get(native_ref).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn plan_mode(&self, session_id: &str) -> bool {
        self.plan_modes.get(session_id).copied().unwrap_or(false)
    }

    /// Focus `session_id` now if listed, else once a `sessions` event lists it.
    pub fn select(&mut self, session_id: &str) {
        match self.sessions.iter().position(|s| s.id == session_id) {
            Some(index) => {
                self.selected = index;
                self.scroll = 0;
            }
            None => self.pending_select = Some(session_id.to_string()),
        }
    }

    /// Fold one `EhtApp` push event. Malformed payloads are ignored: the
    /// backend owns the contract and a bad frame must not take the UI down.
    pub fn apply_event(&mut self, event: &str, payload: &Value) {
        match event {
            "sessions" => self.apply_sessions(payload),
            "stream" => self.apply_stream(payload),
            "tool.question" => {
                if let Ok(question) = QuestionView::deserialize(payload)
                    && !self
                        .questions
                        .iter()
                        .any(|q| q.request_id == question.request_id)
                {
                    self.questions.push(question);
                }
            }
            "tool.question.cancelled" | "tool.question.answered" => {
                if let Some(id) = payload.get("requestId").and_then(Value::as_str) {
                    self.remove_question(id);
                }
            }
            "tool.plan" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                self.record_card_url(session_ref, payload);
                let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
                let choice = payload.get("choice").and_then(Value::as_u64).unwrap_or(0);
                let mut text = format!(
                    "Plan: {title}\n{}",
                    html_to_text(payload.get("html").and_then(Value::as_str).unwrap_or(""),)
                );
                if let Some(options) = payload.get("options").and_then(Value::as_array) {
                    for (i, option) in options.iter().enumerate() {
                        let mark = if (i as u64) + 1 == choice { '>' } else { ' ' };
                        let _ = write!(
                            text,
                            "\n{mark} {}. {}",
                            i + 1,
                            option.as_str().unwrap_or("")
                        );
                    }
                }
                self.push(session_ref, EntryKind::Card, &text);
            }
            "tool.html" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                self.record_card_url(session_ref, payload);
                let blocks = payload.get("blocks").and_then(Value::as_array);
                let text = blocks
                    .into_iter()
                    .flatten()
                    .filter_map(|block| {
                        let content = block.get("content")?.as_str()?;
                        Some(match block.get("contentType").and_then(Value::as_str) {
                            Some("html") => html_to_text(content),
                            Some("image") => format!("[image] {content}"),
                            _ => content.to_string(),
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.push(session_ref, EntryKind::Card, &text);
            }
            "skill.state" => {
                let Some(session_ref) = payload.get("sessionRef").and_then(Value::as_str) else {
                    return;
                };
                let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
                let steps = payload.get("steps").and_then(Value::as_u64).unwrap_or(0);
                // Per-step events are progress noise; only terminal states
                // earn a transcript entry.
                let text = match phase {
                    "done" => format!("SKILL.state: done after {steps} steps"),
                    "blocked" => format!("SKILL.state: blocked after {steps} steps"),
                    _ => return,
                };
                self.push(session_ref, EntryKind::Card, &text);
            }
            "plan.mode" => {
                if let (Some(id), Some(active)) = (
                    payload.get("sessionId").and_then(Value::as_str),
                    payload.get("active").and_then(Value::as_bool),
                ) {
                    self.plan_modes.insert(id.to_string(), active);
                }
            }
            _ => {}
        }
    }

    fn apply_sessions(&mut self, payload: &Value) {
        let Some(sessions) = payload
            .get("sessions")
            .and_then(|s| Vec::<SessionView>::deserialize(s).ok())
        else {
            return;
        };
        let focused = self
            .pending_select
            .take()
            .or_else(|| self.current().map(|s| s.id.clone()));
        self.sessions = sessions;
        self.selected = focused
            .and_then(|id| self.sessions.iter().position(|s| s.id == id))
            .unwrap_or(0);
    }

    fn apply_stream(&mut self, payload: &Value) {
        let (Some(session_ref), Some(category), Some(text)) = (
            payload.get("sessionRef").and_then(Value::as_str),
            payload
                .get("category")
                .and_then(|c| VisibilityCategory::deserialize(c).ok()),
            payload.get("text").and_then(Value::as_str),
        ) else {
            return;
        };
        self.push(session_ref, EntryKind::Output(category), text);
    }

    fn record_card_url(&mut self, session_ref: &str, payload: &Value) {
        if let Some(url) = payload.get("browserUrl").and_then(Value::as_str) {
            self.card_urls
                .insert(session_ref.to_string(), url.to_string());
        }
    }

    fn remove_question(&mut self, request_id: &str) {
        let before = self.questions.first().map(|q| q.request_id.clone());
        self.questions.retain(|q| q.request_id != request_id);
        if self.questions.first().map(|q| &q.request_id) != before.as_ref() {
            self.option_cursor = 0;
            self.input.clear();
        }
    }

    /// Append to a transcript; consecutive output of one category joins the
    /// same entry, as the stream delivers it in pieces.
    fn push(&mut self, session_ref: &str, kind: EntryKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let entries = self.transcripts.entry(session_ref.to_string()).or_default();
        match entries.last_mut() {
            Some(last) if last.kind == kind && matches!(kind, EntryKind::Output(_)) => {
                last.text.push_str(text);
            }
            _ => entries.push(Entry {
                kind,
                text: text.to_string(),
            }),
        }
        let mut total: usize = entries.iter().map(|e| e.text.len()).sum();
        while total > MAX_TRANSCRIPT_BYTES && entries.len() > 1 {
            total -= entries.remove(0).text.len();
        }
    }

    /// Handle one key press; returns the backend call it asks for, if any.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return self.interrupt(),
            KeyCode::Char('d') if ctrl && self.input.is_empty() => {
                self.quit = true;
                return None;
            }
            KeyCode::Char('e') if ctrl => {
                self.expanded = !self.expanded;
                return None;
            }
            _ => {}
        }
        if !self.questions.is_empty() {
            return self.on_question_key(key);
        }
        match key.code {
            KeyCode::Tab => self.cycle(1),
            KeyCode::BackTab => self.cycle(-1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Enter => return self.submit(),
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) if !ctrl => self.input.push(c),
            _ => {}
        }
        None
    }

    fn on_question_key(&mut self, key: KeyEvent) -> Option<Action> {
        let options = self.questions[0].options.as_ref().map_or(0, Vec::len);
        match key.code {
            KeyCode::Up => self.option_cursor = self.option_cursor.saturating_sub(1),
            KeyCode::Down if self.option_cursor + 1 < options => self.option_cursor += 1,
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.push(c);
            }
            KeyCode::Enter => {
                let question = &self.questions[0];
                let answer = if self.input.trim().is_empty() {
                    question.options.as_ref()?.get(self.option_cursor)?.clone()
                } else {
                    self.input.trim().to_string()
                };
                let request_id = question.request_id.clone();
                self.remove_question(&request_id);
                self.input.clear();
                return Some(Action::Answer { request_id, answer });
            }
            _ => {}
        }
        None
    }

    fn interrupt(&mut self) -> Option<Action> {
        let session = self.current()?;
        if matches!(
            session.status,
            SessionStatus::Running | SessionStatus::WaitingForInput
        ) {
            Some(Action::Interrupt(session.id.clone()))
        } else {
            self.input.clear();
            None
        }
    }

    fn cycle(&mut self, step: isize) {
        if self.sessions.is_empty() {
            return;
        }
        let len = self.sessions.len().cast_signed();
        self.selected = (self.selected.cast_signed() + step)
            .rem_euclid(len)
            .cast_unsigned();
        self.scroll = 0;
    }

    fn submit(&mut self) -> Option<Action> {
        let line = std::mem::take(&mut self.input);
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        self.notice = None;
        if let Some(command) = line.strip_prefix('/') {
            return self.command(command);
        }
        let Some(session) = self.current() else {
            self.notice = Some("No Session yet: /new creates one".to_string());
            return None;
        };
        let (id, native_ref) = (session.id.clone(), session.native_ref.clone());
        self.push(&native_ref, EntryKind::Prompt, line);
        self.scroll = 0;
        Some(Action::Send {
            session_id: id,
            text: line.to_string(),
        })
    }

    fn command(&mut self, command: &str) -> Option<Action> {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or("");
        let rest: Vec<&str> = words.collect();
        let session = self.current().map(|s| s.id.clone());
        let need_session = |notice: &mut Option<String>| {
            if session.is_none() {
                *notice = Some("No Session selected".to_string());
            }
            session.clone()
        };
        match (name, rest.as_slice()) {
            ("quit" | "q", []) => {
                self.quit = true;
                None
            }
            ("help", []) => {
                self.notice = Some(HELP.to_string());
                None
            }
            ("new", []) => Some(Action::CreateSession {
                provider: AUTO_PROVIDER.to_string(),
                workspace: self.workspace.clone(),
            }),
            ("new", [provider]) => Some(Action::CreateSession {
                provider: (*provider).to_string(),
                workspace: self.workspace.clone(),
            }),
            ("open", [path]) => Some(Action::OpenWorkspace(absolute(&self.workspace, path))),
            ("resume", []) => need_session(&mut self.notice).map(Action::ResumeSession),
            ("mode", []) => {
                let Some(session) = self.current() else {
                    self.notice = Some("No Session selected".to_string());
                    return None;
                };
                let _ = session;
                self.notice = Some("Usage: /mode interactive|plangoal".to_string());
                None
            }
            ("mode", [mode]) => need_session(&mut self.notice).map(|session_id| Action::SetMode {
                session_id,
                mode: (*mode).to_string(),
            }),
            ("browse", []) => {
                let Some(session) = self.current() else {
                    self.notice = Some("No Session selected".to_string());
                    return None;
                };
                if let Some(url) = self.card_urls.get(&session.native_ref) {
                    return Some(Action::Browse(url.clone()));
                }
                self.notice = Some("No card yet in this Session".to_string());
                None
            }
            ("model", [model]) => {
                need_session(&mut self.notice).map(|session_id| Action::SetModel {
                    session_id,
                    model: (*model).to_string(),
                })
            }
            ("effort", [level]) => {
                let Ok(effort) = ReasoningEffort::deserialize(Value::from(*level)) else {
                    self.notice = Some(format!(
                        "Unknown effort {level}: none|minimal|low|medium|high|xhigh|max"
                    ));
                    return None;
                };
                need_session(&mut self.notice)
                    .map(|session_id| Action::SetEffort { session_id, effort })
            }
            ("plan", [state @ ("on" | "off")]) => {
                need_session(&mut self.notice).map(|session_id| Action::SetPlanMode {
                    session_id,
                    active: *state == "on",
                })
            }
            ("show", [category, mode]) => {
                let category = match *category {
                    "tool" => VisibilityCategory::ToolCall,
                    "output" => VisibilityCategory::UserOutput,
                    "thought" => VisibilityCategory::Thought,
                    _ => {
                        self.notice = Some("Category: tool|output|thought".to_string());
                        return None;
                    }
                };
                let Ok(mode) = VisibilityMode::deserialize(Value::from(*mode)) else {
                    self.notice = Some("Mode: hidden|rolling|full".to_string());
                    return None;
                };
                self.visibility.set_mode(category, mode);
                Some(Action::SetVisibility(category, mode))
            }
            _ => {
                self.notice = Some(format!("Unknown command /{command} · /help"));
                None
            }
        }
    }
}

/// `/open` paths are relative to the current Workspace.
fn absolute(workspace: &str, path: &str) -> String {
    std::path::Path::new(workspace)
        .join(path)
        .to_string_lossy()
        .into_owned()
}

/// Crude HTML-to-text for the terminal: tags dropped, block tags become line
/// breaks, and the common entities decoded.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = &rest[start..];
            break;
        };
        let tag = rest[start + 1..start + end]
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            tag.as_str(),
            "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "ul" | "ol" | "table"
        ) && !out.ends_with('\n')
            && !out.is_empty()
        {
            out.push('\n');
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_line(model: &mut Model, line: &str) -> Option<Action> {
        for c in line.chars() {
            model.on_key(key(KeyCode::Char(c)));
        }
        model.on_key(key(KeyCode::Enter))
    }

    fn session(id: &str, status: &str) -> Value {
        json!({
            "id": id, "provider": "auto", "status": status, "nativeRef": format!("n-{id}"),
            "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
            "model": null, "fastMode": false, "reasoningEffort": null,
            "capabilities": {
                "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
            }
        })
    }

    fn with_sessions(statuses: &[(&str, &str)]) -> Model {
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        let sessions: Vec<Value> = statuses.iter().map(|(id, s)| session(id, s)).collect();
        model.apply_event("sessions", &json!({ "sessions": sessions }));
        model
    }

    #[test]
    fn prompt_is_sent_to_the_focused_session_and_recorded() {
        let mut model = with_sessions(&[("a", "idle"), ("b", "idle")]);
        model.on_key(key(KeyCode::Tab));
        assert_eq!(
            type_line(&mut model, "hello"),
            Some(Action::Send {
                session_id: "b".into(),
                text: "hello".into()
            })
        );
        assert_eq!(model.transcript("n-b")[0].kind, EntryKind::Prompt);
        assert_eq!(model.input, "");
    }

    #[test]
    fn stream_deltas_of_one_category_join_one_entry() {
        let mut model = with_sessions(&[("a", "running")]);
        for text in ["hel", "lo"] {
            model.apply_event(
                "stream",
                &json!({"sessionRef": "n-a", "category": "userOutput", "text": text}),
            );
        }
        model.apply_event(
            "stream",
            &json!({"sessionRef": "n-a", "category": "toolCall", "text": "bash"}),
        );
        let entries = model.transcript("n-a");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "hello");
    }

    #[test]
    fn transcript_drops_oldest_entries_past_the_byte_cap() {
        let mut model = with_sessions(&[("a", "idle")]);
        let chunk = "x".repeat(MAX_TRANSCRIPT_BYTES / 2 + 1);
        for category in ["userOutput", "toolCall", "userOutput"] {
            model.apply_event(
                "stream",
                &json!({"sessionRef": "n-a", "category": category, "text": chunk}),
            );
        }
        assert_eq!(model.transcript("n-a").len(), 1);
    }

    #[test]
    fn question_answers_with_the_highlighted_option_or_typed_text() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q1", "sessionId": "a", "sessionRef": "n-a",
                    "question": "Pick", "options": ["x", "y"]}),
        );
        model.on_key(key(KeyCode::Down));
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            Some(Action::Answer {
                request_id: "q1".into(),
                answer: "y".into()
            })
        );
        assert_eq!(model.questions, []);

        model.apply_event(
            "tool.question",
            &json!({"requestId": "q2", "sessionRef": "n-a", "question": "Why?"}),
        );
        assert_eq!(
            model.on_key(key(KeyCode::Enter)),
            None,
            "empty free-text answer"
        );
        assert_eq!(
            type_line(&mut model, "because"),
            Some(Action::Answer {
                request_id: "q2".into(),
                answer: "because".into()
            })
        );
    }

    #[test]
    fn cancelled_question_closes_and_replayed_question_is_not_duplicated() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        let question = json!({"requestId": "q1", "sessionRef": "n-a", "question": "?"});
        model.apply_event("tool.question", &question);
        model.apply_event("tool.question", &question);
        assert_eq!(model.questions.len(), 1);
        model.apply_event("tool.question.cancelled", &json!({"requestId": "q1"}));
        assert_eq!(model.questions, []);
    }

    #[test]
    fn browser_answered_question_closes_and_cards_feed_browse() {
        let mut model = with_sessions(&[("a", "waitingForInput")]);
        model.apply_event(
            "tool.question",
            &json!({"requestId": "q1", "sessionRef": "n-a", "question": "?"}),
        );
        model.apply_event("tool.question.answered", &json!({"requestId": "q1"}));
        assert_eq!(model.questions, []);
        assert_eq!(type_line(&mut model, "/browse"), None);
        assert!(model.notice.as_deref().unwrap().contains("No card"));
        model.apply_event(
            "tool.html",
            &json!({"sessionRef": "n-a", "blocks": [], "browserUrl": "http://127.0.0.1:1/t/card/n-a"}),
        );
        assert_eq!(
            type_line(&mut model, "/browse"),
            Some(Action::Browse("http://127.0.0.1:1/t/card/n-a".into()))
        );
    }

    #[test]
    fn ctrl_c_interrupts_only_a_live_turn() {
        let mut model = with_sessions(&[("a", "running")]);
        assert_eq!(model.on_key(ctrl('c')), Some(Action::Interrupt("a".into())));
        let mut idle = with_sessions(&[("a", "idle")]);
        idle.input = "draft".into();
        assert_eq!(idle.on_key(ctrl('c')), None);
        assert_eq!(idle.input, "");
    }

    #[test]
    fn commands_map_to_actions_and_reject_bad_arguments() {
        let mut model = with_sessions(&[("a", "idle")]);
        assert_eq!(
            type_line(&mut model, "/effort high"),
            Some(Action::SetEffort {
                session_id: "a".into(),
                effort: ReasoningEffort::High
            })
        );
        assert_eq!(type_line(&mut model, "/effort extreme"), None);
        assert!(model.notice.as_deref().unwrap().contains("extreme"));
        assert_eq!(
            type_line(&mut model, "/plan on"),
            Some(Action::SetPlanMode {
                session_id: "a".into(),
                active: true
            })
        );
        assert_eq!(
            type_line(&mut model, "/show thought full"),
            Some(Action::SetVisibility(
                VisibilityCategory::Thought,
                VisibilityMode::Full
            ))
        );
        assert_eq!(model.visibility.thought, VisibilityMode::Full);
        assert_eq!(
            type_line(&mut model, "/new"),
            Some(Action::CreateSession {
                provider: "auto".into(),
                workspace: "/w".into()
            })
        );
        assert_eq!(type_line(&mut model, "/bogus"), None);
        type_line(&mut model, "/quit");
        assert!(model.quit);
    }

    #[test]
    fn prompt_without_a_session_explains_how_to_create_one() {
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        assert_eq!(type_line(&mut model, "hi"), None);
        assert!(model.notice.as_deref().unwrap().contains("/new"));
    }

    #[test]
    fn selection_follows_the_session_id_across_list_updates() {
        let mut model = with_sessions(&[("a", "idle"), ("b", "idle")]);
        model.select("c");
        let sessions = vec![
            session("a", "idle"),
            session("b", "idle"),
            session("c", "idle"),
        ];
        model.apply_event("sessions", &json!({ "sessions": sessions }));
        assert_eq!(model.current().unwrap().id, "c");
        let reordered = vec![session("c", "idle"), session("a", "idle")];
        model.apply_event("sessions", &json!({ "sessions": reordered }));
        assert_eq!(model.current().unwrap().id, "c");
    }

    #[test]
    fn plan_card_marks_the_chosen_option() {
        let mut model = with_sessions(&[("a", "idle")]);
        model.apply_event(
            "tool.plan",
            &json!({"sessionRef": "n-a", "title": "T", "html": "<p>Do &amp; test</p>",
                    "options": ["a","b","c","d","e"], "choice": 2}),
        );
        let text = &model.transcript("n-a")[0].text;
        assert!(text.contains("Do & test"), "{text}");
        assert!(text.contains("> 2. b"), "{text}");
    }

    #[test]
    fn html_to_text_breaks_blocks_and_decodes_entities() {
        assert_eq!(
            html_to_text("<h1>Title</h1><p>a &lt;b&gt;</p><ul><li>one</li><li>two</li></ul>"),
            "Title\na <b>\none\ntwo"
        );
    }
}
