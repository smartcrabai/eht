//! Per-user state locations (XDG). EHT never writes into the workspace:
//! everything it creates — session indexes, skill-run state, workflow
//! journals — lives under [`state_root`] keyed by workspace.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `$XDG_STATE_HOME/eht` when set and absolute, else `~/.local/state/eht`;
/// `None` without a home. Mirrors [`crate::config::user_config_dir`].
#[must_use]
pub fn state_root() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home::home_dir().map(|home| home.join(".local/state")))
        .map(|dir| dir.join("eht"))
}

/// The directory holding every file EHT writes for one workspace:
/// `<root>/workspaces/<slug>-<hash8>/`. The slug is the workspace's final
/// component (characters outside `[A-Za-z0-9._-]` become `-`, truncated to
/// 40 chars, `"root"` when empty); the hash disambiguates distinct
/// workspaces that share a final component.
#[must_use]
pub fn workspace_state_dir(root: &Path, workspace: &Path) -> PathBuf {
    let normalized = crate::session::normalize(workspace);
    let slug = normalized
        .file_name()
        .map(|name| slugify(&name.to_string_lossy()))
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| "root".to_string());
    let hash = Sha256::digest(normalized.as_os_str().as_encoded_bytes());
    let hash8 = hash[..4].iter().fold(String::new(), |mut out, byte| {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
        out
    });
    root.join("workspaces").join(format!("{slug}-{hash8}"))
}

/// One state root per test process, so no test writes under the real `$HOME`.
#[cfg(test)]
pub(crate) fn test_state_root() -> PathBuf {
    std::env::temp_dir().join(format!("eht-test-state-{}", std::process::id()))
}

fn slugify(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .take(40)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn dir(workspace: &str) -> PathBuf {
        workspace_state_dir(Path::new("/state"), Path::new(workspace))
    }

    fn name(workspace: &str) -> String {
        dir(workspace)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn the_slug_is_the_final_component() {
        let name = name("/Users/admin/apps/eht");
        assert!(name.starts_with("eht-"), "{name}");
        assert_eq!(dir("/x").parent().unwrap(), Path::new("/state/workspaces"));
    }

    #[test]
    fn the_filesystem_root_slugs_to_root() {
        assert!(name("/").starts_with("root-"), "{}", name("/"));
    }

    #[test]
    fn non_ascii_and_special_characters_become_dashes() {
        assert!(
            name("/tmp/ünïcode ws").starts_with("-n-code-ws-"),
            "{}",
            name("/tmp/ünïcode ws")
        );
    }

    #[test]
    fn dots_are_normalized_away_before_hashing() {
        assert_eq!(dir("/a/./b"), dir("/a/b"));
        assert_eq!(dir("/a/c/../b"), dir("/a/b"));
    }

    #[test]
    fn distinct_paths_sharing_a_final_component_get_distinct_hashes() {
        assert_ne!(dir("/one/eht"), dir("/two/eht"));
    }

    #[test]
    fn the_hash_is_eight_lowercase_hex_chars() {
        let name = name("/x");
        let hash = name.rsplit('-').next().unwrap();
        assert_eq!(hash.len(), 8);
        assert!(
            hash.chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
    }

    #[test]
    fn slugs_truncate_to_forty_characters() {
        let name = name(&format!("/{}", "a".repeat(100)));
        // 40 slug chars + '-' + 8 hash chars.
        assert_eq!(name.len(), 49, "{name}");
    }
}
