//! Localhost page server for terminal-browser (ADR-0016, owner answer 4), and
//! opening a URL in the desktop's browser (ADR-0026).
//!
//! # Page server
//!
//! Questions, HTML blocks, and plan cards are served on an ephemeral
//! loopback-only port behind a per-process token in the path; the TUI opens
//! them with `terminal-browser open --split right`. Answers to `eht_question`
//! POST back here and complete the pending question, so the existing question
//! flow works inside the terminal. Every other request is rejected.
//!
//! The server is one accept loop on a thread; connections are short and
//! handled inline. Pages live in memory only and are never written to disk.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

/// Open `url` in the desktop's browser, if there is one to open. Failures are
/// silent: the caller has printed the URL.
pub fn open(url: &str) {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // Without a display, `xdg-open` can start a text browser in this terminal.
    let program = if cfg!(target_os = "macos") && !set("SSH_CONNECTION") {
        "open"
    } else if cfg!(target_os = "linux") && (set("DISPLAY") || set("WAYLAND_DISPLAY")) {
        "xdg-open"
    } else {
        return;
    };
    let child = std::process::Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

/// Largest accepted request (line + headers + form body).
const MAX_REQUEST: usize = 64 * 1024;

/// A page the server can render.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    /// An open `eht_question`; the form posts its answer back. `image_png`
    /// is a base64 PNG rendered above the question (spec review, PR6).
    Question {
        question: String,
        options: Option<Vec<String>>,
        image_png: Option<String>,
    },
    /// A self-contained HTML document (card content from `eht_html`/`eht_plan`).
    Html(String),
}

/// Shared page table: question pages keyed by request id, card pages keyed by
/// Session native ref.
type Pages = Arc<Mutex<HashMap<String, Page>>>;
/// Answer completion callback `(request_id, text)` shared with the server thread.
pub type AnswerSink = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// Runs the loopback server. Drop the `Arc` only at process exit; the thread
/// ends when the listener table is gone and connections stop arriving.
pub struct BrowserServer {
    port: u16,
    token: String,
    pages: Pages,
}

impl BrowserServer {
    /// Binds `127.0.0.1:0` and spawns the accept thread. `answer` completes a
    /// pending question as `(request_id, answer)`; the closure owns only weak
    /// references so the server never keeps the app alive.
    pub fn start(answer: AnswerSink) -> Option<Arc<Self>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        let token = format!("{:032x}", uuid::Uuid::new_v4().as_u128());
        let server = Arc::new(Self {
            port,
            token,
            pages: Arc::default(),
        });
        let pages = Arc::clone(&server.pages);
        let token = server.token.clone();
        std::thread::Builder::new()
            .name("eht-browser".to_string())
            .spawn(move || accept_loop(&listener, &token, &pages, &answer))
            .ok()?;
        Some(server)
    }

    /// Registers or replaces a page under `key` (a request or Session id).
    pub fn publish(&self, key: &str, page: Page) {
        lock(&self.pages).insert(key.to_string(), page);
    }

    /// Drops a page, e.g. once its question is resolved.
    pub fn retract(&self, key: &str) {
        lock(&self.pages).remove(key);
    }

    /// Loopback URL of the question page for `request_id`.
    #[must_use]
    pub fn question_url(&self, request_id: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}/q/{request_id}",
            self.port, self.token
        )
    }

    /// Loopback URL of the latest card page for a Session native ref.
    #[must_use]
    pub fn card_url(&self, session_ref: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}/card/{session_ref}",
            self.port, self.token
        )
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn accept_loop(listener: &TcpListener, token: &str, pages: &Pages, answer: &AnswerSink) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let pages = Arc::clone(pages);
        let token = token.to_string();
        let answer = Arc::clone(answer);
        // Browsers open several parallel connections; each is tiny and short.
        let _ = std::thread::Builder::new()
            .name("eht-browser-conn".to_string())
            .spawn(move || handle(stream, &token, &pages, &answer));
    }
}

fn handle(mut stream: TcpStream, token: &str, pages: &Pages, answer: &AnswerSink) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let mut head_end = None;
    while buf.len() < MAX_REQUEST {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if head_end.is_none() {
                    head_end = find(&buf, b"\r\n\r\n");
                }
                if let Some(end) = head_end {
                    let headers = &buf[..end];
                    let len = content_length(headers).unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        break;
                    }
                } else if buf.len() > 16 * 1024 {
                    break;
                }
            }
        }
    }
    let Some(end) = head_end else {
        return;
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let body = buf[end + 4..].to_vec();
    let mut lines = head.lines();
    let Some(request) = lines.next() else { return };
    let mut parts = request.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    let target = target.split('?').next().unwrap_or(target);
    let response = route(method, target, &body, token, pages, answer);
    let _ = stream.write_all(&response);
    let _ = stream.flush();
}

fn route(
    method: &str,
    target: &str,
    body: &[u8],
    token: &str,
    pages: &Pages,
    answer: &AnswerSink,
) -> Vec<u8> {
    let segments: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    // The token is the first path segment; without it nothing is served.
    if segments.first() != Some(&token) {
        return respond("403 Forbidden", "text/plain", "forbidden".as_bytes());
    }
    match (method, segments.get(1).copied(), segments.get(2).copied()) {
        ("GET", Some("q"), Some(id)) => match lock(pages).get(id).cloned() {
            Some(Page::Question {
                question,
                options,
                image_png,
            }) => respond_html(&question_page(
                &question,
                options.as_deref(),
                image_png.as_deref(),
            )),
            _ => respond("404 Not Found", "text/plain", "unknown question".as_bytes()),
        },
        ("POST", Some("q"), Some(id)) => {
            let form = String::from_utf8_lossy(body);
            let answer_text = form_decode(&form, "answer").unwrap_or_default();
            let answer_text = answer_text.trim();
            if answer_text.is_empty() {
                return respond("400 Bad Request", "text/plain", "empty answer".as_bytes());
            }
            let done = answer(id, answer_text);
            match done {
                Ok(()) => respond_html(
                    "<!doctype html><meta charset=utf-8><title>answered</title>\
                     <body style='font-family:sans-serif;background:#1a1b26;color:#c0caf5;display:grid;place-items:center;height:100vh'>\
                     <p>Answer sent. You can close this tab.",
                ),
                Err(error) => respond(
                    "409 Conflict",
                    "text/plain",
                    format!("could not deliver the answer: {error}").as_bytes(),
                ),
            }
        }
        ("GET", Some("card"), Some(key)) => match lock(pages).get(key).cloned() {
            Some(Page::Html(html)) => respond_html(&html),
            _ => respond("404 Not Found", "text/plain", "no card yet".as_bytes()),
        },
        _ => respond("404 Not Found", "text/plain", "not found".as_bytes()),
    }
}

fn question_page(question: &str, options: Option<&[String]>, image_png: Option<&str>) -> String {
    let mut html = format!(
        "<!doctype html><meta charset=utf-8><title>question</title>\
         <body style='font-family:sans-serif;background:#1a1b26;color:#c0caf5;max-width:42em;margin:2em auto'>\
         <form method=post>\
         <p style='white-space:pre-wrap;font-size:1.1em'>{}</p>",
        escape(question)
    );
    if let Some(png) = image_png {
        use std::fmt::Write as _;
        let _ = write!(
            html,
            "<img alt='spec diagram' src='data:image/png;base64,{png}' \
             style='max-width:100%;border:1px solid #414868;border-radius:6px'>"
        );
    }
    if let Some(options) = options {
        html.push_str("<p>");
        for option in options {
            let _ = std::fmt::Write::write_fmt(
                &mut html,
                format_args!(
                    "<button type=submit name=answer value='{}' \
                     style='display:block;width:100%;margin:.4em 0;padding:.6em;font-size:1em;text-align:left'>{}</button>",
                    escape(option),
                    escape(option)
                ),
            );
        }
    }
    html.push_str(
        "<p><input name=answer autofocus placeholder='your answer' \
         style='width:100%;padding:.6em;font-size:1em'>\
         <p><button type=submit style='padding:.6em 2em;font-size:1em'>Send</button>\
         </form>",
    );
    html
}

fn respond_html(html: &str) -> Vec<u8> {
    respond("200 OK", "text/html; charset=utf-8", html.as_bytes())
}

fn respond(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn content_length(headers: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(headers);
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse().ok();
        }
    }
    None
}

/// One `application/x-www-form-urlencoded` field.
fn form_decode(form: &str, key: &str) -> Option<String> {
    for pair in form.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if pct_decode(name) == key {
            return Some(pct_decode(value));
        }
    }
    None
}

fn pct_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(h * 16 + l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn get(port_url: &str) -> (String, String) {
        let url = port_url.strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path) = url.split_once('/').unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port.parse().unwrap())).unwrap();
        write!(stream, "GET /{path} HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_string(), body.to_string())
    }

    fn post(port_url: &str, body: &str) -> String {
        let url = port_url.strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path) = url.split_once('/').unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", port.parse().unwrap())).unwrap();
        write!(
            stream,
            "POST /{path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap()
            .to_string()
    }

    type Captured = Arc<Mutex<Vec<(String, String)>>>;
    fn start() -> (Arc<BrowserServer>, AnswerSink, Captured) {
        let answers: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let captured = Arc::clone(&answers);
        let answer: AnswerSink = Arc::new(move |id, text| {
            captured
                .lock()
                .unwrap()
                .push((id.to_string(), text.to_string()));
            Ok(())
        });
        let server = BrowserServer::start(Arc::clone(&answer)).unwrap();
        (server, answer, answers)
    }

    #[test]
    fn question_page_round_trips_an_answer() {
        let (server, _answer, answers) = start();
        server.publish(
            "q1",
            Page::Question {
                question: "Pick <one>".into(),
                options: Some(vec!["a".into(), "b c".into()]),
                image_png: None,
            },
        );
        let url = server.question_url("q1");
        let (status, body) = get(&url);
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(body.contains("Pick &lt;one&gt;"), "{body}");
        assert!(body.contains("b c"), "{body}");

        let status = post(&url, "answer=b+c%21");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(
            answers.lock().unwrap().as_slice(),
            [("q1".to_string(), "b c!".to_string())]
        );
    }

    #[test]
    fn tokenless_and_foreign_paths_are_rejected() {
        let (server, _answer, _) = start();
        server.publish("card-1", Page::Html("<h1>card</h1>".into()));
        let good = server.card_url("card-1");
        let (status, body) = get(&good);
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(body.contains("card"));
        // Strip the token segment: forbidden even though the rest is right.
        let bad = good.replace(&format!("/{}/", good.split('/').nth(3).unwrap()), "/");
        let (status, _) = get(&bad);
        assert_eq!(status, "HTTP/1.1 403 Forbidden");
        let (status, _) = get(&good.replace("/card/", "/q/"));
        assert_eq!(status, "HTTP/1.1 404 Not Found");
    }

    #[test]
    fn form_decoding() {
        assert_eq!(
            form_decode("answer=a+b%26c&x=1", "answer").as_deref(),
            Some("a b&c")
        );
        assert_eq!(form_decode("x=1", "answer"), None);
        assert_eq!(pct_decode("%41%42"), "AB");
    }
}
