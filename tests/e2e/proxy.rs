//! A pass-through between `eht` and the real `jcode api-bridge` that can make
//! jcode late in freeing a Session.
//!
//! jcode frees a Session only a moment after `eht` is done with it: the runtime
//! of a failed turn once its connection closed (it refuses an attach that comes
//! first, the defect fixed in 0.6.1, #45), and its lock or its turn some
//! milliseconds after an attach or a cancel (it refuses `list_tools` or
//! `configure_tools` with "Session is busy"). Against a real daemon those
//! moments are too short to hit on purpose, so the scenes about them inject the
//! refusal here, with jcode's own words. Every other frame is jcode's.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jcode_sdk::api::{ApiEvent, ApiRequest, ClientFrame, ErrorCode, ServerFrame};

/// A request of `eht`'s that the proxy can refuse.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusable {
    AttachSession,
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
pub struct Faults(Arc<Mutex<HashMap<Refusable, Counts>>>);

impl Faults {
    fn counts(&self) -> MutexGuard<'_, HashMap<Refusable, Counts>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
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
            faults.take(Refusable::AttachSession).then(|| {
                (
                    ErrorCode::UnknownSession,
                    format!(
                        "Failed to restore session: Session {session_id} still has a runtime owner"
                    ),
                )
            })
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
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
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
