//! End-to-end tests: the shipped `eht` binary on a PTY, a pinned real jcode,
//! and a fake model on loopback, inside a sandbox without any other network.
//!
//! Run them with `scripts/e2e.sh`. See AGENTS.md.
#![cfg_attr(not(unix), allow(missing_docs))]

#[cfg(not(unix))]
fn main() {
    println!("e2e: the end-to-end tests are unix-only");
}

#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod guard;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod mcp;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod model;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod proxy;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod sandbox;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod scenarios;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod shot;
#[cfg(unix)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod term;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    // jcode starts this binary again as the MCP server of the `/mcp` scene.
    if std::env::args().nth(1).as_deref() == Some(mcp::FLAG) {
        mcp::serve();
        return ExitCode::SUCCESS;
    }
    let args = libtest_mimic::Arguments::from_args();
    if !args.list && !sandbox::assets_present() {
        // `cargo test` without the downloads: nothing is run, and said so.
        // scripts/e2e.sh and CI set EHT_E2E=require, where this is a failure.
        eprintln!("e2e: NOT RUN, jcode is not downloaded. Run scripts/e2e.sh.");
        return if std::env::var_os("EHT_E2E").is_some_and(|value| value == "require") {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }
    if !args.list {
        // Returns only inside the sandbox.
        guard::enter();
    }
    libtest_mimic::run(&args, scenarios::all()).exit_code()
}
