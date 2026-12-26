//! A pass-through between `eht` and the real `jcode api-bridge` that can make
//! jcode late in freeing a Session (the defect fixed in 0.6.1, #45).
//!
//! jcode frees the runtime of a Session whose turn failed only a moment after
//! the connection to it closed, and refuses an attach that arrives first. Against
//! a real daemon that moment is too short to hit on purpose, so for that one
//! scene the refusal is injected here, with jcode's own words. Every other frame
//! is jcode's.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jcode_sdk::api::{ApiEvent, ApiRequest, ClientFrame, ErrorCode, ServerFrame};

#[derive(Default)]
struct Counts {
    /// Attaches still to refuse.
    refuse: usize,
    refused: usize,
}

#[derive(Clone, Default)]
pub struct Faults(Arc<Mutex<Counts>>);

impl Faults {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn refuse_attaches(&self, count: usize) {
        self.counts().refuse = count;
    }

    pub fn refused(&self) -> usize {
        self.counts().refused
    }

    fn take(&self) -> bool {
        let mut counts = self.counts();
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
            let attach = serde_json::from_str::<ClientFrame>(&line)
                .ok()
                .and_then(|frame| match frame.request {
                    ApiRequest::AttachSession { session_id } => Some((frame.id, session_id)),
                    _ => None,
                });
            let sent = match attach {
                Some((id, session_id)) if faults.take() => {
                    let refusal = ServerFrame::reply(
                        id,
                        ApiEvent::Error {
                            code: ErrorCode::UnknownSession,
                            message: format!(
                                "Failed to restore session: Session {session_id} still has a runtime owner"
                            ),
                        },
                    );
                    let mut out = replies.lock().unwrap_or_else(PoisonError::into_inner);
                    jcode_sdk::api::write_frame(&mut *out, &refusal).is_ok()
                }
                _ => server_writer.write_all(line.as_bytes()).is_ok(),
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
