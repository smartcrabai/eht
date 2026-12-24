//! Runtime setup and the retained authentication-status probe for EHT's jcode SDK adapter.
//!
//! The harness is shared with the user's normal jcode runtime and home; SDK
//! sessions are attachable through that runtime, while CLI interop is unverified.

use std::io;
use std::process::Stdio;

use anyhow::{Context, Result, anyhow};
#[cfg(not(unix))]
use jcode_sdk::ensure_runtime;
use jcode_sdk::{ConnectOptions, JcodeClient, LaunchOptions};
#[cfg(unix)]
use {
    jcode_sdk::api::{api_socket_path, legacy_socket_path},
    std::os::unix::{net::UnixStream, process::CommandExt},
    std::path::Path,
    std::time::{Duration, Instant},
};

/// Override for the `jcode` executable, for tests and non-`PATH` installs.
const BINARY_ENV: &str = "EHT_JCODE_BINARY";
const DEFAULT_BINARY: &str = "jcode";

/// One provider as reported by `jcode auth status --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderStatus {
    pub id: String,
    pub display_name: String,
    pub status: String,
    pub available: bool,
}

/// The executable that starts the runtime and runs the retained CLI probes.
#[must_use]
pub fn binary() -> String {
    std::env::var_os(BINARY_ENV)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| DEFAULT_BINARY.to_string())
}

/// Start whichever half of the runtime does not answer.
///
/// jcode's daemon exits after five idle minutes while its API bridge stays up,
/// and the socket files of both stay behind. Both take a lock of their own, so
/// starting one that is in fact alive does not replace it. The SDK's
/// `ensure_runtime` is not used: what it starts inherits EHT's directory.
/// A custom API socket may be a forwarded remote endpoint: while it answers,
/// nothing is started.
#[cfg(unix)]
fn start_runtime(
    api: &Path,
    daemon: &Path,
    custom_api: bool,
    mut start: impl FnMut(&'static str, &Path) -> Result<()>,
) -> Result<()> {
    let answers = |socket: &Path| UnixStream::connect(socket).is_ok();
    let bridge_up = answers(api);
    if (!bridge_up || !custom_api) && !answers(daemon) {
        start("serve", daemon)?;
    }
    if !bridge_up {
        start("api-bridge", api)?;
    }
    Ok(())
}

/// The command that starts half of the runtime, in a directory of EHT's own:
/// the daemon loads the MCP servers of the directory it starts in for every
/// session (ADR-0029).
#[cfg(unix)]
fn runtime_command(state_root: &Path, command: &str) -> Result<std::process::Command> {
    let cwd = state_root.join("runtime-cwd");
    std::fs::create_dir_all(&cwd).with_context(|| format!("creating {}", cwd.display()))?;
    let mut binary = binary();
    // A relative path means one from here, not from the new directory.
    if binary.contains('/') {
        binary = std::path::absolute(&binary)?.to_string_lossy().into_owned();
    }
    let mut spawn = std::process::Command::new(binary);
    spawn.arg(command).current_dir(&cwd).env("PWD", &cwd);
    Ok(spawn)
}

/// Spawn `jcode <command>` and wait until `socket` accepts connections. It gets
/// its own process group: the runtime is shared, so closing this terminal must
/// not take it down.
#[cfg(unix)]
fn start_runtime_half(command: &str, socket: &Path, timeout: Duration) -> Result<()> {
    let state_root = crate::dirs::state_root()
        .ok_or_else(|| anyhow!("no state directory: set HOME or XDG_STATE_HOME"))?;
    runtime_command(&state_root, command)?
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not run `{} {command}`", binary()))?;
    let deadline = Instant::now() + timeout;
    while UnixStream::connect(socket).is_err() {
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "`{} {command}` did not start answering at {}",
                binary(),
                socket.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// Connect to the user's shared runtime, starting whatever part of it is not
/// answering with the selected binary.
///
/// SDK RPCs retain the default finite deadline; EHT carries human waits across
/// callback continuations rather than keeping an RPC open.
///
/// # Errors
///
/// Returns an error when the shared daemon/API bridge cannot be started or
/// the SDK cannot complete its protocol handshake.
pub fn connect_shared_runtime() -> Result<JcodeClient> {
    launch_and_connect().context(
        "the jcode runtime is not answering. Try again; if it keeps failing, start EHT on a \
         fresh runtime with `JCODE_RUNTIME_DIR=$(mktemp -d /tmp/eht.XXXXXX) eht` (logins and \
         sessions are kept)",
    )
}

fn launch_and_connect() -> Result<JcodeClient> {
    #[cfg(unix)]
    {
        let timeout = LaunchOptions::default().start_timeout;
        start_runtime(
            &api_socket_path(),
            &legacy_socket_path(),
            std::env::var_os("JCODE_API_SOCKET").is_some(),
            |command, socket| start_runtime_half(command, socket, timeout),
        )?;
    }
    #[cfg(not(unix))]
    ensure_runtime(
        &LaunchOptions {
            binary: Some(std::path::PathBuf::from(binary())),
            ..LaunchOptions::default()
        },
        &|_| {},
    )?;
    Ok(JcodeClient::connect(ConnectOptions {
        ensure_runtime: false,
        ..ConnectOptions::default()
    })?)
}

/// Run a short retained CLI probe with automatic updates and telemetry disabled.
fn probe(args: &[&str]) -> io::Result<std::process::Output> {
    std::process::Command::new(binary())
        .arg("--no-update")
        .args(args)
        .env("JCODE_NO_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
}

fn probe_detail(output: &std::process::Output) -> String {
    let status = match output.status.code() {
        Some(code) => format!("exit status {code}"),
        None => "terminated by a signal".to_string(),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        status
    } else {
        let start = lines.len().saturating_sub(5);
        format!("{status}; stderr: {}", lines[start..].join(" / "))
    }
}

/// Providers jcode knows about and their authentication state.
///
/// The SDK has no auth-status endpoint; this probe remains required for the
/// existing provider picker and is not used to drive turns.
///
/// # Errors
///
/// Returns an error when the CLI probe cannot be executed or its authentication
/// status JSON cannot be parsed.
pub fn auth_status() -> Result<Vec<ProviderStatus>> {
    let output = probe(&["auth", "status", "--json"]).with_context(|| {
        format!(
            "EHT needs the `{}` CLI; running `{} auth status --json` failed",
            binary(),
            binary()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_auth_status(&stdout).ok_or_else(|| {
        anyhow!(
            "could not read authentication status from `{} auth status --json` ({})",
            binary(),
            probe_detail(&output)
        )
    })
}

fn parse_auth_status(stdout: &str) -> Option<Vec<ProviderStatus>> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    value.get("any_available")?.as_bool()?;
    let providers = value
        .get("providers")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let id = entry.get("id").and_then(serde_json::Value::as_str)?;
                    let status = entry
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let display_name = entry
                        .get("display_name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(id);
                    Some(ProviderStatus {
                        id: id.to_string(),
                        display_name: display_name.to_string(),
                        status: status.to_string(),
                        available: is_available(status),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(providers)
}

fn is_available(status: &str) -> bool {
    !matches!(status.trim(), "not_configured" | "expired")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_what_does_not_answer_is_started() {
        use std::os::unix::net::UnixListener;

        #[derive(Clone, Copy)]
        enum Socket {
            Absent,
            Stale,
            Live,
        }
        use Socket::{Absent, Live, Stale};

        for (api, daemon, custom, expected) in [
            (Absent, Absent, false, &["serve", "api-bridge"][..]),
            (Live, Live, false, &[][..]),
            (Absent, Live, false, &["api-bridge"][..]),
            (Live, Stale, false, &["serve"][..]),
            (Live, Absent, false, &["serve"][..]),
            (Stale, Live, false, &["api-bridge"][..]),
            (Stale, Stale, false, &["serve", "api-bridge"][..]),
            (Stale, Absent, false, &["serve", "api-bridge"][..]),
            (Absent, Stale, false, &["serve", "api-bridge"][..]),
            (Live, Stale, true, &[][..]),
            (Stale, Stale, true, &["serve", "api-bridge"][..]),
        ] {
            let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            let make = |name: &str, state: Socket| {
                let path = dir.path().join(name);
                // Dropping a listener leaves its socket file behind.
                let listener = match state {
                    Absent => None,
                    Stale | Live => Some(UnixListener::bind(&path).unwrap()),
                };
                (path, listener.filter(|_| matches!(state, Live)))
            };
            let (api_path, _api) = make("api.sock", api);
            let (daemon_path, _daemon) = make("daemon.sock", daemon);
            let mut started = Vec::new();
            start_runtime(&api_path, &daemon_path, custom, |command, _| {
                started.push(command);
                Ok(())
            })
            .unwrap();
            assert_eq!(started, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_runtime_starts_in_a_directory_of_eht_not_the_current_one() {
        let state = tempfile::tempdir().unwrap();
        let cwd = state.path().join("runtime-cwd");
        for half in ["serve", "api-bridge"] {
            let command = runtime_command(state.path(), half).unwrap();
            assert_eq!(command.get_current_dir(), Some(cwd.as_path()));
            assert!(cwd.is_dir());
        }
    }

    #[test]
    fn auth_status_maps_providers_and_treats_expired_as_unavailable() {
        let parsed = parse_auth_status(
            r#"{"any_available":true,"providers":[
                 {"id":"claude","display_name":"Claude","status":"available","method":"oauth"},
                 {"id":"openai","status":"not_configured"},
                 {"id":"copilot","display_name":"Copilot","status":"expired"}]}"#,
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                ProviderStatus {
                    id: "claude".into(),
                    display_name: "Claude".into(),
                    status: "available".into(),
                    available: true,
                },
                ProviderStatus {
                    id: "openai".into(),
                    display_name: "openai".into(),
                    status: "not_configured".into(),
                    available: false,
                },
                ProviderStatus {
                    id: "copilot".into(),
                    display_name: "Copilot".into(),
                    status: "expired".into(),
                    available: false,
                },
            ]
        );
    }

    #[test]
    fn custom_auth_catalogs_are_not_filtered_by_the_aggregate_flag() {
        let parsed = parse_auth_status(
            r#"{"any_available":false,"providers":[{"id":"openai-compatible","status":"available"}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].available);
    }

    #[test]
    fn unrelated_cli_json_is_not_mistaken_for_an_auth_catalog() {
        assert!(parse_auth_status("not json").is_none());
        assert!(parse_auth_status(r#"{"semver":"1.0.0"}"#).is_none());
        assert_eq!(
            parse_auth_status(r#"{"any_available":false}"#),
            Some(vec![])
        );
    }
}
