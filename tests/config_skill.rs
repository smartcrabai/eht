//! Keeps `skills/eht-config/SKILL.md` in step with the real config loader.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use eht::config::{self, Config};

const SKILL: &str = include_str!("../skills/eht-config/SKILL.md");

fn load(body: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), body).unwrap();
    config::load(Some(dir.path()), None)
}

#[test]
fn every_yaml_example_loads() {
    // Reading a model spec can look at the jcode config, and a test must not
    // read the user's: run again with an empty jcode home.
    if std::env::var_os("EHT_TEST_JCODE_HOME").is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "every_yaml_example_loads"])
            .env("JCODE_HOME", home.path())
            .env("EHT_TEST_JCODE_HOME", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let examples: Vec<&str> = SKILL
        .split("```yaml\n")
        .skip(1)
        .map(|rest| rest.split_once("```").expect("unclosed yaml block").0)
        .collect();
    assert_ne!(examples.len(), 0, "no yaml examples");
    for example in examples {
        if let Err(error) = load(example) {
            panic!("{example}\n{error:#}");
        }
    }
}

/// The backticked names serde lists after `marker ... expected`, when `value`
/// at the dotted `path` is rejected with that message.
fn expected(path: &str, value: &str, marker: &str) -> Vec<String> {
    let yaml = path
        .rsplit('.')
        .filter(|key| !key.is_empty())
        .fold(value.to_string(), |inner, key| {
            format!("{{{key}: {inner}}}")
        });
    let Err(error) = load(&yaml) else {
        return Vec::new();
    };
    let message = format!("{error:#}");
    let first = message.lines().next().unwrap_or_default();
    let Some((_, names)) = first
        .split_once(marker)
        .and_then(|(_, rest)| rest.split_once("expected"))
    else {
        return Vec::new();
    };
    names
        .split('`')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect()
}

/// Every settable field, as the loader itself reports them.
fn fields(path: &str, out: &mut Vec<String>) {
    let keys = expected(path, "{zz: 0}", "unknown field `zz`");
    // A model spec written out is one field, not a section.
    if keys.is_empty() || keys == ["model", "reasoning_effort"] {
        out.push(path.to_string());
        return;
    }
    for key in keys {
        let child = if path.is_empty() {
            key
        } else {
            format!("{path}.{key}")
        };
        fields(&child, out);
    }
}

#[test]
fn the_field_table_matches_the_loader() {
    let mut loader = Vec::new();
    fields("", &mut loader);
    let rows: Vec<(&str, &str)> = SKILL
        .split_once("## Fields")
        .expect("Fields section")
        .1
        .split("\n## ")
        .next()
        .unwrap()
        .lines()
        .filter_map(|line| Some((line.strip_prefix("| `")?.split_once('`')?.0, line)))
        .collect();

    let mut documented: Vec<&str> = rows.iter().map(|(field, _)| *field).collect();
    documented.sort_unstable();
    loader.sort_unstable();
    assert_eq!(documented, loader, "table rows (left) vs loader (right)");

    for (field, row) in rows {
        for variant in expected(field, "zz", "unknown variant `zz`") {
            assert!(
                row.contains(&format!("`{variant}`")),
                "{field}: value `{variant}` is missing from its row"
            );
        }
    }
}
