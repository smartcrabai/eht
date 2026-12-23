//! Development-only fake jcode harness API server, for cost-free end-to-end
//! and PTY verification: it speaks the SDK ndjson protocol on the shared
//! runtime socket path, so `eht` connects to it instead of a real runtime and
//! no model provider is ever called.
//!
//! Usage: run it, then start `eht` with the same `TMPDIR` (or point both at a
//! custom socket with `JCODE_API_SOCKET`). Child sessions complete immediately
//! unless `EHT_FAKE_CHILD_DELAY_MS` stretches them, which keeps workflows busy
//! long enough to exercise the interactive controls. It lists a few model
//! routes for `/model`; `EHT_FAKE_MODELS_FAIL=1` fails that list instead.
#[cfg(unix)]
fn main() {
    use eht::testharness::FakeHarness;
    let socket = jcode_sdk::api_socket_path();
    if let Some(parent) = socket.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        eprintln!("could not create {}: {error}", parent.display());
        std::process::exit(1);
    }
    let _ = std::fs::remove_file(&socket);
    let _harness = FakeHarness::start_at(&socket);
    println!("fake harness listening on {}", socket.display());
    println!(
        "child delay: EHT_FAKE_CHILD_DELAY_MS={:?}",
        std::env::var("EHT_FAKE_CHILD_DELAY_MS").ok()
    );
    loop {
        std::thread::park();
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("eht-fake-harness is unix-only");
    std::process::exit(1);
}
