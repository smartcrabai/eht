//! A pass-through between `eht` and the real `jcode api-bridge` that can make
//! jcode late in freeing a Session, or send a request to run a tool ahead of
//! the events about the call.
//!
//! jcode frees a Session only a moment after `eht` is done with it: the runtime
//! of a failed turn once its connection closed (it refuses an attach that comes
//! first, the defect fixed in 0.6.1, #45), and its lock or its turn some
//! milliseconds after an attach or a cancel (it refuses `list_tools` or
//! `configure_tools` with "Session is busy"). Against a real daemon those
//! moments are too short to hit on purpose, so the scenes about them inject the
//! refusal here, with jcode's own words. Every other frame is jcode's.
//!
//! jcode relays a turn's events through a task of their own, and sends a request
//! to run a custom tool directly, so either can arrive first. The scene about
//! that holds the events back until the request has passed.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jcode_sdk::api::{ApiEvent, ApiRequest, ClientFrame, ErrorCode, ServerFrame};

/// A request of `eht`'s that the proxy can refuse.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusable {
    /// An attach while the runtime of the last connection has not been freed.
    AttachSession,
    /// An attach while jcode's agent of the Session is busy.
    AttachBusySession,
    ConfigureTools,
    ListTools,
}

#[derive(Default)]
struct Counts {
    /// Requests still to refuse.
    refuse: usize,
    refused: usize,
}

#[derive(Clone, Default)]
pub struct Faults {
    refusals: Arc<Mutex<HashMap<Refusable, Counts>>>,
    overtake: Arc<AtomicBool>,
    overtaken: Arc<AtomicUsize>,
    delay_done: Arc<AtomicBool>,
    delayed: Arc<AtomicUsize>,
}

impl Faults {
    fn counts(&self) -> MutexGuard<'_, HashMap<Refusable, Counts>> {
        self.refusals.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Refuse the next `count` requests of this kind.
    pub fn refuse(&self, request: Refusable, count: usize) {
        self.counts().entry(request).or_default().refuse = count;
    }

    pub fn refused(&self, request: Refusable) -> usize {
        self.counts()
            .get(&request)
            .map_or(0, |counts| counts.refused)
    }

    /// Let every request to run a tool arrive before jcode's events about the
    /// call, as jcode, which sends the two by separate tasks, can do.
    pub fn overtake_tool_events(&self) {
        self.overtake.store(true, Ordering::SeqCst);
    }

    /// Requests that arrived before events about their call.
    pub fn overtaken(&self) -> usize {
        self.overtaken.load(Ordering::SeqCst)
    }

    /// Let the second request to run a tool arrive before the first `ToolDone`,
    /// as jcode, which sends the two by separate tasks, can do.
    pub fn delay_first_tool_done(&self) {
        self.delay_done.store(true, Ordering::SeqCst);
    }

    fn passed_done(&self) {
        self.delayed.fetch_add(1, Ordering::SeqCst);
        self.delay_done.store(false, Ordering::SeqCst);
    }

    /// `ToolDone` events that a later request passed.
    pub fn delayed(&self) -> usize {
        self.delayed.load(Ordering::SeqCst)
    }

    fn take(&self, request: Refusable) -> bool {
        let mut all = self.counts();
        let counts = all.entry(request).or_default();
        let take = counts.refuse > 0;
        if take {
            counts.refuse -= 1;
            counts.refused += 1;
        }
        take
    }
}

/// Serve `listen`, forwarding to `target`.
pub fn start(listen: &Path, target: &Path) -> Faults {
    let listener = UnixListener::bind(listen).expect("bind the proxy");
    let target = target.to_path_buf();
    let faults = Faults::default();
    let shared = faults.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let Ok(server) = UnixStream::connect(&target) else {
                continue;
            };
            forward(client, server, shared.clone());
        }
    });
    faults
}

/// jcode's refusal of `request`, when one is due.
fn refusal(request: &ApiRequest, faults: &Faults) -> Option<(ErrorCode, String)> {
    let busy = |kind| {
        faults
            .take(kind)
            .then(|| (ErrorCode::Internal, "Session is busy".to_string()))
    };
    match request {
        ApiRequest::AttachSession { session_id } => {
            let message = if faults.take(Refusable::AttachSession) {
                format!("Failed to restore session: Session {session_id} still has a runtime owner")
            } else if faults.take(Refusable::AttachBusySession) {
                format!("Unknown session '{session_id}' or session has no working directory")
            } else {
                return None;
            };
            Some((ErrorCode::UnknownSession, message))
        }
        ApiRequest::ConfigureTools { .. } => busy(Refusable::ConfigureTools),
        ApiRequest::ListTools { .. } => busy(Refusable::ListTools),
        _ => None,
    }
}

fn forward(client: UnixStream, server: UnixStream, faults: Faults) {
    let (Ok(client_reader), Ok(client_writer), Ok(mut server_writer)) =
        (client.try_clone(), client.try_clone(), server.try_clone())
    else {
        return;
    };
    let overtaking = faults.clone();
    // Both directions write to the client: one frame at a time.
    let client_writer = Arc::new(Mutex::new(client_writer));
    let replies = Arc::clone(&client_writer);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(client_reader);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            let refusal = serde_json::from_str::<ClientFrame>(&line)
                .ok()
                .and_then(|frame| refusal(&frame.request, &faults).map(|error| (frame.id, error)));
            let sent = match refusal {
                Some((id, (code, message))) => {
                    let reply = ServerFrame::reply(id, ApiEvent::Error { code, message });
                    let mut out = replies.lock().unwrap_or_else(PoisonError::into_inner);
                    jcode_sdk::api::write_frame(&mut *out, &reply).is_ok()
                }
                None => server_writer.write_all(line.as_bytes()).is_ok(),
            };
            if !sent {
                break;
            }
            line.clear();
        }
        let _ = server_writer.shutdown(std::net::Shutdown::Both);
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(server);
        let mut line = String::new();
        // A call's events and its request, kept back until both are in.
        let (mut events, mut request) = (String::new(), String::new());
        let mut announced = false;
        // The first `ToolDone`, and the requests to run a tool seen so far.
        let (mut done, mut requests) = (String::new(), 0);
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            if overtaking.overtake.load(Ordering::SeqCst) {
                match serde_json::from_str::<ServerFrame>(&line).map(|frame| frame.event) {
                    Ok(ApiEvent::ToolStart { .. } | ApiEvent::ToolInputDelta { .. }) => {
                        events.push_str(&line);
                        line.clear();
                    }
                    Ok(ApiEvent::ToolExec { .. }) => {
                        events.push_str(&line);
                        line.clear();
                        announced = true;
                    }
                    Ok(ApiEvent::ToolCall { .. }) => request = std::mem::take(&mut line),
                    _ => {}
                }
                if announced && !request.is_empty() {
                    overtaking.overtaken.fetch_add(1, Ordering::SeqCst);
                    line = std::mem::take(&mut request);
                    line.push_str(&std::mem::take(&mut events));
                    announced = false;
                }
                if line.is_empty() {
                    continue;
                }
            }
            if overtaking.delay_done.load(Ordering::SeqCst) {
                match serde_json::from_str::<ServerFrame>(&line).map(|frame| frame.event) {
                    // jcode itself can send the second request first.
                    Ok(ApiEvent::ToolDone { .. }) if done.is_empty() => {
                        if requests < 2 {
                            done = std::mem::take(&mut line);
                            continue;
                        }
                        overtaking.passed_done();
                    }
                    Ok(ApiEvent::ToolCall { .. }) => {
                        requests += 1;
                        if requests == 2 && !done.is_empty() {
                            line.push_str(&std::mem::take(&mut done));
                            overtaking.passed_done();
                        }
                    }
                    _ => {}
                }
            }
            let mut out = client_writer.lock().unwrap_or_else(PoisonError::into_inner);
            if out.write_all(line.as_bytes()).is_err() {
                break;
            }
            drop(out);
            line.clear();
        }
        let _ = client.shutdown(std::net::Shutdown::Both);
    });
}
