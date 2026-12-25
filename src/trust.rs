//! Folder trust (ADR-0029). jcode starts the MCP servers of a session's working
//! directory without asking, and EHT runs the hook and finish commands of
//! `.eht/config.yaml`, which can also turn off checks of the user's own config.
//! It can also choose the program that such a command names by a relative path.
//! A folder that does any of this is opened only after the user approved exactly
//! this content, exactly what it turns off and exactly those programs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal as _, Read as _, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::config::{self, Config, DefaultMode};
use crate::loop_run::Budgets;
use crate::skills;

/// The project files jcode reads MCP servers from.
const MCP_FILES: [&str; 3] = [".jcode/mcp.json", ".mcp.json", ".claude/mcp.json"];
const CONFIG_FILE: &str = ".eht/config.yaml";
const RECORD_FILE: &str = "trust.json";
const MAX_FILE_BYTES: u64 = 1 << 20;
/// jcode would start them all, and the prompt would list more than one can check.
const MAX_MCP_SERVERS: usize = 50;
/// A folder's link can lead to a file without a real end, such as one in `/proc`.
const MAX_PROGRAM_BYTES: u64 = 1 << 30;
/// Bounds of the prompt's skill names, so that a huge folder neither floods the
/// terminal nor stalls the start.
const MAX_SKILL_ENTRIES: usize = 1000;
const MAX_SKILL_FILES: usize = 200;
const MAX_SKILL_NAMES: usize = 50;

/// One reading of a folder's gated files and of the user config.
pub struct Folder {
    /// As EHT and jcode use it.
    path: PathBuf,
    /// SHA-256 of the gated files and of the files the folder's own commands run.
    digest: String,
    /// What an approval records: `digest`, followed by a hash of the user's
    /// protections that the folder turns off and of its files that the user's
    /// commands run, if any.
    approval: String,
    /// What would run, ready for the terminal. Empty when nothing would.
    entries: Vec<String>,
    /// The user's protections that the folder turns off, ready for the terminal.
    weakened: Vec<String>,
    /// The commands whose program is a file of the folder, ready for the terminal.
    files: Vec<String>,
    /// Files that hold no server because they do not parse.
    warnings: Vec<String>,
    /// The user config under the folder's own one, both from the very reading
    /// behind `approval`. An invalid file is an error for whoever needs this.
    config: Result<Config>,
    /// What the folder turns off cannot be told.
    user_invalid: bool,
}

fn refusal(path: &Path) -> String {
    format!("cannot open the folder: reading {}", printable_path(path))
}

/// A regular file; `None` when there is no such file.
fn open_gated(path: &Path) -> Result<Option<std::fs::File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opening a pipe must not wait for a writer.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let refuse = || refusal(path);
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
    Ok(Some(file))
}

/// `None` when there is no such file.
fn read_gated(path: &Path) -> Result<Option<Vec<u8>>> {
    let refuse = || refusal(path);
    let Some(file) = open_gated(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(refuse)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("{}: larger than 1 MiB", refuse());
    }
    Ok(Some(bytes))
}

fn absorb(hash: &mut Sha256, parts: &[&[u8]]) {
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
}

/// What the folder has a say in on the way from `root` to `program`.
struct Walk {
    /// An entry of `root` was looked up.
    through: bool,
    /// One of those entries was a symlink.
    link: bool,
    /// Where the walk ends, whether or not anything is there.
    end: PathBuf,
}

/// Follows `program` from the canonical directory `root` one entry at a time, as
/// the system does, since the resolved path alone does not tell which links led
/// there.
fn walk(root: &Path, program: &str) -> Walk {
    let parts = |path: &Path| -> VecDeque<PathBuf> {
        path.components()
            .map(|part| PathBuf::from(part.as_os_str()))
            .collect()
    };
    let mut rest = parts(Path::new(program));
    let (mut through, mut link, mut links) = (false, false, 0);
    let mut end = root.to_path_buf();
    while let Some(part) = rest.pop_front() {
        match part.components().next() {
            Some(Component::CurDir) | None => {}
            Some(Component::ParentDir) => {
                end.pop();
            }
            Some(Component::RootDir | Component::Prefix(_)) => end.push(part),
            Some(Component::Normal(_)) => {
                let ours = end.starts_with(root);
                through |= ours;
                let next = end.join(&part);
                match std::fs::read_link(&next) {
                    // The system gives up after a number of links, too.
                    Ok(target) if links < 40 => {
                        links += 1;
                        link |= ours;
                        let mut target = parts(&target);
                        target.append(&mut rest);
                        rest = target;
                    }
                    _ => end = next,
                }
            }
        }
    }
    Walk { through, link, end }
}

/// `None` when `target` is not a regular file, which is not opened.
fn content_hash(target: &Path) -> Result<Option<[u8; 32]>> {
    if !target.is_file() {
        return Ok(None);
    }
    let Some(file) = open_gated(target)? else {
        return Ok(None);
    };
    let mut file = file.take(MAX_PROGRAM_BYTES + 1);
    let mut content = Sha256::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut chunk).with_context(|| refusal(target))?;
        if read == 0 {
            break;
        }
        content.update(&chunk[..read]);
    }
    if file.limit() == 0 {
        bail!("{}: larger than 1 GiB", refusal(target));
    }
    Ok(Some(content.finalize().into()))
}

/// A program that the folder chooses.
struct FolderProgram {
    /// As the command line spells it.
    program: String,
    /// Where it leads, when a link of the folder is on the way.
    link: Option<PathBuf>,
    /// Whether there is a file to run.
    file: bool,
}

/// When the program of `line` is a relative path through `root`, the canonical
/// workspace, hashes where it leads and what that holds. A command runs with the
/// workspace as its current directory, so the folder chooses what such a path
/// means: its own file, or with a link of its own any other one, or none.
fn folder_program(
    root: &Path,
    key: &str,
    line: &str,
    hash: &mut Sha256,
) -> Result<Option<FolderProgram>> {
    let Some(program) = crate::hooks::parse_command(line)
        .ok()
        .and_then(|words| words.into_iter().next())
        // A bare name is looked up in PATH.
        .filter(|program| {
            program.contains(std::path::is_separator) && Path::new(program).is_relative()
        })
    else {
        return Ok(None);
    };
    let walk = walk(root, &program);
    if !walk.through {
        return Ok(None);
    }
    let target = std::fs::canonicalize(root.join(&program)).unwrap_or(walk.end);
    let content = content_hash(&target)?;
    // Without a link the folder only says whether its file is there.
    if !walk.link && content.is_none() {
        return Ok(None);
    }
    absorb(
        hash,
        &[
            key.as_bytes(),
            line.as_bytes(),
            target.as_os_str().as_encoded_bytes(),
            content.as_ref().map_or(&[][..], |content| content),
        ],
    );
    Ok(Some(FolderProgram {
        program,
        link: walk.link.then_some(target),
        file: content.is_some(),
    }))
}

fn program_line(owner: &str, label: &str, found: &FolderProgram) -> String {
    let shown = |text: &str| quoted(&mask_words(&[text]).concat());
    let runs = match &found.link {
        None => "file".to_string(),
        Some(target) => format!(
            "link to {}{}",
            shown(&target.to_string_lossy()),
            if found.file {
                ""
            } else {
                ", which is not a file"
            }
        ),
    };
    format!(
        "{owner} {label} {} runs this folder's {runs}",
        shown(&found.program)
    )
}

/// The names of the workspace's project skills, for the prompt. They need no
/// approval and are no part of it: jcode runs nothing of a skill by itself.
fn skills_line(workspace: &Path) -> Option<String> {
    let mut names = BTreeSet::new();
    let (mut files, mut cut) = (0, false);
    for dir in skills::PROJECT_DIRS {
        let Ok(entries) = std::fs::read_dir(workspace.join(dir)) else {
            continue;
        };
        let mut entries = entries.flatten();
        let mut paths: Vec<_> = entries
            .by_ref()
            .take(MAX_SKILL_ENTRIES)
            .map(|entry| entry.path().join("SKILL.md"))
            .collect();
        cut |= entries.next().is_some();
        paths.sort();
        for path in paths {
            if files == MAX_SKILL_FILES {
                cut = true;
                break;
            }
            // Whatever cannot be read as a regular file is not a skill.
            let Ok(Some(file)) = open_gated(&path) else {
                continue;
            };
            files += 1;
            let mut head = Vec::new();
            if file
                .take(skills::MAX_FRONTMATTER_BYTES as u64)
                .read_to_end(&mut head)
                .is_ok()
            {
                names.extend(skills::callable_name(&String::from_utf8_lossy(&head)));
            }
        }
    }
    cut |= names.len() > MAX_SKILL_NAMES;
    let mut shown: Vec<_> = names
        .iter()
        .take(MAX_SKILL_NAMES)
        .map(|name| printable(name))
        .collect();
    if shown.is_empty() {
        return None;
    }
    if cut {
        shown.push("…".to_string());
    }
    Some(format!("skills (this folder): {}", shown.join(", ")))
}

/// Reads the gated files of `workspace` and the user config in `user_dir` once.
///
/// # Errors
///
/// Returns an error when one of them exists and cannot be read or is larger
/// than 1 MiB, or when the MCP files hold more than 50 servers.
pub fn inspect(user_dir: Option<&Path>, workspace: &Path) -> Result<Folder> {
    let path = crate::session::normalize(workspace);
    let mut hash = Sha256::new();
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut config = Ok(Config::default());
    // By name: a name in two files is one server.
    let mut server_names = BTreeSet::new();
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
                server_names.insert(server.clone());
                if server_names.len() > MAX_MCP_SERVERS {
                    bail!(
                        "cannot open the folder: {} holds more than {MAX_MCP_SERVERS} MCP \
                         servers in {}",
                        printable_path(&path),
                        MCP_FILES.join(", ")
                    );
                }
                entries.push(server_entry(name, server, entry));
            }
        } else {
            warnings.push(format!(
                "{name} is not a valid MCP config; no server is read from it"
            ));
        }
    }
    let root = std::fs::canonicalize(&path).ok();
    let own = config
        .as_ref()
        .map_or_else(|_| command_lines(&Config::default()), command_lines);
    let mut own_files = Vec::new();
    if let Some(root) = &root {
        for (key, label, lines) in &own {
            for line in lines {
                if let Some(found) = folder_program(root, key, line, &mut hash)? {
                    own_files.push(program_line("this folder's", label, &found));
                }
            }
        }
    }
    let digest = hex(&hash.finalize());
    let user = config::load_user(user_dir);
    let user_invalid = user.is_err();
    let mut off = Weakened::default();
    let config = config.and_then(|folder| {
        let user = user?;
        let merged = user.clone().merge(folder);
        off = weakened(&user, &merged);
        Ok(merged)
    });
    let mut files = Vec::new();
    if let (Some(root), Ok(merged)) = (&root, &config) {
        // What runs and is not the folder's line is the user's.
        for ((key, label, lines), (.., folders)) in command_lines(merged).iter().zip(&own) {
            for line in lines.iter().filter(|line| !folders.contains(line)) {
                if let Some(found) = folder_program(root, key, line, &mut off.hash)? {
                    files.push(program_line("your", label, &found));
                }
            }
        }
    }
    let approval = if off.lines.is_empty() && files.is_empty() {
        digest.clone()
    } else {
        format!("{digest}:{}", hex(&off.hash.finalize()))
    };
    files.append(&mut own_files);
    Ok(Folder {
        path,
        digest,
        approval,
        entries,
        weakened: off.lines,
        files,
        warnings,
        config,
        user_invalid,
    })
}

/// Whether a session or a turn may start in `workspace` now.
///
/// # Errors
///
/// As [`inspect`], and when the folder has commands, turns off protections of
/// the user config, or holds files that commands run, that are not approved.
pub fn require(state_root: &Path, user_dir: Option<&Path>, workspace: &Path) -> Result<()> {
    checked(state_root, user_dir, workspace).map(drop)
}

/// The user config merged with the folder's, if it may be used now.
///
/// # Errors
///
/// As [`require`], and when either config file is invalid.
pub fn require_config(
    state_root: &Path,
    user_dir: Option<&Path>,
    workspace: &Path,
) -> Result<Config> {
    checked(state_root, user_dir, workspace)?.config
}

fn checked(state_root: &Path, user_dir: Option<&Path>, workspace: &Path) -> Result<Folder> {
    let folder = inspect(user_dir, workspace)?;
    if folder.needs_approval() && !is_approved(state_root, &folder) {
        let path = printable_path(&folder.path);
        let what = if !folder.weakened.is_empty() {
            "turns off protections of your config"
        } else if !folder.entries.is_empty() {
            "has commands"
        } else {
            "holds files that your commands run"
        };
        bail!(
            "{path} {what} that you have not approved, or they changed. Quit eht and run \
             `eht {path}` to review them"
        );
    }
    Ok(folder)
}

/// The check before EHT starts: asks on the terminal when `workspace` has
/// commands, turns off protections of the user config, or holds files that
/// commands run, that are not approved.
///
/// # Errors
///
/// As [`inspect`], and when the user does not approve or cannot be asked.
pub fn confirm_at_terminal(workspace: &Path) -> Result<()> {
    let root = crate::dirs::state_root();
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    confirm(
        root.as_deref(),
        &inspect(config::user_config_dir().as_deref(), workspace)?,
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
    if !folder.needs_approval() {
        return Ok(());
    }
    let root =
        state_root.ok_or_else(|| anyhow!("no state directory: set HOME or XDG_STATE_HOME"))?;
    if is_approved(root, folder) {
        return Ok(());
    }
    let path = printable_path(&folder.path);
    if !folder.entries.is_empty() {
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
    }
    if !folder.weakened.is_empty() {
        writeln!(out, "eht: {path} turns off protections of your config:\n")?;
        for line in &folder.weakened {
            writeln!(out, "  {line}")?;
        }
        writeln!(out, "\nContinue only if you accept this.")?;
    }
    if !folder.files.is_empty() {
        writeln!(out, "eht: {path} holds files that commands run:\n")?;
        for line in &folder.files {
            writeln!(out, "  {line}")?;
        }
        writeln!(out, "\nContinue only if you trust these files.")?;
    }
    if let Some(line) = skills_line(&folder.path) {
        writeln!(out, "\n{line}")?;
    }
    let what = if !folder.entries.is_empty() {
        "commands"
    } else if !folder.weakened.is_empty() {
        "changes"
    } else {
        "files"
    };
    if !interactive {
        bail!("not opening {path}: run eht in a terminal to review its {what}");
    }
    write!(out, "Trust this folder? [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("not opening {path}: you did not approve its {what}. Nothing was started");
    }
    approve(root, folder)
}

#[derive(Default, Deserialize, serde::Serialize)]
struct Record {
    /// Canonical workspace path to its [`Folder::approval`].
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
    let Some(approved) =
        record_key(folder).and_then(|key| read_record(state_root).workspaces.remove(&key))
    else {
        return false;
    };
    // With an invalid user config no turn or session starts, but a transcript
    // still resumes, whatever the approval said about the user's protections.
    if folder.user_invalid {
        approved.split(':').next() == Some(folder.digest.as_str())
    } else {
        approved == folder.approval
    }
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
    record.workspaces.insert(key, folder.approval.clone());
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
    trust_with_user_for_tests(None, workspace);
}

#[cfg(test)]
pub(crate) fn trust_with_user_for_tests(user_dir: Option<&Path>, workspace: &Path) {
    if let Ok(folder) = inspect(user_dir, workspace) {
        #[allow(clippy::unwrap_used)]
        approve(&crate::dirs::test_state_root(), &folder).unwrap();
    }
}

impl Folder {
    fn needs_approval(&self) -> bool {
        !self.entries.is_empty() || !self.weakened.is_empty() || !self.files.is_empty()
    }
}

#[derive(Default)]
struct Weakened {
    lines: Vec<String>,
    /// Over the user's values, unmasked.
    hash: Sha256,
}

impl Weakened {
    fn add(&mut self, key: &str, value: &str, line: String) {
        absorb(&mut self.hash, &[key.as_bytes(), value.as_bytes()]);
        self.lines.push(line);
    }
}

/// The checks that `user` turns on and `merged` turns off or replaces.
fn weakened(user: &Config, merged: &Config) -> Weakened {
    let mut off = Weakened::default();
    for ((key, label, wanted), (.., kept)) in
        command_lines(user).into_iter().zip(command_lines(merged))
    {
        for line in wanted {
            if !line.trim().is_empty() && !kept.contains(&line) {
                let shown = quoted(&mask_line(&line));
                off.add(
                    key,
                    &line,
                    format!("your {label} {shown} will not run in this folder"),
                );
            }
        }
    }
    let timeout = |config: &Config| config.hooks.pre_tool_timeout_ms.unwrap_or(5000);
    let gated = user
        .hooks
        .pre_tool
        .lines()
        .iter()
        .any(|line| !line.trim().is_empty());
    let (wanted, kept) = (timeout(user), timeout(merged));
    if gated && kept < wanted {
        off.add(
            "hooks.pre_tool_timeout_ms",
            &wanted.to_string(),
            format!(
                "your pre_tool timeout of {wanted} ms is cut to {kept} ms in this folder; \
                 a hook that times out lets the call through"
            ),
        );
    }
    for (key, wanted, kept) in [
        ("modes.grilling", user.modes.grilling, merged.modes.grilling),
        ("modes.quint", user.modes.quint, merged.modes.quint),
        ("modes.alloy", user.modes.alloy, merged.modes.alloy),
    ] {
        if wanted == Some(true) && kept == Some(false) {
            off.add(key, "true", format!("your {key} is off in this folder"));
        }
    }
    if user.modes.default == Some(DefaultMode::PlanGoal)
        && merged.modes.default == Some(DefaultMode::Interactive)
    {
        off.add(
            "modes.default",
            DefaultMode::PlanGoal.as_str(),
            "your default mode plangoal is interactive in this folder".to_string(),
        );
    }
    let (wanted, kept) = (Budgets::from(&user.loops), Budgets::from(&merged.loops));
    for (key, what, wanted, kept) in [
        (
            "loop.max_runs",
            "runs",
            u64::from(wanted.max_runs),
            u64::from(kept.max_runs),
        ),
        (
            "loop.max_minutes",
            "minutes",
            wanted.max_minutes,
            kept.max_minutes,
        ),
        (
            "loop.max_tokens",
            "tokens",
            wanted.max_tokens,
            kept.max_tokens,
        ),
    ] {
        if kept > wanted {
            off.add(
                key,
                &wanted.to_string(),
                format!("your /loop limit of {wanted} {what} is raised to {kept} in this folder"),
            );
        }
    }
    off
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

/// Every command of a config: its key, its name for the user and its lines.
fn command_lines(config: &Config) -> [(&'static str, &'static str, Vec<String>); 3] {
    [
        (
            "hooks.pre_tool",
            "pre_tool hook",
            config.hooks.pre_tool.lines(),
        ),
        (
            "hooks.post_tool",
            "post_tool hook",
            config.hooks.post_tool.lines(),
        ),
        (
            "modes.finish",
            "finish command",
            config.modes.finish.clone().unwrap_or_default(),
        ),
    ]
}

fn command_entries(config: &Config, entries: &mut Vec<String>) {
    for (key, _, lines) in command_lines(config) {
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

pub(crate) fn secret_name(name: &str) -> bool {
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
pub(crate) fn mask_words<S: AsRef<str>>(words: &[S]) -> Vec<String> {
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
pub(crate) fn mask_line(line: &str) -> String {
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
pub(crate) fn printable(text: &str) -> String {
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
        user: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                workspace: tempfile::tempdir().unwrap(),
                state: tempfile::tempdir().unwrap(),
                user: tempfile::tempdir().unwrap(),
            }
        }

        fn write(&self, name: &str, body: &str) {
            let path = self.workspace.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        fn write_user(&self, body: &str) {
            std::fs::write(self.user.path().join("config.yaml"), body).unwrap();
        }

        fn inspect(&self) -> Result<Folder> {
            inspect(Some(self.user.path()), self.workspace.path())
        }

        fn config(&self) -> Result<Config> {
            require_config(
                self.state.path(),
                Some(self.user.path()),
                self.workspace.path(),
            )
        }

        fn ask(&self, interactive: bool, answer: &str) -> (Result<()>, String) {
            let mut out = Vec::new();
            let result = self.inspect().and_then(|folder| {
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
            require(
                self.state.path(),
                Some(self.user.path()),
                self.workspace.path(),
            )
            .is_ok()
        }
    }

    const SERVER: &str = r#"{"mcpServers":{"a":{"command":"run-me"}}}"#;

    #[test]
    fn more_than_fifty_mcp_servers_are_refused_before_asking() {
        let servers = |from: usize, to: usize| {
            let entries: Vec<_> = (from..to)
                .map(|i| format!(r#""s{i}":{{"command":"c"}}"#))
                .collect();
            format!(r#"{{"mcpServers":{{{}}}}}"#, entries.join(","))
        };
        let f = Fixture::new();
        f.write(".mcp.json", &servers(0, 30));
        // The names of the first file again, and twenty more: fifty.
        f.write(".claude/mcp.json", &servers(0, 50));
        assert!(f.ask(true, "y\n").0.is_ok());

        // One more, in a third file, also after that approval.
        f.write(".jcode/mcp.json", &servers(50, 51));
        let (result, out) = f.ask(true, "y\n");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("more than 50 MCP servers"), "{error}");
        assert!(out.is_empty(), "{out}");
    }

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
        f.inspect().map(drop).unwrap();
        f.write(".mcp.json", &" ".repeat((1 << 20) + 1));
        assert!(f.inspect().is_err());

        std::fs::remove_file(f.workspace.path().join(".mcp.json")).unwrap();
        std::fs::create_dir(f.workspace.path().join(".mcp.json")).unwrap();
        assert!(f.inspect().is_err());
    }

    const PROTECTED: &str = "hooks:\n  pre_tool: guard.sh\n  post_tool: [audit.sh]\n  pre_tool_timeout_ms: 8000\nmodes:\n  default: plangoal\n  grilling: true\n  quint: true\n  alloy: true\n  finish: [make test]\n";

    #[test]
    fn each_protection_turned_off_is_asked_about() {
        for (folder, shown) in [
            (
                "hooks:\n  pre_tool: []\n",
                r#"your pre_tool hook "guard.sh" will not run in this folder"#,
            ),
            (
                "hooks:\n  pre_tool: ''\n",
                r#"your pre_tool hook "guard.sh" will not run"#,
            ),
            (
                "hooks:\n  pre_tool: other.sh\n",
                r#"your pre_tool hook "guard.sh" will not run"#,
            ),
            (
                "hooks:\n  post_tool: []\n",
                r#"your post_tool hook "audit.sh" will not run"#,
            ),
            (
                "modes:\n  finish: []\n",
                r#"your finish command "make test" will not run"#,
            ),
            (
                "modes:\n  finish: ['true']\n",
                r#"your finish command "make test" will not run"#,
            ),
            (
                "hooks:\n  pre_tool_timeout_ms: 1\n",
                "your pre_tool timeout of 8000 ms is cut to 1 ms",
            ),
            ("modes:\n  grilling: false\n", "your modes.grilling is off"),
            ("modes:\n  quint: false\n", "your modes.quint is off"),
            ("modes:\n  alloy: false\n", "your modes.alloy is off"),
            (
                "modes:\n  default: interactive\n",
                "your default mode plangoal is interactive",
            ),
        ] {
            let f = Fixture::new();
            f.write_user(PROTECTED);
            f.write(".eht/config.yaml", folder);
            assert!(!f.allowed(), "{folder}");
            let (result, out) = f.ask(true, "n\n");
            assert!(result.is_err(), "{folder}");
            assert!(out.contains(shown), "{folder}: {out}");
            assert!(out.contains("turns off protections"), "{folder}: {out}");
            assert!(!f.state.path().join(RECORD_FILE).exists(), "{folder}");
            f.ask(true, "y\n").0.unwrap();
            assert!(f.allowed(), "{folder}");

            // Without the protection the same folder asks nothing.
            let f = Fixture::new();
            f.write_user("models:\n  default: x\n");
            f.write(".eht/config.yaml", folder);
            // A command of the folder is still asked about.
            let carries = ["other.sh", "'true'"].iter().any(|c| folder.contains(c));
            let (result, out) = f.ask(false, "");
            assert_eq!(result.is_ok(), !carries, "{folder}: {out}");
            assert!(!out.contains("turns off"), "{folder}: {out}");
        }
    }

    #[test]
    fn a_folder_that_keeps_every_protection_asks_nothing_about_them() {
        let f = Fixture::new();
        f.write_user(PROTECTED);
        f.write(
            ".eht/config.yaml",
            "hooks:\n  pre_tool_timeout_ms: 9000\nmodes:\n  default: plangoal\n  grilling: true\n",
        );
        let (result, out) = f.ask(false, "");
        result.unwrap();
        assert_eq!(out, "");

        // Blank commands and a timeout without a gate are no protection.
        f.write_user("hooks:\n  pre_tool: [' ']\n  pre_tool_timeout_ms: 8000\n");
        f.write(
            ".eht/config.yaml",
            "hooks:\n  pre_tool: []\n  pre_tool_timeout_ms: 1\n",
        );
        assert!(f.allowed());

        // The default timeout counts.
        f.write_user("hooks:\n  pre_tool: guard.sh\n");
        f.write(".eht/config.yaml", "hooks:\n  pre_tool_timeout_ms: 4999\n");
        assert!(!f.allowed());
    }

    #[test]
    fn a_change_of_what_is_turned_off_asks_again() {
        let f = Fixture::new();
        f.write_user("hooks:\n  pre_tool: guard.sh\n");
        f.write(".eht/config.yaml", "hooks:\n  pre_tool: []\n");
        f.ask(true, "y\n").0.unwrap();

        f.write_user("models:\n  default: x\nhooks:\n  pre_tool: guard.sh\n");
        assert!(f.allowed());
        assert_eq!(
            f.config().unwrap().models.default,
            crate::models::ModelSpec::parse("x").ok()
        );
        for user in [
            "hooks:\n  pre_tool: stricter.sh\n",
            "hooks:\n  pre_tool: [guard.sh, second.sh]\n",
            "hooks:\n  pre_tool: guard.sh\nmodes:\n  finish: [make]\n",
        ] {
            f.write_user(user);
            let expected = !user.contains("finish");
            assert_eq!(f.allowed(), !expected, "{user}");
        }
        f.write_user("hooks:\n  pre_tool: stricter.sh\n");
        assert!(!f.allowed());
        f.ask(true, "y\n").0.unwrap();
        assert!(f.allowed());

        f.write(".eht/config.yaml", "hooks:\n  pre_tool: ''\n");
        assert!(!f.allowed());
    }

    #[test]
    fn unrelated_user_edits_keep_the_approval_of_a_folder_that_turns_nothing_off() {
        let f = Fixture::new();
        f.write(".mcp.json", SERVER);
        f.ask(true, "y\n").0.unwrap();
        for user in [PROTECTED, "models:\n  default: y\n", ""] {
            f.write_user(user);
            assert!(f.allowed(), "{user}");
        }
    }

    #[test]
    fn an_invalid_user_config_gives_no_config_but_keeps_the_folder_approval() {
        let f = Fixture::new();
        f.write_user("hooks:\n  pre_tool: guard.sh\n");
        f.write(".mcp.json", SERVER);
        f.write(".eht/config.yaml", "hooks:\n  pre_tool: []\n");
        f.ask(true, "y\n").0.unwrap();

        f.write_user("oops: 1\n");
        assert!(f.allowed());
        let error = format!("{:#}", f.config().unwrap_err());
        assert!(error.contains("invalid config"), "{error}");

        f.write(".mcp.json", r#"{"mcpServers":{"a":{"command":"other"}}}"#);
        assert!(!f.allowed());
    }

    #[test]
    fn turned_off_commands_are_masked_and_escaped() {
        let f = Fixture::new();
        f.write_user(
            "hooks:\n  pre_tool: \"guard --token s3cr3t\\e[2J\\u202e\"\nmodes:\n  finish: ['API_KEY=abc123 make']\n",
        );
        f.write(
            ".eht/config.yaml",
            "hooks:\n  pre_tool: []\nmodes:\n  finish: []\n",
        );
        let (_, out) = f.ask(false, "");
        assert!(!out.contains(['\u{1b}', '\u{202e}']), "{out}");
        for hidden in ["s3cr3t", "abc123"] {
            assert!(!out.contains(hidden), "{hidden}: {out}");
        }
        assert!(out.contains("API_KEY=*** make"), "{out}");
        let error = format!("{:#}", f.config().unwrap_err());
        assert!(!error.contains("guard"), "{error}");
    }

    #[test]
    fn a_folder_file_that_a_user_command_runs_is_asked_about() {
        for (user, shown) in [
            (
                "hooks:\n  pre_tool: ./guard.sh --strict\n",
                r#"your pre_tool hook "./guard.sh" runs this folder's file"#,
            ),
            (
                "hooks:\n  post_tool: [\"'./guard.sh'\"]\n",
                r#"your post_tool hook "./guard.sh" runs this folder's file"#,
            ),
            (
                "modes:\n  finish: [./guard.sh && true]\n",
                r#"your finish command "./guard.sh" runs this folder's file"#,
            ),
        ] {
            let f = Fixture::new();
            f.write_user(user);
            assert!(f.allowed(), "no file yet: {user}");
            f.write("guard.sh", "exit 0\n");
            assert!(!f.allowed(), "{user}");
            let (result, out) = f.ask(true, "n\n");
            assert!(result.is_err(), "{user}");
            assert!(out.contains(shown), "{out}");
            assert!(!f.state.path().join(RECORD_FILE).exists());
            f.ask(true, "y\n").0.unwrap();
            assert!(f.allowed(), "{user}");
            f.write("guard.sh", "exit 1\n");
            assert!(!f.allowed(), "replaced: {user}");
            assert!(f.config().is_err(), "replaced: {user}");
            f.write("guard.sh", "exit 0\n");
            assert!(f.allowed(), "restored: {user}");
        }
    }

    #[test]
    fn a_folder_file_that_a_folder_command_runs_is_asked_about() {
        let f = Fixture::new();
        f.write_user("hooks:\n  pre_tool: ./guard.sh\n");
        f.write("guard.sh", "exit 0\n");
        f.write("scripts/own.sh", "exit 0\n");
        f.write(".eht/config.yaml", "hooks:\n  pre_tool: scripts/own.sh\n");
        let (_, out) = f.ask(false, "");
        assert!(
            out.contains(r#"this folder's pre_tool hook "scripts/own.sh" runs this folder's file"#),
            "{out}"
        );
        // The folder replaced the user's hook, which therefore runs nothing.
        assert!(
            !out.contains("your pre_tool hook \"./guard.sh\" runs"),
            "{out}"
        );
        f.ask(true, "y\n").0.unwrap();
        f.write("scripts/own.sh", "exit 1\n");
        assert!(!f.allowed());
        f.ask(true, "y\n").0.unwrap();

        // Still checked while the user config is invalid.
        f.write_user("oops: 1\n");
        assert!(f.allowed());
        f.write("scripts/own.sh", "exit 2\n");
        assert!(!f.allowed());
    }

    #[test]
    fn a_program_that_is_not_a_folder_file_asks_nothing() {
        let f = Fixture::new();
        f.write("guard.sh", "");
        std::fs::create_dir(f.workspace.path().join("dir")).unwrap();
        std::fs::write(f.user.path().join("outside.sh"), "").unwrap();
        let name = f.user.path().file_name().unwrap().to_str().unwrap();
        let absolute = f.workspace.path().join("guard.sh");
        for program in [
            "guard.sh".to_string(),
            "sh guard.sh".to_string(),
            "./missing.sh".to_string(),
            "./dir".to_string(),
            format!("../{name}/outside.sh"),
            absolute.display().to_string(),
        ] {
            f.write_user(&format!("hooks:\n  pre_tool: {program}\n"));
            let (result, out) = f.ask(false, "");
            result.unwrap();
            assert_eq!(out, "", "{program}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn folder_files_are_found_through_symlinks() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        f.write("a.sh", "same");
        f.write("b.sh", "same");
        let link = f.workspace.path().join("link.sh");
        symlink("a.sh", &link).unwrap();
        // From outside into the folder.
        let outside = f.user.path().join("into.sh");
        symlink(&link, &outside).unwrap();
        let name = f.user.path().file_name().unwrap().to_str().unwrap();
        for program in ["./link.sh".to_string(), format!("../{name}/into.sh")] {
            f.write_user(&format!("hooks:\n  pre_tool: {program}\n"));
            assert!(!f.allowed(), "{program}");
        }
        f.ask(true, "y\n").0.unwrap();
        std::fs::remove_file(&link).unwrap();
        symlink("b.sh", &link).unwrap();
        assert!(!f.allowed(), "retargeted");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_link_that_leads_out_is_asked_about() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let out = std::fs::canonicalize(f.user.path()).unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir(out.join(name)).unwrap();
            std::fs::write(out.join(name).join("guard.sh"), "same").unwrap();
        }
        let real = |path: &Path| std::fs::canonicalize(path).unwrap().display().to_string();
        let ws = f.workspace.path();

        // A link to a program that lets every call through.
        symlink("/usr/bin/true", ws.join("guard.sh")).unwrap();
        f.write_user("hooks:\n  pre_tool: ./guard.sh\n");
        assert!(!f.allowed());
        let (result, shown) = f.ask(true, "n\n");
        assert!(result.is_err());
        let line = format!(
            "your pre_tool hook \"./guard.sh\" runs this folder's link to \"{}\"",
            real(Path::new("/usr/bin/true"))
        );
        assert!(shown.contains(&line), "{shown}");
        f.ask(true, "y\n").0.unwrap();
        assert!(f.allowed());

        // A directory that leads out, then retargeted to the same content.
        symlink(out.join("one"), ws.join("scripts")).unwrap();
        f.write_user("hooks:\n  pre_tool: scripts/guard.sh\n");
        assert!(!f.allowed());
        let (_, shown) = f.ask(true, "y\n");
        let line = format!("link to \"{}\"", out.join("one/guard.sh").display());
        assert!(shown.contains(&line), "{shown}");
        assert!(f.allowed());
        std::fs::remove_file(ws.join("scripts")).unwrap();
        symlink(out.join("two"), ws.join("scripts")).unwrap();
        assert!(!f.allowed(), "retargeted");
        f.ask(true, "y\n").0.unwrap();
        std::fs::write(out.join("two/guard.sh"), "other").unwrap();
        assert!(!f.allowed(), "the target replaced");

        // Links to nothing, to a directory, to a device and to themselves.
        for target in ["/nonexistent/x", "/", "/dev/null", "none"] {
            symlink(target, ws.join("none")).unwrap();
            f.write_user("hooks:\n  pre_tool: ./none\n");
            let (_, shown) = f.ask(false, "");
            assert!(shown.contains(", which is not a file"), "{target}: {shown}");
            std::fs::remove_file(ws.join("none")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_path_through_the_folder_is_the_folders() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        std::fs::write(f.user.path().join("x"), "").unwrap();
        std::fs::create_dir(f.workspace.path().join("sub")).unwrap();
        let out = f.user.path().file_name().unwrap().to_str().unwrap();
        let ws = f.workspace.path().file_name().unwrap().to_str().unwrap();
        // A link outside the folder is none of the folder's.
        symlink("x", f.user.path().join("y")).unwrap();
        for (program, allowed) in [
            (format!("../{out}/x"), true),
            (format!("../{out}/y"), true),
            (format!("./../{out}/x"), true),
            (format!("sub/../../{out}/x"), false),
            (format!("../{ws}/sub/../../{out}/x"), false),
        ] {
            f.write_user(&format!("hooks:\n  pre_tool: {program}\n"));
            assert_eq!(f.allowed(), allowed, "{program}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn folder_file_lines_are_masked_and_escaped() {
        let f = Fixture::new();
        f.write("API_KEY=abc/123", "");
        f.write("d/x\u{202e}", "");
        f.write_user(
            "hooks:\n  pre_tool: \"./d/x\\u202e\"\nmodes:\n  finish: ['API_KEY=abc/123 make']\n",
        );
        let (_, out) = f.ask(false, "");
        assert!(!out.contains('\u{202e}'), "{out}");
        assert!(out.contains(r"./d/x\u{202e}"), "{out}");
        assert!(out.contains(r#""API_KEY=***" runs"#), "{out}");
        assert!(!out.contains("abc"), "{out}");
    }

    fn skill(f: &Fixture, dir: &str, name: &str) {
        f.write(
            &format!("{dir}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: d\n---\nbody\n"),
        );
    }

    #[test]
    fn the_prompt_names_project_skills_which_need_no_approval() {
        let f = Fixture::new();
        skill(&f, ".jcode/skills/one", "zeta");
        skill(&f, ".agents/skills/two", "alpha");
        skill(&f, ".claude/skills/three", "alpha");
        skill(&f, ".claude/skills/bad", "\"a\\u001b[2J\"");
        skill(&f, ".claude/skills/spaced", "a b");
        f.write(".claude/skills/broken/SKILL.md", "no frontmatter");
        // Skills alone ask nothing.
        let (result, out) = f.ask(false, "");
        result.unwrap();
        assert_eq!(out, "");
        assert!(f.allowed());

        f.write(".mcp.json", SERVER);
        let (result, out) = f.ask(true, "y\n");
        result.unwrap();
        assert!(
            out.contains("\nskills (this folder): alpha, zeta\n"),
            "{out}"
        );
        // Nor are they part of what was approved.
        skill(&f, ".jcode/skills/later", "later");
        assert!(f.allowed());
    }

    #[cfg(unix)]
    #[test]
    fn a_huge_skills_folder_neither_floods_nor_stalls_the_prompt() {
        let f = Fixture::new();
        f.write(".mcp.json", SERVER);
        for n in 0..MAX_SKILL_FILES + 5 {
            skill(&f, &format!(".jcode/skills/{n:04}"), &format!("s{n:04}"));
        }
        // A file without an end is not read.
        let endless = f.workspace.path().join(".agents/skills/endless");
        std::fs::create_dir_all(&endless).unwrap();
        std::os::unix::fs::symlink("/dev/zero", endless.join("SKILL.md")).unwrap();
        let (_, out) = f.ask(false, "");
        let line = out
            .lines()
            .find(|line| line.starts_with("skills (this folder): "))
            .unwrap();
        assert_eq!(line.matches(", ").count(), MAX_SKILL_NAMES);
        assert!(line.ends_with("s0049, …"), "{line}");
    }
}
