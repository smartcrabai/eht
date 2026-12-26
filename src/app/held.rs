//! What jcode refuses while it holds a Session for a moment of its own.

use std::time::{Duration, Instant};

use jcode_sdk::{JcodeClient, SessionToolDefinition};

/// How long [`list_tools`] asks again.
///
/// After every attach jcode takes the Session's lock for work of its own, such
/// as preparing the provider and reading its models. `configure_tools` waits for
/// that lock, `list_tools` does not: it answers "Session is busy". With jcode
/// 1.11.7 the lock was free again within 70 ms, on a machine with three times
/// as many busy loops as processors. The rest is margin.
const HELD_FOR: Duration = Duration::from_secs(2);

/// The pause between two tries.
const ASK_AGAIN: Duration = Duration::from_millis(20);

/// The tools of the Session, once jcode can list them.
///
/// Listing changes nothing, so it can be asked again. A turn that runs holds
/// the lock as well: its refusal is returned after [`HELD_FOR`]. A caller that
/// knows of a running turn asks the client directly.
pub(crate) fn list_tools(
    client: &JcodeClient,
    native_ref: &str,
) -> jcode_sdk::Result<Vec<SessionToolDefinition>> {
    let deadline = Instant::now() + HELD_FOR;
    loop {
        match client.list_tools(native_ref) {
            Err(error)
                if error.to_string().contains("Session is busy") && Instant::now() < deadline =>
            {
                std::thread::sleep(ASK_AGAIN);
            }
            listed => return listed,
        }
    }
}
