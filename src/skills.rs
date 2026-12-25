//! Agent Skills that a user calls with `/name [args]` (ADR-0030).
//!
//! jcode finds the skills; EHT asks it for the list. The one folder EHT reads
//! itself is `~/.claude/skills`, which jcode copies only on its first run.
//! Nothing in a skill is run, and its `allowed-tools` grants nothing.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The largest SKILL.md body that is sent.
pub(crate) const MAX_BODY_BYTES: usize = 256 * 1024;
/// Room for the frontmatter in front of the body.
pub(crate) const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
/// Workspace folders that hold a project's skills.
pub(crate) const PROJECT_DIRS: [&str; 3] = [".jcode/skills", ".agents/skills", ".claude/skills"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Project,
    User,
}

impl Scope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

/// One skill that is listed. `name` and `description` come from the file, so
/// show them through [`clean`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The SKILL.md file.
    pub path: PathBuf,
    pub scope: Scope,
}

impl Skill {
    /// The folder of the skill.
    pub(crate) fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }
}

/// Whether `name` may be offered and called; jcode takes any name.
pub(crate) fn is_callable(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The name and arguments of `/name [args]`.
pub(crate) fn invocation(text: &str) -> Option<(&str, &str)> {
    let command = text.strip_prefix('/')?;
    let (name, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    is_callable(name).then(|| (name, args.trim()))
}

/// `text` as one line that cannot steer the terminal: without ANSI sequences,
/// control characters and direction overrides.
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI ends with a byte in `@..=~`.
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                // OSC and the other string sequences end with BEL or `ESC \`.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

/// The skills of jcode's `skills` runtime command. Relative paths and the
/// scope are resolved against the Session's `workspace`.
pub(crate) fn from_runtime(data: &Value, workspace: &Path) -> Result<Vec<Skill>> {
    let listed = data["skills"]
        .as_array()
        .context("jcode returned no skill list")?;
    Ok(listed
        .iter()
        .filter_map(|entry| {
            let path = workspace.join(entry["path"].as_str()?);
            let project = PROJECT_DIRS
                .iter()
                .any(|dir| path.starts_with(workspace.join(dir)));
            Some(Skill {
                name: entry["name"].as_str()?.to_string(),
                description: entry["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                path,
                scope: if project { Scope::Project } else { Scope::User },
            })
        })
        .collect())
}

/// Add `extra` to `skills` at the lowest precedence, and sort by name.
pub(crate) fn merge(mut skills: Vec<Skill>, extra: Vec<Skill>) -> Vec<Skill> {
    for skill in extra {
        if !skills.iter().any(|listed| listed.name == skill.name) {
            skills.push(skill);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// The skills in `root`, which is `~/.claude/skills`. A folder whose SKILL.md
/// jcode could not load is left out.
pub(crate) fn claude_user(root: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path().join("SKILL.md"))
        .collect();
    paths.sort();
    // One name in two folders: the first folder wins.
    let mut found = BTreeMap::new();
    for path in paths {
        let Some((name, description)) = read_head(&path)
            .ok()
            .and_then(|head| describe(split_frontmatter(&head)?.0))
        else {
            continue;
        };
        found.entry(name.clone()).or_insert(Skill {
            name,
            description,
            path,
            scope: Scope::User,
        });
    }
    found.into_values().collect()
}

/// The name in the start of a SKILL.md, if jcode could load it and EHT could
/// call it.
pub(crate) fn callable_name(head: &str) -> Option<String> {
    let (name, _) = describe(split_frontmatter(head)?.0)?;
    is_callable(&name).then_some(name)
}

/// The body of the SKILL.md at `path`, which is what the model gets.
pub(crate) fn read_body(path: &Path) -> Result<String> {
    let limit = MAX_BODY_BYTES + MAX_FRONTMATTER_BYTES;
    let bytes = read_up_to(path, limit + 1)?;
    let too_large = || {
        format!(
            "{} is larger than the {} KiB a skill may send",
            clean(&path.display().to_string()),
            MAX_BODY_BYTES / 1024
        )
    };
    if bytes.len() > limit {
        bail!(too_large());
    }
    let content = String::from_utf8(bytes).context("SKILL.md is not UTF-8")?;
    let (_, body) = split_frontmatter(&content).context("SKILL.md has no frontmatter")?;
    if body.len() > MAX_BODY_BYTES {
        bail!(too_large());
    }
    Ok(body.to_string())
}

/// What goes with the user's message to the model.
pub(crate) fn reminder(skill: &Skill, body: &str) -> String {
    format!(
        "The user called the skill `{name}` as /{name}. Follow the instructions of its \
         SKILL.md below; in the user's message, what follows /{name} are the arguments. Files that it mentions are \
         relative to {dir}.\n\n{body}",
        name = skill.name,
        dir = skill.dir().display(),
    )
}

/// The start of a regular file; a pipe or a device would block.
fn read_up_to(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let shown = || clean(&path.display().to_string());
    let metadata = std::fs::metadata(path).with_context(|| format!("cannot read {}", shown()))?;
    if !metadata.is_file() {
        bail!("{} is not a regular file", shown());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(limit as u64).read_to_end(&mut bytes))
        .with_context(|| format!("cannot read {}", shown()))?;
    Ok(bytes)
}

fn read_head(path: &Path) -> Result<String> {
    let bytes = read_up_to(path, MAX_FRONTMATTER_BYTES)?;
    // The cut may split a character of the body.
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The frontmatter and the body, split as jcode splits them.
fn split_frontmatter(content: &str) -> Option<(&str, &str)> {
    let rest = content.trim().strip_prefix("---")?;
    let (frontmatter, body) = rest.split_once("---")?;
    Some((frontmatter, body.trim()))
}

/// `name` and `description`. Like jcode, read frontmatter that is not YAML
/// line by line: descriptions with an unquoted `: ` are common.
fn describe(frontmatter: &str) -> Option<(String, String)> {
    #[derive(Deserialize)]
    struct Head {
        name: String,
        description: String,
    }
    if let Ok(head) = serde_saphyr::from_str::<Head>(frontmatter) {
        return Some((head.name, head.description));
    }
    if serde_saphyr::from_str::<Value>(frontmatter).is_ok() {
        return None;
    }
    let line = |key: &str| {
        let value = frontmatter
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
            .trim()
            .trim_matches(['"', '\'']);
        (!value.is_empty()).then(|| value.to_string())
    };
    Some((line("name")?, line("description")?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(root: &Path, dir: &str, content: &str) -> PathBuf {
        let path = root.join(dir).join("SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn skill_file(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\nbody of {name}\n")
    }

    #[test]
    fn only_plain_short_names_are_callable() {
        for name in ["a", "A-b_9", &"x".repeat(64)] {
            assert!(is_callable(name), "{name}");
        }
        for name in [
            "",
            "a b",
            "a/b",
            "a.b",
            "é",
            "a\u{1b}",
            "plugin:skill",
            &"x".repeat(65),
        ] {
            assert!(!is_callable(name), "{name:?}");
        }
        assert_eq!(invocation("/a  two\nlines "), Some(("a", "two\nlines")));
        assert_eq!(invocation("/a"), Some(("a", "")));
        for text in ["a", "/", "/usr/bin/x", " /a"] {
            assert_eq!(invocation(text), None, "{text:?}");
        }
    }

    #[test]
    fn cleaning_removes_escapes_controls_and_line_breaks() {
        assert_eq!(
            clean("\u{1b}[31;1mred\u{1b}[0m\r\nnext\tcell"),
            "red  next cell"
        );
        assert_eq!(
            clean("a\u{1b}]0;title\u{7}b\u{1b}]8;;url\u{1b}\\c\u{1b}(d"),
            "abcd"
        );
        assert_eq!(clean("\u{202e}x\u{0}\u{9b}31m\u{85}y\u{2028}z"), "x31my z");
        assert_eq!(clean("unfinished \u{1b}[31"), "unfinished");
        assert_eq!(clean("café 👩‍💻"), "café 👩‍💻");
    }

    #[test]
    fn jcodes_list_gets_its_scope_from_the_path() {
        let data = json!({"skills": [
            {"name": "p", "description": "d", "path": "/w/.jcode/skills/p/SKILL.md"},
            {"name": "a", "description": "d", "path": "/w/.agents/skills/a/SKILL.md"},
            {"name": "c", "description": "d", "path": ".claude/skills/c/SKILL.md"},
            {"name": "u", "description": "d", "path": "/home/me/.jcode/skills/u/SKILL.md"},
            {"name": "g", "description": "d", "path": "/w/plugins/skills/g/SKILL.md"},
        ]});
        let scopes: Vec<_> = from_runtime(&data, Path::new("/w"))
            .unwrap()
            .into_iter()
            .map(|skill| (skill.name, skill.scope))
            .collect();
        let expected = [
            ("p", Scope::Project),
            ("a", Scope::Project),
            ("c", Scope::Project),
            ("u", Scope::User),
            ("g", Scope::User),
        ];
        assert_eq!(
            scopes,
            expected.map(|(name, scope)| (name.to_string(), scope))
        );
        assert!(from_runtime(&json!({}), Path::new("/w")).is_err());
    }

    #[test]
    fn claude_user_skills_come_last_in_precedence() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "one", &skill_file("shared", "from claude"));
        write(root.path(), "two", &skill_file("mine", "only in claude"));
        let listed = from_runtime(
            &json!({"skills": [{"name": "shared", "description": "from jcode", "path": "/x/SKILL.md"}]}),
            Path::new("/w"),
        )
        .unwrap();
        let merged = merge(listed, claude_user(root.path()));
        let merged: Vec<_> = merged
            .iter()
            .map(|skill| (skill.name.as_str(), skill.description.as_str()))
            .collect();
        assert_eq!(
            merged,
            [("mine", "only in claude"), ("shared", "from jcode")]
        );
    }

    #[test]
    fn broken_claude_skills_are_left_out_and_loose_yaml_is_read() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "plain", "no frontmatter");
        write(root.path(), "open", "---\nname: open\n");
        write(root.path(), "nameless", "---\ndescription: d\n---\n");
        write(
            root.path(),
            "typed",
            "---\nname: [a]\ndescription: d\n---\n",
        );
        write(root.path(), "loose", &skill_file("loose", "deltas: b.args"));
        std::fs::create_dir_all(root.path().join("folder/SKILL.md")).unwrap();
        std::fs::create_dir_all(root.path().join("empty")).unwrap();
        let found = claude_user(root.path());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].description, "deltas: b.args");
        assert_eq!(claude_user(&root.path().join("missing")), []);
    }

    #[test]
    fn a_body_over_the_limit_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let file = |body: usize| {
            let content = format!("---\nname: n\ndescription: d\n---\n{}\n", "x".repeat(body));
            write(root.path(), "n", &content)
        };
        assert_eq!(
            read_body(&file(MAX_BODY_BYTES)).unwrap().len(),
            MAX_BODY_BYTES
        );
        for body in [MAX_BODY_BYTES + 1, MAX_BODY_BYTES * 4] {
            let error = read_body(&file(body)).unwrap_err().to_string();
            assert!(error.contains("256 KiB"), "{error}");
        }
        assert!(read_body(&root.path().join("gone/SKILL.md")).is_err());
    }
}
