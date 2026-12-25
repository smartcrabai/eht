//! One-time import of the session index that eht 0.4.0 kept in
//! `<workspace>/.eht/sessions.json` (ADR-0033).
//!
//! The file lies in the repository, so anyone can plant it: it only proposes
//! jcode session ids. A Session is listed when jcode's own record of that id
//! says it belongs to this very folder. Nothing in the workspace is written.
//!
//! The caller checks folder trust (ADR-0029) before [`run`].

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::session::SessionStore;
use crate::types::{AUTO_PROVIDER, ProviderId, Session, SessionStatus, Workspace};

const OLD_DIR: &str = ".eht";
const OLD_INDEX: &str = ".eht/sessions.json";
/// The state of the import, in the workspace's state directory.
const MARKER: &str = "import-0.4.0.json";
const MAX_OLD_BYTES: u64 = 4 << 20;
const MAX_OLD_ENTRIES: usize = 10_000;
const MAX_ID_BYTES: usize = 128;
const MAX_TIME_BYTES: usize = 64;
/// A jcode record holds its whole conversation.
const MAX_RECORD_BYTES: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum State {
    #[default]
    NotImported,
    InProgress,
    Done,
    Refused,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Marker {
    state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Why nothing, or not everything, was imported: one line for the user.
type Reason = &'static str;

/// What the import needs to know about this computer and user.
pub(crate) struct Env<'a> {
    /// jcode's home, which holds its session records.
    pub jcode_home: Option<&'a Path>,
    /// Who must own the old files.
    pub uid: u32,
}

/// `$JCODE_HOME`, else `~/.jcode`, as jcode resolves it. A relative one would
/// be looked up in the current directory, which may be the workspace.
pub(crate) fn jcode_home() -> Option<PathBuf> {
    std::env::var_os("JCODE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home::home_dir().map(|home| home.join(".jcode")))
        .filter(|dir| dir.is_absolute())
}

#[must_use]
pub(crate) fn current_uid() -> u32 {
    #[cfg(unix)]
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe {
        libc::geteuid()
    }
    #[cfg(not(unix))]
    0
}

/// Merges the old index of `workspace` into the new one, unless that was
/// finished before. Returns the line to show, if any. Never fails: whatever
/// goes wrong is retried at the next open, and said once.
pub(crate) fn run(store: &SessionStore, workspace: &Workspace, env: &Env<'_>) -> Option<String> {
    // Without an old file there is nothing to lock or record.
    match std::fs::symlink_metadata(workspace.path.join(OLD_INDEX)) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return None;
        }
        _ => {}
    }
    match locked(store, workspace, env) {
        Ok(line) => line,
        Err(error) => {
            tracing::warn!(%error, "could not import the previous session index");
            Some(refusal("the session state could not be read or written"))
        }
    }
}

fn refusal(reason: &str) -> String {
    format!("Previous sessions not imported: {reason}")
}

/// One process at a time, from reading the state to recording it.
fn locked(store: &SessionStore, workspace: &Workspace, env: &Env<'_>) -> Result<Option<String>> {
    // Read before the lock, which saving takes while it holds the store.
    let taken = store.list().into_iter().map(|session| session.id).collect();
    let _lock = store.lock(workspace)?;
    let dir = store.state_dir(workspace);
    let marker: Marker = std::fs::read(dir.join(MARKER))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if marker.state == State::Done {
        return Ok(None);
    }
    let (added, reason) = match attempt(store, workspace, env, &dir, taken) {
        Ok(done) => done,
        Err(error) => {
            tracing::warn!(%error, "could not merge the previous session index");
            (0, Some("the current session index could not be updated"))
        }
    };
    let state = if reason.is_some() {
        State::Refused
    } else {
        State::Done
    };
    write_marker(&dir, state, reason)?;
    // The same reason is said once.
    let news = reason.filter(|reason| marker.reason.as_deref() != Some(reason));
    Ok(match (added, news) {
        (0, None) => None,
        (0, Some(reason)) => Some(refusal(reason)),
        (added, news) => {
            let mut line = format!("Imported {added} sessions from the previous version");
            if let Some(reason) = news {
                line = format!("{line}; others not: {reason}");
            }
            Some(line)
        }
    })
}

fn write_marker(dir: &Path, state: State, reason: Option<Reason>) -> Result<()> {
    let marker = Marker {
        state,
        reason: reason.map(str::to_string),
    };
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec(&marker)?)?;
    file.persist(dir.join(MARKER))?;
    Ok(())
}

/// How many Sessions were added, and why the import is not finished.
fn attempt(
    store: &SessionStore,
    workspace: &Workspace,
    env: &Env<'_>,
    state_dir: &Path,
    taken: HashSet<String>,
) -> Result<(usize, Option<Reason>)> {
    let entries = match read_old(&workspace.path, env.uid) {
        Ok(entries) => entries,
        Err(reason) => return Ok((0, Some(reason))),
    };
    let Some(sessions) = env
        .jcode_home
        .map(|home| home.join("sessions"))
        .filter(|dir| dir.is_dir())
    else {
        return Ok((0, Some("jcode's session data was not found")));
    };
    let Ok(folder) = std::fs::canonicalize(&workspace.path) else {
        return Ok((0, Some("the folder's path could not be resolved")));
    };
    write_marker(state_dir, State::InProgress, None)?;
    // Each record is read once, however often the file names it.
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut reason = None;
    for entry in &entries {
        let Some(native_ref) = entry_id(entry, "nativeRef") else {
            continue;
        };
        if !seen.insert(native_ref) {
            continue;
        }
        match record(&sessions, native_ref, &folder) {
            Record::Ours(created) => {
                let created_at = entry
                    .get("createdAt")
                    .and_then(|value| value.as_str())
                    .and_then(timestamp)
                    .or(created)
                    .unwrap_or_else(Utc::now)
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                let id = entry_id(entry, "id")
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .unwrap_or_else(uuid::Uuid::new_v4)
                    .to_string();
                // Only the two ids and the time come from the old file.
                let session = Session {
                    id,
                    provider: ProviderId::from(AUTO_PROVIDER),
                    workspace: workspace.clone(),
                    status: SessionStatus::Idle,
                    native_ref: native_ref.to_owned(),
                    created_at,
                    model: None,
                    fast_mode: false,
                    reasoning_effort: None,
                    model_effort: None,
                    effort_sent: false,
                    unsent: Some(false),
                    runtime_model: None,
                };
                found.push(session);
            }
            Record::NotOurs => {}
            Record::Unreadable => {
                reason = Some("jcode's record of a session could not be read");
            }
        }
    }
    let added = store.merge_locked(workspace, found, taken)?;
    Ok((added, reason))
}

/// A string field that is safe as an id and as a file name.
fn entry_id<'a>(entry: &'a serde_json::Value, field: &str) -> Option<&'a str> {
    entry.get(field)?.as_str().filter(|id| {
        !id.is_empty()
            && id.len() <= MAX_ID_BYTES
            && !id.starts_with('-')
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

fn timestamp(text: &str) -> Option<DateTime<Utc>> {
    (text.len() <= MAX_TIME_BYTES)
        .then(|| DateTime::parse_from_rfc3339(text).ok())
        .flatten()
        .map(|time| time.with_timezone(&Utc))
}

enum Record {
    Ours(Option<DateTime<Utc>>),
    /// jcode has no such session, or it belongs elsewhere.
    NotOurs,
    Unreadable,
}

/// What jcode itself stored about `id`: the snapshot `<id>.json`, whose
/// metadata a later line of `<id>.journal.jsonl` replaces.
fn record(sessions: &Path, id: &str, folder: &Path) -> Record {
    #[derive(Deserialize)]
    struct Snapshot {
        working_dir: Option<String>,
        created_at: Option<String>,
    }
    #[derive(Deserialize)]
    struct Entry {
        meta: Meta,
    }
    #[derive(Deserialize)]
    struct Meta {
        working_dir: Option<String>,
    }

    let file = match open_file(&sessions.join(format!("{id}.json")), true) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Record::NotOurs,
        Err(_) => return Record::Unreadable,
    };
    let reader = BufReader::new(file.take(MAX_RECORD_BYTES));
    let Ok(snapshot) = serde_json::from_reader::<_, Snapshot>(reader) else {
        return Record::Unreadable;
    };
    let mut working_dir = snapshot.working_dir;
    match open_file(&sessions.join(format!("{id}.journal.jsonl")), true) {
        Ok(journal) => {
            for line in BufReader::new(journal.take(MAX_RECORD_BYTES)).split(b'\n') {
                let Ok(line) = line else {
                    return Record::Unreadable;
                };
                // A line can hold several entries, and a torn one at its end.
                let stream = serde_json::Deserializer::from_slice(&line).into_iter::<Entry>();
                for entry in stream.map_while(Result::ok) {
                    working_dir = entry.meta.working_dir;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Record::Unreadable,
    }
    let ours = working_dir
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .is_some_and(|dir| dir == folder);
    if ours {
        Record::Ours(snapshot.created_at.as_deref().and_then(timestamp))
    } else {
        Record::NotOurs
    }
}

/// Opens a regular file without waiting for the writer of a pipe.
fn open_file(path: &Path, follow: bool) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
        options.custom_flags(libc::O_NONBLOCK | nofollow);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// The entries of the old index, unless its source cannot be trusted.
#[cfg(unix)]
fn read_old(workspace: &Path, uid: u32) -> Result<Vec<serde_json::Value>, Reason> {
    use std::os::unix::fs::MetadataExt as _;

    const UNREADABLE: Reason = ".eht/sessions.json could not be read";
    let dir = std::fs::symlink_metadata(workspace.join(OLD_DIR)).map_err(|_| UNREADABLE)?;
    if dir.is_symlink() {
        return Err(".eht is a symlink");
    }
    let path = workspace.join(OLD_INDEX);
    let link = std::fs::symlink_metadata(&path).map_err(|_| UNREADABLE)?;
    if link.is_symlink() {
        return Err(".eht/sessions.json is a symlink");
    }
    if dir.uid() != uid || link.uid() != uid {
        return Err(".eht is not owned by you");
    }
    check_untracked(workspace, &dir, &link)?;
    let file = open_file(&path, false).map_err(|_| UNREADABLE)?;
    let opened = file.metadata().map_err(|_| UNREADABLE)?;
    if (opened.dev(), opened.ino()) != (link.dev(), link.ino()) {
        return Err(UNREADABLE);
    }
    let mut bytes = Vec::new();
    file.take(MAX_OLD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNREADABLE)?;
    if bytes.len() as u64 > MAX_OLD_BYTES {
        return Err(".eht/sessions.json is larger than 4 MiB");
    }
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
        .map_err(|_| ".eht/sessions.json is not a valid session index")?;
    if entries.len() > MAX_OLD_ENTRIES {
        return Err(".eht/sessions.json holds more than 10000 sessions");
    }
    Ok(entries)
}

/// The files cannot be checked for their owner here.
#[cfg(not(unix))]
fn read_old(_: &Path, _: u32) -> Result<Vec<serde_json::Value>, Reason> {
    Err("not supported on this system")
}

/// Refuses when git tracks a file that the import reads: the old index itself,
/// or `.eht` as an entry of its own (a symlink or a submodule). Whatever else is
/// tracked below `.eht` is not read, and does not matter.
///
/// Each is decided by the innermost repository around it, which for the old
/// index is one at `.eht` itself if there is one.
#[cfg(unix)]
fn check_untracked(
    workspace: &Path,
    dir: &std::fs::Metadata,
    file: &std::fs::Metadata,
) -> Result<(), Reason> {
    use std::os::unix::fs::MetadataExt as _;

    const UNKNOWN: Reason = "could not tell whether git tracks .eht/sessions.json";
    let workspace = std::fs::canonicalize(workspace).map_err(|_| UNKNOWN)?;
    // No git of the repository around the folder, or of the folder, is run.
    let avoid = repository(&workspace)
        .map_err(|_| UNKNOWN)?
        .unwrap_or_else(|| workspace.clone());
    for (start, target, reason) in [
        (
            workspace.join(OLD_DIR),
            file,
            "git tracks .eht/sessions.json",
        ),
        (workspace, dir, "git tracks .eht"),
    ] {
        match index_lists(&start, (target.dev(), target.ino()), &avoid) {
            Some(false) => {}
            Some(true) => return Err(reason),
            None => return Err(UNKNOWN),
        }
    }
    Ok(())
}

/// The top of the innermost repository around `dir`, a canonical path, if it is
/// in one.
#[cfg(unix)]
fn repository(dir: &Path) -> std::io::Result<Option<PathBuf>> {
    for dir in dir.ancestors() {
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => return Ok(Some(dir.to_path_buf())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Whether the index of the innermost repository around `start` has an entry
/// that is the file `target` (device and inode); `None` when that cannot be told.
///
/// git never runs inside the repository: its `GIT_DIR` is an empty one of our
/// own and its environment is cleared, so no config, hook, filter or fsmonitor
/// of the repository is read. Only the index file is, as data.
#[cfg(unix)]
fn index_lists(start: &Path, target: (u64, u64), avoid: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;

    let Some(top) = repository(start).ok()? else {
        return Some(false);
    };
    let mut git_dir = top.join(".git");
    if git_dir.is_file() {
        let mut text = String::new();
        open_file(&git_dir, true)
            .ok()?
            .take(4096)
            .read_to_string(&mut text)
            .ok()?;
        git_dir = top.join(text.strip_prefix("gitdir:")?.trim());
    }
    if !git_dir.join("HEAD").exists() {
        return None;
    }
    let index = git_dir.join("index");
    match std::fs::metadata(&index) {
        Ok(meta) if meta.is_file() => {}
        // Nothing was ever added.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
        _ => return None,
    }

    // A relative entry of PATH, or one in the folder, could be planted.
    let git = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| std::fs::canonicalize(dir.join("git")).ok())
        .find(|git| git.is_file() && !git.starts_with(avoid) && !git.starts_with(&top))?;
    let own = tempfile::tempdir().ok()?;
    std::fs::create_dir(own.path().join("objects")).ok()?;
    std::fs::create_dir(own.path().join("refs")).ok()?;
    std::fs::write(own.path().join("HEAD"), "ref: refs/heads/main\n").ok()?;
    let output = std::process::Command::new(git)
        .args(["ls-files", "--cached", "--full-name", "-z"])
        .env_clear()
        .env("GIT_DIR", own.path())
        .env("GIT_INDEX_FILE", &index)
        .env("GIT_WORK_TREE", &top)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", own.path())
        .current_dir(own.path())
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(has_entry(&top, &output.stdout, target, |path| {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }))
}

/// Whether one of the NUL-separated `names` below `top` is the file `target`.
/// Full paths are compared as files, not as names: the file system may ignore
/// case or spell a name in more than one way, and `identity` follows it.
#[cfg(unix)]
fn has_entry(
    top: &Path,
    names: &[u8],
    target: (u64, u64),
    identity: impl Fn(&Path) -> Option<(u64, u64)>,
) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .any(|name| identity(&top.join(std::ffi::OsStr::from_bytes(name))) == Some(target))
}

#[cfg(all(test, unix))]
mod tests;
