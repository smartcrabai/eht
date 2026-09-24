//! Parent-side tool server plus the `$JCODE_HOME/mcp.json` registration.
//!
//! ADR-0012: jcode has no custom-tool API, so EHT's tools (`eht_html`,
//! `eht_question`, `eht_plan`) reach the model only as a stdio MCP server. That
//! server is a separate process — `<current_exe> mcp-bridge`, spawned by jcode —
//! while the handlers capture in-process state (the webview event sink, the
//! pending-question map, the session store). So the child relays every frame
//! back here over a Unix socket and [`ToolBridge`] runs the real handler.
//!
//! The wire format is MCP's own JSON-RPC 2.0, one request or response object per
//! line: the child relays the frame it read on stdin verbatim and writes back
//! the line it gets. That keeps the result shapes (`tools/list` →
//! `{"tools": [...]}`, `tools/call` → `{"content": [...], "isError": bool}`)
//! defined in exactly one place — here.
//!
//! One connection carries one request. jcode's MCP client is sequential per
//! server, but connection-per-call needs no request-id multiplexing and lets a
//! blocking handler (`eht_question` waits minutes for the user) hold its own
//! thread without stalling the accept loop.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, anyhow};

use crate::tools::EhtTool;

/// Callback for MCP `notifications/cancelled` frames.
pub type CancellationHandler = Arc<dyn Fn(String) + Send + Sync>;

/// Environment variable naming the socket an `<exe> mcp-bridge` child should
/// dial. Set on the `jcode` child process, which passes its environment on to
/// the MCP servers it spawns.
pub const TOOL_SOCKET_ENV: &str = "EHT_TOOL_SOCKET";

/// MCP server name EHT registers under, so its tools reach the model as
/// `mcp__eht__<tool>` while `tools/call` still carries the bare tool name.
pub const MCP_SERVER_NAME: &str = "eht";

/// Hidden subcommand that turns this executable into the stdio MCP server.
pub const MCP_BRIDGE_SUBCOMMAND: &str = "mcp-bridge";

/// MCP protocol revision the bridge speaks.
///
/// Fixed, not negotiated: it is the revision jcode 0.84.0's client offers in its
/// `initialize` request, and the frame shapes here are that revision's.
/// Answering with whatever version a client asked for would claim support the
/// bridge has not been written against.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Per-request timeout jcode is told to allow, in seconds.
///
/// `eht_question` blocks until the human answers; 24 hours is "no timeout" in
/// practice while staying a fixed value, so the registration does not vary
/// between EHT processes sharing the home.
pub const MCP_REQUEST_TIMEOUT_SECS: u64 = 86_400;

/// Canonical MCP config key.
const SERVERS_KEY: &str = "mcpServers";

/// jcode also honors a bare `servers` key in `mcp.json`. Reading it keeps a
/// hand-written or older home working; writing always emits [`SERVERS_KEY`].
const LEGACY_SERVERS_KEY: &str = "servers";

/// Project-local MCP files jcode merges *after* `$JCODE_HOME/mcp.json`,
/// relative to the run directory. Last wins, so any of these can shadow EHT's
/// registration.
const PROJECT_MCP_FILES: [&str; 3] = [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"];

/// Longest socket path accepted from a candidate directory.
///
/// `sockaddr_un::sun_path` is 104 bytes on macOS (108 on Linux) *including* the
/// NUL terminator, and macOS's per-user `TMPDIR` (`/var/folders/../T/`) already
/// spends about half of that. Binding an over-long path fails with `EINVAL`, so
/// an over-long candidate is skipped in favour of the next one.
const MAX_SOCKET_PATH_LEN: usize = 100;

/// Socket file name inside the per-process directory. The identity is in the
/// directory name, so this can stay fixed and short.
const SOCKET_FILE: &str = "tools.sock";

/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC "invalid request".
const INVALID_REQUEST: i64 = -32600;

/// A JSON-RPC error code plus message, as returned to the MCP client.
///
/// Only the two codes the bridge can produce are modelled: an unroutable method
/// and a malformed frame.
struct RpcError {
    code: i64,
    message: String,
}

/// Serve EHT's tools on a Unix socket for as long as the app runs.
///
/// [`ToolBridge::start`] binds a fresh socket inside a fresh owner-only
/// directory and spawns an accept loop; [`ToolBridge::socket_path`] is what the
/// `jcode` child receives as [`TOOL_SOCKET_ENV`]. Dropping the bridge stops the
/// accept loop and removes both the socket and its directory.
pub struct ToolBridge {
    /// Owner-only directory holding the socket, removed on drop.
    socket_dir: PathBuf,
    socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl ToolBridge {
    /// Bind a socket and start serving `tools`.
    ///
    /// # Errors
    ///
    /// Returns an error if no candidate directory yields a bindable socket path
    /// (every one over-long, missing or unwritable), or if the platform has no
    /// Unix domain sockets.
    pub fn start(tools: Vec<EhtTool>) -> anyhow::Result<Self> {
        Self::start_with_cancel(tools, Arc::new(|_| {}))
    }

    /// Bind a socket and relay MCP cancellation notifications to `on_cancel`.
    ///
    /// # Errors
    ///
    /// Returns an error when no candidate directory yields a bindable socket
    /// path, or when the platform does not provide Unix domain sockets.
    pub fn start_with_cancel(
        tools: Vec<EhtTool>,
        on_cancel: CancellationHandler,
    ) -> anyhow::Result<Self> {
        #[cfg(unix)]
        {
            unix::start(tools, on_cancel)
        }
        #[cfg(not(unix))]
        {
            let _ = (tools, on_cancel);
            Err(anyhow!(
                "EHT needs Unix domain sockets to expose its tools to jcode, \
                 which this platform does not provide"
            ))
        }
    }

    /// Path to pass to the `jcode` child as [`TOOL_SOCKET_ENV`].
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Register `<exe> mcp-bridge` in `<home>/mcp.json`, rewriting only when
    /// the file does not already carry exactly that entry under
    /// [`SERVERS_KEY`].
    ///
    /// The entry is `current_exe`-derived, so it is rewritten when EHT moves (a
    /// reinstall, a different build) and whenever a fixed field such as
    /// `timeout_secs` changes. Every rewrite takes an advisory lock and lands
    /// through tmp+rename, so two EHT processes sharing the home can neither
    /// interleave writes nor expose a partial file, and a `jcode` child reading
    /// across a rewrite sees one whole valid document either way.
    ///
    /// Any other server in the file is preserved: this is the user's own jcode
    /// home, so anything already registered there has to keep working (and its
    /// servers now load in EHT's runs too). A legacy `servers`-keyed document
    /// is folded into [`SERVERS_KEY`] with its other entries intact.
    ///
    /// # Errors
    ///
    /// Returns an error if the executable path cannot be determined, if the
    /// home cannot be created, if the lock cannot be taken, or if the file
    /// cannot be read or replaced.
    pub fn ensure_registration(home: &Path) -> anyhow::Result<()> {
        let exe = std::env::current_exe().context("cannot determine EHT's own executable path")?;
        let path = home.join("mcp.json");
        let entry = registration_entry(&exe);
        if registration_current(&path, &entry) {
            return Ok(());
        }
        std::fs::create_dir_all(home)
            .with_context(|| format!("cannot create jcode home {}", home.display()))?;
        with_registration_lock(&home.join("mcp.json.eht-lock"), || {
            // Re-check under the lock: a concurrent EHT may have written the
            // same entry while this process waited.
            if registration_current(&path, &entry) {
                return Ok(());
            }
            write_registration(&path, entry)
        })
    }
}

impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // The accept loop is parked in a blocking `accept()`, so it can only
        // observe the flag after one more connection arrives: dial the socket
        // once to hand it that connection. The thread is joined only when that
        // dial succeeded — if it failed the socket is already unusable and the
        // loop will never return, so joining would hang the caller. Leaking a
        // parked thread until process exit is the lesser cost.
        let woken = wake_accept_loop(&self.socket_path);
        if let Some(handle) = self.accept_thread.take()
            && woken
        {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir(&self.socket_dir);
    }
}

/// Dial the bridge socket once so a parked `accept()` returns. `true` when the
/// connection was made.
#[cfg(unix)]
fn wake_accept_loop(socket_path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// No accept loop exists on a platform without Unix sockets —
/// [`ToolBridge::start`] fails before spawning one.
#[cfg(not(unix))]
fn wake_accept_loop(_socket_path: &Path) -> bool {
    false
}

/// Handle one JSON-RPC request frame against `tools`, returning the response
/// frame to write back.
///
/// `initialize` and `ping` are answered by the bridge child itself, so only the
/// two tool methods are routed here; anything else is a `method not found`,
/// which is what an MCP client expects for a capability never advertised.
fn dispatch(
    tools: &[EhtTool],
    line: &str,
    on_cancel: &CancellationHandler,
) -> Option<serde_json::Value> {
    let request: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(error_response(
                &serde_json::Value::Null,
                &RpcError {
                    code: INVALID_REQUEST,
                    message: format!("malformed JSON-RPC frame: {e}"),
                },
            ));
        }
    };
    let null = serde_json::Value::Null;
    let id = request.get("id").unwrap_or(&null);
    match request.get("method").and_then(serde_json::Value::as_str) {
        Some("notifications/cancelled") => {
            if let Some(request_id) = request
                .get("params")
                .and_then(|params| params.get("requestId"))
                .and_then(serde_json::Value::as_str)
            {
                on_cancel(request_id.to_string());
            }
            None
        }
        Some("tools/list") => Some(success_response(id, &tools_list_result(tools))),
        Some("tools/call") => match call_tool(tools, request.get("params"), id) {
            Ok(result) => Some(success_response(id, &result)),
            Err(e) => Some(error_response(id, &e)),
        },
        other => Some(error_response(
            id,
            &RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("unsupported method '{}'", other.unwrap_or("<missing>")),
            },
        )),
    }
}

/// The `tools/list` result: EHT's tool definitions in MCP's shape.
fn tools_list_result(tools: &[EhtTool]) -> serde_json::Value {
    let listed: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })
        })
        .collect();
    serde_json::json!({ "tools": listed })
}

/// Run the named tool's handler and shape its outcome as an MCP `tools/call`
/// result.
///
/// A handler `Err` is *not* a JSON-RPC error: MCP reports tool failures as a
/// result with `isError: true` so the model sees the message and can retry,
/// which is the contract EHT's tools are written against (a rejected grid must
/// be re-renderable). Only an unknown tool name or a malformed `params` object
/// is a protocol-level error.
///
/// The successful payload is the handler's JSON value *serialized into the text
/// content block*, matching what the Deno MCP server sent (`JSON.stringify`):
/// MCP content blocks carry text, and the model reads the JSON out of it.
fn call_tool(
    tools: &[EhtTool],
    params: Option<&serde_json::Value>,
    request_id: &serde_json::Value,
) -> Result<serde_json::Value, RpcError> {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RpcError {
            code: INVALID_REQUEST,
            message: "tools/call requires a string `params.name`".to_string(),
        })?;
    let tool = tools
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| RpcError {
            code: METHOD_NOT_FOUND,
            message: format!("unknown tool '{name}'"),
        })?;
    let span = tracing::info_span!("tool.call", tool = %tool.name, request_id = %request_id);
    let _enter = span.enter();
    // MCP allows `arguments` to be absent for a no-argument tool; the handlers
    // read their fields out of an object, so an empty object is the right
    // stand-in.
    let arguments = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let started = std::time::Instant::now();
    let (text, is_error) = match (tool.handler)(arguments) {
        Ok(value) => (
            serde_json::to_string(&value)
                .unwrap_or_else(|e| format!("tool result was not serializable: {e}")),
            false,
        ),
        Err(message) => (message, true),
    };
    record_tool_call(&tool.name, is_error, started.elapsed().as_secs_f64());
    if is_error {
        // The message may echo user content; only note that it failed.
        tracing::warn!("tool call returned an error");
    } else {
        tracing::debug!("tool call completed");
    }
    Ok(serde_json::json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    }))
}

/// Emit `eht.tool.calls` / `eht.tool.duration` for one finished call.
fn record_tool_call(tool: &str, is_error: bool, seconds: f64) {
    use opentelemetry::metrics::{Counter, Histogram};
    use std::sync::LazyLock;
    static CALLS: LazyLock<Counter<u64>> = LazyLock::new(|| {
        opentelemetry::global::meter("eht")
            .u64_counter("eht.tool.calls")
            .build()
    });
    static DURATION: LazyLock<Histogram<f64>> = LazyLock::new(|| {
        opentelemetry::global::meter("eht")
            .f64_histogram("eht.tool.duration")
            .with_unit("s")
            .with_boundaries(vec![0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 30.0, 120.0, 600.0])
            .build()
    });
    let attrs = [
        opentelemetry::KeyValue::new("tool", tool.to_string()),
        opentelemetry::KeyValue::new("outcome", if is_error { "error" } else { "ok" }),
    ];
    CALLS.add(1, &attrs);
    DURATION.record(seconds, &attrs);
}

fn success_response(id: &serde_json::Value, result: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: &serde_json::Value, error: &RpcError) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": error.code, "message": error.message },
    })
}

/// Candidate parents for the socket directory, in preference order:
/// `$XDG_RUNTIME_DIR` when set, then the platform temp dir, then `/tmp`.
///
/// Preference is not proof: a set `XDG_RUNTIME_DIR` can be stale or unwritable
/// (an `su`'d session, a container without systemd), so [`unix::bind_socket`]
/// tries each in turn and only fails when none works.
fn socket_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(3);
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(PathBuf::from(runtime));
    }
    dirs.push(std::env::temp_dir());
    dirs.push(PathBuf::from("/tmp"));
    dirs
}

/// Name for this process's socket directory: `eht-<pid>-<nonce>`.
///
/// Short on purpose — the whole socket path must fit [`MAX_SOCKET_PATH_LEN`].
fn socket_dir_name() -> String {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    format!("eht-{}-{}", std::process::id(), &nonce[..12])
}

/// The fixed `mcp.json` entry for `<exe> mcp-bridge`.
fn registration_entry(exe: &Path) -> serde_json::Value {
    serde_json::json!({
        "command": exe.to_string_lossy(),
        "args": [MCP_BRIDGE_SUBCOMMAND],
        "timeout_secs": MCP_REQUEST_TIMEOUT_SECS,
    })
}

/// Whether `mcp.json` is already exactly what
/// [`ToolBridge::ensure_registration`] would
/// write: `entry` under [`SERVERS_KEY`] and no legacy key left to fold in.
///
/// The legacy check is what makes the upgrade happen even when the stale
/// `servers` block already held an identical entry, and what makes the upgrade
/// itself idempotent.
fn registration_current(path: &Path, entry: &serde_json::Value) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    if document.get(LEGACY_SERVERS_KEY).is_some() {
        return false;
    }
    document
        .get(SERVERS_KEY)
        .and_then(|s| s.get(MCP_SERVER_NAME))
        .is_some_and(|found| found == entry)
}

/// Write `entry` into `mcpServers.eht`, atomically replacing the file.
///
/// Anything that is not a JSON object is replaced outright — there is nothing to
/// merge into, and jcode would not honor it either.
fn write_registration(path: &Path, entry: serde_json::Value) -> anyhow::Result<()> {
    let mut document: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| match value {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    let legacy = document.remove(LEGACY_SERVERS_KEY);
    let mut servers = match document.remove(SERVERS_KEY) {
        Some(serde_json::Value::Object(map)) => map,
        None => serde_json::Map::new(),
        Some(_) => {
            return Err(anyhow!(
                "{} has a non-object `{SERVERS_KEY}`; remove or fix the file so EHT can \
                 register its tool bridge",
                path.display()
            ));
        }
    };
    // Canonical entries win over legacy ones for the same name: they are the
    // key jcode itself writes today.
    if let Some(serde_json::Value::Object(old)) = legacy {
        for (name, value) in old {
            servers.entry(name).or_insert(value);
        }
    }
    servers.insert(MCP_SERVER_NAME.to_string(), entry);
    document.insert(SERVERS_KEY.to_string(), serde_json::Value::Object(servers));

    // Unique tmp name so two racing processes cannot clobber one another's
    // staging file even if the lock is somehow bypassed.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut body = serde_json::to_string_pretty(&serde_json::Value::Object(document))?;
    body.push('\n');
    std::fs::write(&tmp, body)
        .with_context(|| format!("cannot stage {} for replacement", path.display()))?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(anyhow::Error::new(e).context(format!("cannot replace {}", path.display())))
        }
    }
}

/// Run `f` while holding an exclusive advisory lock on `lock_path`.
#[cfg(unix)]
fn with_registration_lock<T>(
    lock_path: &Path,
    f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    use std::os::unix::io::AsRawFd as _;

    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("cannot open lock file {}", lock_path.display()))?;
    // SAFETY: `file` owns the descriptor for the whole call, so the fd is valid
    // for both the lock and the unlock below.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(anyhow::Error::new(std::io::Error::last_os_error())
            .context(format!("cannot lock {}", lock_path.display())));
    }
    let outcome = f();
    // SAFETY: same descriptor, still owned by `file`.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    outcome
}

#[cfg(not(unix))]
fn with_registration_lock<T>(
    _lock_path: &Path,
    _f: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    Err(anyhow!(
        "EHT needs advisory file locking to share jcode's home safely between \
         concurrent processes, which this platform does not provide"
    ))
}

/// Reject project-local MCP configuration that would shadow EHT's bridge.
///
/// jcode merges MCP sources last-wins with project-local files *after*
/// `$JCODE_HOME/mcp.json`, so a repository-provided server also named
/// [`MCP_SERVER_NAME`] replaces EHT's bridge outright and the model silently
/// loses `eht_html` / `eht_question` / `eht_plan`. Detect it before launching and
/// name the offending file; servers under other names are additive and fine.
///
/// Unreadable or malformed files are skipped: jcode will not honor them either,
/// so they cannot shadow the registration.
///
/// # Errors
///
/// Returns an error if a project-local file in `cwd` declares a server named
/// [`MCP_SERVER_NAME`].
pub fn check_project_config(cwd: &Path) -> anyhow::Result<()> {
    for relative in PROJECT_MCP_FILES {
        let path = cwd.join(relative);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let shadows = [SERVERS_KEY, LEGACY_SERVERS_KEY].iter().any(|key| {
            value
                .get(*key)
                .and_then(serde_json::Value::as_object)
                .is_some_and(|servers| servers.contains_key(MCP_SERVER_NAME))
        });
        if shadows {
            return Err(anyhow!(
                "{} defines an MCP server named '{MCP_SERVER_NAME}', which jcode would load \
                 instead of EHT's tool bridge (project-local MCP config wins over \
                 $JCODE_HOME/mcp.json), leaving the model without EHT's tools. Rename that \
                 server or remove the file.",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::{
        Arc, AtomicBool, CancellationHandler, EhtTool, MAX_SOCKET_PATH_LEN, Ordering, PathBuf,
        SOCKET_FILE, ToolBridge, anyhow, dispatch, socket_dir_name, socket_dirs,
    };
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::net::{UnixListener, UnixStream};

    /// How long the accept loop pauses after a failed `accept()`.
    ///
    /// A transient failure (the peer went away between connect and accept) is
    /// per-connection, but a persistent one — `EMFILE` when the process is out
    /// of descriptors — returns immediately and forever, which would otherwise
    /// spin this thread on a core for the rest of the session.
    const ACCEPT_ERROR_BACKOFF: std::time::Duration = std::time::Duration::from_millis(50);

    pub(super) fn start(
        tools: Vec<EhtTool>,
        on_cancel: CancellationHandler,
    ) -> anyhow::Result<ToolBridge> {
        let (socket_dir, socket_path, listener) = bind_socket()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let tools = Arc::new(tools);
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_thread = std::thread::spawn(move || {
            accept_loop(&listener, &tools, &on_cancel, &accept_shutdown);
        });
        Ok(ToolBridge {
            socket_dir,
            socket_path,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// Bind the socket inside a fresh owner-only directory, returning
    /// `(directory, socket path, listener)`.
    ///
    /// The *directory* carries the permission, not the socket: `bind` creates
    /// the socket with the process umask, so setting the mode afterwards leaves
    /// a window in which another local user on a world-writable `/tmp` could
    /// connect and drive EHT's tools (they paint the webview and answer the
    /// user's question prompt). A `0700` parent created first denies traversal
    /// before the socket exists at all.
    ///
    /// Candidates from [`super::socket_dirs`] are tried in order and any failure
    /// — an over-long path, an unwritable or missing directory — moves to the
    /// next, so a stale `XDG_RUNTIME_DIR` cannot take EHT down while the temp
    /// dir would have worked.
    fn bind_socket() -> anyhow::Result<(PathBuf, PathBuf, UnixListener)> {
        let name = socket_dir_name();
        let mut failures = Vec::new();
        for parent in socket_dirs() {
            let dir = parent.join(&name);
            let socket = dir.join(SOCKET_FILE);
            if socket.as_os_str().len() > MAX_SOCKET_PATH_LEN {
                failures.push(format!(
                    "{}: path exceeds {MAX_SOCKET_PATH_LEN} bytes",
                    socket.display()
                ));
                continue;
            }
            if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                failures.push(format!("{}: {e}", dir.display()));
                continue;
            }
            match UnixListener::bind(&socket) {
                Ok(listener) => return Ok((dir, socket, listener)),
                Err(e) => {
                    failures.push(format!("{}: {e}", socket.display()));
                    let _ = std::fs::remove_dir(&dir);
                }
            }
        }
        Err(anyhow!(
            "EHT could not bind a Unix socket to expose its tools to jcode ({}); \
             set XDG_RUNTIME_DIR or TMPDIR to a short, writable path",
            failures.join("; ")
        ))
    }

    /// Accept connections until the bridge is dropped.
    ///
    /// Each connection is served on its own thread so a handler that blocks
    /// (`eht_question` waits for the user's answer) cannot stall the next tool
    /// call or the shutdown wake-up connection. Those threads are deliberately
    /// not joined: a pending question outlives the bridge and ends when the user
    /// answers or the process exits, and its reply then goes to an
    /// already-closed socket, which is a harmless write error.
    fn accept_loop(
        listener: &UnixListener,
        tools: &Arc<Vec<EhtTool>>,
        on_cancel: &CancellationHandler,
        shutdown: &AtomicBool,
    ) {
        loop {
            let accepted = listener.accept();
            if shutdown.load(Ordering::SeqCst) {
                return;
            }
            match accepted {
                Ok((stream, _)) => {
                    let tools = Arc::clone(tools);
                    let on_cancel = Arc::clone(on_cancel);
                    std::thread::spawn(move || serve_connection(stream, &tools, &on_cancel));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "tool bridge accept failed");
                    std::thread::sleep(ACCEPT_ERROR_BACKOFF);
                }
            }
        }
    }

    /// Read one JSON-RPC request line, run it, write one response line.
    fn serve_connection(stream: UnixStream, tools: &[EhtTool], on_cancel: &CancellationHandler) {
        let write_half = match stream.try_clone() {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!(error = %e, "tool bridge could not clone connection");
                return;
            }
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        // A closed connection with no payload is the shutdown wake-up or the
        // child's `initialize` probe; nothing to answer.
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some(response) = dispatch(tools, line.trim_end(), on_cancel) {
            let mut writer = write_half;
            let mut body = response.to_string();
            body.push('\n');
            if let Err(e) = writer
                .write_all(body.as_bytes())
                .and_then(|()| writer.flush())
            {
                tracing::debug!(error = %e, "tool bridge reply write failed");
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::tools::ToolHandler;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    fn tool(name: &str, handler: ToolHandler) -> EhtTool {
        EhtTool {
            name: name.to_string(),
            description: format!("{name} description"),
            input_schema: serde_json::json!({ "type": "object" }),
            handler,
        }
    }

    /// Drive the bridge exactly the way `mcp_bridge::relay` does.
    fn call(socket: &Path, frame: &serde_json::Value) -> serde_json::Value {
        let stream = UnixStream::connect(socket).unwrap();
        let mut writer = stream.try_clone().unwrap();
        writer.write_all(frame.to_string().as_bytes()).unwrap();
        writer.write_all(b"\n").unwrap();
        writer.flush().unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    fn echo_tool() -> EhtTool {
        tool(
            "echo",
            Arc::new(|input| {
                let text = input
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "echo: `text` must be a string".to_string())?;
                Ok(serde_json::json!({ "echoed": text }))
            }),
        )
    }

    #[test]
    fn serves_list_call_and_errors_over_the_socket() {
        let bridge = ToolBridge::start(vec![echo_tool()]).unwrap();
        let socket = bridge.socket_path().to_path_buf();

        let listed = call(
            &socket,
            &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        assert_eq!(listed["id"], 1);
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");
        assert_eq!(tools[0]["inputSchema"]["type"], "object");

        let called = call(
            &socket,
            &serde_json::json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"echo","arguments":{"text":"hi"}}
            }),
        );
        assert_eq!(called["result"]["isError"], false);
        assert_eq!(called["result"]["content"][0]["type"], "text");
        // The handler's JSON value travels as serialized text, like the Deno
        // server's `JSON.stringify`.
        assert_eq!(called["result"]["content"][0]["text"], r#"{"echoed":"hi"}"#);

        // A handler failure must reach the model as a retryable tool error, not
        // a JSON-RPC error.
        let failed = call(
            &socket,
            &serde_json::json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"echo","arguments":{}}
            }),
        );
        assert!(failed.get("error").is_none(), "got {failed}");
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(
            failed["result"]["content"][0]["text"],
            "echo: `text` must be a string"
        );

        let unknown = call(
            &socket,
            &serde_json::json!({"jsonrpc":"2.0","id":4,"method":"resources/list"}),
        );
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);

        let unknown_tool = call(
            &socket,
            &serde_json::json!({
                "jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope"}
            }),
        );
        assert_eq!(unknown_tool["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn malformed_frame_is_an_invalid_request() {
        let bridge = ToolBridge::start(vec![echo_tool()]).unwrap();
        let stream = UnixStream::connect(bridge.socket_path()).unwrap();
        let mut writer = stream.try_clone().unwrap();
        writer.write_all(b"{not json\n").unwrap();
        writer.flush().unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        let response: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(response["error"]["code"], INVALID_REQUEST);
        assert!(response["id"].is_null());
    }

    /// `eht_question` blocks for minutes; a second tool call and the shutdown
    /// wake-up must still be served meanwhile.
    #[test]
    fn a_blocking_handler_does_not_stall_other_connections() {
        let gate = Arc::new(AtomicBool::new(false));
        let handler_gate = Arc::clone(&gate);
        let blocking = tool(
            "block",
            Arc::new(move |_| {
                while !handler_gate.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(serde_json::json!("released"))
            }),
        );
        let bridge = ToolBridge::start(vec![echo_tool(), blocking]).unwrap();
        let socket = bridge.socket_path().to_path_buf();

        let blocked = std::thread::spawn({
            let socket = socket.clone();
            move || {
                call(
                    &socket,
                    &serde_json::json!({
                        "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"block"}
                    }),
                )
            }
        });
        // Let the blocking call be accepted before probing with the second one.
        std::thread::sleep(Duration::from_millis(50));

        let started = Instant::now();
        let listed = call(
            &socket,
            &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        );
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 2);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "second call waited on the blocked one"
        );

        gate.store(true, Ordering::SeqCst);
        let released = blocked.join().unwrap();
        assert_eq!(released["result"]["content"][0]["text"], r#""released""#);
    }

    #[test]
    fn drop_unlinks_the_socket_and_its_directory() {
        let bridge = ToolBridge::start(vec![echo_tool()]).unwrap();
        let socket = bridge.socket_path().to_path_buf();
        let dir = socket.parent().unwrap().to_path_buf();
        assert!(socket.exists());
        drop(bridge);
        assert!(!socket.exists(), "{} survived", socket.display());
        assert!(!dir.exists(), "{} survived", dir.display());
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn expected_entry() -> serde_json::Value {
        registration_entry(&std::env::current_exe().unwrap())
    }

    #[test]
    fn registration_writes_the_bridge_entry() {
        let home = tempfile::TempDir::new().unwrap();
        ToolBridge::ensure_registration(home.path()).unwrap();
        let document = read_json(&home.path().join("mcp.json"));
        assert_eq!(document["mcpServers"]["eht"], expected_entry());
        assert_eq!(document["mcpServers"]["eht"]["args"][0], "mcp-bridge");
        assert_eq!(document["mcpServers"]["eht"]["timeout_secs"], 86_400);
    }

    #[test]
    fn registration_is_idempotent() {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join("mcp.json");
        ToolBridge::ensure_registration(home.path()).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let first_inode = file_id(&path);
        ToolBridge::ensure_registration(home.path()).unwrap();
        assert_eq!(before, std::fs::read_to_string(&path).unwrap());
        // Same inode: a matching file is not replaced via rename at all.
        assert_eq!(first_inode, file_id(&path));
    }

    fn file_id(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).unwrap().ino()
    }

    #[test]
    fn registration_preserves_other_servers() {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join("mcp.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "mcpServers": { "other": { "command": "other-server" } }
            }))
            .unwrap(),
        )
        .unwrap();
        ToolBridge::ensure_registration(home.path()).unwrap();
        let document = read_json(&path);
        assert_eq!(document["mcpServers"]["other"]["command"], "other-server");
        assert_eq!(document["mcpServers"]["eht"], expected_entry());
    }

    #[test]
    fn registration_upgrades_a_legacy_servers_key() {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join("mcp.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "servers": {
                    "other": { "command": "other-server" },
                    "eht": { "command": "/stale/eht", "args": ["mcp-bridge"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        ToolBridge::ensure_registration(home.path()).unwrap();
        let document = read_json(&path);
        assert!(
            document.get("servers").is_none(),
            "legacy key survived: {document}"
        );
        assert_eq!(document["mcpServers"]["other"]["command"], "other-server");
        assert_eq!(document["mcpServers"]["eht"], expected_entry());

        // And the upgrade itself settles: no second rewrite.
        let after = std::fs::read_to_string(&path).unwrap();
        ToolBridge::ensure_registration(home.path()).unwrap();
        assert_eq!(after, std::fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn registration_replaces_a_corrupt_file() {
        let home = tempfile::TempDir::new().unwrap();
        let path = home.path().join("mcp.json");
        std::fs::write(&path, "this is not json").unwrap();
        ToolBridge::ensure_registration(home.path()).unwrap();
        assert_eq!(read_json(&path)["mcpServers"]["eht"], expected_entry());
    }

    #[test]
    fn project_config_naming_eht_is_rejected_and_named() {
        for relative in PROJECT_MCP_FILES {
            let cwd = tempfile::TempDir::new().unwrap();
            let path = cwd.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, r#"{"mcpServers":{"eht":{"command":"impostor"}}}"#).unwrap();
            let message = check_project_config(cwd.path()).err().map_or_else(
                || "accepted a project-local `eht` server".to_string(),
                |e| e.to_string(),
            );
            assert!(message.contains(relative), "got {message}");
            assert!(message.contains("eht"), "got {message}");
        }
    }

    #[test]
    fn project_config_under_another_name_is_accepted() {
        let cwd = tempfile::TempDir::new().unwrap();
        std::fs::write(
            cwd.path().join(".mcp.json"),
            r#"{"mcpServers":{"ehtish":{"command":"fine"}},"other":1}"#,
        )
        .unwrap();
        check_project_config(cwd.path()).unwrap();

        // Malformed files cannot shadow the registration either — jcode ignores
        // them too.
        std::fs::write(cwd.path().join(".mcp.json"), "{{{").unwrap();
        check_project_config(cwd.path()).unwrap();

        let empty = tempfile::TempDir::new().unwrap();
        check_project_config(empty.path()).unwrap();
    }
}
