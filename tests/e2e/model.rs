//! The only part of the stack that is faked: the model. An OpenAI-compatible
//! chat server on loopback that answers each request with the next scripted
//! reply whose words the request's last message holds.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use crate::term::DEADLINE;

/// One scripted reply.
pub enum Reply {
    /// Streamed text, one event per piece.
    Text(&'static [&'static str]),
    /// `head` is streamed, then nothing until the gate opens.
    Held {
        head: &'static [&'static str],
        tail: &'static [&'static str],
        gate: Gate,
    },
    /// A tool call.
    Tool(&'static str, Value),
    /// Several tool calls in one reply.
    Tools(Vec<(&'static str, Value)>),
    /// An HTTP error.
    Error(u16, Value),
}

/// Holds a reply back until the test releases it.
#[derive(Clone, Default)]
pub struct Gate(Arc<(Mutex<GateState>, Condvar)>);

#[derive(Default)]
struct GateState {
    open: bool,
    /// The client closed the connection while the reply was held.
    dropped: bool,
}

impl Gate {
    fn state(&self) -> MutexGuard<'_, GateState> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn release(&self) {
        self.state().open = true;
        self.0.1.notify_all();
    }

    fn wait_for(&self, what: &str, done: impl Fn(&GateState) -> bool) {
        let (state, timeout) = self
            .0
            .1
            .wait_timeout_while(self.state(), DEADLINE, |state| !done(state))
            .unwrap_or_else(PoisonError::into_inner);
        drop(state);
        assert!(!timeout.timed_out(), "the model never {what}");
    }

    /// Until jcode gave up the held request.
    pub fn wait_dropped(&self) {
        self.wait_for("saw the held request cancelled", |state| state.dropped);
    }

    /// Stream nothing until released, or until the client goes away.
    fn hold(&self, stream: &TcpStream) -> bool {
        stream.set_nonblocking(true).ok();
        let dropped = loop {
            let state = self.state();
            if state.open {
                break false;
            }
            drop(
                self.0
                    .1
                    .wait_timeout(state, Duration::from_millis(20))
                    .unwrap_or_else(PoisonError::into_inner),
            );
            // The request was read whole, so a read of 0 bytes is a closed peer.
            if matches!(stream.peek(&mut [0]), Ok(0)) {
                break true;
            }
        };
        stream.set_nonblocking(false).ok();
        if dropped {
            self.state().dropped = true;
            self.0.1.notify_all();
        }
        !dropped
    }
}

/// What the model was asked.
#[derive(Clone, Debug)]
pub struct Request {
    pub model: String,
    /// Every message, as JSON text.
    pub messages: Vec<String>,
}

impl Request {
    pub fn last(&self) -> &str {
        self.messages.last().map_or("", String::as_str)
    }
}

#[derive(Default)]
struct State {
    script: Vec<(&'static str, Reply)>,
    requests: Vec<Request>,
    unscripted: Vec<String>,
}

#[derive(Clone)]
pub struct FakeModel {
    state: Arc<Mutex<State>>,
    pub port: u16,
}

/// The models of the `fake` profile in jcode's config.
pub const MODELS: [&str; 2] = ["fake-alpha", "fake-beta"];

impl FakeModel {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake model");
        let port = listener.local_addr().expect("address").port();
        let state = Arc::new(Mutex::new(State::default()));
        let server = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&server);
                std::thread::spawn(move || {
                    // jcode closes connections as it likes.
                    let _ = serve(stream, &state);
                });
            }
        });
        Self { state, port }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answer the next request whose last message holds `words` with `reply`.
    pub fn on(&self, words: &'static str, reply: Reply) {
        self.state().script.push((words, reply));
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state().requests.clone()
    }

    /// Every scripted reply was asked for, and nothing else was.
    pub fn assert_done(&self) {
        let state = self.state();
        let left: Vec<&str> = state.script.iter().map(|(words, _)| *words).collect();
        assert!(
            left.is_empty() && state.unscripted.is_empty(),
            "replies never asked for: {left:?}\nrequests without a reply: {:#?}",
            state.unscripted
        );
    }

    pub fn describe(&self) -> String {
        let state = self.state();
        let asked: Vec<String> = state
            .requests
            .iter()
            .map(|r| {
                format!(
                    "{}: {}",
                    r.model,
                    r.last().chars().take(200).collect::<String>()
                )
            })
            .collect();
        format!(
            "model requests: {asked:#?}\nunscripted: {:#?}",
            state.unscripted
        )
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(DEADLINE))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut start = String::new();
    reader.read_line(&mut start)?;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut out = stream;
    if start.starts_with("GET ") {
        // The `fake` profile lists its models in the config, and the login
        // endpoint that only satisfies `jcode auth status` offers none.
        return respond(&mut out, 200, &json!({"object": "list", "data": []}));
    }

    let body: Value = serde_json::from_slice(&body)?;
    let request = Request {
        model: body["model"].as_str().unwrap_or_default().to_string(),
        messages: body["messages"]
            .as_array()
            .map(|list| list.iter().map(Value::to_string).collect())
            .unwrap_or_default(),
    };
    let reply = {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        state.requests.push(request.clone());
        let found = state
            .script
            .iter()
            .position(|(words, _)| request.last().contains(words));
        if let Some(at) = found {
            Some(state.script.remove(at).1)
        } else {
            state.unscripted.push(request.last().to_string());
            None
        }
    };
    let model = request.model.clone();
    match reply {
        None => respond(
            &mut out,
            400,
            &json!({"error": {"message": "the test scripted no reply for this"}}),
        ),
        Some(Reply::Error(status, body)) => respond(&mut out, status, &body),
        Some(Reply::Text(pieces)) => {
            open_stream(&mut out)?;
            text(&mut out, &model, pieces)?;
            finish(&mut out, &model, "stop")
        }
        Some(Reply::Held { head, tail, gate }) => {
            open_stream(&mut out)?;
            text(&mut out, &model, head)?;
            if !gate.hold(&out) {
                return Ok(());
            }
            text(&mut out, &model, tail)?;
            finish(&mut out, &model, "stop")
        }
        Some(Reply::Tool(name, arguments)) => {
            call_tools(&mut out, &request, &model, &[(name, arguments)])
        }
        Some(Reply::Tools(calls)) => call_tools(&mut out, &request, &model, &calls),
    }
}

fn call_tools(
    out: &mut TcpStream,
    request: &Request,
    model: &str,
    calls: &[(&str, Value)],
) -> std::io::Result<()> {
    open_stream(out)?;
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            // Unique within a conversation: it grows with every turn.
            let id = format!("call_{}_{index}", request.messages.len());
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            })
        })
        .collect();
    event(out, model, &json!({"tool_calls": calls}), None)?;
    finish(out, model, "tool_calls")
}

fn respond(out: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let body = body.to_string();
    write!(
        out,
        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn open_stream(out: &mut TcpStream) -> std::io::Result<()> {
    out.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    )
}

fn event(
    out: &mut TcpStream,
    model: &str,
    delta: &Value,
    finish_reason: Option<&str>,
) -> std::io::Result<()> {
    let chunk = json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
    });
    write!(out, "data: {chunk}\n\n")?;
    out.flush()
}

fn text(out: &mut TcpStream, model: &str, pieces: &[&str]) -> std::io::Result<()> {
    pieces
        .iter()
        .try_for_each(|piece| event(out, model, &json!({"content": piece}), None))
}

fn finish(out: &mut TcpStream, model: &str, reason: &str) -> std::io::Result<()> {
    event(out, model, &json!({}), Some(reason))?;
    out.write_all(b"data: [DONE]\n\n")
}
