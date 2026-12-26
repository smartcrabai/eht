//! Dev-only in-process jcode harness used by integration tests and the
//! `eht-fake-harness` binary for PTY verification. Not part of the product
//! surface: no SDK costs, no real model calls, deterministic canned replies.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::missing_panics_doc)]

#[cfg(unix)]
mod turns;
#[cfg(unix)]
pub use turns::Race;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use jcode_sdk::{JcodeClient, ToolConfiguration};
use serde_json::json;

#[cfg(unix)]
const MONITOR_CALL: &str = "monitor-1";
const ALLOY_APPROVAL_CALL: &str = "alloy-approval-call";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
pub struct FakeHarness {
    /// Canned behavior knobs and recorded interactions.
    pub state: Arc<Mutex<FakeHarnessState>>,
    client: Option<JcodeClient>,
    socket: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
    _temp: Option<tempfile::TempDir>,
}

#[cfg(unix)]
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "independent test knobs")]
pub struct FakeHarnessState {
    /// Recorded tool configuration.
    pub configuration: Option<ToolConfiguration>,
    /// Effective tool names advertised.
    pub effective_tools: Vec<String>,
    /// Sessions that received messages.
    pub sent_sessions: Vec<String>,
    /// Recorded tool results: (call id, output, error).
    pub tool_results: Vec<(String, String, Option<String>)>,
    /// Attach calls seen.
    pub attach_count: usize,
    /// Test hook: refuse this many attaches as jcode does while it has not yet
    /// freed the runtime of a closed connection.
    pub attach_refusals: usize,
    /// Cancel calls seen.
    pub cancel_count: usize,
    /// Test hook: swallow cancel replies.
    pub ignore_cancel_reply: bool,
    /// Test hook: stop reading for this long before the next prompt arrives, so
    /// that a large one stays on its way.
    pub stall_before_send: Option<Duration>,
    /// Skill-run prompts seen.
    pub skill_prompts: usize,
    /// Optional provider label replacing the default runtime info label.
    pub runtime_provider: Option<String>,
    /// Models set, in order, across sessions.
    pub models_set: Vec<String>,
    /// The model each session is on.
    session_models: std::collections::HashMap<String, String>,
    /// The receiving session of every message, in order.
    pub message_sessions: Vec<String>,
    /// Reasoning efforts set, in order; a blank one clears.
    pub efforts_set: Vec<String>,
    /// Tools listed beside the built-in ones, as MCP servers add them.
    pub mcp_tools: Vec<String>,
    /// The failed servers that `mcp_ready` names after an attach; `None` sends
    /// no event.
    pub mcp_failed: Option<Vec<String>>,
    /// Test hook: refuse to clear the reasoning effort.
    pub refuse_effort_clear: bool,
    /// How the next messages on a model fail, by model.
    pub failures: std::collections::HashMap<String, std::collections::VecDeque<FakeFailure>>,
    /// Models that `set_model` refuses.
    pub refused_models: Vec<String>,
    /// Efforts that `set_reasoning_effort` refuses.
    pub refused_efforts: Vec<String>,
    /// The effort each session holds.
    session_efforts: std::collections::HashMap<String, String>,
    /// The effort of the receiving session at every message, in order.
    pub message_efforts: Vec<String>,
    /// Every message: (model, content, tools disabled when it arrived).
    pub messages: Vec<(String, String, Vec<String>)>,
    /// User text the model received, by message or soft interrupt, in order.
    pub delivered: Vec<String>,
    /// Soft interrupts queued on the open turn: (client id, content).
    pub held: Vec<(String, String)>,
    /// Do not advertise the soft interrupt capability.
    pub without_steering: bool,
    /// Test hook: an adverse interleaving to force.
    pub race: Option<Race>,
    /// The stored conversation that `get_history` returns.
    pub history: Vec<jcode_sdk::api::HistoryMessage>,
    /// Test hook: refuse `get_history`.
    pub refuse_history: bool,
    /// Answers to permission requests: (request id, decision).
    pub permissions: Vec<(String, jcode_sdk::api::PermissionDecision)>,
    /// Providers whose API key was saved.
    pub saved_keys: Vec<String>,
    /// Providers the runtime was told to reload the credential of.
    pub auth_changes: Vec<String>,
    /// Arguments of the logout commands run.
    pub logouts: Vec<Vec<String>>,
    /// Test hook: refuse API keys, repeating the key in the error.
    pub refuse_api_key: bool,
    /// What the `skills` runtime command lists: (name, description, path).
    pub skills: Vec<(String, String, String)>,
    /// How many `skills` runtime commands to refuse as busy first.
    pub busy_skill_lists: usize,
    /// Every message's hidden system reminder, in order.
    pub reminders: Vec<Option<String>>,
    /// Test hook: no runtime commands, as jcode before 1.0.0.
    pub without_runtime_commands: bool,
    /// Test hook: refuse permission answers, as a bridge without support does.
    pub refuse_permissions: bool,
    /// The model routes that the runtime info lists.
    pub routes: Vec<jcode_sdk::api::ModelRouteInfo>,
    /// Test hook: fail `get_runtime_info`, and with it the model list.
    pub refuse_runtime_info: bool,
    turn: Option<turns::HeldTurn>,
    /// The open turn is one the daemon started itself.
    woken: bool,
    /// The connections that attached to a session; a closed one is gone.
    tool_owners: std::collections::HashMap<String, turns::WeakWriter>,
    attached_writers: Vec<(String, turns::WeakWriter)>,
    /// What the model says when asked to go on after a failure.
    pub continuation_reply: Option<String>,
    /// Test hook: keep every turn open until told to end it, instead of
    /// answering by the prompt's text.
    pub hold_every_turn: bool,
    /// Test hook: keep the turns of child sessions open, apart from the
    /// parent's.
    pub hold_children: bool,
    /// Test hook: list this tool whatever the configuration disables.
    pub kept_tool: Option<String>,
    children: Vec<turns::HeldTurn>,
    /// Questions asked in held turns, to number their calls.
    calls: usize,
    /// Like jcode, forget a session without a message once no connection is
    /// attached to it. jcode waits 30 s first; this harness does not.
    pub forgets_unsent: bool,
    /// Connections attached per session that jcode would hold in memory.
    pub(crate) live: std::collections::HashMap<String, usize>,
    /// Sessions created, to number them.
    created: usize,
    /// The accepted connections, to cut them in a restart.
    connections: Vec<std::os::unix::net::UnixStream>,
}

/// A scripted turn failure.
#[cfg(unix)]
#[derive(Clone)]
pub struct FakeFailure {
    /// The text of the turn-stopped event.
    pub message: String,
    /// Stream some text before failing.
    pub partial: bool,
    /// Run a tool before failing.
    pub tool: bool,
    /// Fail before the message is accepted into the transcript.
    pub unaccepted: bool,
}

#[cfg(unix)]
pub(crate) fn connect_to(socket: &std::path::Path) -> JcodeClient {
    use jcode_sdk::{ConnectOptions, UnixTransport};
    JcodeClient::connect_with(
        Box::new(UnixTransport::connect(socket).unwrap()),
        ConnectOptions {
            socket_path: Some(socket.to_path_buf()),
            client_name: "eht-test".to_string(),
            request_timeout: Some(Duration::from_secs(2)),
            ensure_runtime: false,
            supports_user_response: false,
            supports_inline_html: false,
        },
    )
    .unwrap()
}

#[cfg(unix)]
impl FakeHarnessState {
    fn detach(&mut self, attached: &mut Option<String>) {
        if let Some(id) = attached.take()
            && let Some(count) = self.live.get_mut(&id)
        {
            *count -= 1;
            if *count == 0 {
                self.live.remove(&id);
            }
        }
    }
}

/// Routes for the `eht-fake-harness` binary: two logins' models, a long name,
/// and a Provider that only `jcode auth status` knows to be logged out.
#[cfg(unix)]
fn demo_routes() -> Vec<jcode_sdk::api::ModelRouteInfo> {
    [
        ("claude-opus-4-1", "Anthropic", "claude-oauth"),
        ("claude-sonnet-4-5", "Anthropic", "claude-oauth"),
        ("gpt-4.1", "OpenAI", "openai-api-key"),
        ("gpt-4.1-mini", "OpenAI", "openai-api-key"),
        (
            "meta-llama/llama-4-maverick-17b-128e-instruct-turbo-preview-long-context",
            "auto",
            "openrouter",
        ),
        ("gemini-2.5-pro", "Gemini", "code-assist-oauth"),
    ]
    .into_iter()
    .map(
        |(model, provider, api_method)| jcode_sdk::api::ModelRouteInfo {
            model: model.into(),
            provider: provider.into(),
            api_method: api_method.into(),
            available: true,
            detail: String::new(),
            usage: None,
        },
    )
    .collect()
}

#[cfg(unix)]
impl FakeHarness {
    #[must_use]
    pub fn start() -> Self {
        Self::start_in_tempdir(FakeHarnessState::default())
    }

    /// Like an older bridge: no soft interrupt ids.
    #[must_use]
    pub fn start_without_steering() -> Self {
        Self::start_in_tempdir(FakeHarnessState {
            without_steering: true,
            ..FakeHarnessState::default()
        })
    }

    /// Serve on an explicit socket path instead of a temporary directory;
    /// used by the `eht-fake-harness` binary so a real EHT process finds
    /// it at `$TMPDIR/jcode-api.sock`.
    #[must_use]
    pub fn start_at(socket: &std::path::Path) -> Self {
        Self::start_with(
            socket.to_path_buf(),
            None,
            FakeHarnessState {
                history: turns::stored_conversation(),
                routes: demo_routes(),
                refuse_runtime_info: std::env::var_os("EHT_FAKE_MODELS_FAIL").is_some(),
                forgets_unsent: true,
                ..FakeHarnessState::default()
            },
        )
    }

    fn start_in_tempdir(state: FakeHarnessState) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("harness.sock");
        Self::start_with(socket, Some(temp), state)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one in-process harness fixture drives the adapter's state transitions"
    )]
    fn start_with(
        socket: std::path::PathBuf,
        temp: Option<tempfile::TempDir>,
        state: FakeHarnessState,
    ) -> Self {
        use jcode_sdk::api::{
            self, ApiEvent, ApiRequest, ClientFrame, ServerFrame, SessionInfo,
            SessionToolDefinition,
        };
        use std::io::BufReader;
        use std::os::unix::net::UnixListener;

        fn info(session_id: &str) -> SessionInfo {
            serde_json::from_value(json!({
                "session_id": session_id,
                "status": "idle"
            }))
            .unwrap()
        }

        fn tool(name: &str) -> SessionToolDefinition {
            SessionToolDefinition {
                name: name.to_string(),
                description: String::new(),
                parameters: serde_json::Map::new(),
            }
        }

        fn effective_tools(state: &FakeHarnessState) -> Vec<SessionToolDefinition> {
            let builtin_names = [
                "bash",
                "read",
                "write",
                "edit",
                "replace",
                "apply_patch",
                "agentgrep",
                "ls",
                "glob",
                "grep",
                "schedule",
                "swarm",
            ];
            let mut tools: Vec<SessionToolDefinition> = builtin_names
                .iter()
                .filter(|name| {
                    state.configuration.as_ref().is_none_or(|config| {
                        config
                            .enabled
                            .as_ref()
                            .is_none_or(|enabled| enabled.iter().any(|item| item == **name))
                            && (!config.disabled.iter().any(|item| item == **name)
                                || state.kept_tool.as_deref() == Some(**name))
                    })
                })
                .map(|name| tool(name))
                .collect();
            if let Some(config) = &state.configuration {
                for custom in &config.custom {
                    if !tools.iter().any(|existing| existing.name == custom.name) {
                        tools.push(custom.clone());
                    }
                }
            }
            tools.extend(state.mcp_tools.iter().map(|name| tool(name)));
            tools
        }

        fn reply<W: std::io::Write>(writer: &mut W, request_id: u64, event: ApiEvent) {
            api::write_frame(writer, &ServerFrame::reply(request_id, event)).unwrap();
        }

        let listener = UnixListener::bind(&socket).unwrap();
        let child_delay = std::env::var("EHT_FAKE_CHILD_DELAY_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(Duration::ZERO, Duration::from_millis);
        let state = Arc::new(Mutex::new(state));
        let server_state = Arc::clone(&state);
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            loop {
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if server_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let server_state = Arc::clone(&server_state);
                std::thread::spawn(move || {
                    // macOS propagates the listener's nonblocking flag to accepted
                    // sockets; the frame protocol needs blocking reads.
                    stream.set_nonblocking(false).unwrap();
                    let reader = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(reader);
                    lock(&server_state)
                        .connections
                        .push(stream.try_clone().unwrap());
                    let writer = Arc::new(Mutex::new(stream));
                    let mut attached: Option<String> = None;
                    while let Ok(frame) = api::read_frame::<_, ClientFrame>(&mut reader) {
                        match frame.request {
                            ApiRequest::Hello { .. } => reply(
                                &mut *lock(&writer),
                                frame.id,
                                ApiEvent::HelloOk {
                                    version: api::API_VERSION_MAJOR,
                                    server: "jcode-sdk-test-harness".to_string(),
                                    capabilities: [
                                        "session_tools",
                                        "session_tool_policy",
                                        "soft_interrupt_ids",
                                        "mcp_ready",
                                    ]
                                    .into_iter()
                                    .filter(|name| {
                                        *name != "soft_interrupt_ids"
                                            || !lock(&server_state).without_steering
                                    })
                                    .map(str::to_string)
                                    .collect(),
                                },
                            ),
                            ApiRequest::CreateSession { .. } => {
                                let mut state = lock(&server_state);
                                state.created += 1;
                                let id = if state.forgets_unsent {
                                    let id = format!("fresh-{}", state.created);
                                    state.detach(&mut attached);
                                    state.attach_writer(&id, &writer);
                                    state.live.insert(id.clone(), 1);
                                    attached = Some(id.clone());
                                    id
                                } else {
                                    format!("child-{}", state.created)
                                };
                                drop(state);
                                reply(
                                    &mut *lock(&writer),
                                    frame.id,
                                    ApiEvent::Attached { session: info(&id) },
                                );
                            }
                            ApiRequest::ArchiveSession { .. } | ApiRequest::Clear { .. } => {
                                reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                            }
                            ApiRequest::SetReasoningEffort { session_id, effort } => {
                                let mut state = lock(&server_state);
                                // jcode's bridge takes no empty effort.
                                let event = if effort.is_empty() {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::InvalidRequest,
                                        message: "set_reasoning_effort needs a non-empty `effort`"
                                            .into(),
                                    }
                                } else if effort.trim().is_empty() && state.refuse_effort_clear {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "cannot clear".into(),
                                    }
                                } else if state.refused_efforts.contains(&effort) {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: format!("unsupported effort {effort}"),
                                    }
                                } else {
                                    state
                                        .session_efforts
                                        .insert(session_id, effort.trim().to_string());
                                    state.efforts_set.push(effort);
                                    ApiEvent::Ok
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, event);
                            }
                            ApiRequest::AttachSession { session_id } => {
                                let mut state = lock(&server_state);
                                state.attach_count += 1;
                                let lost = state.forgets_unsent
                                    && !state.live.contains_key(&session_id)
                                    && !state.sent_sessions.contains(&session_id);
                                let held = state.attach_refusals > 0;
                                state.attach_refusals = state.attach_refusals.saturating_sub(1);
                                let answer = if held {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::UnknownSession,
                                        message: format!(
                                            "Failed to restore session: Session {session_id} still has a runtime owner"
                                        ),
                                    }
                                } else if lost {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::UnknownSession,
                                        message: format!(
                                            "Unknown session '{session_id}' or session could not be loaded for attachment"
                                        ),
                                    }
                                } else {
                                    state.detach(&mut attached);
                                    state.attach_writer(&session_id, &writer);
                                    *state.live.entry(session_id.clone()).or_default() += 1;
                                    attached = Some(session_id.clone());
                                    ApiEvent::Attached {
                                        session: info(&session_id),
                                    }
                                };
                                let failed = state.mcp_failed.clone();
                                drop(state);
                                let attached_now = matches!(answer, ApiEvent::Attached { .. });
                                reply(&mut *lock(&writer), frame.id, answer);
                                if let Some(failed_servers) = failed.filter(|_| attached_now) {
                                    let ready = ApiEvent::McpReady {
                                        session_id,
                                        tool_count: 0,
                                        failed_servers,
                                    };
                                    api::write_frame(
                                        &mut *lock(&writer),
                                        &ServerFrame::event(ready),
                                    )
                                    .unwrap();
                                }
                            }
                            ApiRequest::ListSessions { .. } => {
                                let sessions = lock(&server_state)
                                    .sent_sessions
                                    .iter()
                                    .map(|id| info(id))
                                    .collect();
                                reply(
                                    &mut *lock(&writer),
                                    frame.id,
                                    ApiEvent::Sessions { sessions },
                                );
                            }
                            ApiRequest::NotifyAuthChanged { provider } => {
                                lock(&server_state).auth_changes.push(provider);
                                reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                            }
                            ApiRequest::SetApiKey { provider, api_key } => {
                                let mut state = lock(&server_state);
                                let event = if state.refuse_api_key {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: format!("rejected key {api_key}"),
                                    }
                                } else {
                                    state.saved_keys.push(provider.clone());
                                    ApiEvent::CredentialUpdated {
                                        provider,
                                        configured: true,
                                    }
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, event);
                            }
                            ApiRequest::RuntimeCommand {
                                session_id,
                                command,
                                args,
                            } => {
                                let mut state = lock(&server_state);
                                let event = if state.without_runtime_commands {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::UnknownRequest,
                                        message: "unknown request: runtime_command".into(),
                                    }
                                } else if command == api::RuntimeCommand::Skills
                                    && state.busy_skill_lists > 0
                                {
                                    state.busy_skill_lists -= 1;
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "Session is busy. Retry this runtime command after the current turn.".into(),
                                    }
                                } else if command == api::RuntimeCommand::Skills {
                                    let skills: Vec<_> = state
                                        .skills
                                        .iter()
                                        .map(|(name, description, path)| {
                                            json!({"name": name, "description": description, "path": path})
                                        })
                                        .collect();
                                    ApiEvent::RuntimeCommandResult {
                                        session_id,
                                        command,
                                        data: json!({"skills": skills}),
                                        message: "skills".into(),
                                    }
                                } else {
                                    state.logouts.push(args);
                                    ApiEvent::RuntimeCommandResult {
                                        session_id,
                                        command,
                                        data: json!({"errors": []}),
                                        message: "credential removed".into(),
                                    }
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, event);
                            }
                            ApiRequest::Ping => {
                                reply(&mut *lock(&writer), frame.id, ApiEvent::Pong);
                            }
                            ApiRequest::GetRuntimeInfo { session_id } => {
                                let state = lock(&server_state);
                                let answer = if state.refuse_runtime_info {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "model catalog unavailable".into(),
                                    }
                                } else {
                                    ApiEvent::RuntimeInfo {
                                        session_id,
                                        provider: Some(
                                            state
                                                .runtime_provider
                                                .clone()
                                                .unwrap_or_else(|| "Anthropic API".to_string()),
                                        ),
                                        model: Some("gpt-4.1-mini".to_string()),
                                        reasoning_effort: None,
                                        auth_method: None,
                                        account_label: None,
                                        routes: state.routes.clone(),
                                    }
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            ApiRequest::ListTools { session_id } => {
                                let mut state = lock(&server_state);
                                let tools = effective_tools(&state);
                                state.effective_tools =
                                    tools.iter().map(|tool| tool.name.clone()).collect();
                                drop(state);
                                reply(
                                    &mut *lock(&writer),
                                    frame.id,
                                    ApiEvent::Tools { session_id, tools },
                                );
                                // The last request before the prompt.
                                let stall = {
                                    let state = lock(&server_state);
                                    state
                                        .stall_before_send
                                        .filter(|_| state.configuration.is_some())
                                };
                                if let Some(stall) = stall {
                                    std::thread::sleep(stall);
                                }
                            }
                            ApiRequest::ConfigureTools {
                                session_id, tools, ..
                            } => {
                                let mut state = lock(&server_state);
                                // jcode gives a session's tools to one client,
                                // and refuses them while a turn runs.
                                let answer = if !state.own_tools(&session_id, &writer) {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "Session tools are owned by another client".into(),
                                    }
                                } else if state.woken && state.turn.is_some() {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "Session is busy".into(),
                                    }
                                } else {
                                    state.configuration = Some(tools);
                                    ApiEvent::Ok
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            ApiRequest::SetModel { session_id, model } => {
                                let mut state = lock(&server_state);
                                let event = if state.refused_models.contains(&model) {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: format!("unknown model {model}"),
                                    }
                                } else {
                                    state.session_models.insert(session_id, model.clone());
                                    state.models_set.push(model);
                                    ApiEvent::Ok
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, event);
                            }
                            ApiRequest::SendMessage {
                                session_id,
                                content,
                                system_reminder,
                                ..
                            } => {
                                let failure = {
                                    let mut state = lock(&server_state);
                                    state.reminders.push(system_reminder);
                                    state.sent_sessions.push(session_id.clone());
                                    state.delivered.push(content.clone());
                                    state.message_sessions.push(session_id.clone());
                                    let model = state
                                        .session_models
                                        .get(&session_id)
                                        .cloned()
                                        .unwrap_or_default();
                                    let disabled = state
                                        .configuration
                                        .as_ref()
                                        .map(|tools| tools.disabled.clone())
                                        .unwrap_or_default();
                                    state
                                        .messages
                                        .push((model.clone(), content.clone(), disabled));
                                    let effort = state
                                        .session_efforts
                                        .get(&session_id)
                                        .cloned()
                                        .unwrap_or_default();
                                    state.message_efforts.push(effort);
                                    if state.hold_children && session_id.starts_with("child-") {
                                        state.hold_child(&session_id, &writer);
                                        drop(state);
                                        reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                                        continue;
                                    }
                                    if state.hold_every_turn
                                        || matches!(content.as_str(), "hold" | "permission")
                                    {
                                        state.hold(&session_id, &writer);
                                    }
                                    if state.hold_every_turn {
                                        drop(state);
                                        reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                                        continue;
                                    }
                                    state
                                        .failures
                                        .get_mut(&model)
                                        .and_then(std::collections::VecDeque::pop_front)
                                };
                                if let Some(failure) = failure {
                                    let mut events = Vec::new();
                                    if !failure.unaccepted {
                                        events.push(ApiEvent::MessageAccepted {
                                            session_id: session_id.clone(),
                                        });
                                    }
                                    if failure.partial {
                                        events.push(ApiEvent::TextDelta {
                                            session_id: session_id.clone(),
                                            text: "partial".to_string(),
                                            message_id: Some("message-partial".to_string()),
                                        });
                                    }
                                    if failure.tool {
                                        events.push(ApiEvent::ToolExec {
                                            session_id: session_id.clone(),
                                            call_id: "tool-1".to_string(),
                                            name: "bash".to_string(),
                                        });
                                        events.push(ApiEvent::ToolDone {
                                            session_id: session_id.clone(),
                                            call_id: "tool-1".to_string(),
                                            name: "bash".to_string(),
                                            output: "ran".to_string(),
                                            error: None,
                                        });
                                    }
                                    events.push(ApiEvent::TurnStopped {
                                        session_id: session_id.clone(),
                                        reason: api::TurnStopReason::Failure,
                                        message: failure.message,
                                        provider_stop_reason: None,
                                    });
                                    events.push(ApiEvent::TurnDone {
                                        session_id,
                                        success: Some(false),
                                        stop_reason: Some(api::TurnStopReason::Failure),
                                        pending_soft_interrupts: None,
                                    });
                                    for event in events {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(event),
                                        )
                                        .unwrap();
                                    }
                                    continue;
                                }
                                match content.as_str() {
                                    "render-compact" | "render-diff" | "render-stop"
                                    | "render-usage" | "render-no-budget" => {
                                        for event in rendering_scenario(&session_id, &content) {
                                            api::write_frame(
                                                &mut *lock(&writer),
                                                &ServerFrame::event(event),
                                            )
                                            .unwrap();
                                        }
                                    }
                                    "render-tools" => {
                                        for event in rendering_events(&session_id) {
                                            api::write_frame(
                                                &mut *lock(&writer),
                                                &ServerFrame::event(event),
                                            )
                                            .unwrap();
                                        }
                                    }
                                    "render-alloy-approval" => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(alloy_approval_event(&session_id)),
                                        )
                                        .unwrap();
                                    }
                                    "disconnect" => {
                                        reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                                        let _ = lock(&writer).shutdown(std::net::Shutdown::Both);
                                        break;
                                    }
                                    "tool question" => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                text: "before ".to_string(),
                                                message_id: Some("message-1".to_string()),
                                            }),
                                        )
                                        .unwrap();
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::ToolCall {
                                                session_id,
                                                call_id: "call-1".to_string(),
                                                name: "eht_question".to_string(),
                                                input: json!({
                                                    "question": "Proceed?",
                                                    "options": ["yes", "no"]
                                                }),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    "watch the log" => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::ToolCall {
                                                session_id,
                                                call_id: MONITOR_CALL.to_string(),
                                                name: crate::monitor::EHT_MONITOR_TOOL.to_string(),
                                                input: json!({
                                                    "command": "tail -n +1 -F app.log | grep --line-buffered ERROR",
                                                    "description": "errors in app.log"
                                                }),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    "permission" => {
                                        lock(&server_state).ask_permission("permission-1");
                                    }
                                    "hold" => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::TextDelta {
                                                session_id,
                                                text: "waiting".to_string(),
                                                message_id: Some("message-hold".to_string()),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    _ if content.contains("read-only advisor") => {
                                        for event in [
                                            ApiEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                text: "advisor says fine".to_string(),
                                                message_id: Some("advisor-msg".to_string()),
                                            },
                                            ApiEvent::TurnDone {
                                                session_id: session_id.clone(),
                                                success: Some(true),
                                                stop_reason: None,
                                                pending_soft_interrupts: None,
                                            },
                                        ] {
                                            api::write_frame(
                                                &mut *lock(&writer),
                                                &ServerFrame::event(event),
                                            )
                                            .unwrap();
                                        }
                                    }
                                    _ if content.contains("run a workflow") => {
                                        let script = "export const meta = {\"name\":\"t\"}\nconst r = await agent('child task inside workflow');\nreturn r;";
                                        let tool_input = json!({"script": script});
                                        for event in [
                                            // jcode announces the model's call
                                            // before it asks for it to be run.
                                            ApiEvent::ToolStart {
                                                session_id: session_id.clone(),
                                                call_id: "toolu-wf-1".to_string(),
                                                name: "eht_workflow".to_string(),
                                            },
                                            ApiEvent::ToolCall {
                                                session_id: session_id.clone(),
                                                call_id: "wf-call-1".to_string(),
                                                name: "eht_workflow".to_string(),
                                                input: tool_input,
                                            },
                                            ApiEvent::TurnDone {
                                                session_id: session_id.clone(),
                                                success: None,
                                                stop_reason: None,
                                                pending_soft_interrupts: None,
                                            },
                                        ] {
                                            api::write_frame(
                                                &mut *lock(&writer),
                                                &ServerFrame::event(event),
                                            )
                                            .unwrap();
                                        }
                                    }
                                    _ if content.contains("use a subagent") => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::ToolCall {
                                                session_id,
                                                call_id: "subagent-call-1".to_string(),
                                                name: "eht_subagent".to_string(),
                                                input: json!({
                                                    "task": "child task: explore the repo",
                                                }),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    _ if content.contains("child task") => {
                                        let events = [
                                            ApiEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                text: "child report".to_string(),
                                                message_id: Some("child-msg".to_string()),
                                            },
                                            ApiEvent::TurnDone {
                                                session_id: session_id.clone(),
                                                success: Some(true),
                                                stop_reason: None,
                                                pending_soft_interrupts: None,
                                            },
                                        ];
                                        if child_delay.is_zero() {
                                            for event in events {
                                                api::write_frame(
                                                    &mut *lock(&writer),
                                                    &ServerFrame::event(event),
                                                )
                                                .unwrap();
                                            }
                                        } else {
                                            // A slow child, so PTY verification can
                                            // operate a live workflow: the reply is
                                            // written off-thread, keeping Cancel and
                                            // every other request responsive.
                                            let writer = Arc::clone(&writer);
                                            std::thread::spawn(move || {
                                                std::thread::sleep(child_delay);
                                                for event in events {
                                                    api::write_frame(
                                                        &mut *lock(&writer),
                                                        &ServerFrame::event(event),
                                                    )
                                                    .unwrap();
                                                }
                                            });
                                        }
                                    }
                                    _ if content.contains("write the spec") => {
                                        api::write_frame(
                                    &mut *lock(&writer),
                                    &ServerFrame::event(ApiEvent::ToolCall {
                                        session_id,
                                        call_id: "spec-call-1".to_string(),
                                        name: "eht_spec".to_string(),
                                        input: json!({
                                            "language": "quint",
                                            "source": "module counter {\n  var n: int\n  var diagram: { state: str, via: str }\n  action init = all {\n    n' = 0,\n    diagram' = { state: \"zero\", via: \"init\" },\n  }\n  action step = all {\n    n' = n + 1,\n    diagram' = { state: if (n >= 1) \"many\" else \"one\", via: \"step\" },\n  }\n  run counterTest = init.then(step).then(step)\n}\n",
                                            "summary": "counter reaches many",
                                        }),
                                    }),
                                )
                                .unwrap();
                                    }
                                    _ if content.contains("goal-setting phase") => {
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::ToolCall {
                                                session_id,
                                                call_id: "plan-call-1".to_string(),
                                                name: "eht_plan".to_string(),
                                                input: json!({
                                                    "title": "Build X",
                                                    "html": "<p>plan</p>",
                                                    "options": ["a1", "b2", "c3", "d4", "e5"],
                                                }),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    _ if content.contains("SKILL.state") => {
                                        let skill_step = {
                                            let mut state = lock(&server_state);
                                            state.skill_prompts += 1;
                                            state.skill_prompts
                                        };
                                        let (patch, status) = if skill_step >= 2 {
                                            (
                                                json!({"tests": {"cmd": "cargo test", "status": "passing"}}),
                                                "done",
                                            )
                                        } else {
                                            (json!({"decisions": ["d1"]}), "continue")
                                        };
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                text: format!("step {skill_step}"),
                                                message_id: Some(format!("skill-{skill_step}")),
                                            }),
                                        )
                                        .unwrap();
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::ToolCall {
                                                session_id,
                                                call_id: format!("skill-call-{skill_step}"),
                                                name: "eht_state_update".to_string(),
                                                input: json!({
                                                    "state_patch": patch,
                                                    "status": status,
                                                }),
                                            }),
                                        )
                                        .unwrap();
                                    }
                                    _ => {
                                        let continuation = content
                                            .is_empty()
                                            .then(|| lock(&server_state).continuation_reply.clone())
                                            .flatten();
                                        let text = if let Some(reply) = &continuation {
                                            reply
                                        } else if content == "second turn" {
                                            "second"
                                        } else if content.starts_with("[eht monitor") {
                                            "The connection pool is exhausted; I will look at its size."
                                        } else {
                                            "planned"
                                        };
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::TextDelta {
                                                session_id: session_id.clone(),
                                                text: text.to_string(),
                                                message_id: Some("message".to_string()),
                                            }),
                                        )
                                        .unwrap();
                                        api::write_frame(
                                            &mut *lock(&writer),
                                            &ServerFrame::event(ApiEvent::TurnDone {
                                                session_id,
                                                success: None,
                                                stop_reason: None,
                                                pending_soft_interrupts: None,
                                            }),
                                        )
                                        .unwrap();
                                    }
                                }
                            }
                            ApiRequest::ToolResult {
                                session_id,
                                call_id,
                                output,
                                error,
                            } => {
                                let (name, response) = if call_id == ALLOY_APPROVAL_CALL {
                                    eprintln!("Alloy approval fixture received ToolResult");
                                    let approved = error.is_none()
                                        && serde_json::from_str::<serde_json::Value>(&output)
                                            .is_ok_and(|receipt| receipt["approved"] == true);
                                    let response = if approved {
                                        "Alloy approval received".to_string()
                                    } else {
                                        format!(
                                            "Alloy approval failed: {}",
                                            error.as_deref().unwrap_or(&output)
                                        )
                                    };
                                    ("eht_spec", response)
                                } else if call_id == MONITOR_CALL {
                                    let response = "I will look when app.log reports an error.";
                                    ("eht_monitor", response.to_string())
                                } else {
                                    ("eht_question", "answered".to_string())
                                };
                                lock(&server_state).tool_results.push((
                                    call_id.clone(),
                                    output.clone(),
                                    error.clone(),
                                ));
                                reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                                let held = {
                                    let state = lock(&server_state);
                                    state.hold_every_turn || (state.woken && state.turn.is_some())
                                };
                                if held {
                                    continue;
                                }
                                api::write_frame(
                                    &mut *lock(&writer),
                                    &ServerFrame::event(ApiEvent::ToolDone {
                                        session_id: session_id.clone(),
                                        call_id,
                                        name: name.to_string(),
                                        output,
                                        error,
                                    }),
                                )
                                .unwrap();
                                api::write_frame(
                                    &mut *lock(&writer),
                                    &ServerFrame::event(ApiEvent::TextDelta {
                                        session_id: session_id.clone(),
                                        text: response,
                                        message_id: Some("message-1".to_string()),
                                    }),
                                )
                                .unwrap();
                                api::write_frame(
                                    &mut *lock(&writer),
                                    &ServerFrame::event(ApiEvent::TurnDone {
                                        session_id,
                                        success: None,
                                        stop_reason: None,
                                        pending_soft_interrupts: None,
                                    }),
                                )
                                .unwrap();
                            }
                            ApiRequest::Cancel { session_id } => {
                                // Lets a terminal check see that a cancel arrived.
                                eprintln!("fake harness: cancel");
                                let ignore_reply = {
                                    let mut state = lock(&server_state);
                                    state.cancel_count += 1;
                                    if state.race == Some(Race::AskBeforeCancel) {
                                        state.ask_question("one more?");
                                    }
                                    state.turn = None;
                                    state.ignore_cancel_reply
                                };
                                if !ignore_reply {
                                    reply(&mut *lock(&writer), frame.id, ApiEvent::Ok);
                                    api::write_frame(
                                        &mut *lock(&writer),
                                        &ServerFrame::event(ApiEvent::TurnStopped {
                                            session_id: session_id.clone(),
                                            reason: api::TurnStopReason::Unknown,
                                            message: "cancelled".to_string(),
                                            provider_stop_reason: None,
                                        }),
                                    )
                                    .unwrap();
                                    api::write_frame(
                                        &mut *lock(&writer),
                                        &ServerFrame::event(ApiEvent::TurnDone {
                                            session_id,
                                            success: None,
                                            stop_reason: None,
                                            pending_soft_interrupts: None,
                                        }),
                                    )
                                    .unwrap();
                                }
                            }
                            ApiRequest::PermissionResponse {
                                request_id,
                                decision,
                                ..
                            } => {
                                let answer = lock(&server_state).permit(request_id, decision);
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            ApiRequest::GetHistory { session_id } => {
                                let state = lock(&server_state);
                                let answer = if state.refuse_history {
                                    ApiEvent::Error {
                                        code: api::ErrorCode::Internal,
                                        message: "history unavailable".into(),
                                    }
                                } else {
                                    // A session made here has nothing before
                                    // its first message.
                                    let unprompted = state.forgets_unsent
                                        && session_id.starts_with("fresh-")
                                        && !state.sent_sessions.contains(&session_id);
                                    let messages = if unprompted {
                                        Vec::new()
                                    } else {
                                        state.history.clone()
                                    };
                                    ApiEvent::History {
                                        session_id,
                                        messages,
                                        images: Vec::new(),
                                    }
                                };
                                drop(state);
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            ApiRequest::SoftInterrupt {
                                session_id,
                                content,
                                client_id,
                                ..
                            } => {
                                let answer = lock(&server_state).soft_interrupt(
                                    &session_id,
                                    &writer,
                                    client_id.unwrap_or_default(),
                                    content,
                                );
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            ApiRequest::CancelSoftInterrupts {
                                client_ids: Some(ids),
                                ..
                            } => {
                                let answer = lock(&server_state).take_back(&ids);
                                reply(&mut *lock(&writer), frame.id, answer);
                            }
                            _ => reply(&mut *lock(&writer), frame.id, ApiEvent::Ok),
                        }
                    }
                    lock(&server_state).detach(&mut attached);
                });
            }
        });

        let client = connect_to(&socket);
        Self {
            state,
            client: Some(client),
            socket,
            server: Some(server),
            stop,
            _temp: temp,
        }
    }

    /// Where the runtime listens.
    #[must_use]
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Cut every connection and forget what no prompt made jcode store.
    pub fn restart_daemon(&self) {
        let mut state = lock(&self.state);
        for connection in state.connections.drain(..) {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
        state.live.clear();
    }

    #[must_use]
    pub fn client(&self) -> JcodeClient {
        self.client.as_ref().unwrap().clone()
    }
}

#[cfg(unix)]
impl Drop for FakeHarness {
    fn drop(&mut self) {
        self.client.take();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Long enough that the source cannot share a single viewport with its controls.
#[cfg(unix)]
fn alloy_approval_event(session: &str) -> jcode_sdk::ApiEvent {
    use std::fmt::Write as _;

    let mut source = String::from("module approval_probe\n\nsig Probe {}\n");
    for line in 1..=48 {
        writeln!(source, "// Alloy source row {line:02}").unwrap();
    }
    source.push_str("\nrun { some Probe } for 3\n");
    jcode_sdk::ApiEvent::ToolCall {
        session_id: session.into(),
        call_id: ALLOY_APPROVAL_CALL.into(),
        name: "eht_spec".into(),
        input: json!({
            "language": "alloy",
            "source": source,
            "summary": "Long Alloy approval probe",
        }),
    }
}

/// Deterministic wire fixture for the rendering regression and the PTY test.
#[cfg(unix)]
fn rendering_events(session: &str) -> Vec<jcode_sdk::ApiEvent> {
    use jcode_sdk::ApiEvent;

    let start = |id: &str| ApiEvent::ToolStart {
        session_id: session.into(),
        call_id: id.into(),
        name: "edit".into(),
    };
    let arg = |id: &str, delta: &str| ApiEvent::ToolInputDelta {
        session_id: session.into(),
        call_id: id.into(),
        delta: delta.into(),
    };
    let done = |id: &str, output: &str| ApiEvent::ToolDone {
        session_id: session.into(),
        call_id: id.into(),
        name: "edit".into(),
        output: output.into(),
        error: None,
    };
    vec![
        start("first"),
        arg("first", r#"{"path":"alpha"#),
        start("second"),
        arg("second", r#"{"path":"beta"#),
        arg("first", r#".txt"}"#),
        arg("second", r#".txt"}"#),
        ApiEvent::ToolExec {
            session_id: session.into(),
            call_id: "first".into(),
            name: "edit".into(),
        },
        ApiEvent::TextDelta {
            session_id: session.into(),
            text: "applying changes".into(),
            message_id: Some("render-text".into()),
        },
        done("second", "beta-result\nbeta-detail"),
        done("first", "alpha-result\nalpha-detail"),
        ApiEvent::TurnDone {
            session_id: session.into(),
            success: Some(true),
            stop_reason: None,
            pending_soft_interrupts: None,
        },
    ]
}

/// A listing, an edit and a command with the output shapes of jcode's tools.
/// The turn stays open while the command runs.
#[cfg(unix)]
fn compact_events(session: &str) -> Vec<jcode_sdk::ApiEvent> {
    use jcode_sdk::ApiEvent;

    let start = |id: &str, input: &str| {
        [
            ApiEvent::ToolStart {
                session_id: session.into(),
                call_id: id.into(),
                name: id.into(),
            },
            ApiEvent::ToolInputDelta {
                session_id: session.into(),
                call_id: id.into(),
                delta: input.into(),
            },
        ]
    };
    let done = |id: &str, output: &str| ApiEvent::ToolDone {
        session_id: session.into(),
        call_id: id.into(),
        name: id.into(),
        output: output.into(),
        error: None,
    };
    let text = |text: &str| ApiEvent::TextDelta {
        session_id: session.into(),
        text: text.into(),
        message_id: Some(text.into()),
    };
    let mut events = vec![text("I will look at the greeting first.")];
    events.extend(start("read", r#"{"file_path":"src/greet.rs"}"#));
    events.push(done(
        "read",
        "    1\tfn greet() {\n    2\t    println!(\"hello\");\n    3\t}\n",
    ));
    events.extend(start("edit", r#"{"file_path":"src/greet.rs"}"#));
    events.push(done(
        "edit",
        concat!(
            "Edited src/greet.rs: replaced 1 occurrence(s)\n",
            "2-     println!(\"hello\");\n2+     println!(\"good morning\");\n\n",
            "Context after edit (lines 1-3):\n   1│ fn greet() {\n\n",
            "File diff:\n```diff\n--- a/src/greet.rs\n+++ b/src/greet.rs\n",
            "@@ -1,3 +1,3 @@\n fn greet() {\n-    println!(\"hello\");\n",
            "+    println!(\"good morning\");\n }\n```\n"
        ),
    ));
    events.push(text("The greeting is changed. Now the tests."));
    events.extend(start("bash", r#"{"command":"cargo test"}"#));
    events.push(ApiEvent::ToolOutputDelta {
        session_id: session.into(),
        call_id: "bash".into(),
        delta: concat!(
            "test case_1 ... ok\ntest case_2 ... ok\ntest case_3 ... ok\ntest case_4 ... ok\n",
            "test case_5 ... ok\ntest case_6 ... ok\ntest case_7 ... ok\n"
        )
        .into(),
    });
    events
}

#[cfg(unix)]
fn rendering_scenario(session: &str, prompt: &str) -> Vec<jcode_sdk::ApiEvent> {
    use jcode_sdk::ApiEvent;

    if prompt == "render-stop" {
        return vec![ApiEvent::TurnStopped {
            session_id: session.into(),
            reason: jcode_sdk::api::TurnStopReason::Failure,
            message: "provider rejected request".into(),
            provider_stop_reason: None,
        }];
    }
    if prompt == "render-compact" {
        return compact_events(session);
    }
    let mut events = if prompt == "render-diff" {
        vec![
            ApiEvent::ToolStart {
                session_id: session.into(),
                call_id: "edit-1".into(),
                name: "edit".into(),
            },
            ApiEvent::ToolInputDelta {
                session_id: session.into(),
                call_id: "edit-1".into(),
                delta: r#"{"path":"probe.txt"}"#.into(),
            },
            ApiEvent::ToolDone {
                session_id: session.into(),
                call_id: "edit-1".into(),
                name: "edit".into(),
                output: concat!(
                    "Edited probe.txt: replaced 1 occurrence(s)\n",
                    "1- old sentence\n1+ new sentence\n\n",
                    "Context after edit (lines 1-1):\n   1│ new sentence\n\n",
                    "File diff:\n```diff\n--- a/probe.txt\n+++ b/probe.txt\n",
                    "@@ -1 +1 @@\n-old sentence\n+new sentence\n```\n"
                )
                .into(),
                error: None,
            },
        ]
    } else {
        vec![
            ApiEvent::TokenUsage {
                session_id: session.into(),
                input: 3_000,
                output: 0,
                cache_read_input: Some(1_000),
                cache_creation_input: Some(500),
                effective_budget: (prompt == "render-usage").then_some(10_000),
            },
            ApiEvent::TextDelta {
                session_id: session.into(),
                text: "usage checkpoint".into(),
                message_id: None,
            },
        ]
    };
    events.push(ApiEvent::TurnDone {
        session_id: session.into(),
        success: Some(true),
        stop_reason: None,
        pending_soft_interrupts: None,
    });
    events
}
