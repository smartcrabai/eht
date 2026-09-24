//! `<exe> mcp-bridge`: the stdio MCP server jcode spawns for EHT's tools.
//!
//! ADR-0012: jcode has no in-process tool registration, so EHT registers itself
//! in `$JCODE_HOME/mcp.json` as an MCP server whose command is this very binary
//! (see [`crate::tool_bridge::ToolBridge::ensure_registration`]). jcode launches
//! it per session, speaks MCP JSON-RPC 2.0 over its stdin/stdout, and exposes
//! whatever it lists as `mcp__eht__<tool>`.
//!
//! The tools themselves cannot run here: their handlers live in the EHT process
//! that owns the webview (the grid renderer, the question prompt, the plan
//! decision). So `initialize` and `ping` are answered locally and every other
//! frame is relayed verbatim to the parent's [`crate::tool_bridge::ToolBridge`]
//! over the Unix socket named by [`TOOL_SOCKET_ENV`], whose reply is written back
//! verbatim. The socket path arrives through the environment: jcode passes its
//! own environment on to the MCP servers it spawns, and EHT sets the variable on
//! the `jcode` child.
//!
//! This is a hidden subcommand: an implementation detail of the jcode Provider,
//! not something a user invokes. stdout is the protocol — every diagnostic goes
//! to stderr.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::anyhow;

use crate::tool_bridge::{
    MCP_BRIDGE_SUBCOMMAND, MCP_PROTOCOL_VERSION, MCP_SERVER_NAME, TOOL_SOCKET_ENV,
};

/// JSON-RPC "internal error" — used when the parent socket cannot be reached.
const INTERNAL_ERROR: i64 = -32603;

/// Serve MCP on stdin/stdout until stdin reaches EOF (jcode closing the server).
///
/// `socket_override` is an internal caller/test override. The production
/// subcommand reads [`TOOL_SOCKET_ENV`].
///
/// # Errors
///
/// Returns an error if neither the override nor [`TOOL_SOCKET_ENV`] names a
/// socket, or if stdin cannot be read / stdout cannot be written.
pub fn run(socket_override: Option<PathBuf>) -> anyhow::Result<()> {
    let socket = socket_override
        .or_else(|| std::env::var_os(TOOL_SOCKET_ENV).map(PathBuf::from))
        .ok_or_else(|| {
            anyhow!(
                "no tool socket to bridge to: set {TOOL_SOCKET_ENV}. \
                 the EHT executable's `{MCP_BRIDGE_SUBCOMMAND}` subcommand is spawned by jcode \
                 during an EHT session and is not meant to be invoked directly"
            )
        })?;
    let stdin = std::io::stdin();
    // `Stdout` rather than `StdoutLock`: the lock guard is not `Send`, and
    // [`serve`] hands the writer to relay threads. `Stdout` has its own internal
    // lock, and [`serve`] serializes writes anyway.
    let mut stdout = std::io::stdout();
    serve(&mut stdin.lock(), &mut stdout, &socket)
}

/// Read JSON-RPC frames from `input`, write responses to `output`.
///
/// Relayed frames get a thread each: `eht_question` blocks until the user
/// answers, and the read loop must stay free to take the
/// `notifications/cancelled` or second `tools/call` that arrives meanwhile.
/// Responses carry their request id, so JSON-RPC allows them in any order, and
/// `output` is serialized so two of them cannot interleave on a line.
///
/// No client-side deadline is imposed on a relay: a question is allowed to take
/// minutes, and the only timeout that may fire is the 24-hour one EHT registered
/// with jcode.
///
/// Split out from [`run`] so frame handling is testable without touching the
/// process's real stdio.
fn serve<R: BufRead, W: Write + Send>(
    input: &mut R,
    output: &mut W,
    socket: &Path,
) -> anyhow::Result<()> {
    let output = std::sync::Mutex::new(output);
    std::thread::scope(|scope| {
        let mut line = String::new();
        loop {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let frame = line.trim_end();
            if frame.is_empty() {
                continue;
            }
            let (method, id) = frame_meta(frame);
            let span = tracing::info_span!("mcp.request", method, id = %id);
            let _enter = span.enter();
            match route(frame, socket) {
                Route::Answer(response) => {
                    record_request(method, &response);
                    write_frame(&output, &response)?;
                }
                Route::Silent => {}
                Route::Relay => {
                    let frame = frame.to_string();
                    let output = &output;
                    let span = span.clone();
                    scope.spawn(move || {
                        let _enter = span.enter();
                        let response = relay(&frame, socket);
                        record_request(method, &response);
                        if let Err(e) = write_frame(output, &response) {
                            tracing::error!(error = %e, "mcp-bridge stdout write failed");
                        }
                    });
                }
                Route::RelayNotification => {
                    let frame = frame.to_string();
                    let span = span.clone();
                    scope.spawn(move || {
                        let _enter = span.enter();
                        if let Err(e) = relay_notification(&frame, socket) {
                            tracing::warn!(error = %e, "mcp-bridge cancellation relay failed");
                        }
                    });
                }
            }
        }
    })
}

/// Low-cardinality method label and the request id (for span fields only).
fn frame_meta(frame: &str) -> (&'static str, serde_json::Value) {
    const KNOWN: [&str; 5] = [
        "initialize",
        "ping",
        "tools/list",
        "tools/call",
        "notifications/cancelled",
    ];
    let Ok(value) = serde_json::from_str::<serde_json::Value>(frame) else {
        return ("invalid", serde_json::Value::Null);
    };
    let method =
        match value.get("method").and_then(serde_json::Value::as_str) {
            Some(m) => KNOWN.iter().copied().find(|k| *k == m).unwrap_or(
                if m.starts_with("notifications/") {
                    "notifications/other"
                } else {
                    "other"
                },
            ),
            None => "none",
        };
    (
        method,
        value.get("id").cloned().unwrap_or(serde_json::Value::Null),
    )
}

/// Count one answered request; outcome is `error` when the reply is a JSON-RPC error.
fn record_request(method: &'static str, response: &str) {
    static COUNTER: std::sync::LazyLock<opentelemetry::metrics::Counter<u64>> =
        std::sync::LazyLock::new(|| {
            opentelemetry::global::meter("eht")
                .u64_counter("eht.mcp.requests")
                .build()
        });
    let is_error = serde_json::from_str::<serde_json::Value>(response)
        .ok()
        .is_none_or(|v| v.get("error").is_some());
    let outcome = if is_error { "error" } else { "ok" };
    COUNTER.add(
        1,
        &[
            opentelemetry::KeyValue::new("method", method),
            opentelemetry::KeyValue::new("outcome", outcome),
        ],
    );
}

/// Write one response line under the stdout lock.
fn write_frame<W: Write>(output: &std::sync::Mutex<&mut W>, response: &str) -> anyhow::Result<()> {
    let mut guard = output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.write_all(response.as_bytes())?;
    guard.write_all(b"\n")?;
    guard.flush()?;
    Ok(())
}

/// What the bridge does with one frame.
enum Route {
    /// Answered here, without the parent.
    Answer(String),
    /// A notification: by spec it carries no id and must not be answered.
    Silent,
    /// A cancellation notification is relayed to the parent but has no reply.
    RelayNotification,
    /// The parent's business, over the socket.
    Relay,
}

/// Decide how to handle one request frame.
fn route(frame: &str, socket: &Path) -> Route {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(frame) else {
        return Route::Relay;
    };
    let method = value.get("method").and_then(serde_json::Value::as_str);
    match method {
        Some("initialize") => Route::Answer(initialize_response(frame, socket)),
        // Liveness. The spec requires a prompt empty result, and the parent
        // routes only the tool methods, so this has to be answered here.
        Some("ping") => Route::Answer(success_frame(frame, &serde_json::json!({}))),
        Some("notifications/cancelled") => Route::RelayNotification,
        Some(m) if m.starts_with("notifications/") => Route::Silent,
        // `tools/list`, `tools/call`, and any method the parent may learn to
        // serve.
        _ => Route::Relay,
    }
}

/// Answer `initialize` with this server's identity and tool capability — but
/// only once the parent bridge answers a connection.
///
/// The identity is local knowledge, so the handshake could always succeed. It
/// must not: a bridge that cannot reach the parent exposes no tools at all, and
/// a successful handshake would present that to jcode as a working server with
/// an empty tool set, so the turn would run on without `eht_html` /
/// `eht_question` and "succeed" having shown the user nothing. Failing the
/// handshake makes jcode report a broken MCP server instead.
fn initialize_response(frame: &str, socket: &Path) -> String {
    if let Err(e) = probe_parent(socket) {
        return unreachable_frame(frame, socket, &e);
    }
    success_frame(
        frame,
        &serde_json::json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": MCP_SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        }),
    )
}

/// Connect to the parent and hang up. The parent treats a payload-free
/// connection as a probe and closes it, so this costs one local round trip.
#[cfg(unix)]
fn probe_parent(socket: &Path) -> std::io::Result<()> {
    std::os::unix::net::UnixStream::connect(socket).map(|_| ())
}

#[cfg(not(unix))]
fn probe_parent(_socket: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Unix domain sockets are not available on this platform",
    ))
}

fn success_frame(frame: &str, result: &serde_json::Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id(frame),
        "result": result,
    })
    .to_string()
}

/// A JSON-RPC `-32603` response for `frame`, naming why the parent is unusable.
fn unreachable_frame(frame: &str, socket: &Path, e: &std::io::Error) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id(frame),
        "error": {
            "code": INTERNAL_ERROR,
            "message": format!("EHT tool bridge unreachable at {}: {e}", socket.display()),
        },
    })
    .to_string()
}

/// Forward `frame` to the parent over `socket` and return its reply line.
///
/// One connection per frame: the parent runs each call on its own thread, so a
/// blocking tool needs no request multiplexing here. A transport failure becomes
/// a JSON-RPC error rather than a dropped frame, so the model is told the tool is
/// unreachable instead of the client waiting forever.
fn relay(frame: &str, socket: &Path) -> String {
    match relay_over_socket(frame, socket) {
        Ok(reply) => reply,
        Err(e) => unreachable_frame(frame, socket, &e),
    }
}

/// Forward an MCP cancellation notification without manufacturing a response.
fn relay_notification(frame: &str, socket: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        connect_and_write(frame, socket).map(|_| ())
    }
    #[cfg(not(unix))]
    {
        let _ = (frame, socket);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix domain sockets are not available on this platform",
        ))
    }
}

#[cfg(unix)]
fn connect_and_write(
    frame: &str,
    socket: &Path,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(frame.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(stream)
}

#[cfg(unix)]
fn relay_over_socket(frame: &str, socket: &Path) -> std::io::Result<String> {
    let stream = connect_and_write(frame, socket)?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    if reader.read_line(&mut reply)? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the EHT tool bridge closed the connection without replying",
        ));
    }
    Ok(reply.trim_end().to_string())
}

#[cfg(not(unix))]
fn relay_over_socket(_frame: &str, _socket: &Path) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Unix domain sockets are not available on this platform",
    ))
}

/// The request's `id`, defaulting to JSON-RPC `null` when the frame is
/// unparseable or carries none — the only id a response can honestly claim.
fn request_id(frame: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(frame)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::tool_bridge::ToolBridge;
    use crate::tools::EhtTool;

    fn echo_bridge() -> ToolBridge {
        ToolBridge::start(vec![EhtTool {
            name: "echo".to_string(),
            description: "echo".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
            handler: Arc::new(Ok),
        }])
        .unwrap()
    }

    fn drive(frames: &str, socket: &Path) -> Vec<serde_json::Value> {
        let mut input = frames.as_bytes();
        let mut output: Vec<u8> = Vec::new();
        serve(&mut input, &mut output, socket).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn initialize_and_ping_are_answered_locally() {
        let bridge = echo_bridge();
        let replies = drive(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n\
             {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            bridge.socket_path(),
        );
        // The notification must not be answered: two frames in, two replies out.
        assert_eq!(replies.len(), 2, "got {replies:?}");
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "eht");
        assert!(replies[0]["result"]["capabilities"]["tools"].is_object());
        assert_eq!(replies[1]["id"], 2);
        assert_eq!(replies[1]["result"], serde_json::json!({}));
    }

    /// A handshake that succeeds without a reachable parent would hand jcode a
    /// working server with no tools, and the turn would silently run toolless.
    #[test]
    fn initialize_fails_when_the_parent_is_unreachable() {
        let dir = tempfile::TempDir::new().unwrap();
        let replies = drive(
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\"}\n",
            &dir.path().join("absent.sock"),
        );
        assert_eq!(replies[0]["id"], 7);
        assert_eq!(replies[0]["error"]["code"], INTERNAL_ERROR);
        assert!(
            replies[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("absent.sock"),
            "got {}",
            replies[0]
        );
    }

    #[test]
    fn tool_frames_are_relayed_to_the_parent() {
        let bridge = echo_bridge();
        let replies = drive(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\
             \"params\":{\"name\":\"echo\",\"arguments\":{\"a\":1}}}\n",
            bridge.socket_path(),
        );
        assert_eq!(replies.len(), 2, "got {replies:?}");
        // Relays run on their own threads, so order is not guaranteed.
        let by_id = |id: i64| {
            replies
                .iter()
                .find(|r| r["id"] == id)
                .unwrap_or_else(|| panic!("no reply for {id} in {replies:?}"))
                .clone()
        };
        assert_eq!(by_id(1)["result"]["tools"][0]["name"], "echo");
        assert_eq!(by_id(2)["result"]["content"][0]["text"], r#"{"a":1}"#);
    }

    #[test]
    fn cancellation_notifications_are_relayed_without_a_reply() {
        let cancelled = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&cancelled);
        let bridge = ToolBridge::start_with_cancel(
            vec![],
            Arc::new(move |request_id| seen.lock().unwrap().push(request_id)),
        )
        .unwrap();
        let replies = drive(
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\
             \"params\":{\"requestId\":\"question-1\"}}\n",
            bridge.socket_path(),
        );
        assert!(replies.is_empty(), "notifications must not receive replies");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cancelled.lock().unwrap().as_slice() == ["question-1"] {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "cancellation was not relayed: {:?}",
            cancelled.lock().unwrap()
        );
    }

    #[test]
    fn a_relay_to_a_dead_parent_answers_instead_of_hanging() {
        let dir = tempfile::TempDir::new().unwrap();
        let replies = drive(
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
            &dir.path().join("absent.sock"),
        );
        assert_eq!(replies[0]["id"], 3);
        assert_eq!(replies[0]["error"]["code"], INTERNAL_ERROR);
    }
}
