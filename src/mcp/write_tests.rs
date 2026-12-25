#![allow(clippy::unwrap_used)]

use super::*;
use crate::mcp::tests::Fixture;

const USER: &str = "home/.jcode/mcp.json";
const PROJECT: &str = "ws/.mcp.json";

fn fixture() -> Fixture {
    Fixture::new("echo '[]'")
}

fn read(fixture: &Fixture, path: &str) -> String {
    std::fs::read_to_string(fixture.dir.path().join(path)).unwrap()
}

fn json_of(fixture: &Fixture, path: &str) -> Value {
    serde_json::from_str(&read(fixture, path)).unwrap()
}

fn exists(fixture: &Fixture, path: &str) -> bool {
    fixture.dir.path().join(path).exists()
}

fn added(fixture: &Fixture, line: &str) -> Result<String> {
    add(&fixture.env, &fixture.workspace, &parse_add(line).unwrap())
}

fn changed(fixture: &Fixture, name: &str, scope: Scope, what: Change) -> Result<String> {
    change(&fixture.env, &fixture.workspace, name, scope, what)
}

#[cfg(unix)]
fn mode(fixture: &Fixture, path: &str) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = std::fs::metadata(fixture.dir.path().join(path)).unwrap();
    metadata.permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn add_writes_only_jcodes_file_or_with_project_scope_the_workspaces() {
    let fixture = fixture();
    let claude = r#"{"mcpServers":{"c":{"command":"claude"}}}"#;
    fixture.write("home/.claude.json", claude);
    fixture.write("home/.claude/mcp.json", claude);

    let message = added(&fixture, "a -- npx -y @scope/server /tmp").unwrap();
    assert!(message.contains("Added MCP server `a`"), "{message}");
    assert!(message.ends_with(APPLIES), "{message}");
    assert_eq!(
        json_of(&fixture, USER),
        json!({"mcpServers": {"a": {"command": "npx", "args": ["-y", "@scope/server", "/tmp"]}}})
    );
    assert_eq!(mode(&fixture, USER), 0o600);
    assert!(!exists(&fixture, PROJECT));

    added(&fixture, "web --scope project --url https://h.example/mcp").unwrap();
    assert_eq!(
        json_of(&fixture, PROJECT),
        json!({"mcpServers": {"web": {"type": "http", "url": "https://h.example/mcp"}}})
    );
    assert_eq!(mode(&fixture, PROJECT), 0o600);
    assert_eq!(read(&fixture, "home/.claude.json"), claude);
    assert_eq!(read(&fixture, "home/.claude/mcp.json"), claude);
    assert!(!exists(&fixture, "ws/.jcode/mcp.json"));
}

#[test]
fn jcode_home_names_the_user_file() {
    let mut fixture = fixture();
    fixture.env.jcode_home = Some(fixture.dir.path().join("jh"));
    added(&fixture, "a -- c").unwrap();
    assert!(exists(&fixture, "jh/mcp.json"));
    assert!(!exists(&fixture, USER));
}

#[test]
fn what_a_change_does_not_touch_keeps_its_text_and_order() {
    let fixture = fixture();
    let other = r#"{"command": "z", "future": 123456789012345678901234567890,
      "nested": {"b": 1, "a": 2}}"#;
    fixture.write(
        USER,
        &format!(
            r#"{{"zeta": {{"keep": true}}, "servers": {{"z": {other}, "a": {{"command":"c","x-note":"n"}}}}, "alpha": 1}}"#
        ),
    );
    added(&fixture, "m -- c").unwrap();
    changed(&fixture, "a", Scope::User, Change::Disable).unwrap();
    let text = read(&fixture, USER);
    assert!(text.contains(other), "{text}");
    let at = |part: &str| text.find(part).unwrap();
    assert!(at("\"zeta\"") < at("\"servers\""), "{text}");
    assert!(at("\"servers\"") < at("\"alpha\""), "{text}");
    assert!(
        at("\"z\":") < at("\"a\":") && at("\"a\":") < at("\"m\":"),
        "{text}"
    );
    assert!(text.contains(r#""x-note": "n""#), "{text}");
    assert!(
        !text.contains("mcpServers"),
        "the file's own key is kept: {text}"
    );

    changed(&fixture, "m", Scope::User, Change::Remove).unwrap();
    let text = read(&fixture, USER);
    assert!(text.contains(other) && !text.contains("\"m\""), "{text}");
}

#[test]
fn a_file_that_does_not_parse_is_never_written() {
    for broken in [
        "{ not json",
        "",
        "[]",
        r#"{"mcpServers":{"a":{"command":1}}}"#,
        r#"{"servers":{},"mcpServers":{}}"#,
        r#"{"mcpServers":{"a":{"command":"c"}}} trailing"#,
    ] {
        let fixture = fixture();
        fixture.write(USER, broken);
        fixture.write(PROJECT, broken);
        for scope in ["user", "project"] {
            let error = added(&fixture, &format!("n --scope {scope} -- c")).unwrap_err();
            assert!(error.to_string().contains("is broken"), "{broken}: {error}");
        }
        for what in [Change::Remove, Change::Disable, Change::Enable] {
            assert!(
                changed(&fixture, "a", Scope::User, what).is_err(),
                "{broken}"
            );
        }
        assert_eq!(read(&fixture, USER), broken);
        assert_eq!(read(&fixture, PROJECT), broken);
    }
}

#[cfg(unix)]
#[test]
fn a_link_is_followed_only_within_its_directory() {
    use std::os::unix::fs::symlink;
    let original = r#"{"mcpServers":{}}"#;
    let fixture = fixture();
    fixture.write("outside.json", original);
    fixture.write("home/.jcode/inner.json", original);
    let project = fixture.workspace.join(".mcp.json");

    symlink(fixture.dir.path().join("outside.json"), &project).unwrap();
    let error = added(&fixture, "a --scope project -- c").unwrap_err();
    assert!(error.to_string().contains("leads out of"), "{error}");
    assert_eq!(read(&fixture, "outside.json"), original);

    std::fs::remove_file(&project).unwrap();
    symlink(fixture.dir.path().join("nowhere.json"), &project).unwrap();
    let error = added(&fixture, "a --scope project -- c").unwrap_err();
    assert!(error.to_string().contains("leads nowhere"), "{error}");
    assert!(!exists(&fixture, "nowhere.json"));

    let user = fixture.dir.path().join(USER);
    symlink("inner.json", &user).unwrap();
    added(&fixture, "a -- c").unwrap();
    assert!(std::fs::symlink_metadata(&user).unwrap().is_symlink());
    assert!(read(&fixture, "home/.jcode/inner.json").contains("\"a\""));
}

#[test]
fn a_secret_must_be_a_variable_and_no_refusal_shows_it() {
    const SECRET: &str = "hunter2-literal";
    for line in [
        format!("a --env API_KEY={SECRET} -- c"),
        format!("a --env my_token={SECRET} -- c"),
        format!("a --env DB_PASSWORD=x{SECRET} -- c"),
        format!("a --env CLIENT_SECRET=${{OK}}{SECRET} -- c"),
        format!("a --env API_KEY=${{OK:-{SECRET}}} -- c"),
        format!("a --env API_KEY=$SECRET_{SECRET} -- c"),
        "a --env API_KEY= -- c".to_string(),
        format!("a --header 'Authorization: Bearer {SECRET}' --url https://h/"),
        format!("a --header 'authorization: {SECRET} ${{OK}}' --url https://h/"),
        format!("a --header X-Api-Key:{SECRET} --url https://h/"),
    ] {
        let refusal = parse_add(&line).unwrap_err();
        assert!(refusal.contains("looks like a secret"), "{line}: {refusal}");
        assert!(!refusal.contains(SECRET), "{refusal}");
        assert!(!may_remember(&format!("add {line}")), "{line}");
    }
    for line in [
        "a --env API_KEY=${MY_KEY} -- c",
        "a --env API_KEY=${MY_KEY:-} -- c",
        "a --env TOKEN=${A}${B} -- c",
        "a --env LOG_LEVEL=debug -- c",
        "a --header 'Authorization: Bearer ${TOKEN}' --url https://h/",
        "a --header \"X-Trace: on\" --url https://h/",
    ] {
        assert!(parse_add(line).is_ok(), "{line}");
    }
    // Mistakes around a value do not echo it either.
    for line in [
        format!("a --env={SECRET} -- c"),
        format!("a --env {SECRET} -- c"),
        format!("a --header {SECRET} --url https://h/"),
        format!("a {SECRET}"),
        format!("a --url ftp://{SECRET}"),
        format!("a --env A='{SECRET} -- c"),
    ] {
        let refusal = parse_add(&line).unwrap_err();
        assert!(!refusal.contains(SECRET), "{line}: {refusal}");
    }
    let server = parse_add(&format!("a --env A={SECRET} -- c {SECRET}")).unwrap();
    assert!(!format!("{server:?}").contains(SECRET));
}

#[test]
fn added_values_are_stored_and_never_shown() {
    let fixture = fixture();
    let message = added(
        &fixture,
        "a --env MODE=plain-value --env API_KEY=${EHT_TEST_UNSET_VARIABLE} -- c arg-value",
    )
    .unwrap();
    assert!(
        message.contains("Warning: ${EHT_TEST_UNSET_VARIABLE} is not set"),
        "{message}"
    );
    for value in ["plain-value", "arg-value"] {
        assert!(!message.contains(value), "{message}");
    }
    assert_eq!(
        json_of(&fixture, USER)["mcpServers"]["a"]["env"],
        json!({"MODE": "plain-value", "API_KEY": "${EHT_TEST_UNSET_VARIABLE}"})
    );
    let message = added(
        &fixture,
        "b --header 'Authorization: Bearer ${PATH}' --url https://h/",
    )
    .unwrap();
    assert!(!message.contains("Warning"), "{message}");
    assert_eq!(
        json_of(&fixture, USER)["mcpServers"]["b"]["headers"],
        json!({"Authorization": "Bearer ${PATH}"})
    );
}

#[test]
fn a_name_or_an_argument_injects_neither_json_nor_flags() {
    for name in [
        "a\"b",
        "a}",
        "-rf",
        "--scope",
        ".hidden",
        "a/b",
        "a b",
        "é",
        &"x".repeat(65),
    ] {
        let line = format!("'{}' -- c", name.replace('\'', ""));
        assert!(parse_add(&line).is_err(), "{name}");
    }
    for line in [
        "a --url https://h/ -- c",
        "a --url 'https://h/ x'",
        "a --url -x",
        "a --env A=1 --url https://h/",
        "a --header A:1 -- c",
        "a -- -c",
        "a --",
        "a --scope claude -- c",
        "a --unknown -- c",
    ] {
        assert!(parse_add(line).is_err(), "{line}");
    }
    let fixture = fixture();
    added(
        &fixture,
        r#"a -- c '"},"b":{"command":"evil' --scope project "two words" -- ''"#,
    )
    .unwrap();
    assert_eq!(
        json_of(&fixture, USER),
        json!({"mcpServers": {"a": {"command": "c", "args":
            ["\"},\"b\":{\"command\":\"evil", "--scope", "project", "two words", "--", ""]}}})
    );
    assert!(!exists(&fixture, PROJECT));
}

#[test]
fn add_does_not_replace_an_entry_and_says_when_another_one_wins() {
    let fixture = fixture();
    added(&fixture, "a -- old").unwrap();
    let error = added(&fixture, "a -- new").unwrap_err();
    assert!(error.to_string().contains("already in"), "{error}");
    assert!(read(&fixture, USER).contains("old"));

    fixture.write(
        "home/.claude.json",
        r#"{"mcpServers":{"b":{"command":"claude"}}}"#,
    );
    let message = added(&fixture, "b -- mine").unwrap();
    assert!(message.contains("does not use it here"), "{message}");
    assert!(message.contains(".claude.json wins"), "{message}");
    // A local server is not displaced by a remote one, so this one is used.
    fixture.write(
        "home/.claude.json",
        r#"{"mcpServers":{"c":{"url":"https://h/"}}}"#,
    );
    let message = added(&fixture, "c -- mine").unwrap();
    assert!(!message.contains("does not use it"), "{message}");
}

#[test]
fn disable_and_enable_set_what_jcode_reads() {
    let fixture = fixture();
    fixture.write(
        USER,
        r#"{"servers":{"a":{"command":"c"},"b":{"command":"c","disabled":true,"enabled":false}}}"#,
    );
    let message = changed(&fixture, "a", Scope::User, Change::Disable).unwrap();
    assert!(message.starts_with("Disabled MCP server `a`"), "{message}");
    assert!(message.ends_with(APPLIES), "{message}");
    assert_eq!(json_of(&fixture, USER)["servers"]["a"]["enabled"], false);
    let message = changed(&fixture, "a", Scope::User, Change::Disable).unwrap();
    assert!(message.contains("already disabled"), "{message}");
    changed(&fixture, "a", Scope::User, Change::Enable).unwrap();
    assert_eq!(json_of(&fixture, USER)["servers"]["a"]["enabled"], true);

    changed(&fixture, "b", Scope::User, Change::Enable).unwrap();
    assert_eq!(
        json_of(&fixture, USER)["servers"]["b"],
        json!({"command": "c", "disabled": false, "enabled": true})
    );
}

#[test]
fn a_change_without_effect_or_of_a_read_only_file_is_refused() {
    let fixture = fixture();
    let user = r#"{"servers":{"shadowed":{"command":"c"}}}"#;
    fixture.write(USER, user);
    let claude = r#"{"mcpServers":{"shadowed":{"command":"d"},"theirs":{"command":"d"}}}"#;
    fixture.write("home/.claude.json", claude);
    let dot_jcode = r#"{"mcpServers":{"dot":{"command":"d"}}}"#;
    fixture.write("ws/.jcode/mcp.json", dot_jcode);
    fixture.write(PROJECT, r#"{"mcpServers":{"proj":{"command":"d"}}}"#);
    let project = read(&fixture, PROJECT);

    for what in [Change::Disable, Change::Enable] {
        let error = changed(&fixture, "shadowed", Scope::User, what).unwrap_err();
        assert!(error.to_string().contains("no effect"), "{error}");
    }
    for what in [Change::Remove, Change::Disable, Change::Enable] {
        for (name, why) in [
            ("theirs", ".claude.json, which EHT only reads"),
            ("dot", ".jcode/mcp.json, which EHT only reads"),
            ("proj", "add `--scope project`"),
            ("absent", "no MCP server `absent`"),
        ] {
            let error = changed(&fixture, name, Scope::User, what).unwrap_err();
            assert!(error.to_string().contains(why), "{name}: {error}");
        }
        let error = changed(&fixture, "shadowed", Scope::Project, what).unwrap_err();
        assert!(error.to_string().contains("only reads"), "{error}");
    }
    assert_eq!(read(&fixture, USER), user);
    assert_eq!(read(&fixture, "home/.claude.json"), claude);
    assert_eq!(read(&fixture, "ws/.jcode/mcp.json"), dot_jcode);
    assert_eq!(read(&fixture, PROJECT), project);

    changed(&fixture, "proj", Scope::Project, Change::Disable).unwrap();
    assert_eq!(
        json_of(&fixture, PROJECT)["mcpServers"]["proj"]["enabled"],
        false
    );
}

#[test]
fn remove_says_which_entry_jcode_uses_afterwards() {
    let fixture = fixture();
    added(&fixture, "a -- mine").unwrap();
    added(&fixture, "a --scope project -- theirs").unwrap();
    let message = changed(&fixture, "a", Scope::User, Change::Remove).unwrap();
    assert!(message.contains("still configured"), "{message}");
    assert!(message.contains("ws/.mcp.json"), "{message}");
    let message = changed(&fixture, "a", Scope::Project, Change::Remove).unwrap();
    assert!(!message.contains("still configured"), "{message}");
    assert_eq!(json_of(&fixture, PROJECT), json!({"mcpServers": {}}));
}

#[test]
fn only_refused_or_unknown_lines_stay_out_of_the_history() {
    for line in [
        "",
        "list",
        "remove a",
        "disable a --scope project",
        "add a -- c",
    ] {
        assert!(may_remember(line), "{line}");
    }
    for line in ["ad a --env KEY=v -- c", "add a --env KEY=v -- c"] {
        assert!(!may_remember(line), "{line}");
    }
}
