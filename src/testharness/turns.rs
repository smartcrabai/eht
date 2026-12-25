//! A turn the fake daemon keeps open, and the soft interrupts it holds.

use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, Weak};

use jcode_sdk::api::{
    self, ApiEvent, ErrorCode, HistoryMessage, HistoryTool, PermissionDecision, ServerFrame,
};

use super::{FakeHarness, FakeHarnessState, lock};

type Writer = Arc<Mutex<UnixStream>>;
pub(super) type WeakWriter = Weak<Mutex<UnixStream>>;

pub(super) struct HeldTurn {
    session_id: String,
    writer: Writer,
}

/// What the daemon does at the worst possible moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Race {
    /// Inject everything just before a request to take it back.
    InjectBeforeTakeBack,
    /// End the turn just before a soft interrupt arrives.
    FinishBeforeInterrupt,
    /// Refuse soft interrupts.
    RefuseInterrupt,
    /// Have the model ask a question just before it is cancelled.
    AskBeforeCancel,
}

pub(super) fn send(writer: &Writer, event: ApiEvent) {
    // The client may be gone; that is its business.
    let _ = api::write_frame(&mut *lock(writer), &ServerFrame::event(event));
}

pub(super) fn turn_done(session_id: &str) -> ApiEvent {
    ApiEvent::TurnDone {
        session_id: session_id.into(),
        success: None,
        stop_reason: None,
        pending_soft_interrupts: None,
    }
}

impl FakeHarnessState {
    pub(super) fn attach_writer(&mut self, session_id: &str, writer: &Writer) {
        self.attached_writers
            .push((session_id.into(), Arc::downgrade(writer)));
    }

    /// Make `writer`'s connection the owner of the session's tools, unless
    /// another open one is.
    pub(super) fn own_tools(&mut self, session_id: &str, writer: &Writer) -> bool {
        let taken = self
            .tool_owners
            .get(session_id)
            .and_then(Weak::upgrade)
            .is_some_and(|owner| !Arc::ptr_eq(&owner, writer));
        if !taken {
            self.tool_owners
                .insert(session_id.into(), Arc::downgrade(writer));
        }
        !taken
    }

    /// The latest connection that is still attached to `session_id`.
    fn attached_writer(&mut self, session_id: &str) -> Option<Writer> {
        self.attached_writers
            .retain(|(_, writer)| writer.strong_count() > 0);
        self.attached_writers
            .iter()
            .rev()
            .filter(|(id, _)| id == session_id)
            .find_map(|(_, writer)| writer.upgrade())
    }

    pub(super) fn hold(&mut self, session_id: &str, writer: &Writer) {
        self.woken = false;
        self.turn = Some(HeldTurn {
            session_id: session_id.into(),
            writer: Arc::clone(writer),
        });
    }

    pub(super) fn hold_child(&mut self, session_id: &str, writer: &Writer) {
        self.children.push(HeldTurn {
            session_id: session_id.into(),
            writer: Arc::clone(writer),
        });
    }

    /// Queue on the open turn, or start a turn when the session is idle.
    pub(super) fn soft_interrupt(
        &mut self,
        session_id: &str,
        writer: &Writer,
        id: String,
        content: String,
    ) -> ApiEvent {
        match self.race {
            Some(Race::RefuseInterrupt) => {
                return ApiEvent::Error {
                    code: ErrorCode::InvalidRequest,
                    message: "refused".into(),
                };
            }
            Some(Race::FinishBeforeInterrupt) => self.finish(),
            _ => {}
        }
        let command = content.clone();
        if self.turn.is_some() {
            self.held.push((id, content));
        } else {
            self.delivered.push(content);
            send(writer, injected(session_id, vec![id], "turn_start"));
            send(writer, text(session_id, "late reply"));
            send(writer, turn_done(session_id));
        }
        // Lets a PTY script, which has only the prompt, drive the turn.
        match command.as_str() {
            "inject" => self.inject(),
            "finish" => self.finish(),
            _ => {}
        }
        ApiEvent::Ok
    }

    /// Answer a request to take soft interrupts back by id.
    pub(super) fn take_back(&mut self, ids: &[String]) -> ApiEvent {
        if self.race == Some(Race::InjectBeforeTakeBack) {
            self.inject();
        }
        let (cancelled, not_queued): (Vec<_>, Vec<_>) = ids
            .iter()
            .cloned()
            .partition(|id| self.held.iter().any(|(held, _)| held == id));
        self.held.retain(|(id, _)| !ids.contains(id));
        ApiEvent::SoftInterruptsCancelled {
            cancelled,
            not_queued,
        }
    }

    pub(super) fn ask_permission(&self, request_id: &str) {
        if let Some(turn) = &self.turn {
            let event = ApiEvent::PermissionRequest {
                session_id: turn.session_id.clone(),
                request_id: request_id.into(),
                tool_name: "bash".into(),
                description: "cargo test\nin the workspace".into(),
            };
            send(&turn.writer, event);
        }
    }

    /// The open turn goes on after an answer and ends with the last one.
    pub(super) fn permit(&mut self, id: String, decision: PermissionDecision) -> ApiEvent {
        if self.refuse_permissions {
            return ApiEvent::Error {
                code: ErrorCode::InvalidRequest,
                message: "no `permissions` capability".into(),
            };
        }
        self.permissions.push((id, decision));
        if let Some(turn) = &self.turn {
            let answer = text(&turn.session_id, &format!("{decision:?}"));
            send(&turn.writer, answer);
        }
        ApiEvent::Ok
    }

    /// Call the custom tool `name` in the open turn.
    pub(super) fn call_tool(&mut self, name: &str, input: serde_json::Value) {
        if let Some(turn) = &self.turn {
            self.calls += 1;
            let event = ApiEvent::ToolCall {
                session_id: turn.session_id.clone(),
                call_id: format!("call-{}", self.calls),
                name: name.into(),
                input,
            };
            send(&turn.writer, event);
        }
    }

    /// Call `eht_question` in the open turn.
    pub(super) fn ask_question(&mut self, question: &str) {
        if let Some(turn) = &self.turn {
            self.calls += 1;
            let event = ApiEvent::ToolCall {
                session_id: turn.session_id.clone(),
                call_id: format!("question-{}", self.calls),
                name: crate::tools::EHT_QUESTION_TOOL.into(),
                input: serde_json::json!({"question": question, "options": ["yes", "no"]}),
            };
            send(&turn.writer, event);
        }
    }

    fn inject(&mut self) {
        let Some(turn) = self.turn.as_ref().filter(|_| !self.held.is_empty()) else {
            return;
        };
        let (ids, contents): (Vec<_>, Vec<_>) = self.held.drain(..).unzip();
        self.delivered.extend(contents);
        send(&turn.writer, injected(&turn.session_id, ids, "D"));
        send(&turn.writer, text(&turn.session_id, "noted"));
    }

    fn finish(&mut self) {
        if let Some(turn) = self.turn.take() {
            send(&turn.writer, turn_done(&turn.session_id));
        }
    }
}

impl FakeHarness {
    /// Whether a connection is attached to `session_id`.
    #[must_use]
    pub fn is_attached(&self, session_id: &str) -> bool {
        lock(&self.state).attached_writer(session_id).is_some()
    }

    /// Start a turn as jcode does for a finished background task: false, with
    /// nothing done, when no client is attached.
    #[must_use]
    pub fn wake(&self, session_id: &str) -> bool {
        let started = self.wake_unannounced(session_id);
        if started {
            self.announce_wake();
        }
        started
    }

    /// Like [`Self::wake`], with the first events still on their way.
    #[must_use]
    pub fn wake_unannounced(&self, session_id: &str) -> bool {
        let mut state = lock(&self.state);
        let Some(writer) = state.attached_writer(session_id) else {
            return false;
        };
        state.hold(session_id, &writer);
        state.woken = true;
        true
    }

    /// Send what opens a turn that jcode started.
    pub fn announce_wake(&self) {
        self.in_turn(|session_id| injected(&session_id, Vec::new(), "context"));
        self.in_turn(|session_id| ApiEvent::ConnectionPhase {
            session_id,
            phase: "sending request".into(),
        });
    }

    /// Say something in the open turn.
    pub fn say(&self, words: &str) {
        self.in_turn(|session_id| text(&session_id, words));
    }

    /// Give the model everything the daemon holds.
    pub fn inject(&self) {
        lock(&self.state).inject();
    }

    /// Whether the daemon has a turn open. The client does not wait for that.
    #[must_use]
    pub fn holds_turn(&self) -> bool {
        lock(&self.state).turn.is_some()
    }

    /// End the open turn; soft interrupts it holds stay queued.
    pub fn finish(&self) {
        lock(&self.state).finish();
    }

    /// End the open turn with a failure.
    pub fn fail(&self) {
        self.fail_with("provider rejected request");
    }

    /// End the open turn with the failure `message`.
    pub fn fail_with(&self, message: &str) {
        if let Some(turn) = lock(&self.state).turn.take() {
            let event = ApiEvent::TurnStopped {
                session_id: turn.session_id,
                reason: api::TurnStopReason::Failure,
                message: message.into(),
                provider_stop_reason: None,
            };
            send(&turn.writer, event);
        }
    }

    /// Have the model ask a question in the open turn.
    pub fn ask_question(&self, question: &str) {
        lock(&self.state).ask_question(question);
    }

    /// Have the model call an EHT tool in the open turn.
    pub fn call_tool(&self, name: &str, input: serde_json::Value) {
        lock(&self.state).call_tool(name, input);
    }

    /// Report the usage of a model call of the open turn.
    pub fn report_usage(&self, input: u64, output: u64) {
        self.in_turn(|session_id| ApiEvent::TokenUsage {
            session_id,
            input,
            output,
            cache_read_input: None,
            cache_creation_input: None,
            effective_budget: None,
        });
    }

    /// Finish a tool call of the open turn, after which the model is called
    /// again.
    pub fn finish_tool(&self) {
        self.in_turn(|session_id| ApiEvent::ToolDone {
            session_id,
            call_id: "tool-1".into(),
            name: "bash".into(),
            output: "ran".into(),
            error: None,
        });
    }

    fn in_turn(&self, event: impl FnOnce(String) -> ApiEvent) {
        if let Some(turn) = &lock(&self.state).turn {
            send(&turn.writer, event(turn.session_id.clone()));
        }
    }

    /// How many child sessions have a turn open.
    #[must_use]
    pub fn held_children(&self) -> usize {
        lock(&self.state).children.len()
    }

    /// Report the usage of a model call of every open child turn.
    pub fn report_child_usage(&self, input: u64, output: u64) {
        for turn in &lock(&self.state).children {
            let event = ApiEvent::TokenUsage {
                session_id: turn.session_id.clone(),
                input,
                output,
                cache_read_input: None,
                cache_creation_input: None,
                effective_budget: None,
            };
            send(&turn.writer, event);
        }
    }

    /// End every open child turn.
    pub fn finish_children(&self) {
        for turn in lock(&self.state).children.drain(..) {
            send(&turn.writer, turn_done(&turn.session_id));
        }
    }

    /// End every open child turn with the failure `message`.
    pub fn fail_children(&self, message: &str) {
        for turn in lock(&self.state).children.drain(..) {
            let event = ApiEvent::TurnStopped {
                session_id: turn.session_id.clone(),
                reason: api::TurnStopReason::Failure,
                message: message.into(),
                provider_stop_reason: None,
            };
            send(&turn.writer, event);
            send(&turn.writer, turn_done(&turn.session_id));
        }
    }

    /// Ask for one more permission in the open turn.
    pub fn ask_permission(&self, request_id: &str) {
        lock(&self.state).ask_permission(request_id);
    }

    /// Drop the connection in the middle of the open turn.
    pub fn hang_up(&self) {
        if let Some(turn) = lock(&self.state).turn.take() {
            let _ = lock(&turn.writer).shutdown(std::net::Shutdown::Both);
        }
    }
}

/// What `eht --continue` finds on the fake daemon.
pub(super) fn stored_conversation() -> Vec<HistoryMessage> {
    let row = |role: &str, content: &str| HistoryMessage {
        response_stats: None,
        role: role.into(),
        content: content.into(),
        tool: None,
    };
    let tool = HistoryTool {
        id: "stored-1".into(),
        name: "read".into(),
        input: serde_json::json!({"file_path": "notes/会議.txt"}),
    };
    vec![
        row("user", "会議メモを確認して"),
        row("assistant", "Reading the notes."),
        HistoryMessage {
            tool: Some(tool),
            ..row("tool", "1 first item\n2 二番目の項目")
        },
        row("assistant", "Both items are done. 完了です。"),
    ]
}

fn injected(session_id: &str, client_ids: Vec<String>, point: &str) -> ApiEvent {
    ApiEvent::SoftInterruptInjected {
        session_id: session_id.into(),
        client_ids,
        point: point.into(),
        tools_skipped: None,
        display_role: None,
    }
}

fn text(session_id: &str, text: &str) -> ApiEvent {
    ApiEvent::TextDelta {
        session_id: session_id.into(),
        text: text.into(),
        message_id: Some(format!("message-{text}")),
    }
}
