//! The writing half of `/mcp`: `add`, `remove`, `enable` and `disable`
//! (ADR-0032).
//!
//! Only two files are ever written: jcode's `mcp.json` (the user scope) and the
//! workspace's `.mcp.json` (the project scope). Every other file jcode merges is
//! read-only. Entries and fields that a change does not touch keep their text
//! and order. No `env`, header, argument or URL value is part of a message.

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use super::{ConfigFile, Entry, Environment, MAX_CONFIG_BYTES, Scope, configs, winner};
use crate::trust::{mask_words, printable, secret_name};

/// Names that must not get a literal value.
const SECRET_NAMES: [&str; 5] = ["TOKEN", "KEY", "SECRET", "PASSWORD", "AUTHORIZATION"];
/// Words that may stand before a `${VAR}` in such a value.
const SCHEMES: [&str; 3] = ["bearer", "basic", "token"];
const MAX_NAME_CHARS: usize = 64;
const ADD_USAGE: &str = "Usage: /mcp add <name> [--scope user|project] [--env NAME=VALUE]… -- \
    <command> [args…]  or  /mcp add <name> [--scope user|project] [--header 'Name: value']… \
    --url <url>";

/// One writer at a time, so that two changes do not lose each other's entry.
static WRITING: Mutex<()> = Mutex::new(());

/// What a change does to an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Remove,
    Enable,
    Disable,
}

/// What a new entry runs or connects to.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Remote {
        url: String,
        headers: Vec<(String, String)>,
    },
}

/// A checked `/mcp add`.
#[derive(Clone, PartialEq, Eq)]
pub struct NewServer {
    pub name: String,
    /// `User` or `Project`.
    pub scope: Scope,
    target: Target,
}

impl NewServer {
    /// The parts of the step-by-step `add`, each already checked.
    pub(crate) fn new(name: String, scope: Scope, target: Target) -> Self {
        Self {
            name,
            scope,
            target,
        }
    }
}

/// Without the values.
impl std::fmt::Debug for NewServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewServer")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// The value of `--scope`.
#[must_use]
pub fn parse_scope(word: &str) -> Option<Scope> {
    match word {
        "user" => Some(Scope::User),
        "project" => Some(Scope::Project),
        _ => None,
    }
}

/// Words as typed: split at whitespace, with `'…'` and `"…"` keeping it. Nothing
/// is escaped or expanded.
fn words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in text.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("A quote is not closed".to_string());
    }
    words.extend(word);
    Ok(words)
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_CHARS
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn variable_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// Whether `value` is nothing but `${VAR}`s, possibly after an auth scheme.
fn only_references(value: &str) -> bool {
    let mut rest = value.trim();
    if let Some((scheme, after)) = rest.split_once(' ')
        && SCHEMES.iter().any(|word| scheme.eq_ignore_ascii_case(word))
    {
        rest = after.trim_start();
    }
    let mut any = false;
    while !rest.is_empty() {
        let Some((name, after)) = rest.strip_prefix("${").and_then(|r| r.split_once('}')) else {
            return false;
        };
        // A default would be a literal value again.
        if !variable_name(name.strip_suffix(":-").unwrap_or(name)) {
            return false;
        }
        any = true;
        rest = after;
    }
    any
}

/// A new server's name.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    if valid_name(name) {
        return Ok(());
    }
    Err(format!(
        "A server name is 1 to {MAX_NAME_CHARS} letters, digits, `_`, `.` or `-`, and does not \
         start with `.` or `-`"
    ))
}

/// The command and its arguments, as words; `missing` says that there is none.
fn check_command(mut args: Vec<String>, missing: &str) -> Result<(String, Vec<String>), String> {
    if args.iter().any(|arg| arg.chars().any(char::is_control)) {
        return Err("The command holds a control character".to_string());
    }
    if args
        .first()
        .is_none_or(|command| command.trim().is_empty() || command.starts_with('-'))
    {
        return Err(missing.to_string());
    }
    let command = args.remove(0);
    Ok((command, args))
}

/// A whole command line, split and checked as what follows `--` is.
pub(crate) fn parse_command(line: &str) -> Result<(String, Vec<String>), String> {
    check_command(
        words(line)?,
        "A command is needed, and it does not start with `-`",
    )
}

pub(crate) fn check_url(label: &str, url: &str) -> Result<(), String> {
    let http = url.starts_with("http://") || url.starts_with("https://");
    if !http || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{label} needs an http:// or https:// URL"));
    }
    Ok(())
}

/// Add `NAME=VALUE` to `env`.
pub(crate) fn add_env(text: &str, env: &mut Vec<(String, String)>) -> Result<(), String> {
    pair("env", text, '=', variable_name, env)
}

/// Add `Name: value` to `headers`.
pub(crate) fn add_header(text: &str, headers: &mut Vec<(String, String)>) -> Result<(), String> {
    pair("header", text, ':', header_name, headers)
}

/// One env or header entry, split at `separator`.
fn pair(
    option: &str,
    text: &str,
    separator: char,
    valid: fn(&str) -> bool,
    pairs: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let shape = if separator == '=' {
        "NAME=VALUE"
    } else {
        "'Name: value'"
    };
    // Neither side is echoed unless the name is one: it could hold a value.
    let Some((name, value)) = text
        .split_once(separator)
        .map(|(name, value)| (name.trim(), value.trim()))
        .filter(|(name, _)| valid(name))
    else {
        return Err(format!("{option} needs {shape}"));
    };
    if pairs
        .iter()
        .any(|(other, _)| other.eq_ignore_ascii_case(name))
    {
        return Err(format!("{option} {name} is given twice"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{option} {name} holds a control character"));
    }
    let upper = name.to_ascii_uppercase();
    if SECRET_NAMES.iter().any(|part| upper.contains(part)) && !only_references(value) {
        return Err(format!(
            "{option} {name} looks like a secret: give it as ${{VAR}}, not as a literal value"
        ));
    }
    pairs.push((name.to_string(), value.to_string()));
    Ok(())
}

/// What follows `/mcp add`.
///
/// # Errors
///
/// Returns why the line is refused, without any value of it.
pub fn parse_add(text: &str) -> Result<NewServer, String> {
    let usage = || ADD_USAGE.to_string();
    let mut words = words(text)?.into_iter();
    let name = words.next().ok_or_else(usage)?;
    check_name(&name)?;
    let mut scope = Scope::User;
    let (mut env, mut headers) = (Vec::new(), Vec::new());
    let mut url = None;
    let mut command = None;
    while let Some(option) = words.next() {
        let mut value = || words.next().ok_or_else(usage);
        match option.as_str() {
            "--scope" => {
                scope = parse_scope(&value()?).ok_or("--scope is user or project")?;
            }
            "--env" => pair("--env", &value()?, '=', variable_name, &mut env)?,
            "--header" => pair("--header", &value()?, ':', header_name, &mut headers)?,
            "--url" if url.is_none() => url = Some(value()?),
            "--" => command = Some(words.by_ref().collect::<Vec<_>>()),
            _ => return Err(usage()),
        }
    }
    let target = match (command, url) {
        (Some(args), None) if headers.is_empty() => {
            let (command, args) = check_command(args, "`--` needs a command behind it")?;
            Target::Stdio { command, args, env }
        }
        (None, Some(url)) if env.is_empty() => {
            check_url("--url", &url)?;
            Target::Remote { url, headers }
        }
        _ => return Err(usage()),
    };
    Ok(NewServer {
        name,
        scope,
        target,
    })
}

/// Whether what follows `/mcp` may be kept in the composer's history: an `add`
/// that was refused can hold a literal secret, and so can a mistyped one.
#[must_use]
pub fn may_remember(arguments: &str) -> bool {
    let arguments = arguments.trim();
    let (first, rest) = arguments
        .split_once(char::is_whitespace)
        .unwrap_or((arguments, ""));
    match first {
        "add" => rest.is_empty() || parse_add(rest).is_ok(),
        _ => rest.is_empty() || super::SUBCOMMANDS.iter().any(|(word, ..)| *word == first),
    }
}

/// A JSON object whose values keep their text and whose keys keep their order.
#[derive(Default)]
struct Object(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Object;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
                let mut fields = Vec::new();
                while let Some(field) = map.next_entry()? {
                    fields.push(field);
                }
                Ok(Object(fields))
            }
        }
        deserializer.deserialize_map(Fields)
    }
}

impl Object {
    /// The last of a repeated key, as serde reads a map.
    fn get(&self, key: &str) -> Option<&RawValue> {
        let found = self.0.iter().rev().find(|(name, _)| name == key);
        found.map(|(_, value)| &**value)
    }

    /// In the place of the first `key`, or at the end.
    fn set(&mut self, key: &str, value: Box<RawValue>) {
        let at = self.0.iter().position(|(name, _)| name == key);
        self.remove(key);
        let at = at.unwrap_or(self.0.len());
        self.0.insert(at, (key.to_string(), value));
    }

    fn remove(&mut self, key: &str) {
        self.0.retain(|(name, _)| name != key);
    }

    /// As a block whose closing brace is indented by `indent`.
    fn render(&self, indent: usize) -> String {
        if self.0.is_empty() {
            return "{}".to_string();
        }
        let mut text = String::from("{");
        for (index, (key, value)) in self.0.iter().enumerate() {
            let comma = if index == 0 { "" } else { "," };
            let _ = write!(
                text,
                "{comma}\n{:width$}{}: {}",
                "",
                Value::from(key.as_str()),
                value.get(),
                width = indent + 2
            );
        }
        let _ = write!(text, "\n{:indent$}}}", "");
        text
    }
}

fn raw(text: String) -> Result<Box<RawValue>> {
    Ok(RawValue::from_string(text)?)
}

/// One of the two files EHT writes.
struct File {
    /// As jcode names it.
    path: PathBuf,
    /// Where it is written: `path`, or what a link there leads to.
    destination: PathBuf,
    top: Object,
    /// The key of the server map.
    key: &'static str,
    servers: Object,
}

impl File {
    /// An absent file is an empty one.
    fn open(path: PathBuf, dir: &Path) -> Result<Self> {
        let shown = printable(&path.to_string_lossy());
        let reading = || format!("cannot read {shown}");
        let mut destination = path.clone();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                destination = std::fs::canonicalize(&path)
                    .with_context(|| format!("{shown} is a link that leads nowhere"))?;
                if !destination.starts_with(std::fs::canonicalize(dir).with_context(reading)?) {
                    bail!(
                        "{shown} is a link that leads out of {}: EHT does not write through it",
                        printable(&dir.to_string_lossy())
                    );
                }
                Some(std::fs::metadata(&destination).with_context(reading)?)
            }
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(anyhow!(error).context(reading())),
        };
        let mut file = Self {
            path,
            destination,
            top: Object::default(),
            key: "mcpServers",
            servers: Object::default(),
        };
        let Some(metadata) = metadata else {
            return Ok(file);
        };
        if !metadata.is_file() {
            bail!("{shown} is not a regular file");
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&file.destination)
            .with_context(reading)?
            .take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(reading)?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            bail!("{shown} is larger than 1 MiB: EHT does not write it");
        }
        // A parse error could quote the file, so it is not passed on.
        let broken =
            || anyhow!("{shown} is broken (not a valid MCP config): EHT does not write it");
        let text = String::from_utf8(bytes).map_err(|_| broken())?;
        serde_json::from_str::<ConfigFile>(&text).map_err(|_| broken())?;
        file.top = serde_json::from_str(&text).map_err(|_| broken())?;
        if file.top.get("servers").is_some() {
            file.key = "servers";
        }
        if let Some(servers) = file.top.get(file.key) {
            file.servers = serde_json::from_str(servers.get()).map_err(|_| broken())?;
        }
        Ok(file)
    }

    /// Replace the file in one step, readable by its owner only.
    fn store(mut self) -> Result<()> {
        let shown = printable(&self.path.to_string_lossy());
        let writing = || format!("cannot write {shown}");
        self.top.set(self.key, raw(self.servers.render(2))?);
        let text = format!("{}\n", self.top.render(0));
        serde_json::from_str::<ConfigFile>(&text)
            .map_err(|_| anyhow!("{shown} would not be valid: nothing was written"))?;
        let parent = self.destination.parent().with_context(writing)?;
        std::fs::create_dir_all(parent).with_context(writing)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".mcp.json.")
            .tempfile_in(parent)
            .with_context(writing)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .with_context(writing)?;
        }
        temp.write_all(text.as_bytes()).with_context(writing)?;
        temp.as_file().sync_all().with_context(writing)?;
        temp.persist(&self.destination).with_context(writing)?;
        Ok(())
    }
}

/// The file of `scope` and the directory it must stay in.
fn writable(env: &Environment, workspace: &Path, scope: Scope) -> Result<(PathBuf, PathBuf)> {
    match scope {
        Scope::User => {
            let dir = env.jcode_dir().context("no home directory")?;
            Ok((dir.join("mcp.json"), dir))
        }
        Scope::Project => Ok((workspace.join(".mcp.json"), workspace.to_path_buf())),
        Scope::Claude => bail!("EHT only reads Claude Code's files"),
    }
}

/// The file and the entry that jcode uses for `name`.
fn in_use(env: &Environment, workspace: &Path, name: &str) -> Option<(PathBuf, Entry)> {
    let configs = configs(env, workspace);
    let found: Vec<_> = configs
        .entries
        .iter()
        .zip(&configs.sources)
        .filter(|((_, other, entry), _)| other == name && entry.transport().is_some())
        .collect();
    let entries: Vec<_> = found.iter().map(|(entry, _)| *entry).collect();
    let ((.., entry), path) = found[winner(&entries)?];
    Some((path.clone(), entry.clone()))
}

/// Every `${VAR}` without a default that this environment does not set.
fn unset_variables(target: &Target) -> Vec<String> {
    let texts: Vec<&String> = match target {
        Target::Stdio { command, args, env } => std::iter::once(command)
            .chain(args)
            .chain(env.iter().map(|(_, value)| value))
            .collect(),
        Target::Remote { url, headers } => std::iter::once(url)
            .chain(headers.iter().map(|(_, value)| value))
            .collect(),
    };
    let mut names: Vec<String> = texts
        .iter()
        .flat_map(|text| text.split("${").skip(1))
        .filter_map(|rest| rest.split_once('}'))
        .map(|(name, _)| name)
        .filter(|name| variable_name(name) && std::env::var_os(name).is_none())
        .map(|name| format!("${{{name}}}"))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// What `add` or `change` did.
#[derive(Debug)]
pub struct Written {
    /// What to tell the user, without when it applies: that depends on whether
    /// the folder is still approved.
    pub message: String,
    /// False when the entry already was as asked.
    pub changed: bool,
}

impl Written {
    fn changed(message: String) -> Self {
        Self {
            message,
            changed: true,
        }
    }
}

/// The entry that `add` writes.
fn entry_of(target: &Target) -> Value {
    let map = |pairs: &[(String, String)]| -> Value {
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), Value::from(value.as_str())))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    match target {
        Target::Stdio {
            command,
            args,
            env: variables,
        } => {
            let mut entry = json!({ "command": command, "args": args });
            if !variables.is_empty() {
                entry["env"] = map(variables);
            }
            entry
        }
        Target::Remote { url, headers } => {
            let mut entry = json!({ "type": "http", "url": url });
            if !headers.is_empty() {
                entry["headers"] = map(headers);
            }
            entry
        }
    }
}

/// The value of an env or header entry, fit to show.
fn shown_value(name: &str, value: &str) -> String {
    if only_references(value) || value.is_empty() {
        printable(value)
    } else if secret_name(name) {
        "***".to_string()
    } else {
        super::redact(value, &[])
    }
}

/// The entry `add` would write, with whatever looks like a credential as `***`.
pub(crate) fn preview(target: &Target) -> String {
    let pairs = |pairs: &[(String, String)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), shown_value(name, value)))
            .collect()
    };
    let masked = match target {
        Target::Stdio { command, args, env } => {
            let words: Vec<&str> = std::iter::once(command)
                .chain(args)
                .map(String::as_str)
                .collect();
            // Flags such as `--token x` need their neighbour, so mask the
            // words together and then each by its shape.
            let mut words = mask_words(&words)
                .into_iter()
                .map(|word| super::redact(&word, &[]));
            Target::Stdio {
                command: words.next().unwrap_or_default(),
                args: words.collect(),
                env: pairs(env),
            }
        }
        Target::Remote { url, headers } => Target::Remote {
            url: super::redact(url, &[]),
            headers: pairs(headers),
        },
    };
    format!("{:#}", entry_of(&masked))
}

/// `/mcp add`.
///
/// # Errors
///
/// Returns why nothing was written.
pub fn add(env: &Environment, workspace: &Path, server: &NewServer) -> Result<Written> {
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let (path, dir) = writable(env, workspace, server.scope)?;
    // jcode imports Codex's servers only while its own file is missing, so let
    // it do that first.
    if server.scope == Scope::User && !path.exists() {
        let _ = super::list(env, workspace);
    }
    let mut file = File::open(path.clone(), &dir)?;
    let name = &server.name;
    let shown = printable(&path.to_string_lossy());
    if file.servers.get(name).is_some() {
        bail!("`{name}` is already in {shown}: remove it first");
    }
    let entry = entry_of(&server.target);
    // Indented as a value of the server map.
    let entry = serde_json::to_string_pretty(&entry)?.replace('\n', "\n    ");
    file.servers.set(name, raw(entry)?);
    file.store()?;
    let mut message = format!("Added MCP server `{name}` to {shown}.");
    if let Some((used, _)) = in_use(env, workspace, name).filter(|(used, _)| *used != path) {
        let _ = write!(
            message,
            "\njcode does not use it here: the entry in {} wins.",
            printable(&used.to_string_lossy())
        );
    }
    let unset = unset_variables(&server.target);
    if !unset.is_empty() {
        let _ = write!(
            message,
            "\nWarning: {} not set in EHT's environment.",
            match unset.as_slice() {
                [one] => format!("{one} is"),
                many => format!("{} are", many.join(", ")),
            }
        );
    }
    Ok(Written::changed(message))
}

/// Why `name` cannot be changed in the file of `scope`, which lacks it.
fn elsewhere(env: &Environment, workspace: &Path, name: &str, scope: Scope) -> anyhow::Error {
    let shown_name = printable(name);
    let configs = configs(env, workspace);
    let used = in_use(env, workspace, name)
        .map(|(path, _)| path)
        .or_else(|| {
            let at = configs
                .entries
                .iter()
                .position(|(_, other, _)| other == name)?;
            configs.sources.get(at).cloned()
        });
    let Some(used) = used else {
        return anyhow!("no MCP server `{shown_name}` is configured in a file EHT can read");
    };
    let is = |other: Scope| {
        other != scope && writable(env, workspace, other).is_ok_and(|(path, _)| path == used)
    };
    let used = printable(&used.to_string_lossy());
    if is(Scope::Project) {
        anyhow!("`{shown_name}` is configured in {used}: add `--scope project` to change it there")
    } else if is(Scope::User) {
        anyhow!("`{shown_name}` is configured in {used}: run it without `--scope project`")
    } else {
        anyhow!("`{shown_name}` is configured in {used}, which EHT only reads: edit it there")
    }
}

/// `/mcp remove`, `enable` or `disable` in the file of `scope`.
///
/// # Errors
///
/// Returns why nothing was written, which includes a change that would have no
/// effect.
pub fn change(
    env: &Environment,
    workspace: &Path,
    name: &str,
    scope: Scope,
    change: Change,
) -> Result<Written> {
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let (path, dir) = writable(env, workspace, scope)?;
    let mut file = File::open(path.clone(), &dir)?;
    let shown = printable(&path.to_string_lossy());
    let shown_name = printable(name);
    let Some(entry) = file.servers.get(name) else {
        return Err(elsewhere(env, workspace, name, scope));
    };
    if change == Change::Remove {
        file.servers.remove(name);
        file.store()?;
        let mut message = format!("Removed MCP server `{shown_name}` from {shown}.");
        if let Some((used, _)) = in_use(env, workspace, name) {
            let _ = write!(
                message,
                "\nIt is still configured: jcode uses the entry in {}.",
                printable(&used.to_string_lossy())
            );
        }
        return Ok(Written::changed(message));
    }
    let enable = change == Change::Enable;
    let state = if enable { "enabled" } else { "disabled" };
    let Some((used, current)) = in_use(env, workspace, name) else {
        bail!("jcode cannot run `{shown_name}` as it is in {shown}: nothing was changed");
    };
    if used != path {
        bail!(
            "jcode uses the entry of `{shown_name}` in {}, so changing the one in {shown} would \
             have no effect: nothing was changed",
            printable(&used.to_string_lossy())
        );
    }
    if current.is_enabled() == enable {
        return Ok(Written {
            message: format!("`{shown_name}` is already {state} in {shown}."),
            changed: false,
        });
    }
    let mut fields: Object = serde_json::from_str(entry.get())
        .map_err(|_| anyhow!("`{shown_name}` in {shown} is not an object: nothing was changed"))?;
    // jcode lets `disabled` win over `enabled`; neither may contradict.
    if fields.get("disabled").is_some() {
        fields.set("disabled", to_raw_value(&!enable)?);
        if fields.get("enabled").is_some() {
            fields.set("enabled", to_raw_value(&enable)?);
        }
    } else {
        fields.set("enabled", to_raw_value(&enable)?);
    }
    file.servers.set(name, raw(fields.render(4))?);
    file.store()?;
    let verb = if enable { "Enabled" } else { "Disabled" };
    Ok(Written::changed(format!(
        "{verb} MCP server `{shown_name}` in {shown}."
    )))
}

#[cfg(test)]
#[path = "write_tests.rs"]
mod tests;
