//! `/login`, `/logout` and `/auth` as a user drives them: keys go into the
//! model, the real workers run, and the screen is drawn. jcode is a fake CLI
//! (`EHT_JCODE_BINARY`) and [`FakeHarness`] is the runtime, in a second test
//! process with a temporary `HOME`. Nothing reaches a provider.
//!
//! The names of `tests/formal/tui_login.qnt`'s runs are in the comments.
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use super::auth_worker::AuthWorkers;
use super::model::{Action, Model};
use super::view::test_support::{rows, snapshot};
use super::{Event, handle_event};
use crate::testharness::FakeHarness;
use crate::types::VisibilitySettings;

const CHILD: &str = "EHT_TEST_LOGIN_CHILD";
const KEY: &str = "sk-test-DO-NOT-PRINT";
const CODE: &str = "code-DO-NOT-PRINT";

/// Behaves as `jcode auth status` and the scriptable `jcode login` do. Files in
/// its directory script it, and it records what it was asked.
const FAKE_JCODE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case "$*" in
  *"auth status"*)
    [ -f "$dir/status_fails" ] && exit 1
    cat "$dir/status.json"; exit 0 ;;
esac
provider= op=
while [ $# -gt 0 ]; do
  case "$1" in
    --provider) provider=$2; shift ;;
    --print-auth-url|--callback-url|--auth-code|--complete|--cancel) op=$1 ;;
  esac
  shift
done
echo "$provider $op" >> "$dir/calls"
done_() { echo "{\"status\":\"$1\",\"provider\":\"$provider\"}"; exit 0; }
pending() {
  echo "{\"status\":\"pending\",\"provider\":\"$provider\",\"auth_url\":\"$1\",\"input_kind\":\"$2\",\"expires_at_ms\":4102444800000$3}"
}
case "$op" in
  --print-auth-url)
    [ -f "$dir/begin_hangs" ] && exec sleep 60
    case "$provider" in
      claude) pending "https://example.invalid/authorize?client=eht" auth_code ;;
      openai) pending "https://example.invalid/authorize?state=st&redirect_uri=http%3A%2F%2Flocalhost%3A$(cat "$dir/port")%2Fcallback" callback_url ;;
      copilot) pending "https://example.invalid/device" complete ',"user_code":"ABCD-1234"' ;;
    esac ;;
  --auth-code|--callback-url)
    input=$(cat)
    [ -f "$dir/exchange_hangs" ] && exec sleep 60
    case "$input" in
      *bad*) echo "Token exchange failed for $input" >&2; exit 1 ;;
    esac
    done_ authenticated ;;
  --complete)
    while :; do
      [ -f "$dir/approve" ] && done_ authenticated
      [ -f "$dir/expire" ] && { echo "login state expired" >&2; exit 1; }
      sleep 0.02
    done ;;
  --cancel) done_ cancelled ;;
esac
"#;

/// Run `body` in a test process whose environment points at the fakes.
fn sandboxed(name: &str, body: fn(Tui)) {
    if let Some(dir) = std::env::var_os(CHILD) {
        body(Tui::new(PathBuf::from(dir)));
        return;
    }
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let jcode = dir.path().join("jcode");
    std::fs::write(&jcode, FAKE_JCODE).unwrap();
    std::fs::set_permissions(&jcode, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("tui::login_tests::{name}"),
            "--nocapture",
        ])
        .env(CHILD, dir.path())
        .env("HOME", dir.path())
        .env("JCODE_HOME", dir.path())
        .env("EHT_JCODE_BINARY", &jcode)
        .env("JCODE_API_SOCKET", dir.path().join("api.sock"))
        // Keeps `browser::open` from starting anything.
        .env("SSH_CONNECTION", "test")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Tui {
    model: Model,
    auth: AuthWorkers,
    harness: FakeHarness,
    dir: PathBuf,
}

impl Tui {
    /// A TUI whose Session has a turn running, so that an interrupt would show.
    fn new(dir: PathBuf) -> Self {
        let harness = FakeHarness::start_at(&dir.join("api.sock"));
        let mut model = Model::new("/w".into(), VisibilitySettings::default());
        model.apply_event(
            "sessions",
            &json!({"sessions": [{
                "id": "abcdef1234", "provider": "auto", "status": "running", "nativeRef": "n-1",
                "createdAt": "2026-12-19T00:00:00.000Z", "workspace": {"path": "/w"},
                "model": "m-1", "fastMode": false,
                "capabilities": {
                    "supportsNativePlanMode": false, "supportsMidSessionModelSwitch": true,
                    "supportsPerToolDisable": true, "supportsCustomToolApi": true,
                    "supportsPermissionCallback": false, "nativeSessionStoreVerified": true
                }
            }]}),
        );
        let tui = Self {
            model,
            auth: AuthWorkers::new(),
            harness,
            dir,
        };
        tui.status(&[]);
        tui
    }

    /// Providers with a stored credential; all others have none.
    fn status(&self, configured: &[&str]) {
        let providers: Vec<_> = ["claude", "openai", "openai-api", "copilot", "gemini"]
            .into_iter()
            .map(|id| {
                let status = if configured.contains(&id) {
                    "available"
                } else {
                    "not_configured"
                };
                json!({"id": id, "display_name": id, "status": status})
            })
            .collect();
        let report = json!({"any_available": true, "providers": providers});
        self.file("status.json", &report.to_string());
    }

    fn file(&self, name: &str, content: &str) {
        std::fs::write(self.dir.join(name), content).unwrap();
    }

    /// What the fake jcode was asked to do for a login.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn saved_keys(&self) -> Vec<String> {
        self.harness.state.lock().unwrap().saved_keys.clone()
    }

    fn logouts(&self) -> Vec<Vec<String>> {
        self.harness.state.lock().unwrap().logouts.clone()
    }

    fn auth_changes(&self) -> Vec<String> {
        self.harness.state.lock().unwrap().auth_changes.clone()
    }

    fn act(&mut self, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::Auth(action)) => self.auth.run(action),
            // Typing `/` asks for them; these tests have none.
            Some(Action::ListSkills {
                session_id,
                request,
                ..
            }) => self.model.apply_event(
                "tui.skills",
                &json!({"sessionId": session_id, "request": request, "skills": []}),
            ),
            Some(other) => panic!("a login must not ask for {other:?}"),
        }
    }

    fn press(&mut self, key: KeyEvent) {
        let (action, _) = handle_event(&mut self.model, Event::Key(key));
        self.act(action);
    }

    fn key(&mut self, code: KeyCode) {
        self.press(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn ctrl(&mut self, c: char) {
        self.press(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    fn line(&mut self, text: &str) {
        self.type_text(text);
        self.key(KeyCode::Enter);
    }

    fn paste(&mut self, text: &str) {
        handle_event(&mut self.model, Event::Paste(text.to_string()));
    }

    fn screen_at(&self, width: u16, height: u16) -> String {
        rows(&snapshot(&self.model, width, height)).join("\n")
    }

    fn screen(&self) -> String {
        self.screen_at(100, 40)
    }

    fn chat(&self) -> String {
        self.model
            .transcript("n-1")
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Fold worker reports until `done`.
    fn until(&mut self, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out\n{}\n{}",
                self.screen(),
                self.chat()
            );
            if let Some(event) = self.auth.recv_timeout(Duration::from_millis(10)) {
                let action = self.model.on_auth(event);
                self.act(action);
            }
        }
    }

    fn until_screen(&mut self, text: &str) {
        self.until(|tui| tui.screen().contains(text));
    }

    fn until_chat(&mut self, text: &str) {
        self.until(|tui| tui.chat().contains(text));
    }

    /// Wait for the fake jcode to have been asked `call`.
    fn until_called(&mut self, call: &str) {
        self.until(|tui| tui.calls().iter().any(|c| c == call));
    }

    /// Neither on screen, in the chat, nor recalled by the composer.
    fn assert_never_shown(&mut self, secret: &str) {
        assert!(!self.screen().contains(secret), "{}", self.screen());
        assert!(!self.chat().contains(secret), "{}", self.chat());
        assert!(!self.model.input.text().contains(secret));
        assert!(!format!("{:?}", self.model.notice).contains(secret));
        for _ in 0..20 {
            self.key(KeyCode::Up);
            assert!(!self.model.input.text().contains(secret));
        }
        self.model.input.clear();
    }
}

#[test]
fn the_list_logs_in_with_a_pasted_code() {
    sandboxed("the_list_logs_in_with_a_pasted_code", |mut tui| {
        // test_oauth
        tui.status(&["openai"]);
        tui.line("/login");
        tui.until_screen("(logged in)");
        assert!(!tui.screen().contains("Antigravity"), "{}", tui.screen());
        tui.type_text("claude");
        tui.key(KeyCode::Enter);
        tui.until_screen("Paste here (input hidden)");
        assert!(tui.screen().contains("https://example.invalid/authorize"));

        tui.paste(CODE);
        assert!(tui.screen().contains("entered, not shown"));
        assert!(!tui.screen().contains(CODE));
        tui.key(KeyCode::Enter);
        tui.until_chat("Logged in to Anthropic/Claude.");
        assert!(!tui.screen().contains("Log in to"), "{}", tui.screen());
        assert_eq!(tui.auth_changes(), ["claude"]);
        tui.assert_never_shown(CODE);
    });
}

#[test]
fn a_browser_redirect_completes_the_login() {
    sandboxed("a_browser_redirect_completes_the_login", |mut tui| {
        let port = {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            free.local_addr().unwrap().port()
        };
        tui.file("port", &port.to_string());
        tui.line("/login openai");
        tui.until_screen("Waiting for the browser");

        let mut browser = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            browser,
            "GET /callback?code={CODE}&state=st HTTP/1.1\r\nHost: localhost\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        browser.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

        tui.until_chat("Logged in to OpenAI.");
        tui.assert_never_shown(CODE);
    });
}

#[test]
fn a_device_code_login_shows_the_code_and_waits() {
    sandboxed("a_device_code_login_shows_the_code_and_waits", |mut tui| {
        // test_replace_device
        tui.status(&["copilot"]);
        tui.line("/login copilot");
        tui.until_screen("Continue? [y/N]");
        tui.key(KeyCode::Char('y'));
        tui.until_screen("Enter this code there: ABCD-1234");
        tui.until_screen("Waiting for approval");

        tui.ctrl('y');
        assert_eq!(
            tui.model.clipboard.as_deref(),
            Some("https://example.invalid/device")
        );

        tui.file("approve", "");
        tui.until_chat("Logged in to GitHub Copilot.");
    });
}

#[test]
fn an_expired_or_rejected_sign_in_says_why() {
    sandboxed("an_expired_or_rejected_sign_in_says_why", |mut tui| {
        // test_device_fail, by expiry
        tui.line("/login copilot");
        tui.until_screen("Waiting for approval");
        tui.file("expire", "");
        tui.until_chat("Login to GitHub Copilot failed: ");
        tui.until_chat("The pending sign-in expired");
        tui.until_called("copilot --cancel");

        // test_redirect_fail: jcode repeats the input in its error output.
        tui.line("/login claude");
        tui.until_screen("Paste here");
        tui.paste(&format!("bad-{CODE}"));
        tui.key(KeyCode::Enter);
        tui.until_chat("The provider rejected the authorization code");
        tui.assert_never_shown(CODE);
        assert_eq!(tui.auth_changes(), Vec::<String>::new());
    });
}

#[test]
fn replacing_a_login_is_asked_first_and_defaults_to_no() {
    sandboxed(
        "replacing_a_login_is_asked_first_and_defaults_to_no",
        |mut tui| {
            tui.status(&["claude"]);
            for decline in [KeyCode::Enter, KeyCode::Char('n'), KeyCode::Esc] {
                tui.line("/login claude");
                tui.until_screen("credential store is shared");
                tui.paste("y");
                tui.key(KeyCode::Char('x'));
                tui.key(decline);
                tui.until_chat("Cancelled; nothing changed");
                assert!(!tui.screen().contains("Continue?"));
            }
            assert_eq!(tui.calls(), Vec::<String>::new());

            // An unreadable status counts as logged in.
            tui.file("status_fails", "");
            tui.line("/login claude");
            tui.until_screen("Continue? [y/N]");
            tui.key(KeyCode::Char('y'));
            tui.until_screen("Paste here");
            assert_eq!(tui.calls(), ["claude --print-auth-url"]);
        },
    );
}

#[test]
fn esc_and_ctrl_c_cancel_the_login_and_never_the_turn() {
    sandboxed(
        "esc_and_ctrl_c_cancel_the_login_and_never_the_turn",
        |mut tui| {
            // test_cancel_list: `act` panics on an interrupt.
            tui.line("/login");
            tui.key(KeyCode::Esc);
            tui.until_chat("Cancelled; nothing changed");
            // Also from the composer, which the list leaves reachable.
            tui.line("/login");
            tui.key(KeyCode::Tab);
            tui.key(KeyCode::Esc);
            tui.line("/login");
            tui.ctrl('c');
            assert!(!tui.model.quit);
            tui.key(KeyCode::Char('x'));
            tui.model.input.clear();

            // test_cancel_url, and test_new_device
            for (provider, cancel) in [
                ("claude", KeyCode::Esc),
                ("claude", KeyCode::Null),
                ("copilot", KeyCode::Esc),
            ] {
                let _ = std::fs::remove_file(tui.dir.join("calls"));
                tui.line(&format!("/login {provider}"));
                tui.until_screen("Open this URL");
                if cancel == KeyCode::Null {
                    tui.ctrl('c');
                } else {
                    tui.key(cancel);
                }
                assert!(!tui.screen().contains("Open this URL"));
                tui.until_called(&format!("{provider} --cancel"));
                // A device login asks for the token from the start, so it may
                // already be stored.
                let outcome = if provider == "copilot" {
                    "Login cancelled. The sign-in may already have been saved; check `/auth`"
                } else {
                    "Login cancelled; nothing changed"
                };
                // The next login waits for this one's clean-up.
                tui.until(|tui| tui.model.auth_idle());
                assert!(tui.chat().ends_with(outcome), "{}", tui.chat());
                // Keys reach the composer again.
                tui.type_text("x");
                assert_eq!(tui.model.input.text(), "x");
                tui.model.input.clear();
            }

            // While jcode is still preparing the URL.
            tui.file("begin_hangs", "");
            let started = Instant::now();
            tui.line("/login claude");
            tui.until_screen("Requesting the sign-in URL");
            tui.until_called("claude --print-auth-url");
            tui.key(KeyCode::Esc);
            tui.until(|tui| {
                tui.chat()
                    .matches("Login cancelled; nothing changed")
                    .count()
                    >= 3
            });
            assert!(started.elapsed() < Duration::from_secs(15));
        },
    );
}

#[test]
fn cancelling_an_exchange_says_it_may_be_saved() {
    sandboxed("cancelling_an_exchange_says_it_may_be_saved", |mut tui| {
        // test_replace
        tui.status(&["claude"]);
        tui.file("exchange_hangs", "");
        tui.line("/login claude");
        tui.until_screen("Continue?");
        tui.key(KeyCode::Char('y'));
        tui.until_screen("Paste here");
        tui.paste(CODE);
        tui.key(KeyCode::Enter);
        tui.until_called("claude --auth-code");
        tui.key(KeyCode::Esc);
        tui.until_chat("The sign-in may already have been saved; check `/auth`");
        tui.assert_never_shown(CODE);
    });
}

#[test]
fn one_login_at_a_time_and_quitting_cancels_it() {
    sandboxed("one_login_at_a_time_and_quitting_cancels_it", |mut tui| {
        tui.line("/login claude");
        tui.until_screen("Paste here");
        // The composer is out of reach: this is hidden input.
        for tab in [KeyCode::Tab, KeyCode::BackTab] {
            tui.key(tab);
            tui.type_text(KEY);
            assert!(tui.model.input.is_empty(), "{}", tui.model.input.text());
        }
        tui.ctrl('u');
        assert_eq!(tui.calls(), ["claude --print-auth-url"]);

        tui.ctrl('c');
        tui.ctrl('c');
        assert!(tui.model.quit);
        tui.auth.shutdown();
        assert!(
            tui.calls().contains(&"claude --cancel".to_string()),
            "{:?}",
            tui.calls()
        );
    });
}

#[test]
fn an_api_key_reaches_only_jcode() {
    sandboxed("an_api_key_reaches_only_jcode", |mut tui| {
        // test_cancel_confirm, test_replace_key
        tui.status(&["openai-api"]);
        tui.line("/login openai-api");
        tui.until_screen("Continue?");
        tui.key(KeyCode::Esc);
        assert_eq!(tui.saved_keys(), Vec::<String>::new());

        // test_key_saved, typed and then pasted
        tui.status(&[]);
        tui.line("/login openai-api");
        tui.until_screen("API key (input hidden):");
        tui.type_text(KEY);
        assert!(tui.screen().contains("entered, not shown"));
        assert!(!tui.screen().contains(KEY));
        tui.ctrl('u');
        assert!(!tui.screen().contains("entered, not shown"));
        // An empty Enter keeps waiting.
        tui.key(KeyCode::Enter);
        tui.paste(&format!(" {KEY}\n"));
        tui.key(KeyCode::Enter);
        tui.until_chat("Saved the API key for OpenAI API.");
        assert_eq!(tui.saved_keys(), ["openai-api"]);
        assert_eq!(tui.auth_changes(), ["openai-api"]);
        tui.assert_never_shown(KEY);

        // test_new_key: the runtime's error repeats the key.
        tui.harness.state.lock().unwrap().refuse_api_key = true;
        tui.line("/login openai-api");
        tui.until_screen("API key (input hidden):");
        tui.paste(KEY);
        tui.key(KeyCode::Enter);
        tui.until_chat("could not save the API key");
        tui.assert_never_shown(KEY);
    });
}

#[test]
fn a_key_typed_as_an_argument_is_not_repeated_or_remembered() {
    sandboxed(
        "a_key_typed_as_an_argument_is_not_repeated_or_remembered",
        |mut tui| {
            for command in [
                format!("/login {KEY}"),
                format!("/login openai-api {KEY}"),
                format!("/login openai-api\t{KEY}"),
                format!("/Login {KEY}"),
                format!("/logn {KEY}"),
                format!("/logni {KEY}"),
                format!("/lgoin {KEY}"),
                format!("/sginin {KEY}"),
                format!("/sginin openai-api {KEY}"),
                format!("/logout {KEY}"),
                format!("/auth {KEY}"),
                format!("  /login   {KEY}  "),
            ] {
                tui.line(&command);
                // `/logout <name>` asks jcode which names it knows.
                tui.until(|tui| !tui.screen().contains("Checking the current login"));
                tui.assert_never_shown(KEY);
            }
            assert!(
                tui.chat().contains("unsupported provider"),
                "{}",
                tui.chat()
            );
            for unknown in ["/lgoin", "/sginin"] {
                let report = format!("Unknown command {unknown} · /help");
                assert!(tui.chat().contains(&report), "{}", tui.chat());
            }
            assert_eq!(tui.saved_keys(), Vec::<String>::new());
            assert_eq!(tui.logouts(), Vec::<Vec<String>>::new());

            // A command without a secret is recalled as usual.
            tui.line("/auth");
            tui.key(KeyCode::Up);
            assert_eq!(tui.model.input.text(), "/auth");
        },
    );
}

#[test]
fn logout_asks_first_and_refuses_as_the_command_does() {
    sandboxed(
        "logout_asks_first_and_refuses_as_the_command_does",
        |mut tui| {
            tui.status(&["claude", "gemini"]);
            std::fs::write(tui.dir.join("auth.bak"), "{}").unwrap();

            // test_logout_cancel
            tui.line("/logout claude");
            tui.until_screen("all of its accounts");
            tui.key(KeyCode::Enter);
            tui.until_chat("Cancelled; nothing changed");
            assert_eq!(tui.logouts(), Vec::<Vec<String>>::new());

            // test_logout, chosen from the list of what can be removed
            tui.line("/logout");
            tui.until_screen("(logged in)");
            assert!(!tui.screen().contains("gemini"), "{}", tui.screen());
            tui.key(KeyCode::Enter);
            tui.until_screen("Log out of claude?");
            tui.key(KeyCode::Char('y'));
            tui.until_chat("credential removed");
            tui.until_chat("backup copy");
            assert_eq!(tui.logouts(), [["claude", "confirm"]]);
            assert_eq!(tui.auth_changes(), ["claude"]);

            tui.line("/logout gemini");
            assert!(tui.chat().contains("jcode has no way to remove the gemini"));
            tui.until(|tui| !tui.screen().contains("Log out of"));

            tui.line("/logout nosuch");
            tui.until_chat("unknown provider; see `/auth`");
        },
    );
}

#[test]
fn auth_shows_the_status_in_the_chat() {
    sandboxed("auth_shows_the_status_in_the_chat", |mut tui| {
        tui.line("/auth");
        tui.until_chat("Not logged in to any provider. Run: /login");
        tui.status(&["claude"]);
        tui.line("/auth");
        tui.until_chat("claude               available    claude");
    });
}

#[test]
fn the_panel_fits_a_narrow_terminal_and_keeps_the_keys() {
    sandboxed(
        "the_panel_fits_a_narrow_terminal_and_keeps_the_keys",
        |mut tui| {
            tui.line("/login claude");
            tui.until_screen("Paste here");
            let screen = tui.screen_at(46, 24);
            for text in [
                "Log in to Anthropic/Claude",
                "Paste here (input hidden)",
                "Esc cancel",
                "Login in progress",
            ] {
                assert!(screen.contains(text), "{text}\n{screen}");
            }
            // A permission request must not take the keys being typed.
            tui.model.apply_event(
                "tool.question",
                &json!({"requestId": "q", "sessionRef": "n-1", "question": "Run it?",
                        "options": ["Allow", "Deny"], "permission": true}),
            );
            tui.type_text("1");
            assert_eq!(tui.model.questions.len(), 1);
            assert!(tui.screen().contains("Tab to answer"), "{}", tui.screen());
            tui.key(KeyCode::Esc);
        },
    );
}

#[test]
fn a_login_that_ends_while_typing_keeps_the_keys() {
    sandboxed(
        "a_login_that_ends_while_typing_keeps_the_keys",
        |mut tui| {
            tui.line("/login claude");
            tui.until_screen("Paste here");
            tui.type_text("half-typed");
            // The flow ends on its own while the field holds something.
            tui.model.on_auth(super::model::login::AuthEvent::Finished {
                id: 1,
                messages: vec![super::model::login::Message::Failure("boom".into())],
            });
            tui.type_text("-rest");
            assert!(tui.model.input.is_empty());
            assert!(tui.screen().contains("Esc close"), "{}", tui.screen());
            tui.key(KeyCode::Esc);
            assert!(!tui.screen().contains("Esc close"));
            tui.assert_never_shown("half-typed");
            tui.auth.shutdown();
        },
    );
}

#[test]
fn closing_a_pane_or_pasting_into_the_list_shows_no_key() {
    sandboxed(
        "closing_a_pane_or_pasting_into_the_list_shows_no_key",
        |mut tui| {
            tui.line("/login");
            tui.until_screen("OpenAI API");
            tui.paste(KEY);
            tui.assert_never_shown(KEY);
            tui.key(KeyCode::Esc);

            // Closing the workflows pane must not hand the composer to the keys.
            tui.model.workflows.open = true;
            tui.line("/login openai-api");
            tui.until_screen("API key (input hidden):");
            tui.key(KeyCode::Tab);
            tui.key(KeyCode::Esc);
            assert!(!tui.model.workflows.open);
            tui.type_text(KEY);
            assert!(tui.model.input.is_empty());
            assert!(!tui.screen().contains(KEY), "{}", tui.screen());
            tui.key(KeyCode::Esc);
        },
    );
}

#[test]
fn a_login_needs_no_session() {
    sandboxed("a_login_needs_no_session", |mut tui| {
        tui.model = Model::new("/w".into(), VisibilitySettings::default());
        tui.line("/login openai-api");
        tui.until_screen("API key (input hidden):");
        tui.paste(KEY);
        tui.key(KeyCode::Enter);
        tui.until_screen("Saved the API key for OpenAI API.");
        assert!(!tui.screen().contains(KEY));
    });
}
