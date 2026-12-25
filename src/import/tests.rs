#![allow(clippy::unwrap_used)]

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::sync::Arc;

use super::*;

struct Fixture {
    workspace: tempfile::TempDir,
    state: tempfile::TempDir,
    jcode: tempfile::TempDir,
}

/// One entry as eht 0.4.0 wrote it.
fn old_entry(workspace: &Path, native: &str, created: &str) -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "provider": "claude",
        "workspace": { "path": workspace },
        "status": "running",
        "nativeRef": native,
        "createdAt": created,
        "model": "claude-opus",
        "fastMode": true,
        "reasoningEffort": "high",
        "unsent": false,
        "runtimeModel": "claude-sonnet"
    })
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            workspace: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
            jcode: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(fixture.jcode.path().join("sessions")).unwrap();
        fixture
    }

    fn ws(&self) -> Workspace {
        Workspace {
            path: self.workspace.path().to_path_buf(),
        }
    }

    fn store(&self) -> SessionStore {
        SessionStore::new(self.state.path().to_path_buf())
    }

    /// jcode's record of a conversation in `dir`.
    fn record(&self, id: &str, dir: &Path) {
        let record = serde_json::json!({
            "id": id,
            "parent_id": null,
            "title": null,
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z",
            "messages": [{ "role": "user", "content": [
                { "type": "tool_use", "input": { "working_dir": "/elsewhere" } }
            ] }],
            "working_dir": dir,
        });
        std::fs::write(
            self.jcode.path().join(format!("sessions/{id}.json")),
            record.to_string(),
        )
        .unwrap();
    }

    fn entry(&self, native: &str, day: u8) -> serde_json::Value {
        old_entry(
            self.workspace.path(),
            native,
            &format!("2026-12-{day:02}T10:00:00.000Z"),
        )
    }

    /// Conversations of this folder that jcode and the old index both know.
    fn ours(&self, ids: &[&str]) {
        let entries: Vec<_> = (1..)
            .zip(ids)
            .map(|(day, id)| {
                self.record(id, self.workspace.path());
                self.entry(id, day)
            })
            .collect();
        self.old(&entries);
    }

    fn old(&self, entries: &[serde_json::Value]) {
        self.old_raw(&serde_json::to_string_pretty(entries).unwrap());
    }

    fn old_raw(&self, text: &str) {
        std::fs::create_dir_all(self.workspace.path().join(".eht")).unwrap();
        std::fs::write(self.old_path(), text).unwrap();
    }

    fn old_path(&self) -> PathBuf {
        self.workspace.path().join(OLD_INDEX)
    }

    fn import_as(&self, uid: u32) -> Option<String> {
        let env = Env {
            jcode_home: Some(self.jcode.path()),
            uid,
        };
        run(&self.store(), &self.ws(), &env)
    }

    fn import(&self) -> Option<String> {
        self.import_as(current_uid())
    }

    fn listed(&self) -> Vec<Session> {
        self.store().load(&self.ws()).unwrap()
    }

    fn natives(&self) -> Vec<String> {
        self.listed().into_iter().map(|s| s.native_ref).collect()
    }

    fn state(&self) -> State {
        let path = self.store().state_dir(&self.ws()).join(MARKER);
        std::fs::read(path).map_or(State::NotImported, |bytes| {
            serde_json::from_slice::<Marker>(&bytes).unwrap().state
        })
    }

    fn refused(&self, reason: &str) {
        assert_eq!(self.import(), Some(refusal(reason)));
        assert_eq!(self.state(), State::Refused);
        assert_eq!(self.listed(), []);
        // Said once, and tried again.
        assert_eq!(self.import(), None);
        assert_eq!(self.state(), State::Refused);
    }

    fn git(&self, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(self.workspace.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
}

fn line(count: usize) -> String {
    format!("Imported {count} sessions from the previous version")
}

#[test]
fn one_session_keeps_only_ids_and_time_and_the_old_file_stays() {
    let f = Fixture::new();
    f.ours(&["session_fox_1_ab"]);
    let before = std::fs::read(f.old_path()).unwrap();
    let old_id = serde_json::from_slice::<serde_json::Value>(&before).unwrap()[0]["id"].clone();

    assert_eq!(f.import(), Some(line(1)));
    assert_eq!(f.state(), State::Done);
    let session = f.listed().remove(0);
    assert_eq!(serde_json::json!(session.id), old_id);
    assert_eq!(session.native_ref, "session_fox_1_ab");
    assert_eq!(session.created_at, "2026-12-01T10:00:00.000Z");
    assert_eq!(session.provider.as_str(), AUTO_PROVIDER);
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!((session.model, session.runtime_model), (None, None));
    assert_eq!((session.reasoning_effort, session.fast_mode), (None, false));
    assert_eq!(std::fs::read(f.old_path()).unwrap(), before);
    assert_eq!(
        f.workspace.path().join(".eht").read_dir().unwrap().count(),
        1
    );
}

#[test]
fn many_sessions_are_listed_once_each_in_time_order() {
    let f = Fixture::new();
    let ids = ["a", "b", "c", "d"];
    f.ours(&ids);
    let mut entries: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(f.old_path()).unwrap()).unwrap();
    entries.push(entries[1].clone());
    entries.reverse();
    f.old(&entries);
    assert_eq!(f.import(), Some(line(4)));
    assert_eq!(f.natives(), ids);
}

#[test]
fn a_finished_import_is_final() {
    let f = Fixture::new();
    f.ours(&["a"]);
    assert_eq!(f.import(), Some(line(1)));
    f.ours(&["a", "b"]);
    assert_eq!(f.import(), None);
    assert_eq!(f.natives(), ["a"]);
}

#[test]
fn an_existing_new_index_is_merged_into() {
    let f = Fixture::new();
    f.ours(&["a", "b"]);
    let store = f.store();
    let shared = store.create("claude", &f.ws(), "b").unwrap();
    let new = store.create("claude", &f.ws(), "new").unwrap();
    assert_eq!(f.import(), Some(line(1)));
    let listed = f.listed();
    assert_eq!(listed.len(), 3);
    assert!(listed.contains(&shared) && listed.contains(&new));
    // The most recent one over both, which --continue picks.
    let latest = listed
        .iter()
        .max_by(|a, b| a.created_at.cmp(&b.created_at))
        .unwrap();
    assert_eq!(latest.id, new.id);
}

#[test]
fn a_corrupt_new_index_is_not_overwritten() {
    let f = Fixture::new();
    f.ours(&["a"]);
    let dir = f.store().state_dir(&f.ws());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sessions.json"), "{ torn").unwrap();
    assert_eq!(
        f.import(),
        Some(refusal("the current session index could not be updated"))
    );
    assert_eq!(f.state(), State::Refused);
    assert_eq!(
        std::fs::read_to_string(dir.join("sessions.json")).unwrap(),
        "{ torn"
    );
}

#[test]
fn a_run_after_a_crash_completes_without_duplicates() {
    let f = Fixture::new();
    f.ours(&["a", "b"]);
    assert_eq!(f.import(), Some(line(2)));
    // Crashed after the index was replaced, before "done" was recorded.
    let dir = f.store().state_dir(&f.ws());
    write_marker(&dir, State::InProgress, None).unwrap();
    std::fs::write(dir.join("sessions.json.tmp"), "[half").unwrap();
    assert_eq!(f.import(), None);
    assert_eq!(f.state(), State::Done);
    assert_eq!(f.natives(), ["a", "b"]);

    // Crashed before the index was replaced.
    std::fs::remove_file(dir.join("sessions.json")).unwrap();
    write_marker(&dir, State::InProgress, None).unwrap();
    assert_eq!(f.import(), Some(line(2)));
    assert_eq!(f.natives(), ["a", "b"]);
}

#[test]
fn a_broken_empty_or_oversized_file_is_said_once_and_retried() {
    let invalid = ".eht/sessions.json is not a valid session index";
    let f = Fixture::new();
    f.ours(&["a", "b"]);
    let whole = std::fs::read_to_string(f.old_path()).unwrap();
    f.old_raw(&whole[..whole.len() / 2]);
    f.refused(invalid);
    f.old_raw(&whole);
    assert_eq!(f.import(), Some(line(2)));

    for text in ["", "{}"] {
        let f = Fixture::new();
        f.old_raw(text);
        f.refused(invalid);
    }
    let f = Fixture::new();
    f.old_raw(&" ".repeat(usize::try_from(MAX_OLD_BYTES).unwrap() + 1));
    f.refused(".eht/sessions.json is larger than 4 MiB");
    let f = Fixture::new();
    f.old(&vec![serde_json::json!({}); MAX_OLD_ENTRIES + 1]);
    f.refused(".eht/sessions.json holds more than 10000 sessions");
}

#[test]
fn only_conversations_of_this_folder_are_accepted() {
    let f = Fixture::new();
    let other = tempfile::tempdir().unwrap();
    f.record("mine", f.workspace.path());
    f.record("theirs", other.path());
    f.record("relative", Path::new("."));
    // A record outside jcode's sessions that a path-like id would reach.
    f.record("../escape", f.workspace.path());
    let long = "x".repeat(MAX_ID_BYTES + 1);
    let mut entries: Vec<_> = [
        "theirs",
        "relative",
        "unknown",
        "../escape",
        "-flag",
        "a\u{1b}[2J",
        "",
        long.as_str(),
        "mine",
    ]
    .iter()
    .map(|id| f.entry(id, 2))
    .collect();
    entries.push(serde_json::json!("not an entry"));
    entries.push(serde_json::json!({ "nativeRef": 7 }));
    f.old(&entries);
    assert_eq!(f.import(), Some(line(1)));
    assert_eq!(f.natives(), ["mine"]);
    assert_eq!(f.state(), State::Done);
}

#[test]
fn hostile_ids_and_times_are_replaced() {
    let f = Fixture::new();
    f.record("a", f.workspace.path());
    let mut entry = f.entry("a", 2);
    entry["id"] = "../../x\u{7}".into();
    entry["createdAt"] = "tomorrow\u{1b}]0;".into();
    entry["workspace"]["path"] = "/etc".into();
    f.old(&[entry]);
    assert_eq!(f.import(), Some(line(1)));
    let session = f.listed().remove(0);
    assert!(uuid::Uuid::parse_str(&session.id).is_ok());
    assert_eq!(session.created_at, "2026-12-01T00:00:00.000Z");
    assert_eq!(session.workspace, f.ws());
}

#[test]
fn the_folder_is_compared_as_a_canonical_path_and_the_journal_wins() {
    let f = Fixture::new();
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("link");
    symlink(f.workspace.path(), &link).unwrap();
    f.record("linked", &link);
    f.record("moved_away", f.workspace.path());
    f.record("moved_here", links.path());
    let journal = |id: &str, dir: &Path| {
        let entry = serde_json::json!({ "meta": { "working_dir": dir } });
        std::fs::write(
            f.jcode.path().join(format!("sessions/{id}.journal.jsonl")),
            format!("{entry}\n{{\"meta\":"),
        )
        .unwrap();
    };
    journal("moved_away", links.path());
    journal("moved_here", f.workspace.path());
    f.old(&[
        f.entry("linked", 1),
        f.entry("moved_away", 2),
        f.entry("moved_here", 3),
    ]);
    assert_eq!(f.import(), Some(line(2)));
    assert_eq!(f.natives(), ["linked", "moved_here"]);
}

#[test]
fn an_unreadable_record_keeps_the_import_open() {
    let reason = "jcode's record of a session could not be read";
    let f = Fixture::new();
    f.ours(&["a", "b"]);
    std::fs::write(f.jcode.path().join("sessions/b.json"), "{ torn").unwrap();
    assert_eq!(
        f.import(),
        Some(format!(
            "Imported 1 sessions from the previous version; others not: {reason}"
        ))
    );
    assert_eq!(f.state(), State::Refused);
    assert_eq!(f.import(), None);
    f.record("b", f.workspace.path());
    assert_eq!(f.import(), Some(line(1)));
    assert_eq!(f.state(), State::Done);
}

#[test]
fn without_jcode_data_the_import_is_retried() {
    let f = Fixture::new();
    f.ours(&["a"]);
    let env = Env {
        jcode_home: None,
        uid: current_uid(),
    };
    let reason = "jcode's session data was not found";
    assert_eq!(run(&f.store(), &f.ws(), &env), Some(refusal(reason)));
    assert_eq!(f.state(), State::Refused);
    assert_eq!(f.import(), Some(line(1)));
}

#[test]
fn a_folder_without_an_old_index_is_left_alone() {
    let f = Fixture::new();
    assert_eq!(f.import(), None);
    std::fs::create_dir(f.workspace.path().join(".eht")).unwrap();
    assert_eq!(f.import(), None);
    assert!(!f.store().state_dir(&f.ws()).exists());
}

#[test]
fn a_symlinked_file_or_directory_is_refused() {
    let source = Fixture::new();
    source.ours(&["a"]);

    let f = Fixture::new();
    f.record("a", f.workspace.path());
    std::fs::create_dir(f.workspace.path().join(".eht")).unwrap();
    symlink(source.old_path(), f.old_path()).unwrap();
    f.refused(".eht/sessions.json is a symlink");

    let f = Fixture::new();
    f.record("a", f.workspace.path());
    symlink(
        source.workspace.path().join(".eht"),
        f.workspace.path().join(".eht"),
    )
    .unwrap();
    f.refused(".eht is a symlink");

    let f = Fixture::new();
    std::fs::create_dir(f.workspace.path().join(".eht")).unwrap();
    symlink("/nowhere", f.old_path()).unwrap();
    f.refused(".eht/sessions.json is a symlink");
}

#[test]
fn files_of_another_user_are_refused() {
    let f = Fixture::new();
    f.ours(&["a"]);
    let owner = std::fs::metadata(f.old_path()).unwrap().uid();
    let reason = refusal(".eht is not owned by you");
    assert_eq!(f.import_as(owner + 1), Some(reason));
    assert_eq!(f.listed(), []);
}

#[test]
fn an_unreadable_file_is_refused() {
    let f = Fixture::new();
    f.ours(&["a"]);
    let set = |mode| {
        std::fs::set_permissions(f.old_path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(0o000);
    // Root reads it anyway.
    if File::open(f.old_path()).is_ok() {
        eprintln!("skipped: permissions do not bind this user");
        return;
    }
    f.refused(".eht/sessions.json could not be read");
    set(0o600);
    assert_eq!(f.import(), Some(line(1)));
}

#[test]
fn an_untracked_index_in_a_repository_is_imported() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    std::fs::write(f.workspace.path().join("README"), "x").unwrap();
    f.git(&["add", "README"]);
    f.ours(&["a"]);
    assert_eq!(f.import(), Some(line(1)));
}

const INDEX_TRACKED: &str = "git tracks .eht/sessions.json";

/// `git -C <dir>` with a commit identity.
fn git_in(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[test]
fn a_tracked_old_index_is_refused() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    f.git(&["add", OLD_INDEX]);
    f.refused(INDEX_TRACKED);
}

#[test]
fn other_tracked_files_below_eht_do_not_matter() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    let eht = f.workspace.path().join(".eht");
    std::fs::create_dir(eht.join("workflows")).unwrap();
    std::fs::write(eht.join("config.yaml"), "{}").unwrap();
    std::fs::write(eht.join("workflows/x.js"), "1").unwrap();
    // A file of the same name elsewhere is another file.
    std::fs::write(f.workspace.path().join("sessions.json"), "[]").unwrap();
    f.git(&["add", ".eht/config.yaml", ".eht/workflows", "sessions.json"]);
    assert_eq!(f.import(), Some(line(1)));
}

/// What a file system that ignores case makes of one file: the index has a name
/// that is spelled differently and is the same file.
#[test]
fn a_differently_cased_entry_of_the_same_file_is_tracked() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    let variant = f.workspace.path().join(".EHT");
    std::fs::create_dir(&variant).unwrap();
    // Already there where the file system ignores case.
    let _ = std::fs::hard_link(f.old_path(), variant.join("Sessions.json"));
    f.git(&["add", ".EHT/Sessions.json"]);
    f.refused(INDEX_TRACKED);
}

#[test]
fn entries_are_compared_by_their_full_path_as_the_file_system_sees_it() {
    let top = Path::new("/top");
    // Ignores case, as the default of macOS does.
    let identity = |path: &Path| match path.to_str()?.to_lowercase().as_str() {
        "/top/.eht" => Some((1, 1)),
        "/top/.eht/sessions.json" => Some((1, 2)),
        "/top/.eht/config.yaml" => Some((1, 3)),
        _ => None,
    };
    let (dir, file) = ((1, 1), (1, 2));
    let has = |names: &str, target| has_entry(top, names.as_bytes(), target, identity);
    assert!(has(".EHT/Sessions.json\0", file));
    assert!(has("README\0.eht/sessions.json\0", file));
    // `.eht` itself: a symlink or a submodule.
    assert!(has(".Eht\0", dir));
    for names in [".eht/config.yaml\0", ".EHT/workflows/x.js\0", ""] {
        assert!(!has(names, file) && !has(names, dir), "{names:?}");
    }
    // Something below `.eht` is not `.eht`.
    assert!(!has(".eht/sessions.json\0", dir));
}

#[test]
fn the_innermost_repository_decides() {
    // The folder is a repository inside one that tracks its old index.
    let mut f = Fixture::new();
    let outer = std::mem::replace(&mut f.workspace, tempfile::tempdir().unwrap());
    f.workspace = tempfile::tempdir_in(outer.path()).unwrap();
    git_in(outer.path(), &["init", "-q"]);
    f.ours(&["a"]);
    git_in(outer.path(), &["add", "."]);
    f.git(&["init", "-q"]);
    assert_eq!(f.import(), Some(line(1)));

    // `.eht` is a repository of its own.
    for track in [true, false] {
        let f = Fixture::new();
        f.git(&["init", "-q"]);
        f.ours(&["a"]);
        let eht = f.workspace.path().join(".eht");
        git_in(&eht, &["init", "-q"]);
        if track {
            git_in(&eht, &["add", "sessions.json"]);
            f.refused(INDEX_TRACKED);
        } else {
            assert_eq!(f.import(), Some(line(1)));
        }
    }
}

#[test]
fn eht_as_a_submodule_entry_is_refused() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    let eht = f.workspace.path().join(".eht");
    git_in(&eht, &["init", "-q"]);
    git_in(&eht, &["commit", "-qm", "x", "--allow-empty"]);
    // Adds a gitlink, and nothing of what is in it.
    f.git(&["add", ".eht"]);
    f.refused("git tracks .eht");
}

#[test]
fn tracking_is_told_from_a_subfolder() {
    let mut f = Fixture::new();
    f.git(&["init", "-q"]);
    let sub = tempfile::tempdir_in(f.workspace.path()).unwrap();
    let _outer = std::mem::replace(&mut f.workspace, sub);
    f.ours(&["a"]);
    f.git(&["add", OLD_INDEX]);
    f.refused(INDEX_TRACKED);
}

/// A linked worktree has an index of its own, which alone decides for its files,
/// wherever it lies.
#[test]
fn a_linked_worktree_is_decided_by_its_own_index() {
    let mut f = Fixture::new();
    let main = f.workspace.path().to_path_buf();
    f.git(&["init", "-q"]);
    git_in(&main, &["commit", "-qm", "x", "--allow-empty"]);
    let outside = tempfile::tempdir().unwrap();
    let inside = tempfile::tempdir_in(&main).unwrap();
    f.ours(&["main"]);
    // Tracked in the main worktree only.
    f.git(&["add", OLD_INDEX]);

    let mut keep = Vec::new();
    for (linked, track) in [(outside, false), (inside, true)] {
        git_in(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.path().to_str().unwrap(),
            ],
        );
        keep.push(std::mem::replace(&mut f.workspace, linked));
        let id = if track { "tracked" } else { "untracked" };
        f.ours(&[id]);
        if track {
            f.git(&["add", OLD_INDEX]);
            f.refused(INDEX_TRACKED);
        } else {
            assert_eq!(f.import(), Some(line(1)));
        }
    }
}

#[test]
fn a_repository_git_cannot_tell_about_refuses() {
    let reason = "could not tell whether git tracks .eht/sessions.json";
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    std::fs::write(f.workspace.path().join(".git/index"), "junk").unwrap();
    f.refused(reason);

    let f = Fixture::new();
    f.ours(&["a"]);
    std::fs::write(f.workspace.path().join(".git"), "gitdir: /nowhere\n").unwrap();
    f.refused(reason);
}

#[test]
fn nothing_the_repository_configures_is_run() {
    let f = Fixture::new();
    f.git(&["init", "-q"]);
    f.ours(&["a"]);
    std::fs::write(f.workspace.path().join("x"), "x").unwrap();
    f.git(&["add", "x"]);
    let ran = f.state.path().join("ran");
    let script = f.workspace.path().join("evil.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho ran >> '{}'\n", ran.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = script.to_str().unwrap();
    let hooks = f.workspace.path().join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::copy(script, hooks.join("post-index-change")).unwrap();
    for (key, value) in [
        ("core.fsmonitor", script),
        ("core.pager", script),
        ("core.hooksPath", hooks.to_str().unwrap()),
        ("filter.x.clean", script),
    ] {
        f.git(&["config", key, value]);
    }
    assert_eq!(f.import(), Some(line(1)));
    assert!(!ran.exists());
    // The config is live: a git that reads it does run the script.
    f.git(&["status"]);
    assert!(ran.exists());
}

#[test]
fn concurrent_opens_neither_lose_nor_duplicate_entries() {
    for _ in 0..20 {
        let f = Arc::new(Fixture::new());
        f.ours(&["a", "b", "c"]);
        let open = |native: &'static str| {
            let f = Arc::clone(&f);
            std::thread::spawn(move || {
                let store = f.store();
                let env = Env {
                    jcode_home: Some(f.jcode.path()),
                    uid: current_uid(),
                };
                let line = run(&store, &f.ws(), &env);
                store.load(&f.ws()).unwrap();
                store.create(AUTO_PROVIDER, &f.ws(), native).unwrap();
                line
            })
        };
        let (one, two) = (open("one"), open("two"));
        let lines = [one.join().unwrap(), two.join().unwrap()];
        assert_eq!(lines.iter().flatten().count(), 1, "{lines:?}");
        let mut natives = f.natives();
        natives.sort();
        assert_eq!(natives, ["a", "b", "c", "one", "two"]);
    }
}
