//! `/mcp`: browsing of the MCP servers jcode runs, and the changes the user
//! asks for, which are in [`write`](self::write). EHT registers no server of its
//! own (ADR-0015, ADR-0032).
//!
//! What a row says comes from three places:
//!
//! - `jcode mcp list --json`: which names exist, their transport and whether
//!   they are enabled. It never connects and prints no credential.
//! - The config files jcode merges: the scope an entry comes from and the
//!   entries it overrides, which jcode does not report.
//! - The runtime of the current Session: the `mcp_ready` event names the servers
//!   that failed, and `list_tools` the tools per server. jcode lists those only
//!   with provider-side deferred loading or `tools.mcp_tools = "eager"`;
//!   otherwise the count is read from the schema cache jcode itself advertises
//!   from, and only for a server `mcp_ready` did not report as failed.
//!
//! No `env` or header value leaves this module: what jcode prints is masked.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub mod write;

/// The `/mcp` subcommands, in the order completion offers them.
pub const SUBCOMMANDS: [(&str, &str, &str); 8] = [
    ("list", "", "print the MCP servers"),
    ("test", "<name>", "connect once and list its tools"),
    ("login", "<name>", "sign in to a remote server"),
    ("logout", "<name>", "forget a remote server's login"),
    ("add", "[<name> -- <command>]", "configure a server"),
    ("remove", "<name>", "take a server out of its file"),
    ("enable", "<name>", "start a disabled server again"),
    ("disable", "<name>", "keep a server without starting it"),
];

/// How long `jcode mcp list` and `logout` may take.
const QUICK_TIMEOUT: Duration = Duration::from_secs(20);
/// `jcode mcp test` starts the server, which can download it first.
const TEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CONFIG_BYTES: u64 = 1 << 20;
const MAX_OUTPUT_BYTES: u64 = 1 << 16;
/// Shorter values are too likely to be a word of the output itself.
const MIN_SECRET_CHARS: usize = 4;

/// What `/mcp` needs from the process environment.
#[derive(Clone, Debug)]
pub struct Environment {
    /// The `jcode` executable.
    pub binary: String,
    pub home: Option<PathBuf>,
    pub jcode_home: Option<PathBuf>,
    /// jcode reads Claude Code's MCP config unless told not to.
    pub claude: bool,
}

impl Environment {
    #[must_use]
    pub fn current() -> Self {
        let dir = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            binary: crate::jcode::binary(),
            home: home::home_dir(),
            jcode_home: dir("JCODE_HOME"),
            claude: std::env::var_os("JCODE_DISABLE_CLAUDE_MCP").is_none(),
        }
    }

    fn jcode_dir(&self) -> Option<PathBuf> {
        self.jcode_home
            .clone()
            .or_else(|| Some(self.home.as_ref()?.join(".jcode")))
    }

    /// Where jcode looks for other tools' files: under `$JCODE_HOME/external`
    /// when that is set.
    fn external_home(&self) -> Option<PathBuf> {
        self.jcode_home
            .as_ref()
            .map(|dir| dir.join("external"))
            .or_else(|| self.home.clone())
    }

    /// `jcode mcp <args>` in `workspace`, which decides the config it merges.
    fn command(&self, workspace: &Path, args: &[&str]) -> Result<Command> {
        let mut binary = self.binary.clone();
        // A relative path means one from here, not from the workspace.
        if binary.contains('/') {
            binary = std::path::absolute(&binary)?.to_string_lossy().into_owned();
        }
        let mut command = Command::new(binary);
        command
            .arg("--no-update")
            .arg("mcp")
            .args(args)
            .current_dir(workspace)
            .env("PWD", workspace)
            .env("JCODE_NO_TELEMETRY", "1");
        if let Some(dir) = &self.jcode_home {
            command.env("JCODE_HOME", dir);
        }
        Ok(command)
    }
}

/// Where an entry is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// `~/.jcode/mcp.json`.
    User,
    /// `.jcode/mcp.json`, `.mcp.json` or `.claude/mcp.json` of the workspace.
    Project,
    /// Claude Code's own files in the home directory.
    Claude,
}

impl Scope {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Claude => "claude",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// Disabled in its config.
    Off,
    /// The runtime could not connect it.
    Failed,
    /// Connected, with this many tools.
    Connected(usize),
    /// The runtime has said nothing about it.
    Unknown,
    /// Another entry of this name is the one jcode uses.
    Overridden,
}

impl Status {
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Off => "off".to_string(),
            Self::Failed => "failed".to_string(),
            Self::Connected(1) => "connected · 1 tool".to_string(),
            Self::Connected(count) => format!("connected · {count} tools"),
            Self::Unknown => "status not reported".to_string(),
            Self::Overridden => "overridden".to_string(),
        }
    }
}

/// One row of `/mcp`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// `None` when no file EHT reads holds what jcode lists.
    pub scope: Option<Scope>,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    pub enabled: bool,
    pub status: Status,
    /// Whether this entry is used while others of its name are not.
    pub wins: bool,
}

impl Server {
    #[must_use]
    pub fn remote(&self) -> bool {
        self.transport != "stdio"
    }

    /// Scope, transport, on/off and status, as cells.
    #[must_use]
    pub fn cells(&self) -> [String; 4] {
        let scope = self.scope.map_or("?", Scope::as_str);
        let mut status = self.status.label();
        if self.wins {
            let _ = write!(status, " · wins ({scope})");
        }
        if self.status == Status::Failed && self.remote() {
            let _ = write!(
                status,
                " · /mcp login {}",
                crate::trust::printable(&self.name)
            );
        }
        [
            scope.to_string(),
            self.transport.clone(),
            if self.enabled { "on" } else { "off" }.to_string(),
            status,
        ]
    }
}

/// The rows of `/mcp`, and why some of them could say more.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overview {
    pub servers: Vec<Server>,
    pub note: Option<String>,
    /// MCP config files that jcode skips as they are not valid, ready to show.
    #[serde(default)]
    pub broken: Vec<String>,
}

impl Overview {
    /// The `/mcp list` table.
    #[must_use]
    pub fn table(&self) -> String {
        let broken = |table: &mut String| {
            for path in &self.broken {
                let _ = write!(table, "\nbroken: {path}");
            }
        };
        if self.servers.is_empty() {
            let mut table = "No MCP servers configured".to_string();
            broken(&mut table);
            return table;
        }
        let header = ["NAME", "SCOPE", "TYPE", "ON", "STATUS"].map(str::to_string);
        let rows: Vec<[String; 5]> = std::iter::once(header)
            .chain(self.servers.iter().map(|server| {
                let [scope, transport, enabled, status] = server.cells();
                [server.name.clone(), scope, transport, enabled, status]
            }))
            .collect();
        let widths: [usize; 4] = std::array::from_fn(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        });
        let mut table = "MCP servers".to_string();
        for row in rows {
            table.push('\n');
            for (cell, width) in row.iter().zip(widths) {
                let _ = write!(table, "{cell:width$}  ");
            }
            table.push_str(&row[4]);
        }
        broken(&mut table);
        if let Some(note) = &self.note {
            let _ = write!(table, "\n{note}");
        }
        table
    }

    /// The names jcode lists, once each.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.servers.iter().map(|s| s.name.clone()).collect();
        names.dedup();
        names
    }
}

/// What the runtime of a Session says about its servers.
#[derive(Debug, Default)]
pub struct Runtime {
    /// The failed servers of `mcp_ready`; `None` while that has not arrived.
    pub failed: Option<BTreeSet<String>>,
    /// The names `list_tools` returned.
    pub tools: Vec<String>,
    /// Why the runtime could not be asked.
    pub problem: Option<String>,
}

/// One entry of a config file, as much of jcode's `McpServerConfig` as decides
/// what it is. A file with an entry of another shape is ignored, as by jcode.
#[derive(Clone, Debug, Default, Deserialize)]
struct Entry {
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(rename = "type", default)]
    transport: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    disabled: Option<bool>,
    // Read only so that a value jcode rejects breaks the file here too.
    #[serde(default, rename = "shared")]
    _shared: Shared,
    #[serde(default, rename = "timeout_secs")]
    _timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(transparent)]
struct Shared(#[expect(dead_code, reason = "only its type matters")] bool);

impl Entry {
    /// jcode's `remote_transport` and `is_stdio`; `None` for what it skips.
    fn transport(&self) -> Option<&'static str> {
        let kind = self.transport.as_deref().map_or("", str::trim);
        let has_url = self
            .url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
        let has_command = !self.command.trim().is_empty();
        match kind.to_ascii_lowercase().as_str() {
            "http" | "streamable-http" | "streamable_http" | "streamablehttp" => {
                has_url.then_some("http")
            }
            "sse" => has_url.then_some("sse"),
            "" if !has_command => has_url.then_some("http"),
            "" | "stdio" => has_command.then_some("stdio"),
            _ => None,
        }
    }

    fn is_enabled(&self) -> bool {
        self.disabled
            .map_or_else(|| self.enabled.unwrap_or(true), |disabled| !disabled)
    }
}

#[derive(Default, Deserialize)]
struct ConfigFile {
    #[serde(default, alias = "mcpServers")]
    servers: BTreeMap<String, Entry>,
}

/// What the config files hold.
#[derive(Default)]
struct Configs {
    /// Every entry, the lowest precedence first.
    entries: Vec<(Scope, String, Entry)>,
    /// The file of each entry.
    sources: Vec<PathBuf>,
    /// Files that are there and that jcode skips, as they are not valid.
    broken: Vec<PathBuf>,
}

impl Configs {
    fn add(&mut self, scope: Scope, path: &Path, map: BTreeMap<String, Entry>) {
        self.sources.extend(map.keys().map(|_| path.to_path_buf()));
        self.entries
            .extend(map.into_iter().map(|(name, entry)| (scope, name, entry)));
    }

    /// `None` when there is no such file, or it is broken.
    fn read<T: for<'de> Deserialize<'de>>(&mut self, path: &Path) -> Option<T> {
        let metadata = std::fs::metadata(path).ok()?;
        // Opening a pipe would wait for a writer.
        let value = metadata
            .is_file()
            .then(|| std::fs::read_to_string(path).ok())
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok());
        if value.is_none() {
            self.broken.push(path.to_path_buf());
        }
        value
    }

    fn file(&mut self, scope: Scope, path: &Path) {
        if let Some(file) = self.read::<ConfigFile>(path) {
            self.add(scope, path, file.servers);
        }
    }

    /// Claude Code's `~/.claude.json`: jcode skips only the part it cannot read.
    fn claude_json(&mut self, path: &Path, workspace: &Path) {
        let Some(value) = self.read::<serde_json::Value>(path) else {
            return;
        };
        let project = value
            .get("projects")
            .and_then(|projects| projects.get(workspace.to_string_lossy().as_ref()))
            .and_then(|project| project.get("mcpServers"));
        let mut skipped = false;
        for servers in [value.get("mcpServers"), project].into_iter().flatten() {
            match BTreeMap::<String, Entry>::deserialize(servers) {
                Ok(servers) => self.add(Scope::Claude, path, servers),
                Err(_) => skipped = true,
            }
        }
        if skipped {
            self.broken.push(path.to_path_buf());
        }
    }
}

/// A regular file of at most 1 MiB.
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CONFIG_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// jcode's `load_for_dir`.
fn configs(env: &Environment, workspace: &Path) -> Configs {
    let mut found = Configs::default();
    if let Some(dir) = env.jcode_dir() {
        found.file(Scope::User, &dir.join("mcp.json"));
    }
    if env.claude
        && let Some(home) = env.external_home()
    {
        found.claude_json(&home.join(".claude.json"), workspace);
        found.file(Scope::Claude, &home.join(".claude/mcp.json"));
    }
    for name in [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"] {
        found.file(Scope::Project, &workspace.join(name));
    }
    found
}

/// One server of `jcode mcp list --json`.
#[derive(Clone, Debug, Deserialize)]
struct Listed {
    name: String,
    transport: String,
    enabled: bool,
}

/// Which of the entries of one name jcode uses, the lowest precedence first: the
/// last one, except that a remote entry never displaces a local one.
fn winner(found: &[&(Scope, String, Entry)]) -> Option<usize> {
    let mut winner: Option<usize> = None;
    for (index, (.., entry)) in found.iter().enumerate() {
        let keeps = winner.is_some_and(|at| {
            found[at].2.transport() == Some("stdio") && entry.transport() != Some("stdio")
        });
        if !keeps {
            winner = Some(index);
        }
    }
    winner
}

/// The rows: what jcode lists, each followed by the entries it overrides.
fn rows(listed: &[Listed], entries: &[(Scope, String, Entry)]) -> Vec<Server> {
    let mut listed = listed.to_vec();
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    let mut rows = Vec::new();
    for server in &listed {
        let found: Vec<_> = entries
            .iter()
            .filter(|(_, name, entry)| *name == server.name && entry.transport().is_some())
            .collect();
        // jcode's word counts where it differs from this reading.
        let matches = |at: &usize| {
            let entry = &found[*at].2;
            entry.transport() == Some(server.transport.as_str())
                && entry.is_enabled() == server.enabled
        };
        let winner = winner(&found)
            .filter(matches)
            .or_else(|| (0..found.len()).rev().find(matches));
        let shadowed = |index: &usize| Some(*index) != winner;
        rows.push(Server {
            name: server.name.clone(),
            scope: winner.map(|at| found[at].0),
            transport: server.transport.clone(),
            enabled: server.enabled,
            status: Status::Unknown,
            wins: winner.is_some() && (0..found.len()).any(|index| shadowed(&index)),
        });
        if winner.is_none() {
            continue;
        }
        for index in (0..found.len()).rev().filter(shadowed) {
            let (scope, name, entry) = found[index];
            rows.push(Server {
                name: name.clone(),
                scope: Some(*scope),
                transport: entry.transport().unwrap_or_default().to_string(),
                enabled: entry.is_enabled(),
                status: Status::Overridden,
                wins: false,
            });
        }
    }
    rows
}

/// The model-facing prefix of a server's tools, as jcode builds it.
fn tool_prefix(server: &str) -> String {
    let clean: String = server
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("mcp__{clean}__")
}

/// Tools per server name. A tool that two names could own counts for neither.
fn tool_counts(names: &[String], tools: &[String]) -> BTreeMap<String, usize> {
    let prefixes: Vec<_> = names.iter().map(|name| tool_prefix(name)).collect();
    let mut counts = BTreeMap::new();
    for tool in tools {
        let longest = prefixes
            .iter()
            .filter(|prefix| tool.starts_with(prefix.as_str()))
            .map(String::len)
            .max();
        let mut owners = names
            .iter()
            .zip(&prefixes)
            .filter(|(_, p)| Some(p.len()) == longest && tool.starts_with(p.as_str()));
        if let (Some((name, _)), None) = (owners.next(), owners.next()) {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
    }
    counts
}

#[derive(Deserialize)]
struct SchemaCache {
    version: u32,
    servers: BTreeMap<String, CachedServer>,
}

#[derive(Deserialize)]
struct CachedServer {
    tools: Vec<serde::de::IgnoredAny>,
}

/// Tools per server that jcode advertises from its cache.
fn cached_counts(env: &Environment) -> BTreeMap<String, usize> {
    env.jcode_dir()
        .and_then(|dir| read_json::<SchemaCache>(&dir.join("mcp-schema-cache.json")))
        .filter(|cache| cache.version == 1)
        .map(|cache| {
            cache
                .servers
                .into_iter()
                .map(|(name, server)| (name, server.tools.len()))
                .collect()
        })
        .unwrap_or_default()
}

/// Fill in each row's status.
pub fn apply_runtime(env: &Environment, overview: &mut Overview, runtime: &Runtime) {
    let listed = tool_counts(&overview.names(), &runtime.tools);
    let cached = runtime
        .failed
        .as_ref()
        .map(|_| cached_counts(env))
        .unwrap_or_default();
    let mut unknown = false;
    for server in &mut overview.servers {
        if server.status == Status::Overridden {
            continue;
        }
        let failed = runtime
            .failed
            .as_ref()
            .is_some_and(|failed| failed.contains(&server.name));
        server.status = if !server.enabled {
            Status::Off
        } else if failed {
            Status::Failed
        } else if let Some(&count) = listed
            .get(&server.name)
            .or_else(|| cached.get(&server.name))
        {
            Status::Connected(count)
        } else {
            unknown = true;
            Status::Unknown
        };
    }
    overview.note = match &runtime.problem {
        Some(problem) => Some(format!("Runtime status unavailable: {problem}")),
        None if unknown => Some("Status not reported: `/mcp test <name>` checks it".to_string()),
        None => None,
    };
}

/// The configured servers, with `Unknown` where the runtime has to say more.
///
/// # Errors
///
/// Returns an error when `jcode mcp list --json` cannot be run or read.
pub fn list(env: &Environment, workspace: &Path) -> Result<Overview> {
    let mut command = env.command(workspace, &["list", "--json"])?;
    let output = run(&mut command, QUICK_TIMEOUT)?;
    let Configs {
        entries, broken, ..
    } = configs(env, workspace);
    if !output.success {
        bail!(
            "`jcode mcp list --json` failed: {}",
            redact(&output.stderr, &secrets(&entries))
        );
    }
    let listed: Vec<Listed> = serde_json::from_str(output.stdout.trim()).map_err(|_| {
        anyhow!("could not read `jcode mcp list --json`; EHT needs a jcode that has it")
    })?;
    let mut overview = Overview {
        servers: rows(&listed, &entries),
        note: None,
        broken: broken
            .iter()
            .map(|path| crate::trust::printable(&path.to_string_lossy()))
            .collect(),
    };
    for server in &mut overview.servers {
        if server.status == Status::Unknown && !server.enabled {
            server.status = Status::Off;
        }
    }
    Ok(overview)
}

/// A server name goes to jcode as an argument, never as a flag.
fn named<'a>(action: &'a str, name: &'a str) -> [&'a str; 3] {
    [action, "--", name]
}

fn report(
    env: &Environment,
    workspace: &Path,
    action: &str,
    name: &str,
    limit: Duration,
) -> String {
    let secrets = secrets(&configs(env, workspace).entries);
    let shown = redact(name, &secrets);
    let result = env
        .command(workspace, &named(action, name))
        .and_then(|mut command| run(&mut command, limit));
    match result {
        Ok(output) => {
            let outcome = if output.success { "ok" } else { "failed" };
            let text = format!("{}{}", output.stdout, output.stderr);
            format!(
                "jcode mcp {action} {shown}: {outcome}\n{}",
                redact(text.trim_end(), &secrets)
            )
        }
        Err(error) => format!("jcode mcp {action} {shown}: failed\n{error:#}"),
    }
}

/// `jcode mcp test <name>`, with its output masked. It starts the server.
#[must_use]
pub fn test(env: &Environment, workspace: &Path, name: &str) -> String {
    report(env, workspace, "test", name, TEST_TIMEOUT)
}

/// `jcode mcp logout <name>`, with its output masked.
#[must_use]
pub fn logout(env: &Environment, workspace: &Path, name: &str) -> String {
    report(env, workspace, "logout", name, QUICK_TIMEOUT)
}

/// `jcode mcp login <name>`, to run on the user's terminal.
///
/// # Errors
///
/// Returns an error when the binary path cannot be resolved.
pub fn login_command(env: &Environment, workspace: &Path, name: &str) -> Result<Command> {
    env.command(workspace, &named("login", name))
}

struct Output {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Run to the end or to `limit`. Output goes to files: a server that outlives
/// jcode would keep a pipe open.
fn run(command: &mut Command, limit: Duration) -> Result<Output> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not run `{}`", command.get_program().display()))?;
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            bail!("no answer within {} seconds", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let read = |file: &mut std::fs::File| -> Result<String> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(MAX_OUTPUT_BYTES).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    Ok(Output {
        success: status.success(),
        stdout: read(&mut stdout)?,
        stderr: read(&mut stderr)?,
    })
}

/// Stop jcode and the server it started.
fn kill(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(child.id()) {
        // SAFETY: `kill` reads no memory; the group is the child's own.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The values of every entry that must not be shown.
fn secrets(entries: &[(Scope, String, Entry)]) -> Vec<String> {
    let mut found = BTreeSet::new();
    for (.., entry) in entries {
        for value in entry.env.values().chain(entry.headers.values()) {
            found.insert(value.clone());
            // `Bearer abc` also shows as `abc`.
            found.extend(value.split_whitespace().skip(1).map(str::to_string));
        }
        for text in entry.args.iter().chain(&entry.url) {
            let Some((_, rest)) = text.split_once("://") else {
                continue;
            };
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if let Some((user, _)) = authority.rsplit_once('@') {
                found.extend(user.split(':').map(str::to_string));
                found.insert(user.to_string());
            }
            if let Some((_, query)) = rest.split_once('?') {
                let values = query.split(['&', '#']).filter_map(|p| p.split_once('='));
                found.extend(values.map(|(_, value)| value.to_string()));
            }
        }
    }
    // What a `${VAR}` stands for is what jcode sends.
    let expanded: Vec<String> = found
        .iter()
        .flat_map(|value| value.split("${").skip(1))
        .filter_map(|rest| rest.split_once('}'))
        .filter_map(|(name, _)| std::env::var(name.split(":-").next()?).ok())
        .collect();
    found.extend(expanded);
    let mut found: Vec<_> = found
        .into_iter()
        .filter(|value| value.chars().count() >= MIN_SECRET_CHARS)
        .collect();
    // The longest first, so that no part of one stays behind.
    found.sort_by_key(|value| std::cmp::Reverse(value.len()));
    found
}

/// Prefixes of common API keys and tokens.
const TOKEN_PREFIXES: [&str; 8] = [
    "sk-",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "eyJ",
    "AKIA",
];

/// jcode's output made safe to show: configured values and anything shaped
/// like a credential become `***`, control characters are spelled out.
fn redact(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        text = text.replace(secret.as_str(), "***");
    }
    let lines: Vec<String> = text.lines().map(redact_line).collect();
    lines.join("\n")
}

fn redact_line(line: &str) -> String {
    let line = crate::trust::mask_line(line);
    // What follows `Bearer`, or a header or field with a secret-looking name.
    let mut after = false;
    let words: Vec<String> = line
        .split(' ')
        .map(|word| {
            let bare = word.trim_matches(|c: char| "\"'`,;()[]{}<>".contains(c));
            let hide = std::mem::replace(
                &mut after,
                bare.eq_ignore_ascii_case("bearer")
                    || bare.eq_ignore_ascii_case("basic")
                    || bare
                        .strip_suffix(':')
                        .is_some_and(|name| crate::trust::secret_name(name.trim_matches('"'))),
            );
            let token = TOKEN_PREFIXES
                .iter()
                .any(|prefix| bare.starts_with(prefix) && bare.len() > prefix.len() + 8);
            let value = !bare.eq_ignore_ascii_case("bearer") && !bare.eq_ignore_ascii_case("basic");
            if !bare.is_empty() && (token || hide && value) {
                word.replace(bare, "***")
            } else {
                // `Authorization: Bearer x` hides `x`, not the scheme.
                after |= hide && !value;
                word.to_string()
            }
        })
        .collect();
    crate::trust::printable(&words.join(" "))
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    pub(crate) struct Fixture {
        pub dir: tempfile::TempDir,
        pub env: Environment,
        pub workspace: PathBuf,
    }

    impl Fixture {
        /// A home, a workspace and a `jcode` that is the shell script `body`.
        pub(crate) fn new(body: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let workspace = dir.path().join("ws");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&workspace).unwrap();
            let binary = dir.path().join("jcode");
            std::fs::write(&binary, format!("#!/bin/sh\n{body}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Self {
                env: Environment {
                    binary: binary.to_string_lossy().into_owned(),
                    home: Some(home),
                    jcode_home: None,
                    claude: true,
                },
                workspace,
                dir,
            }
        }

        pub(crate) fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    const LIST: &str = r#"echo '[
 {"name":"demo","transport":"stdio","enabled":true,"auth":"not applicable"},
 {"name":"off","transport":"stdio","enabled":false,"auth":"not applicable"},
 {"name":"web","transport":"http","enabled":true,"auth":"no OAuth credentials stored"}]'"#;

    fn configured() -> Fixture {
        let fixture = Fixture::new(LIST);
        fixture.write(
            "home/.jcode/mcp.json",
            r#"{"servers":{"demo":{"command":"old"},"off":{"command":"x","enabled":false}}}"#,
        );
        fixture.write(
            "home/.claude.json",
            r#"{"mcpServers":{"web":{"type":"http","url":"https://example.com/mcp"}}}"#,
        );
        fixture.write(
            "ws/.mcp.json",
            r#"{"mcpServers":{"demo":{"command":"new"}}}"#,
        );
        fixture
    }

    fn summary(overview: &Overview) -> Vec<(String, [String; 4])> {
        overview
            .servers
            .iter()
            .map(|server| (server.name.clone(), server.cells()))
            .collect()
    }

    fn row(name: &str, cells: [&str; 4]) -> (String, [String; 4]) {
        (name.to_string(), cells.map(str::to_string))
    }

    #[cfg(unix)]
    #[test]
    fn rows_name_their_scope_and_what_overrides_what() {
        let fixture = configured();
        let overview = list(&fixture.env, &fixture.workspace).unwrap();
        assert_eq!(
            summary(&overview),
            [
                row(
                    "demo",
                    [
                        "project",
                        "stdio",
                        "on",
                        "status not reported · wins (project)"
                    ]
                ),
                row("demo", ["user", "stdio", "on", "overridden"]),
                row("off", ["user", "stdio", "off", "off"]),
                row("web", ["claude", "http", "on", "status not reported"]),
            ]
        );
        assert_eq!(overview.names(), ["demo", "off", "web"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_that_jcode_skips_is_shown_as_broken() {
        let fixture = Fixture::new("echo '[]'");
        fixture.write("home/.jcode/mcp.json", "{ not json");
        fixture.write(
            "home/.claude.json",
            r#"{"mcpServers":{"a":{"command":"c","timeout_secs":"soon"}},"projects":7}"#,
        );
        fixture.write("home/.claude/mcp.json", "{}");
        fixture.write("ws/.jcode/mcp.json", "");
        fixture.write(
            "ws/.mcp.json",
            r#"{"mcpServers":{"a":{"command":"c","shared":1}}}"#,
        );
        std::fs::create_dir_all(fixture.workspace.join(".claude/mcp.json")).unwrap();
        let overview = list(&fixture.env, &fixture.workspace).unwrap();
        let expected: Vec<String> = [
            "home/.jcode/mcp.json",
            "home/.claude.json",
            "ws/.jcode/mcp.json",
            "ws/.mcp.json",
            "ws/.claude/mcp.json",
        ]
        .iter()
        .map(|path| fixture.dir.path().join(path).display().to_string())
        .collect();
        assert_eq!(overview.broken, expected);
        let table = overview.table();
        assert!(table.starts_with("No MCP servers configured\n"), "{table}");
        for path in expected {
            assert!(table.contains(&format!("\nbroken: {path}")), "{table}");
        }
    }

    #[test]
    fn a_failed_remote_server_names_the_login_command() {
        let server = |transport: &str, status| Server {
            name: "web".into(),
            scope: Some(Scope::User),
            transport: transport.into(),
            enabled: true,
            status,
            wins: false,
        };
        for transport in ["http", "sse"] {
            assert_eq!(
                server(transport, Status::Failed).cells()[3],
                "failed · /mcp login web"
            );
        }
        assert_eq!(server("stdio", Status::Failed).cells()[3], "failed");
        assert_eq!(
            server("http", Status::Unknown).cells()[3],
            "status not reported"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_remote_entry_does_not_override_a_local_one() {
        let fixture =
            Fixture::new(r#"echo '[{"name":"a","transport":"stdio","enabled":true,"auth":""}]'"#);
        fixture.write(
            "home/.jcode/mcp.json",
            r#"{"servers":{"a":{"command":"x"}}}"#,
        );
        fixture.write(
            "ws/.mcp.json",
            r#"{"mcpServers":{"a":{"url":"https://h/"}}}"#,
        );
        let overview = list(&fixture.env, &fixture.workspace).unwrap();
        assert_eq!(overview.servers[0].scope, Some(Scope::User));
        assert_eq!(overview.servers[1].scope, Some(Scope::Project));
        assert_eq!(overview.servers[1].status, Status::Overridden);
    }

    #[cfg(unix)]
    #[test]
    fn a_status_is_only_what_the_runtime_or_jcodes_cache_says() {
        let fixture = configured();
        fixture.write(
            "home/.jcode/mcp-schema-cache.json",
            r#"{"version":1,"servers":{"demo":{"fingerprint":"f","tools":[{},{}]},
                "web":{"fingerprint":"f","tools":[{}]}}}"#,
        );
        let statuses = |runtime: &Runtime| {
            let mut overview = list(&fixture.env, &fixture.workspace).unwrap();
            apply_runtime(&fixture.env, &mut overview, runtime);
            let status = |name| {
                let server = overview.servers.iter().find(|s| s.name == name).unwrap();
                server.status
            };
            [status("demo"), status("off"), status("web")]
        };
        // Without `mcp_ready` the cache alone does not say that anything runs.
        assert_eq!(
            statuses(&Runtime::default()),
            [Status::Unknown, Status::Off, Status::Unknown]
        );
        assert_eq!(
            statuses(&Runtime {
                failed: Some(BTreeSet::from(["web".to_string()])),
                ..Runtime::default()
            }),
            [Status::Connected(2), Status::Off, Status::Failed]
        );
        // What `list_tools` returns wins over the cache.
        assert_eq!(
            statuses(&Runtime {
                tools: vec!["mcp__demo__one".into(), "bash".into()],
                ..Runtime::default()
            }),
            [Status::Connected(1), Status::Off, Status::Unknown]
        );
    }

    #[test]
    fn tools_are_counted_by_jcodes_spelling_of_the_server() {
        let names = ["my-srv", "a", "a__b", "x.y", "x_y"].map(str::to_string);
        let tools = [
            "mcp__my_srv__one",
            "mcp__a__two",
            "mcp__a__b__three",
            "mcp__x_y__four",
            "mcp",
        ]
        .map(str::to_string);
        assert_eq!(
            tool_counts(&names, &tools),
            BTreeMap::from([
                ("a".to_string(), 1),
                ("a__b".to_string(), 1),
                ("my-srv".to_string(), 1),
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_test_shows_the_output_without_any_configured_value() {
        let fixture = Fixture::new(
            r#"echo "args: $*"; pwd
echo "env plain-env-value header Bearer hdr-secret-123"
echo "failed https://bob:hunter22@h.example/?api_key=qqqq1111" >&2
echo "Authorization: Bearer unlisted-token X-Api-Key: other-secret sk-abcdefghijklmnop" >&2
printf 'bell\007\n'
exit 1"#,
        );
        fixture.write(
            "ws/.mcp.json",
            r#"{"mcpServers":{"a":{"command":"c","env":{"X":"plain-env-value"}},
              "b":{"url":"https://bob:hunter22@h.example/?api_key=qqqq1111",
                   "headers":{"Authorization":"Bearer hdr-secret-123"}}}}"#,
        );
        let out = test(&fixture.env, &fixture.workspace, "a");
        assert!(out.starts_with("jcode mcp test a: failed\n"), "{out}");
        assert!(out.contains("args: --no-update mcp test -- a"), "{out}");
        let workspace = fixture.workspace.file_name().unwrap().to_string_lossy();
        assert!(out.contains(workspace.as_ref()), "{out}");
        assert!(out.contains("bell\\u{7}"), "{out}");
        for secret in [
            "plain-env-value",
            "hdr-secret-123",
            "hunter22",
            "qqqq1111",
            "unlisted-token",
            "other-secret",
            "sk-abcdefghijklmnop",
        ] {
            assert!(!out.contains(secret), "{secret}: {out}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_does_not_answer_is_stopped() {
        let fixture = Fixture::new("sleep 30");
        let mut command = fixture.env.command(&fixture.workspace, &["list"]).unwrap();
        let started = Instant::now();
        assert!(run(&mut command, Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn an_old_jcode_is_named_as_the_problem() {
        let fixture = Fixture::new("echo 'unrecognized subcommand mcp' >&2; exit 2");
        let error = list(&fixture.env, &fixture.workspace).unwrap_err();
        assert!(error.to_string().contains("unrecognized"), "{error}");
    }

    #[test]
    fn the_table_aligns_its_columns() {
        let overview = Overview {
            servers: vec![Server {
                name: "a".into(),
                scope: Some(Scope::User),
                transport: "stdio".into(),
                enabled: true,
                status: Status::Connected(1),
                wins: false,
            }],
            note: Some("note".into()),
            broken: Vec::new(),
        };
        assert_eq!(
            overview.table(),
            "MCP servers\nNAME  SCOPE  TYPE   ON  STATUS\n\
             a     user   stdio  on  connected · 1 tool\nnote"
        );
    }
}
