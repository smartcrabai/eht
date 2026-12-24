//! `eht` stops at startup on a user config it cannot read.

#![allow(clippy::unwrap_used)]

#[test]
fn a_broken_user_config_stops_eht_with_the_place_of_the_problem() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("eht")).unwrap();
    let path = home.path().join("eht/config.yaml");
    std::fs::write(&path, "modes:\n  token: sk-FAKE\n").unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_eht"))
        .arg(home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains(&path.display().to_string()) && stderr.contains("line 2 column 3"),
        "{stderr}"
    );
    assert!(!stderr.contains("sk-FAKE"), "{stderr}");
}
