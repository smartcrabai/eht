//! `eht login` / `eht logout` run as a user runs them, with a fake jcode CLI
//! for the authentication status and the fake harness as the runtime.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use eht::testharness::FakeHarness;

const KEY: &str = "sk-test-DO-NOT-PRINT";

struct Sandbox {
    dir: tempfile::TempDir,
    harness: FakeHarness,
    socket: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let jcode = dir.path().join("jcode");
        std::fs::write(
            &jcode,
            r#"#!/bin/sh
echo '{"any_available":true,"providers":[
  {"id":"claude","status":"available"},
  {"id":"openrouter","status":"available"},
  {"id":"openai-api","status":"not_configured"}]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&jcode, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("api.sock");
        let harness = FakeHarness::start_at(&socket);
        Self {
            dir,
            harness,
            socket,
        }
    }

    /// Whether `eht` succeeded, and everything it printed.
    fn eht(&self, args: &[&str], stdin: &str) -> (bool, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_eht"))
            .args(args)
            .env("HOME", self.dir.path())
            .env("JCODE_HOME", self.dir.path())
            .env("EHT_JCODE_BINARY", self.dir.path().join("jcode"))
            .env("JCODE_API_SOCKET", &self.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that exits without reading closes the pipe first.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let output = child.wait_with_output().unwrap();
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    fn changes(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let state = self.harness.state.lock().unwrap();
        (state.saved_keys.clone(), state.logouts.clone())
    }
}

#[test]
fn declining_a_confirmation_leaves_the_credential_store_alone() {
    let sandbox = Sandbox::new();
    for args in [["login", "openrouter"], ["logout", "claude"]] {
        for answer in ["n\n", "\n", ""] {
            let (ok, output) = sandbox.eht(&args, answer);
            assert!(!ok, "{output}");
            assert!(output.contains("credential store is shared"), "{output}");
        }
    }
    assert_eq!(sandbox.changes(), (vec![], vec![]));

    let (ok, output) = sandbox.eht(&["logout", "claude"], "y\n");
    assert!(ok, "{output}");
    assert!(output.contains("all of its accounts"), "{output}");
    let (_, logouts) = sandbox.changes();
    assert_eq!(logouts, [["claude", "confirm"]]);
}

#[test]
fn logout_points_at_the_token_backup_jcode_leaves_behind() {
    let sandbox = Sandbox::new();
    let backup = sandbox.dir.path().join("auth.bak");
    std::fs::write(&backup, "{}").unwrap();

    let (ok, output) = sandbox.eht(&["logout", "openrouter"], "y\n");
    assert!(ok && !output.contains("backup copy"), "{output}");

    let (ok, output) = sandbox.eht(&["logout", "claude"], "y\n");
    assert!(ok && output.contains(backup.to_str().unwrap()), "{output}");
    assert!(backup.exists());
}

#[test]
fn an_api_key_is_saved_without_ever_being_printed() {
    let sandbox = Sandbox::new();
    let (ok, output) = sandbox.eht(&["login", "openai-api"], &format!("{KEY}\n"));
    assert!(ok, "{output}");
    assert!(!output.contains(KEY), "{output}");
    assert_eq!(sandbox.changes().0, ["openai-api"]);

    sandbox.harness.state.lock().unwrap().refuse_api_key = true;
    let (ok, output) = sandbox.eht(&["login", "openai-api"], &format!("{KEY}\n"));
    assert!(!ok && output.contains("could not save"), "{output}");
    assert!(!output.contains(KEY), "{output}");
}

#[test]
fn logout_on_an_old_jcode_asks_for_an_update() {
    let sandbox = Sandbox::new();
    sandbox
        .harness
        .state
        .lock()
        .unwrap()
        .without_runtime_commands = true;
    let (ok, output) = sandbox.eht(&["logout", "openrouter"], "y\n");
    assert!(!ok, "{output}");
    assert!(output.contains("needs jcode 1.0.0 or later"), "{output}");
}
