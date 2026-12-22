//! YAML-configured hooks around EHT-executed custom tools (PR11, ADR-0024).
//! The contract mirrors jcode's HOOKS.md — same env names, stdin payload,
//! exit codes, fail-open policy — so existing policy scripts keep working.
//! jcode's own hooks already cover built-in tools inside the runtime; these
//! cover only the tools EHT executes itself (`eht_html`, `eht_question`,
//! `eht_plan`, `eht_spec`, `eht_state_update`, `eht_subagent`).

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The gate verdict: allow (possibly rewriting the input or appending
/// context) or block with the reason the model receives as the tool error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    /// The call proceeds, with gate rewrites and context applied.
    Allow {
        /// The tool input, replaced when a gate returned `updatedInput`.
        input: Value,
        /// Concatenated `[pre_tool context]` additions for the tool result.
        context: Vec<String>,
    },
    /// The call is blocked; the model sees this reason as the tool error.
    Block {
        /// Trimmed stderr or JSON reason, capped at 2000 chars.
        reason: String,
    },
}

/// One parsed command line: program plus arguments, `~/` expanded on the
/// program. Parsed shell-style but executed directly, never through a shell.
///
/// # Errors
///
/// Returns an error for unbalanced quotes or an empty command.
pub fn parse_command(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    let mut started = false;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some('\''), c) => current.push(c),
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    if next == '"' || next == '\\' {
                        current.push(next);
                    } else {
                        current.push('\\');
                        current.push(next);
                    }
                }
            }
            (None, c) if c.is_whitespace() => {
                if started || !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (_, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unbalanced quote in hook command".to_string());
    }
    if started || !current.is_empty() {
        words.push(current);
    }
    if words.is_empty() {
        return Err("empty hook command".to_string());
    }
    if let Some(program) = words.first_mut()
        && let Some(rest) = program.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        *program = format!("{}/{rest}", home.to_string_lossy());
    }
    Ok(words)
}

/// The env every hook receives; mirrors jcode's contract, 16 KB payload cap.
fn hook_env(
    command: &mut Command,
    event: &str,
    tool_name: &str,
    session_id: &str,
    cwd: &Path,
    payload: &Value,
) {
    let payload_text = payload.to_string();
    let capped: String = payload_text.chars().take(16 * 1024).collect();
    command
        .env("JCODE_HOOK_EVENT", event)
        .env("JCODE_HOOK_SESSION_ID", session_id)
        .env("JCODE_HOOK_CWD", cwd)
        .env("JCODE_HOOK_PAYLOAD", &capped)
        .env("JCODE_HOOKS_DISABLED", "1")
        .env("JCODE_HOOK_TOOL_NAME", tool_name)
        .env("JCODE_HOOK_TOOL_INPUT", &capped)
        .current_dir(cwd);
}

/// One synchronous hook run with stdin, bounded by `timeout`. Returns the
/// exit status and captured streams; a timeout or spawn failure is `Err`.
fn run_sync(
    words: &[String],
    stdin_data: &str,
    timeout: Duration,
    env: impl FnOnce(&mut Command),
) -> Result<(ExitStatus, String, String), String> {
    let mut command = Command::new(&words[0]);
    command
        .args(&words[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The hook leads its own process group so a timeout kills grandchildren
    // too — an orphaned child would hold the pipes open and stall the drain.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    env(&mut command);
    let mut child = command.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    // Pipe reads must not deadlock a chatty hook: drain on threads while the
    // clock runs.
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            use std::io::Read as _;
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            use std::io::Read as _;
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    if let Some(mut stdin) = child.stdin.take() {
        // EPIPE means the hook exited early; the exit status says more.
        let _ = stdin.write_all(stdin_data.as_bytes());
    }
    let deadline = Instant::now() + timeout;
    let mut timed_out = true;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => {
                timed_out = false;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    }
    if timed_out {
        #[cfg(unix)]
        {
            // Negative pid: the whole group, including disowned grandchildren.
            // Use libc directly: procps `kill` parses `-<pid>` as options unless
            // `--` is present, which silently leaves the group alive on Linux.
            if let Ok(pid) = libc::pid_t::try_from(child.id())
                && let Some(group) = pid.checked_neg()
            {
                // SAFETY: the signal number is valid and the call has no
                // memory-safety preconditions; failure is reported only in
                // errno, which the fallback direct kill below covers.
                unsafe {
                    libc::kill(group, libc::SIGKILL);
                }
            }
        }
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| format!("wait failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&stdout_thread.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_thread.join().unwrap_or_default()).into_owned();
    if timed_out {
        return Err("timed out".to_string());
    }
    Ok((status, stdout, stderr))
}

fn hook_name(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<unknown>")
}

fn process_failure(status: ExitStatus, stderr: &str) -> String {
    let stderr: String = stderr.trim().chars().take(2000).collect();
    if stderr.is_empty() {
        status.to_string()
    } else {
        format!("{status}: {stderr}")
    }
}

fn record_denial(
    report: &impl Fn(&str, &str),
    block: &mut Option<String>,
    name: &str,
    reason: String,
    fallback: impl FnOnce() -> String,
) {
    let display_reason = reason.trim();
    report(
        name,
        if display_reason.is_empty() {
            "blocked by hook"
        } else {
            display_reason
        },
    );
    block.get_or_insert_with(|| {
        if reason.is_empty() {
            fallback()
        } else {
            reason
        }
    });
}

/// The `pre_tool` gate chain for one custom tool call. Gates run in declared
/// order, even after a block; the first block wins, rewrites chain through.
/// Exit 2 blocks with stderr as the reason; exit 0 may answer one JSON
/// object (`permissionDecision`, `updatedInput`, `additionalContext`,
/// `systemMessage`); everything else fails open.
#[must_use]
pub fn run_gates(
    commands: &[String],
    tool_name: &str,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    timeout: Duration,
) -> GateOutcome {
    run_gates_reporting(
        commands,
        tool_name,
        input,
        session_id,
        cwd,
        timeout,
        |_, _| {},
    )
}

pub(crate) fn run_gates_reporting(
    commands: &[String],
    tool_name: &str,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    timeout: Duration,
    report: impl Fn(&str, &str),
) -> GateOutcome {
    let mut input = input.clone();
    let mut context = Vec::new();
    let mut block: Option<String> = None;
    for line in commands {
        if line.trim().is_empty() {
            continue;
        }
        let words = match parse_command(line) {
            Ok(words) => words,
            Err(error) => {
                tracing::warn!("pre_tool hook skipped: {error}");
                report("<unknown>", &error);
                continue;
            }
        };
        let name = hook_name(&words[0]);
        let stdin_data = input.to_string();
        let payload = json!({
            "tool_name": tool_name,
            "input": input,
        });
        let result = run_sync(&words, &stdin_data, timeout, |command| {
            hook_env(command, "pre_tool", tool_name, session_id, cwd, &payload);
        });
        let (status, stdout, stderr) = match result {
            Ok(output) => output,
            Err(error) => {
                tracing::warn!("pre_tool hook {name} failed open: {error}");
                report(name, &error);
                continue;
            }
        };
        if status.code() == Some(2) {
            let reason: String = stderr.trim().chars().take(2000).collect();
            record_denial(&report, &mut block, name, reason, || {
                format!("blocked by hook {}", words[0])
            });
            continue;
        }
        if !status.success() {
            tracing::warn!("pre_tool hook {name}: {status}; failing open");
            report(name, &process_failure(status, &stderr));
            continue;
        }
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            continue;
        }
        let json_out = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => value,
            Err(error) => {
                report(name, &format!("invalid JSON output: {error}"));
                continue;
            }
        };
        if let Some(specific) = json_out.get("hookSpecificOutput") {
            if let Some("deny" | "ask") = specific.get("permissionDecision").and_then(Value::as_str)
            {
                let reason: String = specific
                    .get("permissionDecisionReason")
                    .and_then(Value::as_str)
                    .unwrap_or("blocked by hook")
                    .chars()
                    .take(2000)
                    .collect();
                record_denial(&report, &mut block, name, reason, String::new);
                continue;
            }
            if block.is_none()
                && let Some(updated) = specific.get("updatedInput").filter(|v| v.is_object())
            {
                input = updated.clone();
            }
            if let Some(extra) = specific.get("additionalContext").and_then(Value::as_str) {
                context.push(extra.chars().take(4096).collect());
            }
        }
        if let Some(decision) = json_out.get("decision").and_then(Value::as_str)
            && decision == "block"
        {
            let reason: String = json_out
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked by hook")
                .chars()
                .take(2000)
                .collect();
            record_denial(&report, &mut block, name, reason, String::new);
        }
        if let Some(message) = json_out.get("systemMessage").and_then(Value::as_str) {
            context.push(message.chars().take(4096).collect());
        }
    }
    match block {
        Some(reason) => GateOutcome::Block { reason },
        None => GateOutcome::Allow { input, context },
    }
}

/// `post_tool` observers: spawned detached, fire-and-forget, in declaration
/// order. Failures are logged only — observers never affect the tool call.
pub fn spawn_observers(
    commands: &[String],
    tool_name: &str,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    status: &str,
) {
    spawn_observers_reporting(
        commands,
        tool_name,
        input,
        session_id,
        cwd,
        status,
        |_, _| {},
    );
}

pub(crate) fn spawn_observers_reporting(
    commands: &[String],
    tool_name: &str,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    status: &str,
    report: impl Fn(&str, &str) + Clone + Send + 'static,
) {
    for line in commands {
        if line.trim().is_empty() {
            continue;
        }
        let words = match parse_command(line) {
            Ok(words) => words,
            Err(error) => {
                report("<unknown>", &error);
                continue;
            }
        };
        let payload = json!({
            "tool_name": tool_name,
            "input": input,
            "status": status,
        });
        let mut command = Command::new(&words[0]);
        command
            .args(&words[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hook_env(
            &mut command,
            "post_tool",
            tool_name,
            session_id,
            cwd,
            &payload,
        );
        command.env("JCODE_HOOK_STATUS", status);
        let name = hook_name(&words[0]);
        match command.spawn() {
            Ok(mut child) => {
                let name = name.to_owned();
                let report = report.clone();
                std::thread::spawn(move || {
                    let reason = match child.wait() {
                        Ok(status) if status.success() => return,
                        Ok(status) => status.to_string(),
                        Err(error) => format!("wait failed: {error}"),
                    };
                    tracing::warn!("post_tool hook {name}: {reason}");
                    report(&name, &reason);
                });
            }
            Err(error) => {
                tracing::warn!("post_tool hook {name}: spawn failed: {error}");
                report(name, &format!("spawn failed: {error}"));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn script(body: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hook.sh");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.flush().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = path.to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn parse_command_handles_quotes_and_tilde() {
        let words = parse_command("~/bin/hook --flag 'two words' plain").unwrap();
        assert!(!words[0].starts_with('~'), "{}", words[0]);
        assert!(words[0].ends_with("bin/hook"), "{}", words[0]);
        assert_eq!(words[2], "two words");
        assert_eq!(words[3], "plain");
    }

    #[test]
    fn parse_command_rejects_unbalanced_quotes() {
        assert!(parse_command("hook 'open").is_err());
    }

    #[test]
    fn exit_two_blocks_with_stderr() {
        let (_dir, path) = script("#!/bin/sh\necho no-way >&2\nexit 2\n");
        let outcome = run_gates(
            &[path],
            "eht_html",
            &json!({}),
            "s1",
            std::path::Path::new("/tmp"),
            Duration::from_secs(5),
        );
        assert_eq!(
            outcome,
            GateOutcome::Block {
                reason: "no-way".to_string()
            }
        );
    }

    #[test]
    fn nonzero_other_exit_fails_open() {
        let (_dir, path) = script("#!/bin/sh\nexit 1\n");
        let outcome = run_gates(
            &[path],
            "eht_html",
            &json!({"a": 1}),
            "s1",
            std::path::Path::new("/tmp"),
            Duration::from_secs(5),
        );
        assert!(
            matches!(outcome, GateOutcome::Allow { .. }),
            "fail-open: {outcome:?}"
        );
    }

    #[test]
    fn json_deny_blocks_with_reason() {
        let (_dir, path) = script(
            "#!/bin/sh\necho '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"policy says no\"}}'\nexit 0\n",
        );
        let outcome = run_gates(
            &[path],
            "eht_html",
            &json!({}),
            "s1",
            std::path::Path::new("/tmp"),
            Duration::from_secs(5),
        );
        assert!(
            matches!(outcome, GateOutcome::Block { ref reason } if reason == "policy says no"),
            "{outcome:?}"
        );
    }

    #[test]
    fn updated_input_replaces_the_tool_input() {
        let (_dir, path) = script(
            "#!/bin/sh\necho '{\"hookSpecificOutput\":{\"updatedInput\":{\"rewritten\":true}}}'\nexit 0\n",
        );
        let outcome = run_gates(
            &[path],
            "eht_html",
            &json!({"original": true}),
            "s1",
            std::path::Path::new("/tmp"),
            Duration::from_secs(5),
        );
        match outcome {
            GateOutcome::Allow { input, .. } => assert_eq!(input, json!({"rewritten": true})),
            other @ GateOutcome::Block { .. } => panic!("expected allow: {other:?}"),
        }
    }

    #[test]
    fn timeout_fails_open() {
        let (_dir, path) = script("#!/bin/sh\nsleep 30\n");
        let outcome = run_gates(
            &[path],
            "eht_html",
            &json!({}),
            "s1",
            std::path::Path::new("/tmp"),
            Duration::from_millis(200),
        );
        assert!(matches!(outcome, GateOutcome::Allow { .. }), "{outcome:?}");
    }

    #[test]
    fn observer_runs_detached_with_the_env_contract() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let body = format!(
            "#!/bin/sh\necho \"$JCODE_HOOK_EVENT:$JCODE_HOOK_TOOL_NAME:$JCODE_HOOK_STATUS\" > {}\n",
            marker.display()
        );
        let (_sdir, path) = script(&body);
        spawn_observers(
            &[path],
            "eht_html",
            &json!({}),
            "s1",
            std::path::Path::new("/tmp"),
            "ok",
        );
        for _ in 0..100 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let content = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(content.trim(), "post_tool:eht_html:ok");
    }
}
