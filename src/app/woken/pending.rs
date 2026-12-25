//! Whether jcode may still start a turn in a Session by itself (ADR-0035).
//!
//! The SDK has no call that lists background tasks, and no event says that one
//! is pending. jcode keeps one status file per task, which is read here. A file
//! that cannot be read or understood counts as nothing pending.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;

/// How long after a task ended the turn it wakes can still be on its way.
const GRACE: Duration = Duration::from_secs(10);

/// The fields of jcode's `TaskStatusFile` that decide a wake.
#[derive(Deserialize)]
struct Task {
    session_id: String,
    tool_name: String,
    status: String,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    wake: bool,
    #[serde(default)]
    stall_wake_seconds: Option<u64>,
    #[serde(default)]
    owner_pid: Option<u32>,
    #[serde(default)]
    detached: bool,
}

/// Where jcode keeps the status files of its background tasks.
pub(crate) fn task_dir() -> PathBuf {
    std::env::temp_dir().join("jcode-bg-tasks")
}

/// The tasks that may wake one Session.
pub(super) struct Watch {
    files: Vec<PathBuf>,
    session: String,
    /// A task that ended before this has had its turn already, or none.
    not_before: SystemTime,
}

impl Watch {
    /// Look through every task. No task starts while no turn runs, so later
    /// checks read only these files.
    pub(super) fn scan(dir: &Path, session: &str, not_before: SystemTime) -> Self {
        let mut watch = Self {
            files: Vec::new(),
            session: session.to_string(),
            not_before,
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return watch;
        };
        watch.files = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().ends_with(".status.json"))
            .filter(|path| watch.may_wake(path))
            .collect();
        watch
    }

    pub(super) fn pending(&self) -> bool {
        self.files.iter().any(|path| self.may_wake(path))
    }

    fn may_wake(&self, path: &Path) -> bool {
        let Some(task) = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Task>(&bytes).ok())
        else {
            return false;
        };
        if task.session_id != self.session {
            return false;
        }
        if task.status == "running" {
            // jcode also looks in on a long `bash` or build that reports,
            // whether or not it was asked to wake the model when it ends.
            let reviewed =
                task.notify && matches!(task.tool_name.as_str(), "bash" | "selfdev-build");
            return (task.wake || task.stall_wake_seconds.is_some() || reviewed)
                // A daemon that died leaves its tasks "running" for ever.
                && (task.detached || task.owner_pid.is_none_or(is_alive));
        }
        task.wake
            && fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|ended| {
                    ended >= self.not_before && ended.elapsed().is_ok_and(|age| age < GRACE)
                })
    }
}

#[cfg(unix)]
fn is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let sent = unsafe { libc::kill(pid, 0) };
    sent == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn is_alive(_pid: u32) -> bool {
    true
}
