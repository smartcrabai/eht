use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::Notice;

const JS: &str = include_str!("page.js");
const CSS: &str = "body{font:16px/1.55 system-ui;margin:1rem;color-scheme:light dark}main{max-width:60rem;margin:auto;overflow-wrap:anywhere}pre{white-space:pre-wrap;background:#8882;padding:.6rem}blockquote{margin-inline:1rem;border-inline-start:3px solid #888;padding-inline-start:.7rem}";
const HEAD_LIMIT: u64 = 8192;
const IO_LIMIT: Duration = Duration::from_secs(2);
const OPEN_LIMIT: Duration = Duration::from_secs(12);
const HEARTBEAT: Duration = Duration::from_secs(1);
const DOCUMENT_LIMIT: usize = 8192;

struct Mailbox {
    body: Mutex<Option<Arc<Update>>>,
    changed: Condvar,
}

impl Mailbox {
    fn close(&self) {
        *lock(&self.body) = None;
        self.changed.notify_all();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Arrival {
    Placed,
    Subscribed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchStatus {
    Waiting(Option<Arrival>),
    Open,
    Expired,
}

pub(super) struct Launch {
    deadline: Instant,
    state: Mutex<LaunchState>,
}

struct LaunchState {
    status: LaunchStatus,
    handoff: Option<tempfile::TempDir>,
}

impl Launch {
    fn new(deadline: Instant, handoff: Option<tempfile::TempDir>) -> Self {
        Self {
            deadline,
            state: Mutex::new(LaunchState {
                status: LaunchStatus::Waiting(None),
                handoff,
            }),
        }
    }

    fn status_at(&self, now: Instant) -> LaunchStatus {
        let mut state = lock(&self.state);
        if matches!(state.status, LaunchStatus::Waiting(_)) && now >= self.deadline {
            state.status = LaunchStatus::Expired;
            let handoff = state.handoff.take();
            drop(state);
            drop(handoff);
            return LaunchStatus::Expired;
        }
        state.status
    }

    pub(super) fn arrive(&self, arrival: Arrival, now: Instant, events: &Sender<Notice>) {
        let mut state = lock(&self.state);
        if now >= self.deadline {
            return;
        }
        match state.status {
            LaunchStatus::Waiting(None) => state.status = LaunchStatus::Waiting(Some(arrival)),
            LaunchStatus::Waiting(Some(first)) if first != arrival => {
                state.status = LaunchStatus::Open;
                let handoff = state.handoff.take();
                drop(state);
                drop(handoff);
                let _ = events.send(Notice::Opened);
            }
            _ => {}
        }
    }

    pub(super) fn revoke(&self) {
        let handoff = {
            let mut state = lock(&self.state);
            state.status = LaunchStatus::Expired;
            state.handoff.take()
        };
        drop(handoff);
    }
}

#[derive(Serialize)]
struct Update {
    generation: u64,
    revision: u64,
    folded: usize,
    content: Vec<Token>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Token {
    Open(&'static str),
    Close,
    Text(String),
    Code(String),
    Break,
    Rule,
}

fn element(tag: &Tag<'_>) -> Option<&'static str> {
    Some(match tag {
        Tag::Heading { level, .. } => match level {
            HeadingLevel::H1 => "h1",
            HeadingLevel::H2 => "h2",
            HeadingLevel::H3 => "h3",
            HeadingLevel::H4 => "h4",
            HeadingLevel::H5 => "h5",
            HeadingLevel::H6 => "h6",
        },
        Tag::Paragraph => "p",
        Tag::BlockQuote(_) => "blockquote",
        Tag::List(None) => "ul",
        Tag::List(Some(_)) => "ol",
        Tag::Item => "li",
        Tag::Emphasis => "em",
        Tag::Strong => "strong",
        _ => return None,
    })
}

fn tokens(text: String) -> Vec<Token> {
    let mut content = Vec::new();
    let mut in_code = false;
    for event in Parser::new(&text) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                content.extend([Token::Open("pre"), Token::Open("code")]);
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                content.extend([Token::Close, Token::Close]);
            }
            Event::Start(tag) => content.extend(element(&tag).map(Token::Open)),
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::List(_)
                | TagEnd::Item
                | TagEnd::Emphasis
                | TagEnd::Strong,
            ) => content.push(Token::Close),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                content.push(Token::Text(text.into_string()));
            }
            Event::Code(text) => content.push(Token::Code(text.into_string())),
            Event::SoftBreak if !in_code => content.push(Token::Text(" ".into())),
            Event::SoftBreak | Event::HardBreak => content.push(Token::Break),
            Event::Rule => content.push(Token::Rule),
            _ => {}
        }
        if content.len() > DOCUMENT_LIMIT {
            return vec![Token::Open("pre"), Token::Text(text), Token::Close];
        }
    }
    content
}

pub(super) struct Page {
    mailbox: Arc<Mailbox>,
    handoff: PathBuf,
    launch: Arc<Launch>,
    revision: u64,
}

impl Page {
    pub(super) fn start(events: Sender<Notice>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let host = listener.local_addr()?.to_string();
        let route = format!("/{}/", uuid::Uuid::new_v4().simple());
        let temp = handoff_dir()?;
        let handoff = temp.path().join("output.html");
        let mut file = tempfile::NamedTempFile::new_in(temp.path())?;
        file.write_all(handoff_html(&host, &route).as_bytes())?;
        file.persist_noclobber(&handoff).map_err(|e| e.error)?;
        let initial = Update {
            generation: 0,
            revision: 1,
            folded: 0,
            content: Vec::new(),
        };
        let mailbox = Arc::new(Mailbox {
            body: Mutex::new(Some(Arc::new(initial))),
            changed: Condvar::new(),
        });
        let launch = Arc::new(Launch::new(Instant::now() + OPEN_LIMIT, Some(temp)));
        let shared = Arc::clone(&mailbox);
        let opening = Arc::clone(&launch);
        std::thread::Builder::new()
            .name("eht-output-http".into())
            .spawn(move || {
                serve(&listener, &host, &route, &shared, &events, &opening);
                opening.revoke();
                shared.close();
            })?;
        Ok(Self {
            mailbox,
            handoff,
            launch,
            revision: 1,
        })
    }

    pub(super) fn handoff(&self) -> &Path {
        &self.handoff
    }

    pub(super) fn launch(&self) -> Arc<Launch> {
        Arc::clone(&self.launch)
    }

    pub(super) fn publish(&mut self, generation: u64, body: Option<(String, usize)>) {
        self.revision += 1;
        let (content, folded) =
            body.map_or_else(|| (Vec::new(), 0), |(text, folded)| (tokens(text), folded));
        let mut current = lock(&self.mailbox.body);
        if current.is_some() {
            *current = Some(Arc::new(Update {
                generation,
                revision: self.revision,
                folded,
                content,
            }));
            self.mailbox.changed.notify_all();
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.launch.revoke();
        self.mailbox.close();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn handoff_dir() -> io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir()
    }
}

fn handoff_html(host: &str, route: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><meta name=referrer content=no-referrer><meta http-equiv=refresh content='0;url=http://{host}{route}'><title>EHT output</title>"
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Shell,
    Events,
    Reject,
}

fn classify(head: &str, host: &str, route: &str) -> Request {
    let Some((head, "")) = head.split_once("\r\n\r\n") else {
        return Request::Reject;
    };
    let mut lines = head.split("\r\n");
    let mut hosts = 0;
    let request_line = lines.next();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Request::Reject;
        };
        if name.eq_ignore_ascii_case("host") {
            if value.trim() != host {
                return Request::Reject;
            }
            hosts += 1;
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
        {
            return Request::Reject;
        }
    }
    if hosts != 1 {
        return Request::Reject;
    }
    let Some(path) = request_line
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|line| line.strip_suffix(" HTTP/1.1"))
        .and_then(|path| path.strip_prefix(route))
    else {
        return Request::Reject;
    };
    match path {
        "" => Request::Shell,
        "events" => Request::Events,
        _ => Request::Reject,
    }
}

fn header(stream: &mut TcpStream, deadline: Instant) -> io::Result<String> {
    let mut head = Vec::new();
    let mut buf = [0; 1024];
    while (head.len() as u64) < HEAD_LIMIT {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
        if head.ends_with(b"\r\n\r\n") && head.len() as u64 <= HEAD_LIMIT {
            return String::from_utf8(head).map_err(io::Error::other);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid output request",
    ))
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(left)
    }
}

fn write(stream: &mut TcpStream, body: &[u8]) -> io::Result<()> {
    write_before(stream, body, Instant::now() + IO_LIMIT)
}

fn write_before(stream: &mut TcpStream, mut body: &[u8], deadline: Instant) -> io::Result<()> {
    while !body.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let n = stream.write(body)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        body = &body[n..];
    }
    Ok(())
}

fn serve(
    listener: &TcpListener,
    host: &str,
    route: &str,
    mailbox: &Arc<Mailbox>,
    events: &Sender<Notice>,
    launch: &Arc<Launch>,
) {
    let (shell, csp) = shell();
    let mut subscribed = false;
    while lock(&mailbox.body).is_some() {
        let now = Instant::now();
        let deadline = match launch.status_at(now) {
            LaunchStatus::Waiting(_) => (now + IO_LIMIT).min(launch.deadline),
            LaunchStatus::Open => now + IO_LIMIT,
            LaunchStatus::Expired => {
                let _ = events.send(Notice::Disconnected);
                break;
            }
        };
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(Duration::from_millis(30));
                continue;
            }
            Err(_) => {
                let _ = events.send(Notice::Disconnected);
                break;
            }
        };
        let Ok(head) = header(&mut stream, deadline) else {
            continue;
        };
        if lock(&mailbox.body).is_none() {
            break;
        }
        let now = Instant::now();
        if now >= deadline || launch.status_at(now) == LaunchStatus::Expired {
            continue;
        }
        match classify(&head, host, route) {
            Request::Shell if !subscribed => {
                let _ = write_before(
                    &mut stream,
                    response("200 OK", "text/html; charset=utf-8", &csp, &shell).as_bytes(),
                    deadline,
                );
            }
            Request::Events if !subscribed => {
                subscribed = true;
                let mailbox = Arc::clone(mailbox);
                let sender = events.clone();
                let launch = Arc::clone(launch);
                let thread = std::thread::Builder::new()
                    .name("eht-output-sse".into())
                    .spawn(move || {
                        let _ = stream_updates(&mut stream, &mailbox, &launch, &sender, deadline);
                        launch.revoke();
                        mailbox.close();
                        let _ = sender.send(Notice::Disconnected);
                    });
                if thread.is_err() {
                    let _ = events.send(Notice::Disconnected);
                    break;
                }
            }
            _ => {
                let _ = write_before(
                    &mut stream,
                    response(
                        "404 Not Found",
                        "text/plain",
                        "default-src 'none'",
                        "Not found",
                    )
                    .as_bytes(),
                    deadline,
                );
            }
        }
    }
}

fn stream_updates(
    stream: &mut TcpStream,
    mailbox: &Mailbox,
    launch: &Launch,
    events: &Sender<Notice>,
    deadline: Instant,
) -> io::Result<()> {
    write_before(stream, format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{SECURITY}Connection: close\r\n\r\n").as_bytes(), deadline)?;
    launch.arrive(Arrival::Subscribed, Instant::now(), events);
    let mut revision = 0;
    loop {
        let current = lock(&mailbox.body);
        let (current, _) = mailbox
            .changed
            .wait_timeout_while(current, HEARTBEAT, |current| {
                current.as_ref().is_some_and(|v| v.revision == revision)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(update) = current.as_ref().map(Arc::clone) else {
            return Ok(());
        };
        drop(current);
        if update.revision == revision {
            write(stream, b": heartbeat\n\n")?;
        } else {
            let json = serde_json::to_string(&*update).map_err(io::Error::other)?;
            let is_current = lock(&mailbox.body)
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &update));
            if is_current {
                write(stream, format!("data: {json}\n\n").as_bytes())?;
            }
            revision = update.revision;
        }
    }
}

const SECURITY: &str = "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n";

fn shell() -> (String, String) {
    let hash = |text: &str| BASE64_STANDARD.encode(Sha256::digest(text));
    let html = format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><title>EHT output</title><style>{CSS}</style><main id=output>Waiting for a completed response.</main><script>{JS}</script></html>"
    );
    let csp = format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'sha256-{}'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'",
        hash(JS),
        hash(CSS)
    );
    (html, csp)
}

fn response(status: &str, mime: &str, csp: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{SECURITY}Content-Security-Policy: {csp}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod output_pane_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn handoff_parent_is_owner_only() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = handoff_dir()?;
        assert_eq!(dir.path().metadata()?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }

    #[test]
    fn placement_and_subscription_must_arrive_before_expiry_not_before_ui_tick() {
        let (tx, rx) = std::sync::mpsc::channel();
        let deadline = Instant::now() + OPEN_LIMIT;
        let before = deadline - Duration::from_millis(1);
        for (first, second) in [
            (Arrival::Placed, Arrival::Subscribed),
            (Arrival::Subscribed, Arrival::Placed),
        ] {
            let launch = Launch::new(deadline, None);
            launch.arrive(first, before, &tx);
            launch.arrive(first, before, &tx);
            assert!(rx.try_recv().is_err());
            launch.arrive(second, before, &tx);
            assert!(launch.status_at(deadline) == LaunchStatus::Open);
            assert!(matches!(rx.try_recv(), Ok(Notice::Opened)));

            let late = Launch::new(deadline, None);
            late.arrive(first, before, &tx);
            late.arrive(second, deadline, &tx);
            assert!(late.status_at(deadline) == LaunchStatus::Expired);
            late.arrive(second, before, &tx);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn revoked_launch_removes_the_handoff_without_waiting_for_ui() -> io::Result<()> {
        let dir = handoff_dir()?;
        let path = dir.path().join("output.html");
        std::fs::write(&path, b"handoff")?;
        let (tx, rx) = std::sync::mpsc::channel();
        let now = Instant::now();
        let launch = Launch::new(now + OPEN_LIMIT, Some(dir));
        launch.arrive(Arrival::Subscribed, now, &tx);
        launch.revoke();
        assert!(!path.exists());
        launch.arrive(Arrival::Placed, now, &tx);
        assert!(launch.status_at(now) == LaunchStatus::Expired);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn output_origin_accepts_only_exact_get_routes_on_its_host() {
        let host = "127.0.0.1:12345";
        let route = "/owned/";
        let check = |line: &str, extra: &str, host: &str| {
            classify(
                &format!("{line}\r\nHost: {host}\r\n{extra}\r\n"),
                "127.0.0.1:12345",
                route,
            )
        };
        assert_eq!(check("GET /owned/ HTTP/1.1", "", host), Request::Shell);
        assert_eq!(
            check("GET /owned/events HTTP/1.1", "", host),
            Request::Events
        );
        for (line, extra, host) in [
            ("POST /owned/events HTTP/1.1", "", host),
            (
                "GET /owned/events HTTP/1.1",
                "Host: 127.0.0.1:12345\r\n",
                host,
            ),
            ("GET /owned/events HTTP/1.1", "Content-Length: 1\r\n", host),
            (
                "GET /owned/events HTTP/1.1",
                "Transfer-Encoding: chunked\r\n",
                host,
            ),
            ("GET /owned/events HTTP/1.1", "", "localhost:12345"),
            ("GET /owned/events?x HTTP/1.1", "", host),
            ("GET /other/events HTTP/1.1", "", host),
            ("GET /owned/q HTTP/1.1", "", host),
        ] {
            assert_eq!(
                check(line, extra, host),
                Request::Reject,
                "{line}: {extra} {host}"
            );
        }
    }

    #[test]
    fn pathological_markdown_falls_back_to_literal_text() {
        let source = "**x** ".repeat(DOCUMENT_LIMIT);
        assert_eq!(
            tokens(source.clone()),
            vec![Token::Open("pre"), Token::Text(source), Token::Close]
        );
    }

    #[test]
    fn model_html_is_literal_and_urls_do_not_reach_the_page() {
        let source = "# **Title**\n\nUse `<img>` and <img src='https://img.invalid'>. [name](https://link.invalid) ![alt](https://asset.invalid)\n\n```html\n<script>alert(1)</script>\n```";
        let result = tokens(source.into());
        assert!(result.contains(&Token::Open("h1")));
        assert!(result.contains(&Token::Open("strong")));
        assert!(result.contains(&Token::Code("<img>".into())));
        assert!(result.contains(&Token::Text("<script>alert(1)</script>\n".into())));
        let serialized = serde_json::to_string(&result).unwrap_or_default();
        assert!(
            serialized.contains("https://img.invalid"),
            "raw HTML stays literal"
        );
        assert!(
            !serialized.contains("https://link.invalid")
                && !serialized.contains("https://asset.invalid")
        );
        assert!(
            result.contains(&Token::Text("name".into()))
                && result.contains(&Token::Text("alt".into()))
        );
    }
}
