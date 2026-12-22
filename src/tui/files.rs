//! Workspace paths offered after `@`, listed once per workspace on a worker
//! thread so that a large repository never delays typing.

use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

/// Most paths ever offered, whichever way they were listed.
pub(crate) const MAX_FILES: usize = 10_000;
/// Directory levels searched below a workspace that is not a git repository.
const MAX_DEPTH: usize = 8;
/// Directory entries read in such a workspace, whether offered or not.
const MAX_ENTRIES: usize = 50_000;

#[derive(Debug, Default)]
pub(crate) struct FileIndex {
    root: Option<PathBuf>,
    files: Arc<OnceLock<Vec<String>>>,
    announced: bool,
}

impl FileIndex {
    /// Start listing `root`, unless that already happened.
    pub(crate) fn load(&mut self, root: &Path) {
        if self.root.as_deref() == Some(root) {
            return;
        }
        *self = Self {
            root: Some(root.to_path_buf()),
            ..Self::default()
        };
        let (root, files) = (root.to_path_buf(), Arc::clone(&self.files));
        let spawned = std::thread::Builder::new()
            .name("eht-tui-files".to_string())
            .spawn(move || {
                let _ = files.set(list(&root));
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start the file listing thread");
        }
    }

    /// An index of `root` that already holds `files`.
    #[cfg(test)]
    pub(crate) fn listed(root: &str, files: &[&str]) -> Self {
        let files: Vec<_> = files.iter().map(ToString::to_string).collect();
        Self {
            root: Some(root.into()),
            files: Arc::new(OnceLock::from(files)),
            announced: true,
        }
    }

    /// The listed paths; empty until the worker has finished.
    pub(crate) fn files(&self) -> &[String] {
        self.files.get().map_or(&[], Vec::as_slice)
    }

    /// True once, when the listing has arrived and the screen may need it.
    pub(crate) fn arrived(&mut self) -> bool {
        !self.announced && self.files.get().is_some() && {
            self.announced = true;
            true
        }
    }
}

fn list(root: &Path) -> Vec<String> {
    let mut files =
        git_files(root, MAX_FILES).unwrap_or_else(|| walk(root, MAX_FILES, MAX_DEPTH, MAX_ENTRIES));
    files.sort_unstable();
    files.dedup();
    files
}

/// Tracked and untracked paths without ignored ones; `None` outside git.
fn git_files(root: &Path, limit: usize) -> Option<Vec<String>> {
    let mut child = Command::new("git")
        // A repository can name a program to run as its file system monitor.
        .args(["-c", "core.fsmonitor=false"])
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut reader = BufReader::new(child.stdout.take()?);
    let mut files = Vec::new();
    let mut path = Vec::new();
    while files.len() < limit && reader.read_until(0, &mut path).is_ok_and(|read| read > 0) {
        files.push(String::from_utf8_lossy(path.strip_suffix(&[0]).unwrap_or(&path)).into_owned());
        path.clear();
    }
    if files.len() == limit {
        let _ = child.kill();
        let _ = child.wait();
        return Some(files);
    }
    child.wait().ok()?.success().then_some(files)
}

/// Files below `root`, nearest levels first. Symbolic links are listed but not
/// followed, so a link cycle cannot trap the search.
fn walk(root: &Path, limit: usize, max_depth: usize, max_entries: usize) -> Vec<String> {
    let mut files = Vec::new();
    let mut entries = 0;
    let mut directories = VecDeque::from([(root.to_path_buf(), 1)]);
    while let Some((directory, depth)) = directories.pop_front() {
        let Ok(listing) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in listing.flatten() {
            if files.len() == limit || entries == max_entries {
                return files;
            }
            entries += 1;
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if depth < max_depth && entry.file_name() != ".git" {
                    directories.push_back((path, depth + 1));
                }
            } else if let Ok(relative) = path.strip_prefix(root) {
                files.push(relative.to_string_lossy().into_owned());
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn write(root: &Path, path: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git").current_dir(root).args(args).status();
        assert!(status.unwrap().success(), "git {args:?}");
    }

    #[test]
    fn git_lists_tracked_and_untracked_paths_without_ignored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "--quiet"]);
        for path in ["tracked", "src/下書き.txt", "ignored"] {
            write(root, path);
        }
        std::fs::write(root.join(".gitignore"), "ignored\ntracked\n").unwrap();
        git(root, &["add", "--force", "--", "tracked"]);
        assert_eq!(list(root), [".gitignore", "src/下書き.txt", "tracked"]);
        assert_eq!(git_files(root, 2).unwrap().len(), 2);
    }

    #[test]
    fn a_plain_directory_is_walked_within_the_depth_and_count_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in ["a", "b", "one/c", "one/two/d", ".git/config"] {
            write(root, path);
        }
        assert_eq!(git_files(root, 10), None);
        let walked = |limit, depth, entries| {
            let mut files = walk(root, limit, depth, entries);
            files.sort_unstable();
            files
        };
        assert_eq!(walked(10, 8, 100), ["a", "b", "one/c", "one/two/d"]);
        assert_eq!(walked(10, 2, 100), ["a", "b", "one/c"]);
        assert_eq!(walked(2, 8, 100).len(), 2);
        assert!(walked(10, 8, 1).len() <= 1);
        assert_eq!(MAX_FILES, 10_000);
    }

    #[test]
    fn a_workspace_is_listed_once_until_another_one_replaces_it() {
        let wait = |index: &mut FileIndex| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !index.arrived() {
                assert!(std::time::Instant::now() < deadline, "listing never came");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write(first.path(), "before");
        write(second.path(), "other");
        let mut index = FileIndex::default();
        index.load(first.path());
        wait(&mut index);
        assert!(!index.arrived(), "announced twice");
        write(first.path(), "after");
        index.load(first.path());
        assert_eq!(index.files(), ["before"]);
        index.load(second.path());
        wait(&mut index);
        assert_eq!(index.files(), ["other"]);
    }
}
