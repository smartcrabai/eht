//! Folder trust (ADR-0029). jcode starts the MCP servers of a session's working
//! directory without asking, and EHT runs the hook and finish commands of
//! `.eht/config.yaml`. A folder that has any of them is opened only after the
//! user approved exactly this content.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal as _, Read as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::config::{self, Config};

/// The project files jcode reads MCP servers from.
const MCP_FILES: [&str; 3] = [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"];
const CONFIG_FILE: &str = ".eht/config.yaml";
const RECORD_FILE: &str = "trust.json";
const MAX_FILE_BYTES: u64 = 1 << 20;

/// One reading of a folder's gated files.
pub struct Folder {
    /// As EHT and jcode use it.
    path: PathBuf,
    digest: String,
    /// What would run, ready for the terminal. Empty when nothing would.
    entries: Vec<String>,
    /// Files that hold no server because they do not parse.
    warnings: Vec<String>,
    /// The folder's config, parsed from the very bytes behind `digest`. An
    /// invalid one runs nothing, and is an error for whoever needs it.
    config: Result<Config>,
}

/// `None` when there is no such file.
fn read_gated(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a pipe must not wait for a writer.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let refuse = || format!("cannot open the folder: reading {}", printable_path(path));
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(anyhow!(error).context(refuse())),
    };
    if !file.metadata().with_context(refuse)?.is_file() {
        bail!("{}: not a regular file", refuse());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(refuse)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("{}: larger than 1 MiB", refuse());
    }
    Ok(Some(bytes))
}

/// Reads the gated files of `workspace` once.
///
/// # Errors
///
/// Returns an error when one of them exists and cannot be read or is larger
/// than 1 MiB.
pub fn inspect(workspace: &Path) -> Result<Folder> {
    let path = crate::session::normalize(workspace);
    let mut hash = Sha256::new();
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut config = Ok(Config::default());
    for name in MCP_FILES.into_iter().chain([CONFIG_FILE]) {
        let file = path.join(name);
        let Some(bytes) = read_gated(&file)? else {
            continue;
        };
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
        if name == CONFIG_FILE {
            config = String::from_utf8(bytes)
                .map_err(|_| anyhow!("{} is not UTF-8", file.display()))
                .and_then(|raw| config::parse(&file, &raw));
            if let Ok(config) = &config {
                command_entries(config, &mut entries);
            }
        } else if let Ok(servers) = serde_json::from_slice::<McpFile>(&bytes) {
            for (server, entry) in servers.servers.iter().chain(&servers.mcp_servers) {
                entries.push(server_entry(name, server, entry));
            }
        } else {
            warnings.push(format!(
                "{name} is not a valid MCP config; no server is read from it"
            ));
        }
    }
    let digest = hex(&hash.finalize());
    Ok(Folder {
        path,
        digest,
        entries,
        warnings,
        config,
    })
}

/// Whether a session or a turn may start in `workspace` now.
///
/// # Errors
///
/// As [`inspect`], and when the folder has commands that are not approved.
pub fn require(state_root: &Path, workspace: &Path) -> Result<()> {
    checked(state_root, workspace).map(drop)
}

/// The folder's config, if it may be used now.
///
/// # Errors
///
/// As [`require`], and when the config file is invalid.
pub fn require_config(state_root: &Path, workspace: &Path) -> Result<Config> {
    checked(state_root, workspace)?.config
}

fn checked(state_root: &Path, workspace: &Path) -> Result<Folder> {
    let folder = inspect(workspace)?;
    if !folder.entries.is_empty() && !is_approved(state_root, &folder) {
        let path = printable_path(&folder.path);
        bail!(
            "{path} has commands that you have not approved, or they changed. Quit eht and run \
             `eht {path}` to review them"
        );
    }
    Ok(folder)
}

/// The check before EHT starts: asks on the terminal when `workspace` has
/// commands that are not approved.
///
/// # Errors
///
/// As [`inspect`], and when the user does not approve or cannot be asked.
pub fn confirm_at_terminal(workspace: &Path) -> Result<()> {
    let root = crate::dirs::state_root();
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    confirm(
        root.as_deref(),
        &inspect(workspace)?,
        interactive,
        &mut io::stdin().lock(),
        &mut io::stderr(),
    )
}

fn confirm(
    state_root: Option<&Path>,
    folder: &Folder,
    interactive: bool,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    for warning in &folder.warnings {
        writeln!(out, "eht: {warning}")?;
    }
    if folder.entries.is_empty() {
        return Ok(());
    }
    let root =
        state_root.ok_or_else(|| anyhow!("no state directory: set HOME or XDG_STATE_HOME"))?;
    if is_approved(root, folder) {
        return Ok(());
    }
    let path = printable_path(&folder.path);
    writeln!(out, "eht: {path} wants to run commands on this computer:\n")?;
    for entry in &folder.entries {
        writeln!(out, "{entry}")?;
    }
    writeln!(
        out,
        "Entries: {}. They run with your permissions and environment, without asking again. \
         Continue only if you trust this folder.",
        folder.entries.len()
    )?;
    if !interactive {
        bail!("not opening {path}: run eht in a terminal to review its commands");
    }
    write!(out, "Trust this folder? [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("not opening {path}: you did not approve its commands. Nothing was started");
    }
    approve(root, folder)
}

#[derive(Default, Deserialize, serde::Serialize)]
struct Record {
    /// Canonical workspace path to the SHA-256 of its approved content.
    workspaces: BTreeMap<String, String>,
}

/// Anything wrong with the file means that nothing is trusted.
fn read_record(state_root: &Path) -> Record {
    let path = state_root.join(RECORD_FILE);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Record::default();
    }
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn record_key(folder: &Folder) -> Option<String> {
    std::fs::canonicalize(&folder.path)
        .ok()?
        .into_os_string()
        .into_string()
        .ok()
}

fn is_approved(state_root: &Path, folder: &Folder) -> bool {
    record_key(folder)
        .is_some_and(|key| read_record(state_root).workspaces.get(&key) == Some(&folder.digest))
}

fn approve(state_root: &Path, folder: &Folder) -> Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = record_key(folder).ok_or_else(|| {
        anyhow!(
            "cannot record the approval of {}",
            printable_path(&folder.path)
        )
    })?;
    let mut record = read_record(state_root);
    record.workspaces.insert(key, folder.digest.clone());
    std::fs::create_dir_all(state_root)?;
    // Created owner-only, and renamed over the old record.
    let mut file = tempfile::NamedTempFile::new_in(state_root)?;
    file.write_all(&serde_json::to_vec_pretty(&record)?)?;
    file.persist(state_root.join(RECORD_FILE))?;
    Ok(())
}

/// Approves a test's workspace as it is now; a broken config stays refused.
#[cfg(test)]
pub(crate) fn trust_for_tests(workspace: &Path) {
    if let Ok(folder) = inspect(workspace) {
        #[allow(clippy::unwrap_used)]
        approve(&crate::dirs::test_state_root(), &folder).unwrap();
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// jcode's `McpConfig`, only looser: whatever jcode starts must parse here. It
/// is derived the same way, so that the array forms serde accepts for a struct
/// are accepted too.
#[derive(Deserialize)]
struct McpFile {
    #[serde(default)]
    servers: BTreeMap<String, McpServer>,
    #[serde(default, rename = "mcpServers")]
    mcp_servers: BTreeMap<String, McpServer>,
}

/// In jcode's field order, which is what the array form goes by.
#[derive(Deserialize)]
#[expect(dead_code, reason = "the unread fields hold their place in the order")]
struct McpServer {
    #[serde(default)]
    command: Option<Box<RawValue>>,
    #[serde(default)]
    args: Option<Box<RawValue>>,
    #[serde(default)]
    env: Option<Box<RawValue>>,
    #[serde(default)]
    shared: IgnoredAny,
    #[serde(rename = "type", default)]
    transport: IgnoredAny,
    #[serde(default)]
    url: Option<Box<RawValue>>,
    #[serde(default)]
    headers: Option<Box<RawValue>>,
    #[serde(default)]
    enabled: IgnoredAny,
    #[serde(default)]
    disabled: IgnoredAny,
    #[serde(default)]
    timeout_secs: IgnoredAny,
}

fn value_of(raw: Option<&RawValue>) -> Option<Value> {
    raw.map(|raw| {
        serde_json::from_str(raw.get()).unwrap_or_else(|_| Value::String(raw.get().to_string()))
    })
}

fn text_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

fn server_entry(file: &str, name: &str, server: &McpServer) -> String {
    let mut out = format!("  {file}: MCP server {}\n", quoted(name));
    let mut texts = Vec::new();
    let command = value_of(server.command.as_deref()).map(|value| text_of(&value));
    let args: Vec<String> = match value_of(server.args.as_deref()) {
        Some(Value::Array(args)) => args.iter().map(text_of).collect(),
        Some(other) => vec![text_of(&other)],
        None => Vec::new(),
    };
    if command.is_some() || !args.is_empty() {
        texts.extend(command.iter().chain(&args).cloned());
        let words: Vec<String> = command
            .iter()
            .cloned()
            .chain(mask_words(&args))
            .map(|word| quoted(&word))
            .collect();
        let _ = writeln!(out, "    command: {}", words.join(" "));
    }
    if let Some(url) = value_of(server.url.as_deref()).map(|value| text_of(&value)) {
        let _ = writeln!(out, "    url: {}", quoted(&mask_url(&url)));
        texts.push(url);
    }
    for (label, raw) in [("env", &server.env), ("headers", &server.headers)] {
        match value_of(raw.as_deref()) {
            Some(Value::Object(map)) if !map.is_empty() => {
                let names: Vec<String> = map
                    .keys()
                    .map(|key| format!("{}=***", quoted(key)))
                    .collect();
                let _ = writeln!(out, "    {label}: {}", names.join(" "));
                texts.extend(map.values().map(text_of));
            }
            Some(Value::Object(_) | Value::Null) | None => {}
            Some(other) => {
                let _ = writeln!(out, "    {label}: ***");
                texts.push(text_of(&other));
            }
        }
    }
    references_line(&texts, &mut out);
    out
}

fn command_entries(config: &Config, entries: &mut Vec<String>) {
    let groups = [
        ("hooks.pre_tool", config.hooks.pre_tool.lines()),
        ("hooks.post_tool", config.hooks.post_tool.lines()),
        (
            "modes.finish",
            config.modes.finish.clone().unwrap_or_default(),
        ),
    ];
    for (key, lines) in groups {
        for line in lines.into_iter().filter(|line| !line.trim().is_empty()) {
            let mut out = format!(
                "  {CONFIG_FILE}: {key}\n    command: {}\n",
                quoted(&mask_line(&line))
            );
            references_line(std::slice::from_ref(&line), &mut out);
            entries.push(out);
        }
    }
}

/// Every `${VAR}` and `${VAR:-default}`, which jcode or a shell expands.
fn references_line(texts: &[String], out: &mut String) {
    let names: BTreeSet<String> = texts
        .iter()
        .flat_map(|text| text.split("${").skip(1))
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .map(|name| format!("${{{name}}}"))
        .collect();
    if !names.is_empty() {
        let names: Vec<String> = names.into_iter().collect();
        let _ = writeln!(
            out,
            "    reads your environment variables: {}",
            names.join(" ")
        );
    }
}

fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["key", "token", "secret", "passw", "pwd", "auth", "cred"]
        .iter()
        .any(|part| name.contains(part))
}

/// `value` as `***`, unless it could be more than a plain value: a script or a
/// variable reference must stay visible.
fn masked(value: &str) -> Option<&'static str> {
    let inner = ['"', '\'']
        .iter()
        .find_map(|&quote| value.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(value);
    let plain = !inner.is_empty()
        && !inner
            .chars()
            .any(|c| c.is_whitespace() || ";|&$(){}<>`'\"\\".contains(c));
    plain.then_some("***")
}

/// `NAME=value` with a secret-looking name.
fn mask_assignment(word: &str) -> Option<String> {
    let (name, value) = word.split_once('=')?;
    let is_name = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (is_name && secret_name(name))
        .then(|| masked(value))
        .flatten()
        .map(|stars| format!("{name}={stars}"))
}

/// Hides `--token x`, `--api-key=x`, `KEY=x` and credentials in URLs.
fn mask_words<S: AsRef<str>>(words: &[S]) -> Vec<String> {
    let mut after_flag = false;
    words
        .iter()
        .map(|word| {
            let word = word.as_ref();
            let hide = std::mem::replace(
                &mut after_flag,
                word.starts_with('-') && !word.contains('=') && secret_name(word),
            );
            if hide
                && !word.starts_with('-')
                && let Some(stars) = masked(word)
            {
                return stars.to_string();
            }
            mask_assignment(word).unwrap_or_else(|| mask_url(word))
        })
        .collect()
}

/// [`mask_words`] on a command line, keeping its spacing.
fn mask_line(line: &str) -> String {
    let pieces: Vec<&str> = line.split_inclusive(char::is_whitespace).collect();
    let words: Vec<&str> = pieces
        .iter()
        .map(|piece| piece.trim_end())
        .filter(|word| !word.is_empty())
        .collect();
    let mut shown = mask_words(&words).into_iter();
    pieces
        .iter()
        .map(|piece| {
            let word = piece.trim_end();
            if word.is_empty() {
                (*piece).to_string()
            } else {
                shown.next().unwrap_or_default() + &piece[word.len()..]
            }
        })
        .collect()
}

/// Hides the user info and secret-looking query values of one URL.
fn mask_url(url: &str) -> String {
    if url.contains(char::is_whitespace) {
        return url.to_string();
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // A backslash ends the host as `/` does.
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let authority = authority
        .rsplit_once('@')
        .map_or_else(|| authority.to_string(), |(_, host)| format!("***@{host}"));
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let query: Vec<String> = query
                .split('&')
                .map(|pair| mask_assignment(pair).unwrap_or_else(|| pair.to_string()))
                .collect();
            format!("{path}?{}", query.join("&"))
        }
        None => tail.to_string(),
    };
    format!("{scheme}://{authority}{tail}")
}

/// Untrusted text for the terminal: control characters, ANSI sequences,
/// invisible and direction-changing characters are spelled out.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let hidden = c.is_control()
            || (c.is_whitespace() && c != ' ')
            || matches!(c,
                '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
                | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
                | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}');
        if hidden || c == '\\' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", printable(text).replace('"', "\\\""))
}

fn printable_path(path: &Path) -> String {
    printable(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    struct Fixture {
        workspace: tempfile::TempDir,
        state: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                workspace: tempfile::tempdir().unwrap(),
                state: tempfile::tempdir().unwrap(),
            }
        }

        fn write(&self, name: &str, body: &str) {
            let path = self.workspace.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        fn ask(&self, interactive: bool, answer: &str) -> (Result<()>, String) {
            let mut out = Vec::new();
            let result = inspect(self.workspace.path()).and_then(|folder| {
                confirm(
                    Some(self.state.path()),
                    &folder,
                    interactive,
                    &mut answer.as_bytes(),
                    &mut out,
                )
            });
            (result, String::from_utf8(out).unwrap())
        }

        fn allowed(&self) -> bool {
            require(self.state.path(), self.workspace.path()).is_ok()
        }
    }

    const SERVER: &str = r#"{"mcpServers":{"a":{"command":"run-me"}}}"#;

    #[test]
    fn nothing_to_run_asks_nothing() {
        let f = Fixture::new();
        f.write(".mcp.json", r#"{"mcpServers":{}}"#);
        f.write(".eht/config.yaml", "models:\n  default: x\n");
        let (result, out) = f.ask(false, "");
        result.unwrap();
        assert_eq!(out, "");
        assert!(f.allowed());
        assert!(!f.state.path().join(RECORD_FILE).exists());
    }

    #[test]
    fn approval_is_remembered_until_any_gated_file_changes() {
        let f = Fixture::new();
        f.write(".mcp.json", SERVER);
        assert!(!f.allowed());
        f.ask(true, "y\n").0.unwrap();
        assert!(f.allowed());
        let (result, out) = f.ask(false, "");
        result.unwrap();
        assert_eq!(out, "");
        for (name, body) in [
            (".mcp.json", r#"{"mcpServers":{"a":{"command":"other"}}}"#),
            (".jcode/mcp.json", SERVER),
            (".claude/mcp.json", "{}"),
            (".eht/config.yaml", "models:\n  default: x\n"),
        ] {
            f.write(name, body);
            assert!(!f.allowed(), "{name}");
            f.ask(true, "yes\n").0.unwrap();
            assert!(f.allowed(), "{name}");
        }
    }

    #[test]
    fn anything_but_yes_refuses_and_records_nothing() {
        let f = Fixture::new();
        f.write(".mcp.json", SERVER);
        for (interactive, answer) in [
            (true, "n\n"),
            (true, "\n"),
            (true, ""),
            (true, "nope\n"),
            (false, "y\n"),
        ] {
            let (result, out) = f.ask(interactive, answer);
            assert!(result.is_err(), "{interactive} {answer:?}");
            assert!(out.contains("run-me"), "{out}");
        }
        assert!(!f.state.path().join(RECORD_FILE).exists());
    }

    #[test]
    fn a_damaged_or_linked_record_trusts_nothing() {
        let f = Fixture::new();
        f.write(".mcp.json", SERVER);
        f.ask(true, "y\n").0.unwrap();
        let record = f.state.path().join(RECORD_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&record).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let elsewhere = f.state.path().join("elsewhere");
            std::fs::rename(&record, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &record).unwrap();
            assert!(!f.allowed());
            std::fs::remove_file(&record).unwrap();
        }
        std::fs::write(&record, "{\"workspaces\":").unwrap();
        assert!(!f.allowed());
        f.ask(true, "y\n").0.unwrap();
        assert!(f.allowed());
    }

    #[test]
    fn commands_of_every_source_are_listed_with_secrets_masked() {
        let f = Fixture::new();
        f.write(
            ".jcode/mcp.json",
            r#"{"servers":{"off":{"disabled":true,"command":"srv","args":["--token","t0p","--api-key=k3y","DB_PASSWORD=pw","-x","LD_PRELOAD=./e.so"],"env":{"API":"literal-env","B":"${HOME_SECRET:-d}"}}}}"#,
        );
        f.write(
            ".claude/mcp.json",
            r#"{"mcpServers":{"web":{"url":"https://u:hunter2@host.example/p?api_key=q3&x=${AWS_KEY}","headers":{"Authorization":"Bearer literal-header"}}}}"#,
        );
        f.write(
            ".eht/config.yaml",
            "hooks:\n  pre_tool: guard --secret s3 ${GH_TOKEN}\n  post_tool: [note]\nmodes:\n  finish: ['TOKEN=abc make test']\n",
        );
        let (_, out) = f.ask(false, "");
        for shown in [
            "MCP server \"off\"",
            "\"srv\" \"--token\" \"***\" \"--api-key=***\" \"DB_PASSWORD=***\" \"-x\" \"LD_PRELOAD=./e.so\"",
            "env: \"API\"=*** \"B\"=***",
            "${HOME_SECRET}",
            "https://***@host.example/p?api_key=***&x=${AWS_KEY}",
            "${AWS_KEY}",
            "headers: \"Authorization\"=***",
            "guard --secret *** ${GH_TOKEN}",
            "${GH_TOKEN}",
            "hooks.post_tool",
            "TOKEN=*** make test",
            "Entries: 5.",
        ] {
            assert!(out.contains(shown), "{shown}: {out}");
        }
        for hidden in [
            "t0p",
            "k3y",
            "=pw",
            "literal-env",
            "literal-header",
            "hunter2",
            "q3",
            "s3",
            "abc",
        ] {
            assert!(!out.contains(hidden), "{hidden}: {out}");
        }
    }

    #[test]
    fn masking_never_hides_a_script() {
        for words in [
            ["--token", "a;rm -rf ."],
            ["--auth", "$(id)"],
            ["-c", "TOKEN=x curl example.com"],
            ["API_KEY=$(id)", "x"],
        ] {
            assert_eq!(mask_words(&words), words);
        }
        assert_eq!(
            mask_url(r"https://evil.example\@good.example/"),
            r"https://evil.example\@good.example/"
        );
    }

    #[test]
    fn control_characters_and_ansi_are_escaped_and_nothing_is_cut() {
        let f = Fixture::new();
        let long = "z".repeat(20_000);
        f.write(
            ".mcp.json",
            &format!(
                r#"{{"mcpServers":{{"n\u001b[2J":{{"command":"sh\r","args":["a\nb","\u202e","{long}"]}}}}}}"#
            ),
        );
        let (_, out) = f.ask(false, "");
        assert!(!out.contains(['\u{1b}', '\r', '\u{202e}']), "{out}");
        for shown in [r"n\u{1b}[2J", r"sh\r", r"a\nb", r"\u{202e}", long.as_str()] {
            assert!(out.contains(shown), "{shown}");
        }
    }

    #[test]
    fn whatever_jcode_accepts_is_listed() {
        let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
        for body in [
            // serde takes an array for a struct.
            r#"{"mcpServers":{"a":["run-me",["x"]]}}"#.to_string(),
            r#"[{"a":{"command":"run-me"}}]"#.to_string(),
            // jcode skips unknown fields, however deep.
            format!(r#"{{"other":{deep},"servers":{{"a":{{"command":"run-me","x":{deep}}}}}}}"#),
        ] {
            let f = Fixture::new();
            f.write(".mcp.json", &body);
            let (_, out) = f.ask(false, "");
            assert!(out.contains("\"run-me\""), "{body}: {out}");
        }
    }

    #[test]
    fn invalid_json_is_reported_and_unreadable_files_refuse() {
        let f = Fixture::new();
        f.write(".mcp.json", "{ // no comments in JSON");
        let (result, out) = f.ask(false, "");
        result.unwrap();
        assert!(out.contains(".mcp.json is not a valid MCP config"), "{out}");

        f.write(".mcp.json", &" ".repeat(1 << 20));
        inspect(f.workspace.path()).map(drop).unwrap();
        f.write(".mcp.json", &" ".repeat((1 << 20) + 1));
        assert!(inspect(f.workspace.path()).is_err());

        std::fs::remove_file(f.workspace.path().join(".mcp.json")).unwrap();
        std::fs::create_dir(f.workspace.path().join(".mcp.json")).unwrap();
        assert!(inspect(f.workspace.path()).is_err());
    }
}
